//! Exclusive process ownership, including cleanup before the owner thread starts.

use super::*;

/// No code outside this guard may reap the child. Keeping the leader unreaped
/// pins its PID (and therefore our PGID) until after the last group signal.
/// Stop capabilities carry flags, never numeric process IDs.
pub(super) struct OwnedChild(Option<Child>);

impl OwnedChild {
    pub(super) fn spawn(
        command: &str,
        args: &[String],
        env: &std::collections::HashMap<std::ffi::OsString, std::ffi::OsString>,
    ) -> std::io::Result<Self> {
        let resolved = Self::resolve_on_map_path(command, env);
        let mut command = std::process::Command::new(&resolved);
        command
            .args(args)
            // The binding's environment, and nothing else: the lookup
            // above already ran on the map's `PATH`, not the host's
            // (`docs/servers.md`).
            .env_clear()
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // Piped, not inherited: a server's log lines go to the host's
            // `ServerLog`, not straight to whatever terminal the host
            // started on (docs/transport.md).
            .stderr(Stdio::piped());
        // The child becomes its own process-group leader before exec. Never
        // signal the parent's group. Descendants that detach are not covered.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        command.spawn().map(|child| Self(Some(child)))
    }

    /// The absolute path of the first executable `command` names on the
    /// map's `PATH`, in order; `command` itself when it carries a `/`,
    /// the map names no `PATH`, or nothing there matches. Resolving here
    /// keeps the platform's fast spawn path with the environment
    /// replaced: on Darwin a changed `PATH` with a bare program leaves
    /// `posix_spawn` for fork/exec (`docs/servers.md`).
    fn resolve_on_map_path(
        command: &str,
        env: &std::collections::HashMap<std::ffi::OsString, std::ffi::OsString>,
    ) -> std::path::PathBuf {
        if command.contains('/') {
            return std::path::PathBuf::from(command);
        }
        let Some(path) = env.get(std::ffi::OsStr::new("PATH")) else {
            return std::path::PathBuf::from(command);
        };
        // Relative and empty components resolve against the launch
        // directory: the child inherits ours, since none is set. An
        // unreadable launch directory skips those components.
        let cwd = std::env::current_dir().ok();
        for dir in std::env::split_paths(path) {
            let dir = if dir.as_os_str().is_empty() {
                let Some(cwd) = &cwd else { continue };
                cwd.clone()
            } else if dir.is_relative() {
                let Some(cwd) = &cwd else { continue };
                cwd.join(&dir)
            } else {
                dir
            };
            let candidate = dir.join(command);
            if Self::is_executable(&candidate) {
                return candidate;
            }
        }
        std::path::PathBuf::from(command)
    }

    /// Whether `path` names a file the spawn may execute: present, a
    /// file, and carrying an execute bit.
    #[cfg(unix)]
    fn is_executable(path: &std::path::Path) -> bool {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }

    /// Whether `path` names a file the spawn may execute. Non-Unix
    /// targets have no execute bit; presence as a file decides.
    #[cfg(not(unix))]
    fn is_executable(path: &std::path::Path) -> bool {
        path.is_file()
    }

    pub(super) fn pipes(&mut self) -> Result<(ChildStdin, ChildStdout, ChildStderr)> {
        let child = self.0.as_mut().expect("child not reaped before startup");
        let stdin = child.stdin.take().context("child stdin was not piped")?;
        let stdout = child.stdout.take().context("child stdout was not piped")?;
        let stderr = child.stderr.take().context("child stderr was not piped")?;
        Ok((stdin, stdout, stderr))
    }

    pub(super) fn kill_and_reap(&mut self) {
        let Some(mut child) = self.0.take() else {
            return;
        };
        #[cfg(unix)]
        {
            // SAFETY: this is the positive PID of our unreaped group leader,
            // created with process_group(0). We never wait/try_wait before
            // this signal, even if stdout closed or the leader already died.
            // Once wait releases the PID, self no longer contains the child.
            let pid = i32::try_from(child.id()).expect("Unix child PID fits pid_t");
            assert!(pid > 0);
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
        // Direct-child fallback also covers non-Unix targets. Child::kill
        // alone does not reclaim descendants retaining inherited pipes.
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}
