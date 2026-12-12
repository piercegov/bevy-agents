//! Exercise the actual detached CLI, wait status and checkout discovery.
//! The fixture runs in its own process and never opens a default port.
#![cfg(all(feature = "cli", unix))]

use std::process::Command;
use std::time::Duration;

use bevy::app::ScheduleRunnerPlugin;
use bevy::asset::uuid::Uuid;
use bevy::prelude::*;
use bevy_agent_harness::AgentHarnessPlugin;
use serde_json::Value;

#[test]
#[ignore = "child process for managed_shutdown"]
fn shutdown_fixture() {
    let mode = std::env::var("BEVY_AGENT_TEST_EXIT").unwrap();
    let mut app = App::new();
    app.add_plugins(MinimalPlugins.set(ScheduleRunnerPlugin::run_loop(Duration::from_millis(5))))
        .add_plugins(AgentHarnessPlugin::default());
    assert_eq!(app.run(), AppExit::Success);
    // The app has already returned. A listener-only test cannot
    // distinguish any of these cases after the process disappears.
    match mode.as_str() {
        "clean" => (),
        "failed" => std::process::exit(7),
        "forced" => {
            // SAFETY: signal this fixture only, after its app has exited.
            unsafe { libc::raise(libc::SIGKILL) };
        }
        _ => unreachable!(),
    }
}

#[test]
fn managed_shutdown() {
    let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    let run = |mode: &str, args: &[&str], ok: bool| {
        let output = Command::new(env!("CARGO_BIN_EXE_bevy-agent"))
            .current_dir(&dir)
            .env("TMPDIR", &dir)
            .env_remove("BEVY_AGENT_URL")
            .env("BEVY_AGENT_TEST_EXIT", mode)
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.success(), ok, "{output:?}");
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    for mode in ["clean", "failed", "forced"] {
        let game = run(
            mode,
            &[
                "run",
                "--isolated",
                "--ready-timeout",
                "10",
                "--",
                std::env::current_exe().unwrap().to_str().unwrap(),
                "--ignored",
                "--exact",
                "shutdown_fixture",
                "--nocapture",
            ],
            true,
        );
        assert!(game["status"]["diagnostics"]["render"].is_null());
        let result = if mode == "clean" {
            // Explicit routing to the same live game must still collect
            // the correct receipt, and never fall back to a default URL.
            run(
                mode,
                &["--url", game["url"].as_str().unwrap(), "stop"],
                true,
            )
        } else {
            run(mode, &["stop"], false)
        };
        assert_eq!(result["outcome"], mode, "{result}");
        assert_eq!(result["pid"], game["status"]["process"]["pid"]);
        if mode == "failed" {
            assert_eq!(result["code"], 7);
        }
        if mode == "forced" {
            assert_eq!(result["signal"], libc::SIGKILL);
        }
        assert_eq!(run(mode, &["stop"], true)["outcome"], "already_stopped");
    }
    std::fs::remove_dir_all(dir).unwrap();
}
