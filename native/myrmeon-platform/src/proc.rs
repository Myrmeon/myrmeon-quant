//! Process supervision: spawn without a shell, confirm OS exit, terminate the tree.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug)]
pub enum ProcError {
    Io(std::io::Error),
    StillRunning(String),
}

impl std::fmt::Display for ProcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProcError::Io(e) => write!(f, "process io: {e}"),
            ProcError::StillRunning(name) => write!(f, "process still running: {name}"),
        }
    }
}

impl std::error::Error for ProcError {}

impl From<std::io::Error> for ProcError {
    fn from(value: std::io::Error) -> Self {
        ProcError::Io(value)
    }
}

pub type Result<T> = std::result::Result<T, ProcError>;

pub struct ChildHandle {
    pub name: String,
    pub child: Child,
    pub pid: u32,
    log_path: Option<PathBuf>,
}

impl ChildHandle {
    /// Spawn a native binary directly with an explicit environment and log redirect.
    pub fn spawn(
        name: impl Into<String>,
        program: &Path,
        args: &[String],
        envs: &[(String, String)],
        cwd: Option<&Path>,
        log_path: Option<&Path>,
    ) -> Result<ChildHandle> {
        let mut command = Command::new(program);
        command.args(args);
        for (key, value) in envs {
            command.env(key, value);
        }
        if let Some(dir) = cwd {
            command.current_dir(dir);
        }
        match log_path {
            Some(path) => {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let stdout = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)?;
                let stderr = stdout.try_clone()?;
                command.stdout(Stdio::from(stdout));
                command.stderr(Stdio::from(stderr));
            }
            None => {
                command.stdout(Stdio::null());
                command.stderr(Stdio::null());
            }
        }
        command.stdin(Stdio::null());
        let child = command.spawn()?;
        let pid = child.id();
        Ok(ChildHandle {
            name: name.into(),
            child,
            pid,
            log_path: log_path.map(|p| p.to_path_buf()),
        })
    }

    pub fn log_path(&self) -> Option<&Path> {
        self.log_path.as_deref()
    }

    /// Ask the OS to terminate the whole process tree and confirm the exit.
    pub fn terminate_tree(&mut self) -> Result<()> {
        #[cfg(windows)]
        {
            // Direct exec (not a shell) so there is no injection surface.
            let status = Command::new("taskkill")
                .args(["/PID", &self.pid.to_string(), "/T", "/F"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = status;
        }
        #[cfg(not(windows))]
        {
            let _ = Command::new("kill")
                .args(["-TERM", &self.pid.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = self.child.kill();
        self.wait_timeout(Duration::from_secs(5));
        if self.confirm_exit() {
            Ok(())
        } else {
            Err(ProcError::StillRunning(self.name.clone()))
        }
    }

    pub fn wait_timeout(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let start = Instant::now();
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) => {
                    if start.elapsed() >= timeout {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return None,
            }
        }
    }

    pub fn confirm_exit(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)))
    }
}

impl Drop for ChildHandle {
    fn drop(&mut self) {
        if !self.confirm_exit() {
            let _ = self.terminate_tree();
        }
    }
}

/// Run a short command to completion and capture its exit status (no shell).
pub fn run(program: &Path, args: &[&str]) -> Result<ExitStatus> {
    Ok(Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(windows)]
    fn spawn_and_confirm_exit() {
        let handle = ChildHandle::spawn(
            "cmd",
            Path::new("C:\\Windows\\System32\\cmd.exe"),
            &["/C".into(), "exit".into(), "7".into()],
            &[],
            None,
            None,
        );
        let mut handle = handle.unwrap();
        let status = handle.wait_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(status.code(), Some(7));
        assert!(handle.confirm_exit());
    }

    #[test]
    #[cfg(windows)]
    fn terminate_tree_kills_long_child() {
        let mut handle = ChildHandle::spawn(
            "ping",
            Path::new("C:\\Windows\\System32\\PING.EXE"),
            &["-n".into(), "60".into(), "127.0.0.1".into()],
            &[],
            None,
            None,
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert!(!handle.confirm_exit());
        handle.terminate_tree().unwrap();
        assert!(handle.confirm_exit());
    }
}
