//! Screenshots over BRP. Capture is asynchronous in Bevy, so the flow is:
//! `harness.screenshot` (returns an id) then `harness.screenshot.result+watch`
//! (streams one result when the image is ready).

use std::collections::HashMap;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use base64::Engine;
use bevy::camera::RenderTarget;
use bevy::prelude::*;
use bevy::remote::{BrpError, BrpResult};
use bevy::render::view::screenshot::{Capturing, Screenshot, ScreenshotCaptured};
use bevy::window::{PrimaryWindow, WindowRef};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{invalid_params, parse_params};

#[derive(Debug)]
pub enum ShotState {
    Pending { entity: Entity, since: Instant },
    Done(Value),
    Failed(String),
}

#[derive(Resource, Default, Clone)]
pub struct ScreenshotStore {
    inner: Arc<Mutex<StoreInner>>,
}

#[derive(Default)]
struct StoreInner {
    next_id: u64,
    pending: usize,
    failed: usize,
    last: Option<Value>,
    shots: HashMap<u64, ShotState>,
}

impl ScreenshotStore {
    fn allocate(&self, entity: Entity) -> u64 {
        let mut inner = self.inner.lock().unwrap();
        let id = inner.next_id;
        inner.next_id += 1;
        inner.pending += 1;
        inner.shots.insert(
            id,
            ShotState::Pending {
                entity,
                since: Instant::now(),
            },
        );
        id
    }
    fn set(&self, id: u64, state: ShotState) {
        let mut inner = self.inner.lock().unwrap();
        let Some(ShotState::Pending { since, .. }) = inner.shots.get(&id) else {
            return;
        };
        let elapsed = since.elapsed();
        let error = match &state {
            ShotState::Failed(e) => {
                inner.failed += 1;
                Some(e)
            }
            _ => None,
        };
        inner.last =
            Some(json!({"id": id, "elapsed_ms": elapsed.as_secs_f64() * 1000.0, "error": error}));
        inner.pending -= 1;
        inner.shots.insert(id, state);
    }

    pub(super) fn failed(&self) -> usize {
        self.inner.lock().unwrap().failed
    }

    pub(super) fn pending(&self) -> usize {
        self.inner.lock().unwrap().pending
    }

    pub(super) fn progress(&self, world: &World) -> Value {
        let inner = self.inner.lock().unwrap();
        let mut pending = Vec::new();
        for (&id, state) in &inner.shots {
            if let ShotState::Pending { entity, since } = state {
                pending.push(json!({
                    "id": id, "age_ms": since.elapsed().as_millis(),
                    "stage": stage(world, *entity),
                }));
                if pending.len() == 8 {
                    break;
                }
            }
        }
        json!({
            "requested": inner.next_id, "pending": inner.pending, "failed": inner.failed,
            "in_flight": pending, "last": inner.last,
        })
    }
    fn take_if_done(&self, id: u64) -> Option<Result<Value, String>> {
        let mut inner = self.inner.lock().unwrap();
        match inner.shots.get(&id) {
            Some(ShotState::Pending { .. }) => None,
            Some(ShotState::Done(_)) | Some(ShotState::Failed(_)) => {
                match inner.shots.remove(&id) {
                    Some(ShotState::Done(v)) => Some(Ok(v)),
                    Some(ShotState::Failed(e)) => Some(Err(e)),
                    _ => unreachable!(),
                }
            }
            None => Some(Err(format!("unknown screenshot id {id}"))),
        }
    }
}

pub(crate) fn stage(world: &World, entity: Entity) -> &'static str {
    if world.get::<Capturing>(entity).is_some() {
        "awaiting_readback"
    } else if world.get::<Screenshot>(entity).is_some() {
        "queued"
    } else {
        "missing_entity"
    }
}

pub(crate) fn plugin(app: &mut App) {
    app.init_resource::<ScreenshotStore>();
}

#[derive(Deserialize, Default)]
struct ShotParams {
    /// Where to save the PNG. Relative paths are resolved against the game's
    /// working directory. When omitted the PNG is returned base64-encoded.
    #[serde(default)]
    path: Option<PathBuf>,
    /// Capture whatever this camera renders to (window or image target).
    #[serde(default)]
    camera: Option<u64>,
    /// Capture this window entity.
    #[serde(default)]
    window: Option<u64>,
}

/// Convert a captured `Image` to an RGBA8 `image::RgbaImage`.
pub fn to_rgba(image: Image) -> Result<image::RgbaImage, String> {
    let dynamic = image
        .try_into_dynamic()
        .map_err(|e| format!("unsupported screenshot format: {e}"))?;
    Ok(dynamic.to_rgba8())
}

/// Encode as PNG bytes.
pub fn encode_png(rgba: &image::RgbaImage) -> Result<Vec<u8>, String> {
    let mut buf = Cursor::new(Vec::new());
    rgba.write_to(&mut buf, image::ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    Ok(buf.into_inner())
}

/// Pick what to capture: an explicit camera or window, else the headless
/// offscreen image, else the primary window, else any camera rendering to an image.
pub(crate) fn resolve_target(
    world: &mut World,
    camera: Option<u64>,
    window: Option<u64>,
) -> Result<RenderTarget, BrpError> {
    if let Some(bits) = camera {
        let entity =
            Entity::try_from_bits(bits).ok_or_else(|| invalid_params("bad camera entity"))?;
        if world.get::<Camera>(entity).is_none() {
            return Err(invalid_params("no Camera on the requested entity"));
        }
        return Ok(world
            .get::<RenderTarget>(entity)
            .cloned()
            .unwrap_or_else(|| RenderTarget::Window(WindowRef::Primary)));
    }
    if let Some(bits) = window {
        let entity =
            Entity::try_from_bits(bits).ok_or_else(|| invalid_params("bad window entity"))?;
        if world.get::<Window>(entity).is_none() {
            return Err(invalid_params("no Window on the requested entity"));
        }
        if let Some(offscreen) = world.get_resource::<super::headless::OffscreenTarget>() {
            if world.get::<PrimaryWindow>(entity).is_none() {
                return Err(invalid_params(
                    "headless capture supports only the primary window",
                ));
            }
            return Ok(RenderTarget::Image(offscreen.0.clone().into()));
        }
        return Ok(RenderTarget::Window(WindowRef::Entity(entity)));
    }
    if let Some(offscreen) = world.get_resource::<super::headless::OffscreenTarget>() {
        // Headless: the window has no surface; every window camera renders here.
        return Ok(RenderTarget::Image(offscreen.0.clone().into()));
    }
    let has_primary = world
        .query_filtered::<Entity, With<PrimaryWindow>>()
        .iter(world)
        .next()
        .is_some();
    if has_primary {
        return Ok(RenderTarget::Window(WindowRef::Primary));
    }
    // Headless: pick the first active camera with an image target.
    let mut q = world.query::<(&Camera, &RenderTarget)>();
    q.iter(world)
        .filter(|(c, _)| c.is_active)
        .find_map(|(_, t)| matches!(t, RenderTarget::Image(_)).then(|| t.clone()))
        .ok_or_else(|| invalid_params("no primary window and no camera rendering to an image"))
}

// Bevy discards duplicate targets within a frame. Share a queued capture
// regardless of whether the screenshot or the recording requested it first.
pub(super) fn queued_target<'a>(
    target: &RenderTarget,
    primary: Option<Entity>,
    mut shots: impl Iterator<Item = (Entity, &'a Screenshot)>,
) -> Option<Entity> {
    let normalized = target.normalize(primary)?;
    shots
        .find(|(_, shot)| shot.0.normalize(primary).as_ref() == Some(&normalized))
        .map(|(entity, _)| entity)
}

/// `harness.screenshot`
pub fn request(In(params): In<Option<Value>>, world: &mut World) -> BrpResult {
    super::shutdown::allow_capture(world)?;
    let p: ShotParams = parse_params(params)?;
    let target = resolve_target(world, p.camera, p.window)?;

    let store = world.resource::<ScreenshotStore>().clone();
    let primary = world
        .query_filtered::<Entity, With<PrimaryWindow>>()
        .iter(world)
        .next();
    let mut shots = world.query_filtered::<(Entity, &Screenshot), Without<Capturing>>();
    let entity = queued_target(&target, primary, shots.iter(world))
        .unwrap_or_else(|| world.spawn(Screenshot(target)).id());
    let id = store.allocate(entity);
    let pipelines = world
        .resource::<super::diagnostics::RenderProbe>()
        .pending_count();
    let path = p.path.map(|p| {
        if p.is_absolute() {
            p
        } else {
            std::env::current_dir().map(|d| d.join(&p)).unwrap_or(p)
        }
    });

    world
        .entity_mut(entity)
        .observe(move |captured: On<ScreenshotCaptured>| {
            let image = captured.event().image.clone();
            let result = (|| -> Result<Value, String> {
                let rgba = to_rgba(image)?;
                let (width, height) = rgba.dimensions();
                match &path {
                    Some(path) => {
                        if let Some(parent) = path.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        rgba.save(path)
                            .map_err(|e| format!("saving {}: {e}", path.display()))?;
                        Ok(json!({ "path": path, "width": width, "height": height }))
                    }
                    None => {
                        let png = encode_png(&rgba)?;
                        Ok(json!({
                            "png_base64": base64::engine::general_purpose::STANDARD.encode(png),
                            "width": width,
                            "height": height,
                        }))
                    }
                }
            })();
            match result {
                Ok(mut v) => {
                    v["pipelines_pending_at_request"] = json!(pipelines);
                    store.set(id, ShotState::Done(v));
                }
                Err(e) => store.set(id, ShotState::Failed(e)),
            }
        });

    Ok(json!({ "id": id }))
}

#[derive(Deserialize, Default)]
struct ResultParams {
    id: u64,
}

/// `harness.screenshot.result+watch`
pub fn poll_result(
    In(params): In<Option<Value>>,
    store: Res<ScreenshotStore>,
) -> BrpResult<Option<Value>> {
    let p: ResultParams = parse_params(params)?;
    match store.take_if_done(p.id) {
        None => Ok(None),
        Some(Ok(v)) => Ok(Some(v)),
        Some(Err(e)) => Err(BrpError::internal(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::{record, shutdown};

    #[test]
    fn shutdown_drives_readbacks_even_without_a_watcher() {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, record::plugin, plugin, shutdown::plugin));
        let shots = app.world().resource::<ScreenshotStore>().clone();
        let entity = app.world_mut().spawn(Screenshot::primary_window()).id();
        let id = shots.allocate(entity);
        shutdown::exit(In(None), app.world_mut()).unwrap();
        app.update();
        assert!(app.should_exit().is_none());
        assert_eq!(
            shots.progress(app.world())["in_flight"][0]["stage"],
            "queued"
        );
        app.world_mut().entity_mut(entity).insert(Capturing);
        assert_eq!(
            shots.progress(app.world())["in_flight"][0]["stage"],
            "awaiting_readback"
        );
        shots.set(id, ShotState::Done(json!({"path": "shot.png"})));
        app.update();
        assert_eq!(app.should_exit(), Some(AppExit::Success));
        assert!(shots.take_if_done(id).unwrap().is_ok());
    }
}
