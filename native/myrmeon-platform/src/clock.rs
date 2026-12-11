//! Platform clock: one boot namespace shared by every process of a supervised run.

use myrmeon_core::time::{AuthorityClockHandle, MonoTime};
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Load the existing boot namespace, or publish a complete one without replacing it.
pub fn boot_namespace(path: &Path) -> io::Result<String> {
    match read_namespace(path) {
        Ok(namespace) => Ok(namespace),
        Err(err) if err.kind() == ErrorKind::NotFound => create_namespace(path),
        Err(err) => Err(err),
    }
}

fn read_namespace(path: &Path) -> io::Result<String> {
    let invalid = || {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("invalid boot namespace file: {}", path.display()),
        )
    };
    if !fs::metadata(path)?.is_file() {
        return Err(invalid());
    }
    let text = fs::read_to_string(path)?;
    let namespace = text.trim();
    if namespace.is_empty() || namespace.chars().any(char::is_control) {
        return Err(invalid());
    }
    Ok(namespace.to_owned())
}

fn create_namespace(path: &Path) -> io::Result<String> {
    let path = std::path::absolute(path)?;
    let file_name = path.file_name().ok_or(ErrorKind::InvalidInput)?;
    let parent = path.parent().ok_or(ErrorKind::InvalidInput)?;
    fs::create_dir_all(parent)?;
    let parent = fs::canonicalize(parent)?;
    let path = parent.join(file_name);
    let staging_path = parent.join(format!(
        ".boot-namespace-{}.stage",
        crate::ipc::new_session_token()
    ));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staging_path)?;
    let staging = NamespaceStagingFile(staging_path);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let namespace = format!("boot-{now:x}-{pid:x}");
    let written = writeln!(file, "{namespace}").and_then(|()| file.sync_all());
    drop(file);
    written?;
    match publish_namespace(&staging.0, &path) {
        Ok(()) => {
            #[cfg(unix)]
            fs::File::open(parent)?.sync_all()?;
            Ok(namespace)
        }
        Err(err) if err.kind() == ErrorKind::AlreadyExists => read_namespace(&path),
        Err(err) => Err(err),
    }
}

struct NamespaceStagingFile(PathBuf);

impl Drop for NamespaceStagingFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[cfg(not(windows))]
fn publish_namespace(staging: &Path, path: &Path) -> io::Result<()> {
    fs::hard_link(staging, path)
}

#[cfg(windows)]
fn publish_namespace(staging: &Path, path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }

    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    let wide_path = |path: &Path| -> io::Result<Vec<u16>> {
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err(ErrorKind::InvalidInput.into());
        }
        wide.push(0);
        Ok(wide)
    };
    let staging = wide_path(staging)?;
    let path = wide_path(path)?;
    // Both paths are in the same directory. Request a write-through move with
    // replacement and cross-volume copying disabled.
    // SAFETY: Both paths are NUL-terminated buffers valid for the call.
    if unsafe { MoveFileExW(staging.as_ptr(), path.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A process-local authority clock bound to a boot namespace.
pub fn authority_clock(namespace: impl Into<String>) -> AuthorityClockHandle {
    AuthorityClockHandle::new(namespace)
}

/// Monotonic nanoseconds since process start, useful for latency measurement.
pub struct Stopwatch {
    start: std::time::Instant,
}

impl Stopwatch {
    pub fn start() -> Stopwatch {
        Stopwatch {
            start: std::time::Instant::now(),
        }
    }

    pub fn elapsed_ns(&self) -> i64 {
        self.start.elapsed().as_nanos().min(i64::MAX as u128) as i64
    }
}

/// Validate that two mono times belong to the same boot namespace.
pub fn same_namespace(a: &MonoTime, b: &MonoTime) -> bool {
    a.boot_namespace == b.boot_namespace
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    const PROCESS_TEST_DIR: &str = "MYRMEON_BOOT_NAMESPACE_TEST_DIR";

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../target/test-tmp")
                .join(format!("boot-{}", crate::ipc::new_session_token()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn existing_namespace_is_preserved() {
        let dir = TestDir::new();
        let path = dir.0.join("boot");
        let existing = b" boot-preconfigured-lane\r\n";
        fs::write(&path, existing).unwrap();

        assert_eq!(boot_namespace(&path).unwrap(), "boot-preconfigured-lane");
        // Exercise a creator that saw a missing file before a peer published it.
        assert_eq!(create_namespace(&path).unwrap(), "boot-preconfigured-lane");
        assert_eq!(fs::read(&path).unwrap(), existing);
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[test]
    fn corrupt_namespace_is_preserved_and_rejected() {
        let dir = TestDir::new();
        let path = dir.0.join("boot");
        for contents in [b"".as_slice(), b" \r\n", b"\xff", b"one\ntwo\n"] {
            fs::write(&path, contents).unwrap();
            assert_eq!(
                boot_namespace(&path).unwrap_err().kind(),
                ErrorKind::InvalidData
            );
            assert_eq!(fs::read(&path).unwrap(), contents);
        }
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert_eq!(
            boot_namespace(&path).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }

    #[test]
    fn concurrent_processes_share_one_published_namespace() {
        const PROCESSES: usize = 8;
        let dir = TestDir::new();
        let exe = std::env::current_exe().unwrap();
        let children: Vec<_> = (0..PROCESSES)
            .map(|_| {
                Command::new(&exe)
                    .args(["--exact", "clock::tests::namespace_process", "--nocapture"])
                    .env(PROCESS_TEST_DIR, &dir.0)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        wait_for(|| fs::read_dir(&dir.0).unwrap().count() == PROCESSES);
        fs::write(dir.0.join("start"), []).unwrap();

        let path = dir.0.join("state/nested/boot");
        let namespaces: Vec<_> = children
            .into_iter()
            .map(|child| {
                let output = child.wait_with_output().unwrap();
                let stdout = String::from_utf8(output.stdout).unwrap();
                assert!(
                    output.status.success(),
                    "{stdout}\n{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                stdout
                    .lines()
                    .find_map(|line| line.strip_prefix("namespace="))
                    .unwrap()
                    .to_owned()
            })
            .collect();
        let namespace = boot_namespace(&path).unwrap();
        assert!(namespaces.iter().all(|value| value == &namespace));
        assert_eq!(fs::read_to_string(&path).unwrap(), format!("{namespace}\n"));
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn namespace_process() {
        let Some(dir) = std::env::var_os(PROCESS_TEST_DIR).map(PathBuf::from) else {
            return;
        };
        fs::write(dir.join(format!("ready-{}", std::process::id())), []).unwrap();
        wait_for(|| dir.join("start").exists());
        println!(
            "namespace={}",
            boot_namespace(&dir.join("state/nested/boot")).unwrap()
        );
    }

    fn wait_for(mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !ready() {
            assert!(
                Instant::now() < deadline,
                "boot namespace process barrier timed out"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn stopwatch_is_monotonic() {
        let watch = Stopwatch::start();
        let a = watch.elapsed_ns();
        let b = watch.elapsed_ns();
        assert!(b >= a);
    }
}
