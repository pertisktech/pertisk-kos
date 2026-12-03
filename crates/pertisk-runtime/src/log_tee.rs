//! Tee child stderr to a log file and optional line sink.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::ChildStderr;
use std::sync::Arc;
use std::thread;

/// Optional callback for each stderr line (e.g. console log ring).
pub type LineSink = Arc<dyn Fn(&str) + Send + Sync>;

pub fn spawn_stderr_tee(
    stderr: ChildStderr,
    log_path: PathBuf,
    prefix: &'static str,
    sink: Option<LineSink>,
) {
    if let Some(parent) = log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = thread::Builder::new()
        .name(format!("{prefix}-log"))
        .spawn(move || {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)
                .ok();
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                if let Some(ref mut f) = file {
                    let _ = writeln!(f, "{line}");
                }
                if let Some(ref sink) = sink {
                    sink(&line);
                }
            }
        });
}

pub fn containerd_log_path() -> PathBuf {
    PathBuf::from("/var/log/containerd.log")
}

pub fn crio_log_path() -> PathBuf {
    PathBuf::from("/var/log/crio.log")
}

pub fn ensure_var_log() {
    let _ = std::fs::create_dir_all("/var/log");
}

#[allow(dead_code)]
pub fn path_str(path: &Path) -> &str {
    path.to_str().unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn log_path_and_path_str() {
        assert!(containerd_log_path().ends_with("containerd.log"));
        assert!(crio_log_path().ends_with("crio.log"));
        assert_eq!(path_str(Path::new("/tmp/x")), "/tmp/x");
        ensure_var_log();
    }

    #[test]
    fn tee_writes_stderr_and_notifies_sink() {
        let dir = std::env::temp_dir().join(format!("pertisk-runtime-tee-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let log = dir.join("nested").join("containerd.log");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink_seen = Arc::clone(&seen);
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg("echo hello-runtime-tee >&2")
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        spawn_stderr_tee(
            stderr,
            log.clone(),
            "containerd",
            Some(Arc::new(move |line| sink_seen.lock().unwrap().push(line.to_string()))),
        );
        let _ = child.wait();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline && !log.is_file() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(text.contains("hello-runtime-tee"), "{text}");
        assert!(seen.lock().unwrap().iter().any(|l| l.contains("hello-runtime-tee")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
