//! Safe process-tree lifecycle wrapper using `process-wrap` (`unsafe_code = "forbid"`).
//!
//! Spawns MCP stdio child processes inside a dedicated Unix process group (or Windows Job Object)
//! with `KillOnDrop`, ensuring timeout, cancellation, restart, or app exit terminates the entire
//! process tree and reaps the child with zero zombies.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use process_wrap::tokio::{KillOnDrop, TokioChildWrapper, TokioCommandWrap};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout};

#[cfg(unix)]
use process_wrap::tokio::ProcessGroup;
#[cfg(windows)]
use process_wrap::tokio::JobObject;

use crate::error::{McpError, McpResult};
use crate::secrets::SecretString;

/// Spawned child process wrapped in a process-group / job-object guard plus captured stdio pipes.
pub struct SpawnedProcess {
    pub child: ManagedChild,
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
    pub stderr: ChildStderr,
    pub pid: Option<u32>,
}

/// Owned handle to a `process-wrap` child guaranteeing process-tree termination and reaping.
pub struct ManagedChild {
    server_name: String,
    inner: Box<dyn TokioChildWrapper>,
    reaped: bool,
}

impl ManagedChild {
    /// Spawns a child process inside a dedicated process group / job object with `KillOnDrop`.
    pub fn spawn(
        server_name: &str,
        command: &str,
        args: &[String],
        cwd: Option<&Path>,
        env: &BTreeMap<String, String>,
        env_secrets: &BTreeMap<String, SecretString>,
    ) -> McpResult<SpawnedProcess> {
        let mut wrap = TokioCommandWrap::with_new(command, |cmd| {
            cmd.args(args);
            if let Some(dir) = cwd {
                cmd.current_dir(dir);
            }
            for (k, v) in env {
                cmd.env(k, v);
            }
            for (k, secret) in env_secrets {
                cmd.env(k, secret.expose_secret());
            }
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
        });

        #[cfg(unix)]
        wrap.wrap(ProcessGroup::leader());
        #[cfg(windows)]
        wrap.wrap(JobObject);
        wrap.wrap(KillOnDrop);

        let mut child = wrap.spawn().map_err(|err| McpError::ProcessSpawn {
            server: server_name.to_owned(),
            message: err.to_string(),
        })?;

        let pid = child.id();
        let stdin = child
            .stdin()
            .take()
            .ok_or_else(|| McpError::ProcessSpawn {
                server: server_name.to_owned(),
                message: "child process stdin pipe unavailable".to_owned(),
            })?;
        let stdout = child
            .stdout()
            .take()
            .ok_or_else(|| McpError::ProcessSpawn {
                server: server_name.to_owned(),
                message: "child process stdout pipe unavailable".to_owned(),
            })?;
        let stderr = child
            .stderr()
            .take()
            .ok_or_else(|| McpError::ProcessSpawn {
                server: server_name.to_owned(),
                message: "child process stderr pipe unavailable".to_owned(),
            })?;

        Ok(SpawnedProcess {
            child: Self {
                server_name: server_name.to_owned(),
                inner: child,
                reaped: false,
            },
            stdin,
            stdout,
            stderr,
            pid,
        })
    }

    /// Returns the OS PID of the direct child process (if not yet reaped).
    #[must_use]
    pub fn id(&self) -> Option<u32> {
        if self.reaped {
            None
        } else {
            self.inner.id()
        }
    }

    /// Non-blocking check for whether the child process has already exited.
    pub fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        if self.reaped {
            return Ok(None);
        }
        let status = self.inner.try_wait()?;
        if status.is_some() {
            self.reaped = true;
        }
        Ok(status)
    }

    /// Sends an immediate non-blocking kill signal to the entire process group / job object.
    pub fn start_kill_now(&mut self) {
        #[cfg(unix)]
        {
            // Group-wide SIGKILL (9) sweeps surviving grandchildren even if the leader already exited.
            let _ = self.inner.signal(9);
        }
        if !self.reaped {
            let _ = self.inner.start_kill();
        }
    }

    /// Awaits process exit to reap the child from the OS process table (zero zombies).
    pub async fn wait_reap(&mut self) -> Option<ExitStatus> {
        #[cfg(unix)]
        {
            let _ = self.inner.signal(9);
        }
        if self.reaped {
            return None;
        }
        match Box::into_pin(self.inner.wait()).await {
            Ok(status) => {
                self.reaped = true;
                Some(status)
            }
            Err(_) => {
                self.reaped = true;
                None
            }
        }
    }

    /// Terminates the entire process group / job object and reaps the child with zero zombies.
    ///
    /// - If `grace > 0`, first sends a group-wide `SIGTERM` (on Unix, before reaping the leader so
    ///   grandchildren also receive it), waits up to `grace` for exit, and then sends a group-wide
    ///   `SIGKILL` to sweep any surviving `SIGTERM`-ignoring grandchildren.
    /// - If `grace == 0`, immediately sends a group-wide `SIGKILL` before reaping so even
    ///   grandchildren that trap `SIGTERM` are terminated immediately.
    pub async fn terminate_and_reap(&mut self, grace: Duration) -> Option<ExitStatus> {
        if self.reaped {
            #[cfg(unix)]
            {
                let _ = self.inner.signal(9);
            }
            return None;
        }

        // Wait briefly for graceful EOF/SIGTERM shutdown across the entire process group.
        if !grace.is_zero() {
            #[cfg(unix)]
            {
                // Send SIGTERM (15) to the entire process group BEFORE waiting/reaping the leader,
                // ensuring grandchildren are signaled even if the leader exits immediately on EOF.
                let _ = self.inner.signal(15);
            }
            if let Ok(Ok(status)) =
                tokio::time::timeout(grace, Box::into_pin(self.inner.wait())).await
            {
                #[cfg(unix)]
                {
                    // Even if the leader exited cleanly on EOF/SIGTERM, sweep the process group
                    // with SIGKILL (9) so any grandchild that ignored SIGTERM cannot survive.
                    let _ = self.inner.signal(9);
                }
                self.reaped = true;
                return Some(status);
            }
        }

        // Force-kill the entire process group / job object and reap cleanly.
        #[cfg(unix)]
        {
            let _ = self.inner.signal(9);
        }
        let kill_res = Box::into_pin(self.inner.kill()).await;
        if let Err(err) = kill_res {
            tracing::debug!(
                server = %self.server_name,
                error = %err,
                "process-wrap kill returned error (child may have already exited)"
            );
        }

        match Box::into_pin(self.inner.wait()).await {
            Ok(status) => {
                self.reaped = true;
                Some(status)
            }
            Err(err) => {
                tracing::debug!(
                    server = %self.server_name,
                    error = %err,
                    "wait() after kill returned error"
                );
                self.reaped = true;
                None
            }
        }
    }
}
