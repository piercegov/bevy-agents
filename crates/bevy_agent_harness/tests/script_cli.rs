//! Exercise source expansion, the actual CLI exit status and both BRP methods.
#![cfg(feature = "cli")]

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use bevy::asset::uuid::Uuid;
use bevy::prelude::*;
use bevy_agent_harness::{AgentHarnessPlugin, ScriptAppExt, share};
use serde_json::{Value, json};

#[derive(Resource, Reflect, Default)]
#[reflect(Resource)]
struct Scene {
    hour: i32,
}

#[test]
fn edit_and_rerun_an_include_on_one_live_endpoint() {
    let ip = std::net::Ipv4Addr::LOCALHOST.into();
    let port = share::free_port(ip).unwrap();
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(AgentHarnessPlugin::default().with_port(port))
        .register_script_command("echo", |_, args| Ok(args))
        .register_type::<Scene>()
        .init_resource::<Scene>();
    app.update();
    let start = Instant::now();
    while !share::is_up(ip, port) {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(2));
    }
    let cli = std::thread::spawn(move || {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        let run = |args: &[&str], stdin: &str, success: bool| {
            let mut child = Command::new(env!("CARGO_BIN_EXE_bevy-agent"))
                .current_dir(&dir)
                .args(["--url", &format!("http://{ip}:{port}"), "script"])
                .args(args)
                .arg("--json")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(stdin.as_bytes())
                .unwrap();
            let output = child.wait_with_output().unwrap();
            assert_eq!(
                output.status.code(),
                Some(if success { 0 } else { 1 }),
                "{output:?}"
            );
            serde_json::from_slice::<Value>(&output.stdout).unwrap()
        };
        assert_eq!(run(&["commands"], "", true), json!(["echo"]));
        let setup = dir.join("scripts/setup.ba");
        std::fs::write(dir.join("scripts/test.ba"),
            "include \"setup.ba\"\nparam hour = 12\ncall set_time($hour)\nstep 2\nassert Scene.hour == $hour").unwrap();
        let args = ["run", "scripts/test.ba", "--var", "hour=21"];
        std::fs::write(
            &setup,
            "setup set_time(n)\nset Scene.hour = $n\nassert Scene.hour == 10\nend",
        )
        .unwrap();
        let failure = run(&args, "", false);
        assert_eq!(
            failure["file"],
            setup.canonicalize().unwrap().to_str().unwrap()
        );
        assert_eq!(failure["line"], 3);
        assert_eq!(failure["actual"], 21);
        assert_eq!(failure["expected"], 10);
        std::fs::write(&setup, "setup set_time(n)\nset Scene.hour = $n\nend").unwrap();
        let report = run(&args, "", true);
        assert_eq!(report["checks"], 1);
        assert_eq!(
            report["frame"].as_u64().unwrap(),
            report["start_frame"].as_u64().unwrap() + 2
        );
        let stdin = run(
            &["run", "-"],
            "do echo Scene.hour\nassert $result == 21",
            true,
        );
        assert_eq!(stdin["outputs"][0]["file"], "<stdin>");
        let included = run(&["run"], "include \"scripts/test.ba\"", true);
        assert_eq!(included["ok"], true);
        std::fs::write(&setup, "include \"test.ba\"").unwrap();
        let cycle = run(&args, "", false);
        assert!(
            cycle["error"].as_str().unwrap().contains("cycle"),
            "{cycle}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    });
    while !cli.is_finished() {
        app.update();
        std::thread::sleep(Duration::from_millis(2));
    }
    cli.join().unwrap();
}
