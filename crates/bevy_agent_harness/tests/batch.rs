use bevy::prelude::*;
use bevy_agent_harness::{harness::batch, testing::TestApp};
use serde_json::{Value, json};

#[derive(Resource, Reflect, Default)]
#[reflect(Resource)]
struct Orbit {
    pitch: f32,
}

#[derive(Component, Reflect, Default)]
#[reflect(Component)]
struct Position {
    x: i32,
}

fn scene() -> (TestApp, Entity) {
    let mut app = TestApp::new();
    app.with_app(|app| {
        app.register_type::<Orbit>()
            .register_type::<Position>()
            .init_resource::<Orbit>();
    });
    let player = app.spawn(Position::default());
    app.advance(1);
    (app, player)
}

fn pitch(value: f32) -> Value {
    json!({ "method": "world.mutate_resources", "params": {
        "resource": Orbit::type_path(), "path": "pitch", "value": value
    }})
}

fn position(player: Entity, path: &str) -> Value {
    json!({ "method": "world.mutate_components", "params": {
        "entity": player.to_bits(), "component": Position::type_path(), "path": path, "value": -90
    }})
}

#[test]
fn edits_are_ordered_within_one_frame_and_visible_together() {
    let (mut app, player) = scene();
    let frame = app.frame();
    let result = batch::apply(
        In(Some(json!({ "edits": [
        { "method": "world.insert_resources", "params": {
            "resource": Orbit::type_path(), "value": { "pitch": 1.0 }
        }},
        pitch(-0.2),
        position(player, "x"),
    ] }))),
        app.world_mut(),
    )
    .unwrap();
    assert_eq!(result, json!({ "applied": 3, "frame": frame }));
    assert_eq!(app.frame(), frame);
    app.advance(1);
    assert_eq!(app.resource::<Orbit>().pitch, -0.2);
    assert_eq!(app.component::<Position>(player).x, -90);
}

#[test]
fn failure_reports_index_and_skips_the_rest_including_on_stale_entities() {
    let (mut app, player) = scene();
    for invalid in [
        position(player, "unknown"),
        json!({ "method": "harness.exit", "params": {} }),
    ] {
        let error = batch::apply(
            In(Some(json!({ "edits": [
            pitch(-0.2), invalid, pitch(2.0)
        ] }))),
            app.world_mut(),
        )
        .unwrap_err();
        assert_eq!(error.data.unwrap()["index"], 1);
        assert_eq!(app.resource::<Orbit>().pitch, -0.2);
    }
    app.world_mut().despawn(player);
    let error = batch::apply(
        In(Some(json!({ "edits": [
        position(player, "x"), pitch(2.0)
    ] }))),
        app.world_mut(),
    )
    .unwrap_err();
    assert_eq!(error.code, bevy::remote::error_codes::ENTITY_NOT_FOUND);
    assert_eq!(error.data.unwrap()["applied"], 0);
    assert_eq!(app.resource::<Orbit>().pitch, -0.2);
}

/// Exercise clap, JSON output and the real BRP handlers together without a GPU.
#[cfg(feature = "cli")]
#[test]
fn cli_waits_for_game_state_and_stops_before_the_next_group_on_timeout() {
    use bevy::remote::{RemotePlugin, http::RemoteHttpPlugin};
    use bevy_agent_harness::{harness, share};
    use std::process::Command;
    use std::time::Duration;

    let ip = std::net::Ipv4Addr::LOCALHOST.into();
    let port = share::free_port(ip).unwrap();
    let mut app = TestApp::new();
    app.with_app(|app| {
        app.register_type::<Orbit>()
            .init_resource::<Orbit>()
            .add_plugins((
                RemotePlugin::default()
                    .with_method_main("harness.status", harness::status)
                    .with_method_main("harness.diagnostics", harness::diagnostics::get)
                    .with_method_main("harness.batch", batch::apply),
                RemoteHttpPlugin::default().with_port(port),
            ));
    });
    app.advance(1);
    let started = std::time::Instant::now();
    while !share::is_up(ip, port) {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "BRP did not start"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    let cli = std::thread::spawn(move || {
        let run = |commands: &[&str], success: bool| {
            let output = Command::new(env!("CARGO_BIN_EXE_bevy-agent"))
                .args(["--url", &format!("http://{ip}:{port}"), "--json", "batch"])
                .args(commands)
                .output()
                .unwrap();
            assert_eq!(output.status.success(), success, "{output:?}");
            serde_json::from_slice::<Value>(&output.stdout).unwrap()
        };
        let success = run(
            &[
                "resource mutate Orbit pitch -3",
                "resource mutate Orbit pitch -2",
                "wait --until Orbit.pitch=-2 --timeout 2",
            ],
            true,
        );
        assert_eq!(success["steps"][0]["result"]["applied"], 2);
        assert_eq!(success["steps"][2]["result"]["matched"], true);
        let failure = run(
            &[
                "resource mutate Orbit pitch -1",
                "wait --until Orbit.pitch=0 --timeout 0.25",
                "resource mutate Orbit pitch 1",
            ],
            false,
        );
        assert_eq!(failure["step"], 2, "{failure}");
        assert_eq!(failure["last"], -1.0);
        assert_eq!(failure["matched"], false);
        assert_eq!(failure["diagnostics_fresh"], true, "{failure}");
        assert!(failure["diagnostics"]["render"].is_null());
        assert!(failure["diagnostics"]["wall"]["frame_ms"].is_number());
        assert!(failure["error"].as_str().unwrap().contains("timed out"));
    });
    while !cli.is_finished() {
        app.advance(1);
        std::thread::sleep(Duration::from_millis(2));
    }
    cli.join().unwrap();
    assert_eq!(app.resource::<Orbit>().pitch, -1.0);
}
