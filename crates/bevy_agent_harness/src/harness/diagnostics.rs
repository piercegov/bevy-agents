//! Cheap measurements at schedule boundaries. Bevy's Time<Real> can be driven
//! manually by the stepper, so it cannot measure how long these updates take.
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bevy::diagnostic::FrameCount;
use bevy::prelude::*;
use bevy::remote::BrpResult;
use bevy::render::render_resource::{
    CachedPipeline, CachedPipelineState, PipelineCache, PipelineDescriptor,
};
use bevy::render::{Render, RenderApp, RenderSystems};
use bevy::shader::ShaderCacheError;
use serde::Serialize;
use serde_json::{Value, json};

use super::{record::Recorder, screenshot::ScreenshotStore};

pub(crate) fn plugin(app: &mut App) {
    app.init_resource::<FrameTimes>()
        .add_systems(First, begin_frame)
        .add_systems(Last, end_frame);
    if let Some(render) = app.get_sub_app_mut(RenderApp) {
        let probe = RenderProbe::default();
        render
            .insert_resource(probe.clone())
            .init_resource::<RenderStart>()
            .add_systems(
                Render,
                (
                    begin_render.before(RenderSystems::ExtractCommands),
                    end_render.after(RenderSystems::PostCleanup),
                ),
            );
        app.insert_resource(probe);
    }
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

#[derive(Default, Resource)]
struct FrameTimes {
    start: Option<Instant>,
    interval: Option<Duration>,
    main: Option<Duration>,
    mean_ms: Option<f64>,
}

fn begin_frame(mut t: ResMut<FrameTimes>) {
    let now = Instant::now();
    if let Some(previous) = t.start.replace(now) {
        let interval = now.duration_since(previous);
        t.interval = Some(interval);
        let sample = ms(interval);
        t.mean_ms = Some(t.mean_ms.map_or(sample, |old| old + 0.1 * (sample - old)));
    }
}

fn end_frame(mut t: ResMut<FrameTimes>) {
    t.main = t.start.map(|s| s.elapsed());
}

#[derive(Resource, Default)]
struct RenderStart(Option<Instant>);

fn begin_render(mut start: ResMut<RenderStart>) {
    start.0 = Some(Instant::now());
}

#[derive(Default, Clone, Serialize)]
pub(super) struct Pipelines {
    total: usize,
    pub pending: usize,
    queued: usize,
    compiling: usize,
    waiting_for_shader: usize,
    failed: usize,
    pending_examples: Vec<Value>,
    failures: Vec<Value>,
}

impl Pipelines {
    pub fn sample(cache: &PipelineCache) -> Self {
        Self::from_pipelines(cache.pipelines())
    }

    fn from_pipelines<'a>(pipelines: impl Iterator<Item = &'a CachedPipeline>) -> Self {
        let mut counts = Self::default();
        for (id, pipeline) in pipelines.enumerate() {
            counts.total += 1;
            let label = match &pipeline.descriptor {
                PipelineDescriptor::RenderPipelineDescriptor(d) => &d.label,
                PipelineDescriptor::ComputePipelineDescriptor(d) => &d.label,
                PipelineDescriptor::MeshPipelineDescriptor(d) => &d.label,
            };
            match &pipeline.state {
                CachedPipelineState::Ok(_) => continue,
                CachedPipelineState::Creating(_) => counts.compiling += 1,
                CachedPipelineState::Queued => counts.queued += 1,
                // Bevy retries these two states. Other shader errors are terminal.
                CachedPipelineState::Err(
                    ShaderCacheError::ShaderNotLoaded(_)
                    | ShaderCacheError::ShaderImportNotYetAvailable,
                ) => counts.waiting_for_shader += 1,
                CachedPipelineState::Err(error) => {
                    counts.failed += 1;
                    if counts.failures.len() < 4 {
                        let reason: String = error.to_string().chars().take(512).collect();
                        counts
                            .failures
                            .push(json!({"id": id, "label": label, "error": reason}));
                    }
                    continue;
                }
            }
            counts.pending += 1;
            if counts.pending_examples.len() < 4 {
                counts
                    .pending_examples
                    .push(json!({"id": id, "label": label}));
            }
        }
        counts
    }
}

#[derive(Resource, Default, Clone)]
pub(super) struct RenderProbe(Arc<Mutex<RenderStats>>);

#[derive(Default)]
struct RenderStats {
    completed: u64,
    end: Option<Instant>,
    duration: Option<Duration>,
    pipelines: Option<Pipelines>,
}

impl RenderProbe {
    pub fn pending_count(&self) -> Option<usize> {
        self.0.lock().unwrap().pipelines.as_ref().map(|p| p.pending)
    }

    pub fn pending(&self) -> bool {
        let stats = self.0.lock().unwrap();
        stats.end.is_none() || stats.pipelines.as_ref().is_some_and(|p| p.pending > 0)
    }
}

fn end_render(start: Res<RenderStart>, probe: Res<RenderProbe>, cache: Option<Res<PipelineCache>>) {
    let now = Instant::now();
    let mut stats = probe.0.lock().unwrap();
    stats.end = Some(now);
    stats.completed += 1;
    stats.duration = start.0.map(|s| now.duration_since(s));
    let Some(cache) = cache else {
        stats.pipelines = None;
        return;
    };
    // Avoid walking a potentially large stable cache every frame. Re-sample
    // when work arrives, while pending, and on the transition back to idle.
    if cache.waiting_pipelines().next().is_some()
        || stats
            .pipelines
            .as_ref()
            .is_none_or(|p| p.pending > 0 || cache.pipelines().size_hint().1 != Some(p.total))
    {
        stats.pipelines = Some(Pipelines::sample(&cache));
    }
}

/// Snapshot shared by the live harness and TestApp. Absent measurements are null.
pub fn snapshot(world: &World) -> Value {
    let t = world.get_resource::<FrameTimes>();
    let render = world.get_resource::<RenderProbe>().map(|probe| {
        let s = probe.0.lock().unwrap();
        json!({
            "completed": s.completed,
            "age_ms": s.end.map(|at| ms(at.elapsed())),
            "schedule_ms": s.duration.map(ms),
            "pipelines": s.pipelines,
            "gpu_ms": null,
        })
    });
    json!({
        "frame": world.get_resource::<FrameCount>().map(|f| f.0),
        "paused": world.get_resource::<Time<Virtual>>().map(|v| v.is_paused()),
        "simulation_ms": world.get_resource::<Time<Virtual>>().map(|v| ms(v.delta())),
        "wall": {
            "frame_ms": t.and_then(|t| t.interval).map(ms),
            "smoothed_ms": t.and_then(|t| t.mean_ms),
            "main_ms": t.and_then(|t| t.main).map(ms),
        },
        "render": render,
        "screenshots": world.get_resource::<ScreenshotStore>().map(|s| s.progress(world)),
        "recording": world.get_resource::<Recorder>().map(Recorder::progress),
        "shutting_down": world.contains_resource::<super::shutdown::Shutdown>(),
    })
}

pub fn get(In(_): In<Option<Value>>, world: &mut World) -> BrpResult {
    Ok(snapshot(world))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_imports_are_pending_but_compile_errors_are_terminal() {
        let pipelines = [
            CachedPipelineState::Queued,
            CachedPipelineState::Err(ShaderCacheError::ShaderImportNotYetAvailable),
            CachedPipelineState::Err(ShaderCacheError::ProcessShaderError("bad syntax".into())),
        ]
        .map(|state| CachedPipeline {
            descriptor: PipelineDescriptor::ComputePipelineDescriptor(Box::default()),
            state,
        });
        let counts = Pipelines::from_pipelines(pipelines.iter());
        assert_eq!((counts.total, counts.pending, counts.failed), (3, 2, 1));
        assert_eq!((counts.waiting_for_shader, counts.queued), (1, 1));
        assert!(
            counts.failures[0]["error"]
                .as_str()
                .unwrap()
                .contains("bad syntax")
        );
    }
}
