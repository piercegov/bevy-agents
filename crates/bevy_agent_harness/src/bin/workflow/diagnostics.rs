//! Human display and bounded, best-effort timeout evidence. Never retry a
//! mutation or lose the original error/condition/step while diagnosing it.
use std::fmt;
use std::time::Duration;

use bevy_agent_harness::client::BrpClient;
use serde_json::Value;

fn ms(v: &Value) -> String {
    v.as_f64()
        .map_or_else(|| "n/a".into(), |v| format!("{v:.2} ms"))
}

pub(super) fn summary(d: &Value) -> String {
    let w = &d["wall"];
    let mut text = format!(
        "frame {}  wall {} (smoothed {})  main {}  simulation {}{}",
        d["frame"],
        ms(&w["frame_ms"]),
        ms(&w["smoothed_ms"]),
        ms(&w["main_ms"]),
        ms(&d["simulation_ms"]),
        if d["paused"] == true { " PAUSED" } else { "" }
    );
    let r = &d["render"];
    if r.is_null() {
        text.push_str("\nrenderer unavailable");
    } else {
        text.push_str(&format!(
            "\nrender {} updates  last {} ago  schedule {}  GPU {}",
            r["completed"],
            ms(&r["age_ms"]),
            ms(&r["schedule_ms"]),
            ms(&r["gpu_ms"])
        ));
        let p = &r["pipelines"];
        if p.is_null() {
            text.push_str("\npipelines unavailable");
        } else {
            text.push_str(&format!("\npipelines {} total  {} pending ({} queued, {} compiling, {} waiting for shader)  {} failed",
                p["total"], p["pending"], p["queued"], p["compiling"], p["waiting_for_shader"], p["failed"]));
            for key in ["pending_examples", "failures"] {
                for entry in p[key].as_array().into_iter().flatten() {
                    text.push_str(&format!(
                        "\n  #{} {}  {}",
                        entry["id"],
                        entry["label"].as_str().unwrap_or("(unlabelled)"),
                        entry["error"].as_str().unwrap_or("pending")
                    ));
                }
            }
        }
    }
    let shots = &d["screenshots"];
    if shots.is_object() {
        text.push_str(&format!(
            "\nscreenshots {} requested  {} pending  {} failed",
            shots["requested"], shots["pending"], shots["failed"]
        ));
        for shot in shots["in_flight"].as_array().into_iter().flatten() {
            text.push_str(&format!(
                "  #{} {} for {} ms",
                shot["id"],
                shot["stage"].as_str().unwrap_or("?"),
                shot["age_ms"]
            ));
        }
        if shots["last"].is_object() {
            text.push_str(&format!(
                "  last #{} in {} {}",
                shots["last"]["id"],
                ms(&shots["last"]["elapsed_ms"]),
                shots["last"]["error"].as_str().unwrap_or("")
            ));
        }
    }
    let video = &d["recording"];
    if let Some(state) = video["state"].as_str() {
        text.push_str(&format!(
            "\nvideo {state}  {} captures  {} readbacks pending  {} frames written {}",
            video["captures"],
            video["pending_readbacks"],
            video["frames_written"],
            video["error"].as_str().unwrap_or("")
        ));
    }
    text
}

#[derive(Debug)]
pub(super) struct Evidence {
    pub snapshot: Value,
    pub fresh: bool,
    pub hint: &'static str,
}

impl fmt::Display for Evidence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.snapshot.is_object() {
            write!(
                f,
                "{}\n{}\n",
                if self.fresh {
                    "diagnostics"
                } else {
                    "last known diagnostics"
                },
                summary(&self.snapshot)
            )?;
        }
        f.write_str(self.hint)
    }
}

fn hint(before: &Value, d: &Value, fresh: bool) -> &'static str {
    let p = &d["render"]["pipelines"];
    let positive = |v: &Value| v.as_u64().is_some_and(|n| n > 0);
    if !fresh {
        "No fresh diagnostic reply. Check the game log for a stalled frame, overloaded server or crash."
    } else if positive(&p["failed"]) {
        "Inspect the failed shader labels and game log. More frames may not help."
    } else if positive(&p["pending"]) {
        "Pipelines are pending. Recheck diagnostics for compilation or shader loading progress."
    } else if before["frame"].is_number()
        && d["frame"] != before["frame"]
        && d["render"]["completed"].is_number()
        && d["render"]["completed"] == before["render"]["completed"]
    {
        "Main frames advanced without render progress. Check the render schedule and game log."
    } else if positive(&d["screenshots"]["pending"])
        || positive(&d["recording"]["pending_readbacks"])
    {
        "Capture is outstanding. Check the active camera, target and readback progress."
    } else if d["recording"]["state"] == "finalizing" {
        "Readbacks have finished. Check ffmpeg and output storage."
    } else if d["paused"] == true {
        "Simulation is paused. Step or resume if the condition depends on game time."
    } else {
        "Check the game's loading signal and logs. Pipeline readiness alone cannot confirm game readiness."
    }
}

pub(super) fn error_text(e: &anyhow::Error) -> String {
    // Evidence is the outermost context. Keep the original error first for
    // humans and separate from the structured measurements for JSON.
    if e.downcast_ref::<Evidence>().is_some() {
        return e
            .chain()
            .skip(1)
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(": ");
    }
    format!("{e:#}")
}

pub(super) fn on_error(e: anyhow::Error, client: &BrpClient, before: &Value) -> anyhow::Error {
    let text = e.root_cause().to_string().to_lowercase();
    if !text.contains("timed out")
        && !text.contains("timeout")
        && !text.contains("would block")
        && !text.contains("temporarily unavailable")
    {
        return e;
    }
    let fresh = client
        .with_timeout(Duration::from_millis(250))
        .diagnostics()
        .ok();
    let snapshot = fresh.as_ref().unwrap_or(before);
    e.context(Evidence {
        snapshot: snapshot.clone(),
        fresh: fresh.is_some(),
        hint: hint(before, snapshot, fresh.is_some()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn missing_is_not_a_zero_timing_or_a_stall() {
        let d = json!({"frame": 1, "render": null});
        assert!(summary(&d).contains("wall n/a"));
        assert!(summary(&d).contains("renderer unavailable"));
        assert!(!hint(&Value::Null, &d, true).contains("without render"));
        let before = json!({"frame": 1, "render": {"completed": 1}});
        let after = json!({"frame": 3, "render": {"completed": 1}});
        assert!(hint(&before, &after, true).contains("without render"));
        assert!(hint(&before, &after, false).contains("No fresh"));
    }
}
