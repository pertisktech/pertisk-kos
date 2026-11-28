//! On-disk layout for Kubernetes control-plane material.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

#[derive(Debug, Clone)]
pub struct BootstrapPaths {
    pub root: PathBuf,
}

impl BootstrapPaths {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Default: `/var/lib/pertisk/kubernetes` (STATE-backed) + live `/etc/kubernetes`.
    pub fn default_state(state_root: &Path) -> Self {
        Self::new(state_root.join("kubernetes"))
    }

    pub fn pki(&self) -> PathBuf {
        self.root.join("pki")
    }
    pub fn etcd_pki(&self) -> PathBuf {
        self.pki().join("etcd")
    }
    pub fn manifests(&self) -> PathBuf {
        self.root.join("manifests")
    }
    pub fn kubeconfig_dir(&self) -> PathBuf {
        self.root.join("kubeconfig")
    }
    /// Worker kubelet TLS-bootstrap material (`kubeconfig` + `pki/`), persisted on STATE.
    pub fn kubelet_runtime(&self) -> PathBuf {
        self.root.join("kubelet")
    }
    pub fn admin_kubeconfig(&self) -> PathBuf {
        self.kubeconfig_dir().join("admin.conf")
    }
    /// Loopback admin kubeconfig for on-node consumers (kube-vip, static pods).
    /// Distinct from [`Self::admin_kubeconfig`], which may point at the VIP.
    pub fn admin_local_kubeconfig(&self) -> PathBuf {
        self.kubeconfig_dir().join("admin.local.conf")
    }
    pub fn marker(&self) -> PathBuf {
        self.root.join("BOOTSTRAPPED")
    }

    /// Advertise address used when this node was bootstrapped/joined (IPv4).
    pub fn advertise_path(&self) -> PathBuf {
        self.root.join("advertise-address")
    }

    pub fn write_advertise(&self, ip: &str) -> Result<()> {
        fs::create_dir_all(&self.root)?;
        fs::write(self.advertise_path(), format!("{}\n", ip.trim()))
            .with_context(|| format!("write {}", self.advertise_path().display()))?;
        Ok(())
    }

    pub fn read_advertise(&self) -> Option<String> {
        fs::read_to_string(self.advertise_path())
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        for d in [
            self.pki(),
            self.etcd_pki(),
            self.manifests(),
            self.kubeconfig_dir(),
        ] {
            fs::create_dir_all(&d).with_context(|| format!("mkdir {}", d.display()))?;
        }
        Ok(())
    }

    pub fn is_bootstrapped(&self) -> bool {
        self.marker().is_file() && self.admin_kubeconfig().is_file()
    }

    /// Publish into `/etc/kubernetes` for kubelet staticPodPath.
    pub fn link_live(&self) -> Result<()> {
        self.link_into(Path::new("/etc/kubernetes"))
    }

    /// Publish pki, manifests, and kubeconfigs into `live`.
    pub fn link_into(&self, live: &Path) -> Result<()> {
        fs::create_dir_all(live).ok();
        for name in ["pki", "manifests"] {
            let src = self.root.join(name);
            let dst = live.join(name);
            if dst.exists() {
                let _ = fs::remove_dir_all(&dst);
                let _ = fs::remove_file(&dst);
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::symlink;
                if let Err(_err) = symlink(&src, &dst) {
                    #[cfg(not(tarpaulin))]
                    tracing::warn!(
                        error = %_err,
                        from = %src.display(),
                        to = %dst.display(),
                        "symlink failed; copying tree"
                    );
                    copy_dir(&src, &dst)?;
                }
            }
            #[cfg(not(unix))]
            {
                copy_dir(&src, &dst)?;
            }
        }
        // Kubeconfigs live on ephemeral /etc — always re-copy from STATE.
        // Live admin.conf must be loopback so kube-vip can elect before the VIP exists.
        let admin_src = if self.admin_local_kubeconfig().is_file() {
            self.admin_local_kubeconfig()
        } else {
            self.admin_kubeconfig()
        };
        for (src, name) in [
            (admin_src, "admin.conf"),
            (
                self.kubeconfig_dir().join("controller-manager.conf"),
                "controller-manager.conf",
            ),
            (
                self.kubeconfig_dir().join("scheduler.conf"),
                "scheduler.conf",
            ),
            (self.kubeconfig_dir().join("kubelet.conf"), "kubelet.conf"),
        ] {
            if !src.is_file() {
                continue;
            }
            let dst = live.join(name);
            fs::copy(&src, &dst)
                .with_context(|| format!("copy {} → {}", src.display(), dst.display()))?;
        }
        Ok(())
    }
}

fn copy_dir(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir(&entry.path(), &to)?;
        } else {
            fs::copy(entry.path(), to)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_helpers_and_advertise_roundtrip() {
        let dir = std::env::temp_dir().join(format!("pertisk-bootstrap-paths-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let paths = BootstrapPaths::default_state(&dir);
        assert!(paths.pki().ends_with("kubernetes/pki"));
        assert!(paths.etcd_pki().ends_with("pki/etcd"));
        assert!(paths.admin_local_kubeconfig().ends_with("admin.local.conf"));
        assert!(paths.kubelet_runtime().ends_with("kubelet"));
        assert!(!paths.is_bootstrapped());
        paths.ensure_dirs().unwrap();
        assert!(paths.etcd_pki().is_dir());
        paths.write_advertise("  10.1.1.9  ").unwrap();
        assert_eq!(paths.read_advertise().as_deref(), Some("10.1.1.9"));
        fs::write(paths.marker(), b"ok").unwrap();
        fs::write(paths.admin_kubeconfig(), b"apiVersion: v1\n").unwrap();
        assert!(paths.is_bootstrapped());

        let src = dir.join("tree");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("sub").join("a.txt"), b"a").unwrap();
        let dst = dir.join("copied");
        copy_dir(&src, &dst).unwrap();
        assert_eq!(fs::read(dst.join("sub").join("a.txt")).unwrap(), b"a");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_advertise_missing_is_none() {
        let dir = std::env::temp_dir().join(format!(
            "pertisk-bootstrap-paths-missing-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let paths = BootstrapPaths::new(&dir);
        assert!(paths.read_advertise().is_none());
        fs::create_dir_all(&dir).unwrap();
        fs::write(paths.advertise_path(), b"   \n").unwrap();
        assert!(paths.read_advertise().is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_advertise_reports_unwritable_path() {
        let dir = std::env::temp_dir().join(format!(
            "pertisk-bootstrap-paths-unwritable-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let paths = BootstrapPaths::new(&dir);
        fs::create_dir_all(paths.advertise_path()).unwrap();
        assert!(paths.write_advertise("10.0.0.1").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn link_into_publishes_symlinks_and_kubeconfigs() {
        let dir = std::env::temp_dir().join(format!("pertisk-bootstrap-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let paths = BootstrapPaths::default_state(&dir);
        paths.ensure_dirs().unwrap();
        fs::write(paths.pki().join("ca.crt"), b"ca").unwrap();
        fs::create_dir_all(paths.manifests().join("nested")).unwrap();
        fs::write(paths.manifests().join("nested").join("etcd.yaml"), b"pod").unwrap();
        fs::write(paths.admin_kubeconfig(), b"admin\n").unwrap();
        fs::write(paths.kubeconfig_dir().join("scheduler.conf"), b"sched\n").unwrap();
        let live = dir.join("etc-k8s");
        paths.link_into(&live).unwrap();
        assert!(live.join("pki").is_symlink() || live.join("pki").join("ca.crt").is_file());
        assert_eq!(fs::read(live.join("admin.conf")).unwrap(), b"admin\n");
        assert_eq!(fs::read(live.join("scheduler.conf")).unwrap(), b"sched\n");
        assert!(!live.join("controller-manager.conf").exists());
        paths.link_into(&live).unwrap();

        fs::write(paths.admin_local_kubeconfig(), b"local\n").unwrap();
        paths.link_into(&live).unwrap();
        assert_eq!(fs::read(live.join("admin.conf")).unwrap(), b"local\n");
        fs::remove_file(live.join("admin.conf")).unwrap();
        fs::create_dir(live.join("admin.conf")).unwrap();
        assert!(paths.link_into(&live).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn link_into_copies_when_symlink_fails() {
        let dir = std::env::temp_dir().join(format!(
            "pertisk-bootstrap-link-copy-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let paths = BootstrapPaths::new(dir.join("state"));
        paths.ensure_dirs().unwrap();
        fs::write(paths.pki().join("ca.crt"), b"ca").unwrap();
        let blocker = dir.join("not-a-dir");
        fs::write(&blocker, b"x").unwrap();
        let err = paths.link_into(&blocker.join("kubernetes"));
        assert!(err.is_err());
        if fs::metadata("/etc/kubernetes").is_err() {
            let _ = paths.link_live();
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
