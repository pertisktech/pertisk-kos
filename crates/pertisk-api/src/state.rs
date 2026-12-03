//! Shared node state for the management API and init supervisor.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use pertisk_disk::DEFAULT_CONFIG_NAME;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerAction {
    None,
    Reboot,
    Shutdown,
}

#[derive(Debug, Clone)]
pub struct NodeState {
    pub version: String,
    pub api_version: String,
    pub platform: String,
    pub state_root: PathBuf,
    pub config_path: PathBuf,
    /// Ed25519 public key used to verify OS upgrade bundles.
    pub trust_public_key: PathBuf,
    /// Selected CRI: `containerd` or `cri-o`.
    pub runtime_name: String,
    /// Up/down/absent for the selected CRI daemon.
    pub containerd: String,
    pub kubelet: String,
    pub containerd_pid: u32,
    pub kubelet_pid: u32,
    pub power: PowerAction,
    /// Set by ApplyConfiguration — supervise loop reloads config + starts kubelet.
    pub config_reload: bool,
    /// Set after Bootstrap — supervise loop restarts kubelet with cert kubeconfig.
    pub kubelet_reload: bool,
    /// True after the STATE partition (or `--state-dir`) is bound. Apply before
    /// this writes `/system/state/config.yaml` on initramfs, which `prepare_state`
    /// then mounts over.
    pub state_mounted: bool,
    pub ready: bool,
    pub message: String,
}

impl NodeState {
    pub fn new(state_root: PathBuf, trust_public_key: PathBuf) -> Self {
        let config_path = state_root.join(DEFAULT_CONFIG_NAME);
        Self {
            version: pertisk_config::release_version().to_string(),
            api_version: "v1alpha1".into(),
            platform: std::env::consts::OS.to_string(),
            state_root,
            config_path,
            trust_public_key,
            containerd: "absent".into(),
            kubelet: "absent".into(),
            runtime_name: "containerd".into(),
            containerd_pid: 0,
            kubelet_pid: 0,
            power: PowerAction::None,
            config_reload: false,
            kubelet_reload: false,
            state_mounted: false,
            ready: true,
            message: "booting".into(),
        }
    }

    pub fn set_runtime_status(
        &mut self,
        containerd: impl Into<String>,
        kubelet: impl Into<String>,
        containerd_pid: u32,
        kubelet_pid: u32,
    ) {
        self.containerd = containerd.into();
        self.kubelet = kubelet.into();
        self.containerd_pid = containerd_pid;
        self.kubelet_pid = kubelet_pid;
        let name = if self.runtime_name.is_empty() {
            "containerd"
        } else {
            self.runtime_name.as_str()
        };
        self.message = format!("{name}={} kubelet={}", self.containerd, self.kubelet);
        self.ready = self.power == PowerAction::None;
    }

    /// Point shared state at the real STATE volume once it is mounted.
    pub fn bind_state(&mut self, state_root: PathBuf, trust_public_key: PathBuf) {
        self.config_path = state_root.join(DEFAULT_CONFIG_NAME);
        self.state_root = state_root;
        self.trust_public_key = trust_public_key;
        self.state_mounted = true;
    }

    pub fn set_message(&mut self, message: impl Into<String>) {
        self.message = message.into();
    }
}

pub type SharedState = Arc<Mutex<NodeState>>;

pub fn shared(state_root: PathBuf, trust_public_key: PathBuf) -> SharedState {
    Arc::new(Mutex::new(NodeState::new(state_root, trust_public_key)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_status_and_bind() {
        let mut state = NodeState::new(PathBuf::from("/state"), PathBuf::from("/trust.pub"));
        assert_eq!(state.message, "booting");
        state.set_runtime_status("running", "running", 1, 2);
        assert!(state.ready);
        assert!(state.message.contains("containerd=running"));
        state.runtime_name.clear();
        state.set_runtime_status("up", "up", 3, 4);
        assert_eq!(state.message, "containerd=up kubelet=up");
        state.runtime_name = "cri-o".into();
        state.set_runtime_status("up", "down", 3, 0);
        assert_eq!(state.message, "cri-o=up kubelet=down");
        state.power = PowerAction::Reboot;
        state.set_runtime_status("running", "stopped", 1, 0);
        assert!(!state.ready);
        state.bind_state(PathBuf::from("/mnt/state"), PathBuf::from("/mnt/trust.pub"));
        assert!(state.state_mounted);
        assert_eq!(state.config_path, PathBuf::from("/mnt/state/config.yaml"));
        state.set_message("ok");
        assert_eq!(state.message, "ok");
        let shared = shared(PathBuf::from("/state"), PathBuf::from("/trust.pub"));
        assert_eq!(shared.lock().unwrap().message, "booting");
    }
}
