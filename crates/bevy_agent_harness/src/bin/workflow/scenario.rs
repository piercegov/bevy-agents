//! A scenario is data: command lines are tokenized and parsed by clap, never
//! passed to a shell. The URL and output format belong to the invocation.
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use bevy_agent_harness::client::{BrpClient, RpcError};
use clap::Parser;
use serde_json::{Value, json};

use super::{
    Action, Cmd, Out, RecordCmd, ResourceCmd, condition::Observation, parse_json,
    parse_json_object, resolve_entity, resolve_map,
};

pub(super) fn read(file: &Path) -> Result<Vec<String>> {
    let bytes = std::fs::read(file).with_context(|| format!("reading {}", file.display()))?;
    serde_json::from_slice(&bytes).with_context(|| {
        format!(
            "{}: expected a JSON array of command strings",
            file.display()
        )
    })
}

pub(super) fn batch(commands: Vec<String>) -> Result<Vec<String>> {
    if !commands.is_empty() {
        return Ok(commands);
    }
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input)?;
    if input.trim_start().starts_with('[') {
        return Ok(serde_json::from_str(&input)?);
    }
    Ok(input
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect())
}

#[derive(Parser)]
struct Line {
    #[arg(long, global = true)]
    timeout: Option<f64>,
    #[command(subcommand)]
    cmd: Cmd,
}

impl Line {
    fn parse_command(s: &str) -> Result<Self> {
        let words = shlex::split(s).context("unclosed quote or escape")?;
        let line = Self::try_parse_from(std::iter::once("bevy-agent".to_string()).chain(words))?;
        match line.cmd {
            Cmd::Action(
                Action::Key { no_wait: true, .. }
                | Action::Click { no_wait: true, .. }
                | Action::Step { no_wait: true, .. },
            ) => bail!("--no-wait is incompatible with ordered execution"),
            Cmd::Record(RecordCmd::Stop { share: true, .. }) => {
                bail!("run share separately after the scenario")
            }
            Cmd::Action(_)
            | Cmd::Record(_)
            | Cmd::Mutate { .. }
            | Cmd::Insert { .. }
            | Cmd::Resource(ResourceCmd::Set { .. } | ResourceCmd::Mutate { .. }) => Ok(line),
            _ => bail!(
                "expected mutate, insert, resource set/mutate, wait, pause, resume, speed, step, key, click, mouse, screenshot or record"
            ),
        }
    }
}

#[derive(Debug)]
struct FailedStep {
    number: usize,
    command: String,
}

impl std::fmt::Display for FailedStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "step {} (`{}`)", self.number, self.command)
    }
}

pub(super) fn failure(error: &anyhow::Error) -> Value {
    let mut result = error
        .downcast_ref::<Observation>()
        .map(|o| o.0.clone())
        .or_else(|| {
            error
                .downcast_ref::<super::script::Failure>()
                .map(|f| f.0.clone())
        })
        .or_else(|| {
            error
                .downcast_ref::<bevy_agent_harness::harness::script::Line>()
                .map(|l| json!(l))
        })
        .unwrap_or_else(|| json!({}));
    if let Some(d) = error.downcast_ref::<super::diagnostics::Evidence>() {
        result["diagnostics"] = d.snapshot.clone();
        result["diagnostics_fresh"] = json!(d.fresh);
        result["hint"] = json!(d.hint);
    }
    if let Some(step) = error.downcast_ref::<FailedStep>() {
        result["step"] = json!(step.number);
        result["command"] = json!(step.command);
    }
    result["ok"] = json!(false);
    result["error"] = json!(super::diagnostics::error_text(error));
    result
}

// Resolve short names and @entities before issuing any writes in the group.
fn edit(client: &BrpClient, cmd: Cmd, names: &mut Option<Vec<Value>>) -> Result<Value> {
    let (method, params) = match cmd {
        Cmd::Mutate {
            entity,
            component,
            path,
            value,
        } => (
            "world.mutate_components",
            json!({
                "entity": resolve_entity(client, &entity, names)?, "component": client.resolve_component(&component)?,
                "path": path, "value": parse_json(&value)?,
            }),
        ),
        Cmd::Insert { entity, components } => (
            "world.insert_components",
            json!({
                "entity": resolve_entity(client, &entity, names)?, "components": resolve_map(client, parse_json_object(&components)?)?,
            }),
        ),
        Cmd::Resource(ResourceCmd::Set { name, value }) => (
            "world.insert_resources",
            json!({
                "resource": client.resolve_resource(&name)?, "value": parse_json(&value)?,
            }),
        ),
        Cmd::Resource(ResourceCmd::Mutate { name, path, value }) => (
            "world.mutate_resources",
            json!({
                "resource": client.resolve_resource(&name)?, "path": path, "value": parse_json(&value)?,
            }),
        ),
        _ => unreachable!("validated in parse_command"),
    };
    Ok(json!({ "method": method, "params": params }))
}

pub(super) fn run(
    client: &BrpClient,
    out: &Out,
    timeout: Duration,
    commands: Vec<String>,
) -> Result<()> {
    ensure!(!commands.is_empty(), "expected at least one command");
    let failed = |index: usize| FailedStep {
        number: index + 1,
        command: commands[index].clone(),
    };
    // Reject malformed command lines before changing the world.
    let lines = commands
        .iter()
        .enumerate()
        .map(|(i, s)| Line::parse_command(s).with_context(|| failed(i)))
        .collect::<Result<Vec<_>>>()?;
    let mut results = Vec::new();
    let mut lines = lines.into_iter().enumerate().peekable();
    while let Some((i, line)) = lines.next() {
        let (end, value) = if matches!(line.cmd, Cmd::Action(_) | Cmd::Record(_)) {
            let limit = line
                .timeout
                .map(Duration::try_from_secs_f64)
                .transpose()
                .context("invalid --timeout")
                .with_context(|| failed(i))?
                .unwrap_or(timeout);
            let value = match line.cmd {
                Cmd::Action(action) => action.execute(client, limit).map(|r| r.value()),
                Cmd::Record(record) => record.execute(client, limit),
                _ => unreachable!(),
            }
            .with_context(|| failed(i))?;
            (i, value)
        } else {
            let mut names = None;
            let mut edits = vec![edit(client, line.cmd, &mut names).with_context(|| failed(i))?];
            while let Some((j, line)) =
                lines.next_if(|(_, l)| !matches!(l.cmd, Cmd::Action(_) | Cmd::Record(_)))
            {
                edits.push(edit(client, line.cmd, &mut names).with_context(|| failed(j))?);
            }
            let end = i + edits.len() - 1;
            let result = client
                .call("harness.batch", Some(json!({ "edits": edits })))
                .map_err(|error| {
                    let rpc = error.downcast_ref::<RpcError>();
                    let offset = rpc
                        .and_then(|rpc| rpc.data.as_ref())
                        .and_then(|d| d["index"].as_u64())
                        .unwrap_or(0) as usize;
                    let error = if rpc.is_some_and(|rpc| {
                        rpc.code == i64::from(bevy::remote::error_codes::METHOD_NOT_FOUND)
                    }) {
                        error.context(
                            "harness.batch unavailable; rebuild the game with the updated harness",
                        )
                    } else {
                        error
                    };
                    error.context(failed(i + offset.min(end - i)))
                })?;
            (end, result)
        };
        for (offset, command) in commands[i..=end].iter().enumerate() {
            let step = i + offset + 1;
            if out.json {
                results.push(json!({ "step": step, "command": command, "result": value }));
            } else {
                println!("{step}  {command}  ok");
            }
        }
    }
    if out.json {
        out.value(json!({ "ok": true, "steps": results }));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supports_demo_and_preserves_json_and_negative_numbers() {
        let demo: Vec<String> =
            serde_json::from_str(include_str!("../../../examples/preview.json")).unwrap();
        for command in demo {
            Line::parse_command(&command).unwrap();
        }
        let cmd = Line::parse_command("resource mutate CameraOrbit pitch -0.2")
            .unwrap()
            .cmd;
        assert!(matches!(cmd, Cmd::Resource(ResourceCmd::Mutate { value, .. }) if value == "-0.2"));
        let cmd = Line::parse_command("mutate '@Player One' Transform translation '[-1, 0, 2]'")
            .unwrap()
            .cmd;
        assert!(
            matches!(cmd, Cmd::Mutate { entity, value, .. } if entity == "@Player One" && value == "[-1, 0, 2]")
        );
    }

    #[test]
    fn invalid_line_prevents_execution_and_reports_its_position() {
        Line::parse_command("record start -o demo.mp4 --quality high --cursor").unwrap();
        Line::parse_command("record stop").unwrap();
        for invalid in [
            "record stop --share",
            "record start --quality ultra",
            "stop",
            "run -- foo",
            "key d --no-wait",
            "step --url http://other",
            "wait 1 --until Done=true",
            "key 'bad",
        ] {
            let err = run(
                &BrpClient::local(0),
                &Out {
                    json: true,
                    short: false,
                },
                Duration::ZERO,
                vec!["pause".into(), invalid.into(), "resume".into()],
            )
            .unwrap_err();
            let failure = failure(&err);
            assert_eq!(failure["step"], 2, "{failure}");
            assert_eq!(failure["command"], invalid);
        }
    }

    #[test]
    fn wait_failure_retains_last_observation_and_step() {
        let err = anyhow::anyhow!("timed out")
            .context(Observation(json!({
                "condition": "Loading.done=true", "matched": false, "last": false
            })))
            .context(FailedStep {
                number: 3,
                command: "wait --until Loading.done=true".into(),
            });
        let result = failure(&err);
        assert_eq!(result["step"], 3);
        assert_eq!(result["last"], false);
        assert!(
            result["error"]
                .as_str()
                .unwrap()
                .contains("last observed false")
        );
    }
}
