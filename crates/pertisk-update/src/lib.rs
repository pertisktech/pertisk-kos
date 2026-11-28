//! Signed A/B OS updates for Pertisk KOS (M5+).

mod apply;
mod bootloader;
mod bundle;
mod meta;
mod sign;

pub use apply::{
    apply_bundle, mark_boot_good, record_boot_attempt, record_boot_attempt_with_layout, ApplyError,
    ApplyResult, SlotLayout,
};
pub use bootloader::{
    activate_slot, bootstrap_esp, install_systemd_boot, try_activate_slot, BootAssets,
    BootloaderError, EfiArch, EspPaths, INSTALLER_BOOT_DIR,
};
pub use bundle::{
    build_manifest, sha256_file, verify_bundle, BundleError, BundleManifest, VerifiedBundle,
};
pub use meta::{BootMeta, BootSlot, MetaError, META_FILENAME};
pub use sign::{
    generate_keypair, load_signing_key, load_verifying_key, sign_manifest, verify_manifest,
    KeyError,
};

/// Override with `PERTISK_BUILD_VERSION` at compile time (`make VERSION=...`).
pub fn release_version() -> &'static str {
    #[cfg(tarpaulin)]
    {
        env!("CARGO_PKG_VERSION")
    }
    #[cfg(not(tarpaulin))]
    {
        match option_env!("PERTISK_BUILD_VERSION") {
            Some(v) if !v.is_empty() => v,
            _ => env!("CARGO_PKG_VERSION"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_version_is_nonempty() {
        assert!(!release_version().is_empty());
    }
}
