//! Client-side file handling only. A single start and at most one result
//! stream, regardless of loop count, step length or number of observations.
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use bevy_agent_harness::client::{BrpClient, RpcError};
use bevy_agent_harness::harness::script::Line;
use serde_json::{Map, Value, json};

use super::Out;

#[derive(Debug)]
pub(super) struct Failure(pub Value);

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0["error"].as_str().unwrap_or("script failed"))
    }
}
impl std::error::Error for Failure {}

#[derive(Default)]
struct Source {
    lines: Vec<Line>,
    stack: Vec<PathBuf>,
    bytes: usize,
}

impl Source {
    fn load(&mut self, path: &Path) -> Result<()> {
        ensure!(self.stack.len() < 16, "include depth exceeds 16");
        let stdin = self.stack.is_empty() && path == Path::new("-");
        let mut text = String::new();
        let file = if stdin {
            std::io::stdin().take(1_048_577).read_to_string(&mut text)?;
            PathBuf::from("<stdin>")
        } else {
            let file = path
                .canonicalize()
                .with_context(|| format!("opening {}", path.display()))?;
            ensure!(
                !self.stack.contains(&file),
                "include cycle at {}",
                file.display()
            );
            std::fs::File::open(&file)?
                .take(1_048_577)
                .read_to_string(&mut text)?;
            file
        };
        self.bytes += text.len();
        ensure!(self.bytes <= 1_048_576, "expanded script exceeds 1 MiB");
        self.stack.push(file.clone());
        for (index, command) in text.lines().enumerate() {
            let command = command.trim();
            if command.is_empty() || command.starts_with('#') {
                continue;
            }
            let line = Line {
                file: file.display().to_string(),
                line: index + 1,
                command: command.to_owned(),
            };
            if command.split_whitespace().next() == Some("include") {
                let words = shlex::split(command)
                    .filter(|w| w.len() == 2)
                    .context("expected include \"file\"")
                    .with_context(|| line.clone())?;
                let child = file.parent().unwrap_or(Path::new("")).join(&words[1]);
                self.load(&child).with_context(|| line)?;
            } else {
                ensure!(self.lines.len() < 10_000, "script exceeds 10000 lines");
                self.lines.push(line);
            }
        }
        self.stack.pop();
        Ok(())
    }
}

pub(super) fn run(
    client: &BrpClient,
    out: &Out,
    timeout: Duration,
    file: &Path,
    args: Vec<String>,
) -> Result<()> {
    let mut source = Source::default();
    source.load(file)?;
    let mut vars = Map::new();
    for arg in args {
        let (name, text) = arg.split_once('=').context("expected --var NAME=JSON")?;
        ensure!(
            !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_'),
            "invalid variable name `{name}`"
        );
        let value = serde_json::from_str(text)
            .with_context(|| format!("expected JSON for --var {name}"))?;
        ensure!(
            vars.insert(name.to_owned(), value).is_none(),
            "duplicate --var {name}"
        );
    }
    let params = json!({"lines": source.lines, "vars": vars, "cwd": std::env::current_dir()?, "timeout":timeout.as_secs_f64()});
    // Allow the game's timeout report (including the last observation) to arrive.
    let limit = timeout.saturating_add(Duration::from_secs(1));
    let start = std::time::Instant::now();
    let mut report = client.with_timeout(limit).call("harness.script.run", Some(params))
        .map_err(|e| {
            if e.downcast_ref::<RpcError>().is_some_and(|r| r.code == i64::from(bevy::remote::error_codes::METHOD_NOT_FOUND)) {
                e.context("harness.script.run unavailable, rebuild the game once with the updated harness")
            } else { e }
        })?;
    if let Some(id) = report.get("id") {
        report = client.watch_first(
            "harness.script.result+watch",
            Some(json!({"id":id})),
            limit.saturating_sub(start.elapsed()),
        )?;
    }
    if !out.json {
        for item in report["outputs"].as_array().into_iter().flatten() {
            println!(
                "{}:{}  {}  {}",
                item["file"].as_str().unwrap_or("?"),
                item["line"],
                item["command"].as_str().unwrap_or("?"),
                item["value"]
            );
        }
    }
    if report["ok"] != true {
        return Err(Failure(report).into());
    }
    if out.json {
        out.value(report);
    } else {
        println!(
            "ok  {} checks  {} instructions  frames {}..{}",
            report["checks"], report["steps"], report["start_frame"], report["frame"]
        );
    }
    Ok(())
}
