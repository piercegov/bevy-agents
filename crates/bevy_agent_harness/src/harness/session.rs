//! Opt-in loopback transport for a single launch. The launch id is a routing
//! guard against port reuse, not authentication: normal BRP clients still work.

use bevy::asset::uuid::Uuid;
use bevy::prelude::*;
use bevy::remote::{RemoteMethods, http::HostPort};
use bevy::render::RenderApp;

/// Correlates a live game and its launcher. Does not select a port.
pub const LAUNCH_ENV: &str = "BEVY_AGENT_LAUNCH";
pub const SESSION_ENV: &str = "BEVY_AGENT_SESSION";

pub(super) fn configured() -> Option<(u16, Uuid)> {
    let spec = std::env::var(SESSION_ENV).ok()?;
    let (port, id) = spec.split_once(':')?;
    Some((port.parse().ok()?, id.parse().ok()?))
}

pub(crate) fn method(id: Uuid, name: &str) -> String {
    format!("session.{id}.{name}")
}

pub(super) fn install(app: &mut App, id: Uuid) {
    // RemoteHttpPlugin exposes no render-port builder. Its startup system
    // reads HostPort; let the OS pick a separate port instead of sharing 15703.
    if let Some(render) = app.get_sub_app_mut(RenderApp) {
        render.insert_resource(HostPort(0));
    }

    // Bind every request (including exit, watches and later scenario steps)
    // to this launch, even if the game dies *after* a successful status check.
    app.add_systems(PreStartup, move |mut methods: ResMut<RemoteMethods>| {
        for name in methods.methods() {
            let handler = *methods.get(&name).unwrap();
            methods.insert(method(id, &name), handler);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::remote::RemotePlugin;

    #[test]
    fn reused_port_rejects_old_exit_mutations_and_watches_but_keeps_plain_brp() {
        let current = Uuid::new_v4();
        let stale = Uuid::new_v4();
        let mut app = App::new();
        app.add_plugins(
            RemotePlugin::default().with_method_main("harness.exit", super::super::exit),
        );
        install(&mut app, current);
        app.update();
        let methods = app.world().resource::<RemoteMethods>();
        for name in [
            "harness.exit",
            "world.mutate_resources",
            "world.get_components+watch",
        ] {
            assert!(methods.get(name).is_some());
            assert!(methods.get(&method(current, name)).is_some());
            assert!(methods.get(&method(stale, name)).is_none());
        }
    }
}
