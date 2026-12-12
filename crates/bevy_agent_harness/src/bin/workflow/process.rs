//! A detached parent keeps the actual wait status. Neither a closed HTTP
//! socket nor a vanished PID distinguishes an orderly exit from a core dump.
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use bevy::asset::uuid::Uuid;
use bevy_agent_harness::client::BrpClient;
use bevy_agent_harness::harness::{session::LAUNCH_ENV, shutdown::REPORT_ENV};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::session::{Session, private_dir};

#[derive(Serialize, Deserialize)]
struct Launch {
    id: Uuid,
    url: String,
    log: PathBuf,
    game_pid: Option<u64>,
    reports_drain: bool,
}

fn write_atomic(path: &Path, value: &impl Serialize) -> Result<()> {
    let staging = path.with_extension(format!("{}.tmp", Uuid::new_v4()));
    fs::write(&staging, serde_json::to_vec(value)?)?;
    fs::rename(staging, path)?;
    Ok(())
}

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        bytes => Ok(Some(serde_json::from_slice(&bytes?)?)),
    }
}

fn launch_path(url: &str, scope: Option<Uuid>) -> Result<PathBuf> {
    let mut key = DefaultHasher::new();
    url.hash(&mut key);
    scope.hash(&mut key);
    Ok(private_dir()?.join(format!("{:016x}.launch", key.finish())))
}

pub(super) struct Monitor {
    id: Uuid,
    receipt: PathBuf,
}

impl Monitor {
    pub fn new(session: Option<&Session>) -> Result<Self> {
        let id = session.map_or_else(Uuid::new_v4, |s| s.id);
        Ok(Self {
            id,
            receipt: private_dir()?.join(format!("{id}.exit")),
        })
    }

    pub fn command(&self, args: &[String]) -> Result<Command> {
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.arg("supervise")
            .arg(&self.receipt)
            .arg("--")
            .args(args)
            .env(LAUNCH_ENV, self.id.to_string())
            .env(REPORT_ENV, self.receipt.with_extension("drain"));
        Ok(cmd)
    }

    pub fn register(
        &self,
        url: &str,
        session: Option<&Session>,
        log: &Path,
        status: &Value,
    ) -> Result<()> {
        let launch = Launch {
            id: self.id,
            url: url.to_string(),
            log: log.to_owned(),
            game_pid: status["process"]["pid"].as_u64(),
            reports_drain: status["process"]["launch_id"] == self.id.to_string(),
        };
        write_atomic(&launch_path(url, session.map(|s| s.id))?, &launch)
    }

    pub fn startup_exit(&self, fallback: ExitStatus) -> String {
        let status = read::<Receipt>(&self.receipt).ok().flatten();
        let _ = fs::remove_file(&self.receipt);
        status.map_or_else(|| fallback.to_string(), |r| r.description)
    }
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    command_pid: u32,
    code: Option<i32>,
    signal: Option<i32>,
    description: String,
}

impl Receipt {
    fn from_status(command_pid: u32, status: ExitStatus) -> Self {
        #[cfg(unix)]
        let signal = std::os::unix::process::ExitStatusExt::signal(&status);
        #[cfg(not(unix))]
        let signal = None;
        Self {
            command_pid,
            code: status.code(),
            signal,
            description: status.to_string(),
        }
    }

    fn outcome(&self, game_pid: Option<u64>) -> &'static str {
        #[cfg(unix)]
        if matches!(
            self.signal,
            Some(libc::SIGKILL | libc::SIGTERM | libc::SIGINT | libc::SIGHUP)
        ) {
            return "forced";
        }
        if self.signal.is_some() {
            return "crashed";
        }
        if self.code.is_some_and(|c| c != 0) {
            return "failed";
        }
        if self.code == Some(0) && game_pid == Some(u64::from(self.command_pid)) {
            return "clean";
        }
        // A wrapper that forks and exits successfully can hide a child's crash.
        "unknown"
    }
}

/// Inherits the log pipes and the launcher's private process group. Never
/// look up a PID from disk or from a server to send it a signal.
pub(super) fn supervise(receipt: &Path, args: &[String]) -> Result<()> {
    let mut child = Command::new(&args[0])
        .args(&args[1..])
        .spawn()
        .with_context(|| format!("starting `{}`", args.join(" ")))?;
    let status = child.wait()?;
    write_atomic(receipt, &Receipt::from_status(child.id(), status))
}

fn refused(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::ConnectionRefused)
    })
}

pub(super) fn stop(
    client: &BrpClient,
    session: Option<&Session>,
    limit: Duration,
) -> Result<Value> {
    let start = Instant::now();
    let remaining = || limit.saturating_sub(start.elapsed());
    let url = client.url();
    let mut path = launch_path(url, session.map(|s| s.id))?;
    let mut launch = read::<Launch>(&path)?;
    if let Some(l) = &launch {
        ensure!(
            l.url == url && session.is_none_or(|s| s.id == l.id),
            "launch identity mismatch"
        );
    }
    // The scoped command may already have crashed and its port may now
    // belong to another service. Its receipt is sufficient in that case.
    let exited = if let (Some(_), Some(l)) = (session, &launch) {
        read::<Receipt>(&private_dir()?.join(format!("{}.exit", l.id)))?
            .is_some_and(|r| Some(u64::from(r.command_pid)) == l.game_pid)
    } else {
        false
    };
    let probe = client.with_timeout(client.timeout.min(remaining()));
    let status = match session {
        Some(_) if exited => None,
        Some(s) => s.live(&probe)?,
        None => match probe.status() {
            Ok(v) => Some(v),
            Err(e) if refused(&e) => None,
            Err(e) => return Err(e.context("could not verify the game")),
        },
    };
    // Explicit URLs bypass checkout discovery, including when they point
    // at a managed isolated launch. Require that exact live ID and URL.
    if session.is_none()
        && let Some(id) = status
            .as_ref()
            .and_then(|s| s["process"]["launch_id"].as_str())
            .and_then(|id| id.parse::<Uuid>().ok())
        && launch.as_ref().is_none_or(|l| l.id != id)
    {
        path = launch_path(url, Some(id))?;
        launch = read::<Launch>(&path)?.filter(|l| l.url == url && l.id == id);
    }
    let mut request_error = None;
    if status.is_some() {
        // A crash or a fast exit can close the connection before the reply.
        // Always consult the wait status, including on this error path.
        request_error = client
            .with_timeout(client.timeout.min(remaining()))
            .call("harness.exit", None)
            .err();
    } else if launch.is_none() {
        return Ok(json!({"outcome": "already_stopped", "stopped": null, "ok": true, "url": url}));
    }
    let Some(launch) = launch.filter(|l| {
        status.as_ref().is_none_or(|s| {
            s["process"]["pid"].as_u64() == l.game_pid
                && (!l.reports_drain || s["process"]["launch_id"] == l.id.to_string())
        })
    }) else {
        bail!(
            "exit requested at {url}, but no matching launch monitor can confirm its exit status"
        );
    };
    let receipt = private_dir()?.join(format!("{}.exit", launch.id));
    if !super::wait_until(remaining(), || receipt.exists()) {
        let detail = request_error
            .map(|e| format!("; exit request: {e:#}"))
            .unwrap_or_default();
        bail!(
            "timed out awaiting the command exit status at {url}{detail}; no PID was signalled. Log: {}",
            launch.log.display()
        );
    }
    let receipt_data = read::<Receipt>(&receipt)?.context("missing exit status")?;
    let drain_path = receipt.with_extension("drain");
    // A crash can interrupt the game's own report. Its OS status still wins.
    let drain = read::<Value>(&drain_path)
        .unwrap_or_else(|e| Some(json!({"errors": [format!("unreadable shutdown report: {e}")]})));
    let outcome = receipt_data.outcome(launch.game_pid);
    let incomplete = drain
        .as_ref()
        .is_some_and(|d| d["errors"].as_array().is_none_or(|e| !e.is_empty()))
        || (status.is_some() && launch.reports_drain && drain.is_none());
    let outcome = if outcome == "clean" && incomplete {
        "incomplete"
    } else {
        outcome
    };
    let description = status
        .as_ref()
        .map(super::describe_process)
        .unwrap_or_else(|| format!("previous launch at {url}"));
    let result = json!({
        "outcome": outcome, "ok": outcome == "clean", "stopped": description,
        "code": receipt_data.code, "signal": receipt_data.signal,
        "exit": receipt_data.description, "pid": launch.game_pid,
        "command_pid": receipt_data.command_pid, "log": launch.log, "url": url,
        "status_source": if launch.game_pid == Some(u64::from(receipt_data.command_pid)) { "game" } else { "launcher" },
        "drain": drain,
    });
    // Consume a completed outcome exactly once. Keep the checkout slot in
    // place so later commands can never fall through to someone else's game.
    if read::<Launch>(&path)?.is_some_and(|l| l.id == launch.id) {
        fs::remove_file(path)?;
    }
    let _ = fs::remove_file(receipt);
    let _ = fs::remove_file(drain_path);
    Ok(result)
}

#[derive(Debug)]
pub(super) struct StopReport(pub Value);

impl std::fmt::Display for StopReport {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("stop failed")
    }
}

pub(super) fn require_clean(result: &Value) -> Result<()> {
    if result["ok"] == true {
        return Ok(());
    }
    let outcome = result["outcome"].as_str().unwrap_or("unknown");
    let reason = match outcome {
        "unknown" => "a separate launcher cannot confirm the game exit. Launch the binary directly or use exec".into(),
        "incomplete" if result["drain"].is_null() => "missing final drain report".into(),
        "incomplete" => result["drain"]["errors"].to_string(),
        _ => result["exit"].as_str().unwrap_or("unknown status").to_string(),
    };
    bail!(
        "shutdown {outcome} ({reason}) for {}. Log: {}",
        result["stopped"].as_str().unwrap_or("?"),
        result["log"].as_str().unwrap_or("?")
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn distinguish_wait_status_from_wrapper_success() {
        for (raw, outcome) in [
            (0, "clean"),
            (3 << 8, "failed"),
            (libc::SIGSEGV, "crashed"),
            (libc::SIGABRT, "crashed"),
            (libc::SIGKILL, "forced"),
        ] {
            assert_eq!(
                Receipt::from_status(42, ExitStatus::from_raw(raw)).outcome(Some(42)),
                outcome
            );
        }
        assert_eq!(
            Receipt::from_status(42, ExitStatus::from_raw(0)).outcome(Some(43)),
            "unknown"
        );
    }
}
