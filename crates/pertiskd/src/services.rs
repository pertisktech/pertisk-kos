//! Start and babysit the selected CRI (containerd or CRI-O) + kubelet.

use anyhow::Result;
use pertisk_config::{ContainerRuntime, MachineConfig, MachineType};
use pertisk_kubelet::{
    ensure_kubelet_version, start_kubelet_with_sink, try_start_kubelet_with_sink, KubeletHandle,
    KubeletPaths,
};
use pertisk_runtime::{
    start_containerd_with_sink, start_crio_with_sink, ContainerdHandle, CrioHandle, CrioPaths,
    RuntimePaths,
};
use tracing::{info, warn};

use crate::guest_agent::{self, GuestAgentHandle};
use crate::log_ring::LogRing;

fn has_global_ipv4() -> bool {
    pertisk_net::first_global_ipv4().is_some()
}

/// Static pods (etcd) advertise the DHCP address. Starting kubelet before the
/// NIC has an address leaves HA members unable to form quorum after a cluster
/// reboot (`127.0.0.1:6443 connection refused`, nodes never register).
pub(crate) fn wait_for_guest_ipv4(timeout: std::time::Duration) {
    let deadline = std::time::Instant::now() + timeout;
    if has_global_ipv4() {
        return;
    }
    info!(
        timeout_s = timeout.as_secs(),
        "waiting for guest IPv4 before kubelet"
    );
    loop {
        if has_global_ipv4() {
            info!("guest IPv4 is up; starting kubelet");
            return;
        }
        if std::time::Instant::now() >= deadline {
            warn!(
                timeout_s = timeout.as_secs(),
                "no guest IPv4 yet; starting kubelet anyway"
            );
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(400));
    }
}

pub struct NodeServices {
    pub containerd: Option<ContainerdHandle>,
    pub crio: Option<CrioHandle>,
    pub kubelet: Option<KubeletHandle>,
    pub guest_agent: Option<GuestAgentHandle>,
    /// `containerd` or `cri-o` — the runtime this node was asked to run.
    pub runtime_name: &'static str,
    kubelet_retry_warn_at: Option<std::time::Instant>,
    /// True once the running binary matches `cluster.kubernetesVersion`.
    kubelet_version_ok: bool,
}

impl NodeServices {
    pub fn empty(guest_agent: Option<GuestAgentHandle>) -> Self {
        Self {
            containerd: None,
            crio: None,
            kubelet: None,
            guest_agent,
            runtime_name: "containerd",
            kubelet_retry_warn_at: None,
            kubelet_version_ok: false,
        }
    }

    /// Attempt to start runtime services. Missing binaries are soft-warned.
    #[allow(dead_code)]
    pub fn start(cfg: &MachineConfig, logs: &LogRing) -> Result<Self> {
        Self::start_with_guest_agent(cfg, logs, guest_agent::start())
    }

    /// Like [`start`] but reuses an already-running qemu-ga (early boot).
    pub fn start_with_guest_agent(
        cfg: &MachineConfig,
        logs: &LogRing,
        guest_agent: Option<GuestAgentHandle>,
    ) -> Result<Self> {
        let mut services = Self {
            containerd: None,
            crio: None,
            kubelet: None,
            guest_agent,
            runtime_name: "containerd",
            kubelet_retry_warn_at: None,
            kubelet_version_ok: false,
        };
        services.start_selected_runtime(cfg, logs);

        if services.runtime_healthy() && cfg.cluster.is_some() {
            // `/usr/local/bin` is the image pin and is wiped on reboot. Wait for
            // an address first — downloading the requested version (alpha/beta/RC)
            // before DHCP fails and leaves the stable image binary running.
            wait_for_guest_ipv4(std::time::Duration::from_secs(180));
            if has_global_ipv4() {
                let _ = services.align_kubernetes_version(cfg);
            }
            if !has_global_ipv4() {
                warn!("deferring kubelet until guest IPv4 is up");
            } else {
                match start_kubelet_with_sink(
                    &KubeletPaths::default(),
                    cfg,
                    Some(logs.sink("kubelet")),
                ) {
                    Ok(handle) => {
                        info!(pid = handle.pid(), "kubelet running");
                        services.kubelet = Some(handle);
                    }
                    Err(pertisk_kubelet::KubeletError::MissingBinary(path)) => {
                        warn!(%path, "kubelet binary missing; skip kubelet");
                    }
                    Err(err) => {
                        warn!(error = %err, "kubelet failed to start");
                    }
                }
            }
        } else if cfg.cluster.is_none() {
            info!("no cluster config; kubelet not started");
        }

        Ok(services)
    }

    pub fn ensure_alive(&mut self, cfg: &MachineConfig) {
        // Cilium Bidirectional hostPath can tear down host /proc; heal before
        // restarting runtimes that depend on /proc/<pid>/ns/*.
        if let Err(err) = crate::linux::ensure_proc_readable() {
            warn!(error = %err, "ensure /proc failed");
        }
        if let Some(ref mut ga) = self.guest_agent {
            ga.ensure_alive();
        }
        self.start_selected_runtime(cfg, &crate::log_ring());
        if let Some(ref mut cd) = self.containerd {
            if let Err(err) = cd.ensure_alive() {
                warn!(error = %err, "containerd restart failed");
            }
        }
        if let Some(ref mut cr) = self.crio {
            if let Err(err) = cr.ensure_alive() {
                warn!(error = %err, "cri-o restart failed");
            }
        }
        // After reboot kubelet can lose the CRI race (socket exists, plugin not
        // ready). Start/retry even when the handle was never stored.
        if self.runtime_healthy() && cfg.cluster.is_some() && has_global_ipv4() && !self.kubelet_version_ok
        {
            if self.align_kubernetes_version(cfg) == Some(true) {
                if self.kubelet.is_some() {
                    info!("restarting kubelet after version restore");
                    self.restart_kubelet(cfg, crate::log_ring());
                }
            }
        }
        if self.kubelet.is_none() && self.runtime_healthy() && cfg.cluster.is_some() {
            if has_global_ipv4() {
                match try_start_kubelet_with_sink(
                    &KubeletPaths::default(),
                    cfg,
                    Some(crate::log_ring().sink("kubelet")),
                ) {
                    Ok(handle) => {
                        info!(pid = handle.pid(), "kubelet started after earlier failure");
                        self.kubelet = Some(handle);
                        self.kubelet_retry_warn_at = None;
                    }
                    Err(err) => {
                        let now = std::time::Instant::now();
                        let noisy = self.kubelet_retry_warn_at.is_none_or(|t| {
                            now.duration_since(t) >= std::time::Duration::from_secs(5)
                        });
                        if noisy {
                            warn!(error = %err, "kubelet retry failed");
                            self.kubelet_retry_warn_at = Some(now);
                        }
                    }
                }
            }
        }
        if let Some(ref mut kl) = self.kubelet {
            if let Err(err) = kl.ensure_alive(cfg) {
                warn!(error = %err, "kubelet restart failed");
            }
        }
    }

    /// After `pertiskctl apply`, start kubelet if cluster config is now present.
    /// When `kubernetesVersion` changes: bump static-pod images (CP) and replace kubelet.
    pub fn on_config_reload(&mut self, cfg: &MachineConfig, logs: &crate::log_ring::LogRing) {
        let previous = self.runtime_name;
        self.start_selected_runtime(cfg, logs);
        let switched = previous != self.runtime_name;

        self.kubelet_version_ok = false;
        let kubelet_needs_restart = self.align_kubernetes_version(cfg) == Some(true) || switched;

        if self.kubelet.is_none() && self.runtime_healthy() && cfg.cluster.is_some() {
            match start_kubelet_with_sink(&KubeletPaths::default(), cfg, Some(logs.sink("kubelet")))
            {
                Ok(handle) => {
                    info!(pid = handle.pid(), "kubelet started after config reload");
                    self.kubelet = Some(handle);
                }
                Err(err) => warn!(error = %err, "kubelet start after reload failed"),
            }
        } else if cfg.cluster.is_none() {
            info!("config reload: still no cluster block; kubelet not started");
        } else if kubelet_needs_restart {
            self.restart_kubelet(cfg, logs);
        }
    }

    /// Match static-pod images and the kubelet binary to `cluster.kubernetesVersion`.
    /// `Some(true)` when the binary was replaced, `Some(false)` when it already
    /// matched, `None` when the download/restore failed (caller should retry).
    fn align_kubernetes_version(&mut self, cfg: &MachineConfig) -> Option<bool> {
        let Some(ver) = cfg
            .cluster
            .as_ref()
            .and_then(|c| c.kubernetes_version.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            self.kubelet_version_ok = true;
            return Some(false);
        };
        if matches!(cfg.machine.machine_type, MachineType::Controlplane) {
            match pertisk_bootstrap::static_pods::bump_control_plane_images(
                std::path::Path::new("/etc/kubernetes/manifests"),
                ver,
            ) {
                Ok(0) => {}
                Ok(n) => {
                    info!(files = n, version = %ver, "bumped control-plane static pod images")
                }
                Err(err) => warn!(error = %err, "static pod image bump failed"),
            }
        }
        match ensure_kubelet_version(&KubeletPaths::default(), ver) {
            Ok(replaced) => {
                self.kubelet_version_ok = true;
                if replaced {
                    info!(version = %ver, "kubelet binary matches requested version after replace");
                }
                Some(replaced)
            }
            Err(err) => {
                self.kubelet_version_ok = false;
                warn!(error = %err, version = %ver, "kubelet binary upgrade failed; will retry");
                None
            }
        }
    }

    /// After bootstrap, restart kubelet so it loads cert credentials.
    pub fn restart_kubelet(&mut self, cfg: &MachineConfig, logs: &crate::log_ring::LogRing) {
        if let Some(kl) = self.kubelet.take() {
            info!(pid = kl.pid(), "stopping kubelet for credential reload");
            kl.stop();
        }
        if !self.runtime_healthy() {
            warn!(runtime = self.runtime_name, "kubelet restart skipped; CRI not running");
            return;
        }
        if cfg.cluster.is_none() {
            warn!("kubelet restart skipped; no cluster config");
            return;
        }
        match start_kubelet_with_sink(&KubeletPaths::default(), cfg, Some(logs.sink("kubelet"))) {
            Ok(handle) => {
                info!(pid = handle.pid(), "kubelet restarted after bootstrap");
                self.kubelet = Some(handle);
            }
            Err(err) => warn!(error = %err, "kubelet restart after bootstrap failed"),
        }
    }

    fn selected_runtime(cfg: &MachineConfig) -> ContainerRuntime {
        cfg.cluster
            .as_ref()
            .map(|c| c.container_runtime)
            .unwrap_or_default()
    }

    /// Start the cluster's CRI and stop the other one. Missing binaries are warnings.
    fn start_selected_runtime(&mut self, cfg: &MachineConfig, logs: &crate::log_ring::LogRing) {
        let want = Self::selected_runtime(cfg);
        self.runtime_name = want.as_str();
        match want {
            ContainerRuntime::CriO => {
                if let Some(cd) = self.containerd.take() {
                    info!(pid = cd.pid(), "stopping containerd; cluster runtime is cri-o");
                    cd.stop();
                }
                if self.crio.is_some() {
                    return;
                }
                match start_crio_with_sink(&CrioPaths::default(), Some(logs.sink("crio"))) {
                    Ok(handle) => {
                        info!(pid = handle.pid(), "cri-o running");
                        self.crio = Some(handle);
                    }
                    Err(pertisk_runtime::RuntimeError::MissingBinary(path)) => {
                        warn!(%path, "cri-o binary missing; skip runtime");
                    }
                    Err(err) => warn!(error = %err, "cri-o failed to start"),
                }
            }
            ContainerRuntime::Containerd => {
                if let Some(cr) = self.crio.take() {
                    info!(pid = cr.pid(), "stopping cri-o; cluster runtime is containerd");
                    cr.stop();
                }
                if self.containerd.is_some() {
                    return;
                }
                match start_containerd_with_sink(
                    &RuntimePaths::default(),
                    Some(logs.sink("containerd")),
                ) {
                    Ok(handle) => {
                        info!(pid = handle.pid(), "containerd running");
                        self.containerd = Some(handle);
                    }
                    Err(pertisk_runtime::RuntimeError::MissingBinary(path)) => {
                        warn!(%path, "containerd binary missing; skip runtime");
                    }
                    Err(err) => warn!(error = %err, "containerd failed to start"),
                }
            }
        }
    }

    fn runtime_healthy(&mut self) -> bool {
        if self.runtime_name == "cri-o" {
            self.crio.as_mut().is_some_and(|h| h.is_healthy())
        } else {
            self.containerd.as_mut().is_some_and(|h| h.is_healthy())
        }
    }

    pub fn status_summary(&mut self) -> String {
        let (cd, kl, _, _) = self.status_parts();
        format!("{}={cd} kubelet={kl}", self.runtime_name)
    }

    pub fn status_parts(&mut self) -> (&'static str, &'static str, u32, u32) {
        let (cd, cd_pid) = if self.runtime_name == "cri-o" {
            if let Some(h) = self.crio.as_mut() {
                let pid = h.pid();
                if h.is_healthy() {
                    ("up", pid)
                } else {
                    ("down", 0)
                }
            } else {
                ("absent", 0)
            }
        } else if let Some(h) = self.containerd.as_mut() {
            let pid = h.pid();
            if h.is_healthy() {
                ("up", pid)
            } else {
                ("down", 0)
            }
        } else {
            ("absent", 0)
        };
        let (kl, kl_pid) = if let Some(h) = self.kubelet.as_mut() {
            if h.is_alive() {
                ("up", h.pid())
            } else {
                ("down", 0)
            }
        } else {
            ("absent", 0)
        };
        (cd, kl, cd_pid, kl_pid)
    }
}
