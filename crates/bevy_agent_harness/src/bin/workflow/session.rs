//! A checkout owns one slot. Keep it outside the source tree (in particular,
//! never follow a URL or PID checked into an untrusted repository).
use std::fs::{self, File};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use bevy::asset::uuid::Uuid;
use bevy_agent_harness::client::{BrpClient, RpcError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Serialize, Deserialize)]
pub(super) struct Session {
    root: PathBuf,
    port: u16,
    id: Uuid,
    pub log: PathBuf,
}

impl Session {
    pub fn client(&self) -> BrpClient {
        BrpClient::local(self.port).for_session(self.id)
    }

    pub fn spec(&self) -> String {
        format!("{}:{}", self.port, self.id)
    }

    // Failure to get a reply from a busy listener is not evidence it is dead.
    pub fn live(&self, client: &BrpClient) -> Result<Option<Value>> {
        match client.status() {
            Ok(status) => Ok(Some(status)),
            Err(e)
                if e.downcast_ref::<RpcError>().is_some_and(|rpc| {
                    rpc.code == i64::from(bevy::remote::error_codes::METHOD_NOT_FOUND)
                }) =>
            {
                Ok(None)
            } // another process reused the port
            Err(_) if !self.listening() => Ok(None),
            Err(e) => Err(e.context("could not verify the isolated game")),
        }
    }

    pub fn listening(&self) -> bool {
        bevy_agent_harness::share::is_up(Ipv4Addr::LOCALHOST.into(), self.port)
    }
}

pub(super) struct Slot {
    root: PathBuf,
    path: PathBuf,
}

fn state_dir() -> PathBuf {
    #[cfg(unix)]
    // SAFETY: geteuid takes no arguments and only returns the caller's uid.
    let name = format!("bevy-agent-{}", unsafe { libc::geteuid() });
    #[cfg(not(unix))]
    let name = "bevy-agent".to_string();
    std::env::temp_dir().join(name)
}

fn verify_private(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = dir.symlink_metadata()?;
        // SAFETY: geteuid only reads the caller's uid.
        if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
            bail!("expected a private session directory at {}", dir.display());
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

fn path_for(dir: &Path, root: &Path) -> PathBuf {
    let mut hash = DefaultHasher::new();
    root.hash(&mut hash);
    dir.join(format!("{:016x}.json", hash.finish()))
}

fn try_lock(path: &Path) -> std::io::Result<Option<File>> {
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(error)) => Err(error),
    }
}

impl Slot {
    pub fn here() -> Result<Self> {
        let dir = state_dir();
        if dir.try_exists()? {
            verify_private(&dir)?;
        }
        Self::find(&std::env::current_dir()?.canonicalize()?, &dir)
    }

    fn find(cwd: &Path, dir: &Path) -> Result<Self> {
        // Both real .git directories and worktree/submodule .git files are
        // boundaries. Outside Git, discover an earlier launch from below it.
        let mut root = cwd;
        for parent in cwd.ancestors() {
            if parent.join(".git").try_exists()? || path_for(dir, parent).try_exists()? {
                root = parent;
                break;
            }
        }
        Ok(Self {
            root: root.to_owned(),
            path: path_for(dir, root),
        })
    }

    pub fn exists(&self) -> Result<bool> {
        Ok(self.path.try_exists()?)
    }

    /// Serialize launch, restart and stop for this checkout only. A dead CLI
    /// cannot leave an advisory lock held.
    pub fn lock(&self) -> Result<File> {
        let dir = self.path.parent().unwrap();
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        if let Err(e) = builder.create(dir)
            && e.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(e.into());
        }
        verify_private(dir)?;
        try_lock(&self.path.with_extension("lock"))?
            .context("another run or stop is in progress for this checkout")
    }

    pub fn read(&self) -> Result<Option<Session>> {
        let bytes = match fs::read(&self.path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        let session: Session = serde_json::from_slice(&bytes)
            .with_context(|| format!("invalid isolated session file {}", self.path.display()))?;
        if session.root != self.root {
            bail!("isolated session belongs to a different checkout");
        }
        Ok(Some(session))
    }

    pub fn clear(&self) -> Result<()> {
        fs::remove_file(&self.path)?;
        Ok(())
    }

    /// Publish before spawning, so a slow compile or a failed launch can
    /// never redirect subsequent commands to the default port. Reserve the
    /// port among concurrent launches until Bevy takes over the TCP bind.
    pub fn begin(&self, log: Option<PathBuf>) -> Result<(Session, File)> {
        let dir = self.path.parent().unwrap();
        let (port, reservation) = loop {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
            let port = listener.local_addr()?.port();
            if port == bevy::remote::http::DEFAULT_PORT {
                continue;
            }
            let path = dir.join(format!("port-{port}.lock"));
            if let Some(file) = try_lock(&path)? {
                break (port, file);
            }
        };
        let id = Uuid::new_v4();
        let log = std::env::current_dir()?
            .join(log.unwrap_or_else(|| dir.join(format!("{port}-{id}.log"))));
        let session = Session {
            root: self.root.clone(),
            port,
            id,
            log,
        };
        let staging = self.path.with_extension("tmp");
        fs::write(&staging, serde_json::to_vec(&session)?)?;
        fs::rename(staging, &self.path)?;
        Ok((session, reservation))
    }
}

/// No PID from a stale file or remote server is ever signalled. Only the
/// launch-specific exit method can stop this process.
pub(super) fn stop(session: &Session, status: &Value) -> Result<String> {
    let client = session.client();
    let exit = client.call("harness.exit", None);
    if !super::wait_until(Duration::from_secs(5), || !session.listening()) {
        exit?;
        bail!(
            "isolated game at {} has not exited; refusing to signal a PID",
            client.url()
        );
    }
    Ok(super::describe_process(status))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_stops_at_both_kinds_of_git_boundary_and_checks_root() -> Result<()> {
        let temp = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let dir = temp.join("state");
        let repo = temp.join("checkout");
        let nested = repo.join("worktree");
        fs::create_dir_all(repo.join(".git"))?;
        fs::create_dir_all(nested.join("src"))?;
        fs::write(nested.join(".git"), "gitdir: elsewhere")?;
        let main = Slot::find(&repo, &dir)?;
        let linked = Slot::find(&nested.join("src"), &dir)?;
        assert_eq!(linked.root, nested);
        assert_ne!(linked.path, main.path);
        let guard = main.lock()?;
        assert!(main.lock().is_err());
        let other_guard = linked.lock()?;
        let session = Session {
            root: repo,
            port: 34567,
            id: Uuid::new_v4(),
            log: temp.join("output.log"),
        };
        fs::write(&main.path, serde_json::to_vec(&session)?)?;
        assert!(linked.read()?.is_none());
        fs::copy(&main.path, &linked.path)?;
        assert!(linked.read().is_err());
        fs::write(&linked.path, "{")?;
        assert!(linked.read().is_err());
        drop((guard, other_guard));
        fs::remove_dir_all(temp)?;
        Ok(())
    }

    #[test]
    fn non_git_launch_is_found_from_a_child() -> Result<()> {
        let temp = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let dir = temp.join("state");
        let project = temp.join("example");
        fs::create_dir_all(project.join("sub"))?;
        fs::create_dir_all(&dir)?;
        fs::write(path_for(&dir, &project), "")?;
        assert_eq!(Slot::find(&project.join("sub"), &dir)?.root, project);
        fs::remove_dir_all(temp)?;
        Ok(())
    }
}
