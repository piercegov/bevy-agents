//! harness.exit has two phases. Keep updating until readbacks, encoding and
//! pipeline creation settle. Then fence the *last* render after submission:
//! even the update that sends AppExit still runs the render sub-app.
use std::time::{Duration, Instant};

use bevy::prelude::*;
use bevy::remote::{BrpError, BrpResult};
use bevy::render::render_resource::{CachedPipelineState, PipelineCache, PollType};
use bevy::render::renderer::RenderDevice;
use bevy::render::{Extract, ExtractSchedule, Render, RenderApp, RenderSystems};
use serde::Serialize;
use serde_json::Value;

use super::diagnostics::{Pipelines, RenderProbe};
use super::{invalid_params, record::Recorder, screenshot::ScreenshotStore};

/// Set on managed launches. The CLI waits for the OS exit status separately.
pub const REPORT_ENV: &str = "BEVY_AGENT_SHUTDOWN_REPORT";
const DRAIN_LIMIT: Duration = Duration::from_secs(15);
const FENCE_LIMIT: Duration = Duration::from_secs(3);

#[derive(Resource)]
pub(super) struct Shutdown {
    started: Instant,
    recording: bool,
    screenshots: usize,
    failed_before: usize,
    pipelines: Option<usize>,
}

#[derive(Resource, Clone, Serialize)]
struct FinalDrain {
    drain_ms: u128,
    screenshots_at_exit: usize,
    screenshots_pending: usize,
    pipelines_pending_at_exit: Option<usize>,
    recording: Option<Value>,
    errors: Vec<String>,
    pipelines: Option<Pipelines>,
    gpu_wait: Option<String>,
}

pub(super) fn plugin(app: &mut App) {
    app.add_systems(Last, finish.run_if(resource_exists::<Shutdown>));
    if let Some(render) = app.get_sub_app_mut(RenderApp) {
        render
            .add_systems(ExtractSchedule, extract_drain)
            .add_systems(
                Render,
                fence
                    .after(RenderSystems::PostCleanup)
                    .run_if(resource_exists::<FinalDrain>),
            );
    }
}

pub(super) fn allow_capture(world: &World) -> Result<(), BrpError> {
    if world.contains_resource::<Shutdown>() {
        return Err(invalid_params("shutdown in progress"));
    }
    if !world.contains_resource::<RenderProbe>() {
        return Err(invalid_params("no RenderApp; capture requires a renderer"));
    }
    Ok(())
}

/// Begin shutdown once. Repeated requests must never extend the deadline.
pub fn exit(In(_): In<Option<Value>>, world: &mut World) -> BrpResult {
    if !world.contains_resource::<Shutdown>() {
        let mut recorder = world.resource_mut::<Recorder>();
        let recording = recorder.needs_report();
        recorder.stop();
        world.insert_resource(Shutdown {
            started: Instant::now(),
            recording,
            screenshots: world.resource::<ScreenshotStore>().pending(),
            failed_before: world.resource::<ScreenshotStore>().failed(),
            pipelines: world
                .get_resource::<RenderProbe>()
                .and_then(RenderProbe::pending_count),
        });
    }
    Ok(Value::Null)
}

fn finish(
    mut commands: Commands,
    request: Res<Shutdown>,
    shots: Res<ScreenshotStore>,
    recorder: Res<Recorder>,
    render: Option<Res<RenderProbe>>,
    mut exit: MessageWriter<AppExit>,
) {
    let pending = shots.pending();
    let recording = request.recording && recorder.result().is_none();
    let waiting = pending > 0 || recording || render.as_ref().is_some_and(|r| r.pending());
    if waiting && request.started.elapsed() < DRAIN_LIMIT {
        return;
    }
    if recording {
        recorder.cancel("recording did not finalize before the shutdown deadline");
    }
    let video = request.recording.then(|| recorder.result().unwrap());
    let mut errors = Vec::new();
    if shots.failed() > request.failed_before {
        errors.push("screenshot failed during shutdown".into());
    }
    if pending > 0 {
        errors.push(format!("{pending} screenshot readbacks still pending"));
    }
    if let Some(Err(e)) = &video {
        errors.push(format!("recording: {e}"));
    }
    let outcome = if errors.is_empty() {
        AppExit::Success
    } else {
        AppExit::error()
    };
    let report = FinalDrain {
        drain_ms: request.started.elapsed().as_millis(),
        screenshots_at_exit: request.screenshots,
        screenshots_pending: pending,
        pipelines_pending_at_exit: request.pipelines,
        recording: video.and_then(Result::ok),
        errors,
        pipelines: None,
        gpu_wait: None,
    };
    if render.is_some() {
        commands.insert_resource(report);
    } else {
        publish(&report);
    }
    exit.write(outcome);
}

fn extract_drain(mut commands: Commands, report: Extract<Option<Res<FinalDrain>>>) {
    if let Some(report) = report.as_deref() {
        commands.insert_resource(report.clone());
    }
}

fn fence(
    mut report: ResMut<FinalDrain>,
    cache: Option<ResMut<PipelineCache>>,
    device: Option<Res<RenderDevice>>,
) {
    let deadline = Instant::now() + FENCE_LIMIT;
    if let Some(mut cache) = cache {
        // Late specializations may have been queued by this very render.
        // Drive tasks to completion without submitting any more frames.
        cache.process_queue();
        while cache
            .pipelines()
            .any(|p| matches!(p.state, CachedPipelineState::Creating(_)))
            && Instant::now() < deadline
        {
            std::thread::yield_now();
            cache.process_queue();
        }
        let pipelines = Pipelines::sample(&cache);
        if pipelines.pending != 0 {
            report
                .errors
                .push("pipeline compilation did not drain".into());
        }
        report.pipelines = Some(pipelines);
    }
    if let Some(device) = device {
        match device.poll(PollType::Wait {
            submission_index: None,
            timeout: Some(deadline.saturating_duration_since(Instant::now())),
        }) {
            Ok(status) => report.gpu_wait = Some(format!("{status:?}")),
            Err(e) => report.errors.push(format!("GPU wait: {e}")),
        }
    }
    publish(&report);
}

fn publish(report: &FinalDrain) {
    if !report.errors.is_empty() {
        error!("bevy-agent shutdown incomplete: {:?}", report.errors);
    }
    if let Some(path) = std::env::var_os(REPORT_ENV)
        && let Err(e) = std::fs::File::create_new(path)
            .and_then(|file| serde_json::to_writer(file, report).map_err(std::io::Error::other))
    {
        error!("could not write shutdown report: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::{record, screenshot};

    #[test]
    fn no_renderer_rejects_capture_and_shutdown_does_not_reset_its_deadline() {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, record::plugin, screenshot::plugin, plugin));
        assert!(
            screenshot::request(In(None), app.world_mut())
                .unwrap_err()
                .message
                .contains("RenderApp")
        );
        exit(In(None), app.world_mut()).unwrap();
        let start = app.world().resource::<Shutdown>().started;
        exit(In(None), app.world_mut()).unwrap();
        assert_eq!(start, app.world().resource::<Shutdown>().started);
        app.update();
        assert_eq!(app.should_exit(), Some(AppExit::Success));
    }
}
