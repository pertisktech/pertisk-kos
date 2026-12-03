//! CRI-O supervisor for Pertisk (no systemd, cgroupfs, initramfs root).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tracing::{info, warn};

use crate::log_tee::{crio_log_path, ensure_var_log, spawn_stderr_tee, LineSink};
use crate::process::RuntimeError;

/// Filesystem layout for the CRI-O static bundle (`crio`, `conmon`, `pinns`, `crun`).
#[derive(Debug, Clone)]
pub struct CrioPaths {
    pub binary: PathBuf,
    pub conmon: PathBuf,
    pub pinns: PathBuf,
    pub crun: PathBuf,
    pub config: PathBuf,
    pub policy: PathBuf,
    pub registries: PathBuf,
    pub root: PathBuf,
    pub runroot: PathBuf,
    pub socket: PathBuf,
    pub log_dir: PathBuf,
}

impl Default for CrioPaths {
    fn default() -> Self {
        Self {
            binary: PathBuf::from("/usr/local/bin/crio"),
            conmon: PathBuf::from("/usr/local/bin/conmon"),
            pinns: PathBuf::from("/usr/local/bin/pinns"),
            crun: PathBuf::from("/usr/local/bin/crun"),
            config: PathBuf::from("/etc/crio/crio.conf"),
            policy: PathBuf::from("/etc/containers/policy.json"),
            registries: PathBuf::from("/etc/containers/registries.conf"),
            root: PathBuf::from("/var/lib/containers/storage"),
            runroot: PathBuf::from("/run/containers/storage"),
            socket: PathBuf::from("/run/crio/crio.sock"),
            log_dir: PathBuf::from("/var/log/crio/pods"),
        }
    }
}

impl CrioPaths {
    pub fn with_prefix(prefix: impl AsRef<Path>) -> Self {
        let p = prefix.as_ref();
        Self {
            binary: p.join("usr/local/bin/crio"),
            conmon: p.join("usr/local/bin/conmon"),
            pinns: p.join("usr/local/bin/pinns"),
            crun: p.join("usr/local/bin/crun"),
            config: p.join("etc/crio/crio.conf"),
            policy: p.join("etc/containers/policy.json"),
            registries: p.join("etc/containers/registries.conf"),
            root: p.join("var/lib/containers/storage"),
            runroot: p.join("run/containers/storage"),
            socket: p.join("run/crio/crio.sock"),
            log_dir: p.join("var/log/crio/pods"),
        }
    }

    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        for path in [
            &self.config,
            &self.policy,
            &self.registries,
            &self.socket,
            &self.root,
            &self.runroot,
            &self.log_dir,
        ] {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
        }
        fs::create_dir_all(&self.root)?;
        fs::create_dir_all(&self.runroot)?;
        fs::create_dir_all(&self.log_dir)?;
        if let Some(parent) = self.socket.parent() {
            fs::create_dir_all(parent)?;
        }
        Ok(())
    }
}

/// Write a cgroupfs + no-pivot CRI-O config and an accept-any image policy.
pub fn write_crio_config(paths: &CrioPaths) -> Result<(), RuntimeError> {
    paths.ensure_dirs()?;
    let conf = format!(
        r#"[crio]
root = "{root}"
runroot = "{runroot}"
storage_driver = "overlay"
log_dir = "{log_dir}"
version_file = "/run/crio/version"
version_file_persist = "/var/lib/crio/version"
internal_wipe = true

[crio.api]
listen = "{socket}"
stream_address = "127.0.0.1"
stream_port = "0"

[crio.image]
pause_image = "registry.k8s.io/pause:3.10"
signature_policy = "{policy}"

[crio.runtime]
default_runtime = "crun"
no_pivot = true
cgroup_manager = "cgroupfs"
conmon = "{conmon}"
conmon_cgroup = ""
pinns_path = "{pinns}"
log_to_journald = false
selinux = false
drop_infra_ctr = false
# No criu binary in the image. Default checkpoint_only exits with
# "CRIU binary not found in $PATH".
enable_criu_support = false

[crio.checkpoint_restore]
container_level_enabled = "none"

[crio.runtime.runtimes.crun]
runtime_path = "{crun}"
runtime_type = "oci"
monitor_path = "{conmon}"
monitor_cgroup = ""

[crio.network]
network_dir = "/etc/cni/net.d"
plugin_dirs = ["/opt/cni/bin"]
"#,
        root = paths.root.display(),
        runroot = paths.runroot.display(),
        log_dir = paths.log_dir.display(),
        socket = paths.socket.display(),
        policy = paths.policy.display(),
        conmon = paths.conmon.display(),
        pinns = paths.pinns.display(),
        crun = paths.crun.display(),
    );
    let mut f = fs::File::create(&paths.config)?;
    f.write_all(conf.as_bytes())?;

    if let Some(parent) = paths.policy.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut policy = fs::File::create(&paths.policy)?;
    policy.write_all(
        br#"{
  "default": [
    { "type": "insecureAcceptAnything" }
  ]
}
"#,
    )?;

    // Short names (alpine:3.20) fail ImageInspect when this file is absent:
    // "did not resolve to an alias and no containers-registries.conf(5) was found".
    // One search registry resolves them with no TTY prompt.
    if let Some(parent) = paths.registries.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut registries = fs::File::create(&paths.registries)?;
    registries.write_all(
        br#"unqualified-search-registries = ["docker.io"]
short-name-mode = "permissive"
"#,
    )?;
    info!(path = %paths.config.display(), "wrote cri-o config");
    Ok(())
}

/// Running CRI-O child process.
pub struct CrioHandle {
    pub paths: CrioPaths,
    child: Child,
    log_sink: Option<LineSink>,
}

impl CrioHandle {
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn socket(&self) -> &Path {
        &self.paths.socket
    }

    pub fn is_healthy(&mut self) -> bool {
        match self.child.try_wait() {
            Ok(None) => self.paths.socket.exists(),
            Ok(Some(status)) => {
                warn!(status = ?status, "cri-o exited");
                false
            }
            Err(err) => {
                warn!(error = %err, "cri-o wait failed");
                false
            }
        }
    }

    pub fn ensure_alive(&mut self) -> Result<(), RuntimeError> {
        if self.is_healthy() {
            return Ok(());
        }
        warn!("restarting cri-o");
        let restarted = start_crio_with_sink(&self.paths, self.log_sink.clone())?;
        self.child = restarted.child;
        Ok(())
    }

    pub fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn missing(path: &Path) -> bool {
    !path.exists()
}

/// Write config and spawn `crio`. The static bundle supplies conmon, pinns, and crun.
pub fn start_crio_with_sink(
    paths: &CrioPaths,
    log_sink: Option<LineSink>,
) -> Result<CrioHandle, RuntimeError> {
    for bin in [&paths.binary, &paths.conmon, &paths.pinns, &paths.crun] {
        if missing(bin) {
            return Err(RuntimeError::MissingBinary(bin.display().to_string()));
        }
    }
    write_crio_config(paths)?;
    ensure_var_log();

    info!(bin = %paths.binary.display(), "starting cri-o");
    let mut child = match Command::new(&paths.binary)
        .arg("--config")
        .arg(&paths.config)
        .env("SSL_CERT_FILE", "/etc/ssl/certs/ca-certificates.crt")
        .env("PATH", "/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(RuntimeError::Msg(format!(
                "failed to exec {}: {err}",
                paths.binary.display()
            )));
        }
        Err(err) => return Err(RuntimeError::Io(err)),
    };

    if let Some(stderr) = child.stderr.take() {
        spawn_stderr_tee(stderr, crio_log_path(), "crio", log_sink.clone());
    }

    let mut handle = CrioHandle {
        paths: paths.clone(),
        child,
        log_sink,
    };

    let deadline = Instant::now() + Duration::from_secs(8);
    let mut socket_seen = None;
    while Instant::now() < deadline {
        if matches!(handle.child.try_wait(), Ok(Some(_))) {
            return Err(RuntimeError::Msg("cri-o exited during startup".into()));
        }
        if handle.paths.socket.exists() {
            if socket_seen.is_none() {
                socket_seen = Some(Instant::now());
            }
            if socket_seen.is_some_and(|t| t.elapsed() >= Duration::from_secs(2)) {
                info!(pid = handle.pid(), socket = %handle.paths.socket.display(), "cri-o ready");
                return Ok(handle);
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    if handle.paths.socket.exists() {
        info!(pid = handle.pid(), socket = %handle.paths.socket.display(), "cri-o socket up");
    } else {
        warn!("cri-o socket not ready yet; continuing");
    }
    Ok(handle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn scratch() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("pertisk-crio-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn write_exe(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).unwrap();
    }

    fn place_helpers(paths: &CrioPaths) {
        for bin in [&paths.conmon, &paths.pinns, &paths.crun] {
            write_exe(bin, "#!/bin/sh\nexit 0\n");
        }
    }

    /// Script that reads `listen` from `--config` and touches that socket.
    fn socket_script(after: &str) -> String {
        format!(
            r#"#!/bin/sh
cfg=""
while [ $# -gt 0 ]; do
  if [ "$1" = "--config" ]; then cfg=$2; break; fi
  shift
done
sock=$(awk -F'"' '/^listen = /{{print $2; exit}}' "$cfg")
mkdir -p "$(dirname "$sock")"
echo crio-stderr >&2
{after}
"#
        )
    }

    #[test]
    fn default_paths_are_absolute() {
        let paths = CrioPaths::default();
        assert_eq!(paths.binary, PathBuf::from("/usr/local/bin/crio"));
        assert_eq!(paths.conmon, PathBuf::from("/usr/local/bin/conmon"));
        assert_eq!(paths.pinns, PathBuf::from("/usr/local/bin/pinns"));
        assert_eq!(paths.crun, PathBuf::from("/usr/local/bin/crun"));
        assert_eq!(paths.config, PathBuf::from("/etc/crio/crio.conf"));
        assert_eq!(paths.policy, PathBuf::from("/etc/containers/policy.json"));
        assert_eq!(
            paths.registries,
            PathBuf::from("/etc/containers/registries.conf")
        );
        assert_eq!(paths.root, PathBuf::from("/var/lib/containers/storage"));
        assert_eq!(paths.runroot, PathBuf::from("/run/containers/storage"));
        assert_eq!(paths.socket, PathBuf::from("/run/crio/crio.sock"));
        assert_eq!(paths.log_dir, PathBuf::from("/var/log/crio/pods"));
    }

    #[test]
    fn start_reports_missing_and_unspawnable_binaries() {
        let dir = scratch();
        let paths = CrioPaths::with_prefix(&dir);
        match start_crio_with_sink(&paths, None) {
            Err(RuntimeError::MissingBinary(_)) => {}
            Err(err) => panic!("expected missing binary, got {err}"),
            Ok(_) => panic!("expected missing binary"),
        }

        place_helpers(&paths);
        fs::create_dir_all(&paths.binary).unwrap();
        match start_crio_with_sink(&paths, None) {
            Err(RuntimeError::Io(_)) => {}
            Err(err) => panic!("expected io error, got {err}"),
            Ok(_) => panic!("expected io error"),
        }

        let _ = fs::remove_dir_all(&paths.binary);
        write_exe(&paths.binary, "#!/no/such/pertisk-crio-interp\nexit 0\n");
        match start_crio_with_sink(&paths, None) {
            Err(RuntimeError::Msg(msg)) => assert!(msg.contains("failed to exec"), "{msg}"),
            Err(err) => panic!("expected exec failure, got {err}"),
            Ok(_) => panic!("expected exec failure"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn start_errors_when_crio_exits_immediately() {
        let dir = scratch();
        let paths = CrioPaths::with_prefix(&dir);
        place_helpers(&paths);
        write_exe(&paths.binary, "#!/bin/sh\necho died >&2\nexit 1\n");
        match start_crio_with_sink(&paths, None) {
            Err(RuntimeError::Msg(msg)) => assert!(msg.contains("exited during startup"), "{msg}"),
            Err(err) => panic!("expected startup exit, got {err}"),
            Ok(_) => panic!("expected startup exit"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn supervises_ready_socket_then_restarts() {
        let dir = scratch();
        let paths = CrioPaths::with_prefix(&dir);
        place_helpers(&paths);
        write_exe(
            &paths.binary,
            &socket_script("touch \"$sock\"\nsleep 3\nexit 0\n"),
        );
        let mut handle = start_crio_with_sink(&paths, None).unwrap();
        assert!(handle.socket().ends_with("crio.sock"));
        assert!(handle.pid() > 0);
        assert!(handle.is_healthy());
        handle.ensure_alive().unwrap();
        let _ = fs::remove_file(&paths.socket);
        assert!(!handle.is_healthy());
        write_exe(&paths.socket, "");
        assert!(handle.is_healthy());

        let deadline = Instant::now() + Duration::from_secs(5);
        while handle.is_healthy() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!handle.is_healthy(), "fake crio should have exited");
        handle.ensure_alive().unwrap();
        assert!(handle.is_healthy());
        handle.stop();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn continues_when_socket_never_appears() {
        let dir = scratch();
        let paths = CrioPaths::with_prefix(&dir);
        place_helpers(&paths);
        write_exe(&paths.binary, "#!/bin/sh\necho waiting >&2\nsleep 30\n");
        let handle = start_crio_with_sink(&paths, None).unwrap();
        assert!(!paths.socket.exists());
        handle.stop();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn returns_when_socket_appears_too_late_to_settle() {
        let dir = scratch();
        let paths = CrioPaths::with_prefix(&dir);
        place_helpers(&paths);
        // Socket shows up inside the 8s wait, but not for the 2s settle window.
        write_exe(
            &paths.binary,
            &socket_script("sleep 7\ntouch \"$sock\"\nsleep 30\n"),
        );
        let handle = start_crio_with_sink(&paths, None).unwrap();
        assert!(paths.socket.exists());
        handle.stop();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unhealthy_when_child_was_already_reaped() {
        let dir = scratch();
        let paths = CrioPaths::with_prefix(&dir);
        place_helpers(&paths);
        write_exe(
            &paths.binary,
            &socket_script("touch \"$sock\"\nsleep 30\n"),
        );
        let mut handle = start_crio_with_sink(&paths, None).unwrap();
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
            fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
        }
        let pid = handle.pid() as i32;
        unsafe {
            assert_eq!(kill(pid, 9), 0, "kill failed");
            assert!(waitpid(pid, std::ptr::null_mut(), 0) > 0, "waitpid failed");
        }
        assert!(!handle.is_healthy());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn writes_cgroupfs_nopivot_config() {
        let dir = std::env::temp_dir().join(format!("pertisk-crio-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let paths = CrioPaths::with_prefix(&dir);
        write_crio_config(&paths).unwrap();
        let text = fs::read_to_string(&paths.config).unwrap();
        assert!(text.contains("cgroup_manager = \"cgroupfs\""));
        assert!(text.contains("no_pivot = true"));
        assert!(text.contains("log_to_journald = false"));
        assert!(text.contains("enable_criu_support = false"));
        assert!(text.contains("container_level_enabled = \"none\""));
        assert!(text.contains("runtime_path"));
        assert!(paths.socket.ends_with("crio.sock"));
        let policy = fs::read_to_string(&paths.policy).unwrap();
        assert!(policy.contains("insecureAcceptAnything"));
        let registries = fs::read_to_string(&paths.registries).unwrap();
        assert!(registries.contains("unqualified-search-registries = [\"docker.io\"]"));
        assert!(registries.contains("short-name-mode = \"permissive\""));
        let _ = fs::remove_dir_all(&dir);
    }
}
