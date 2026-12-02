//! containerd and CRI-O supervisors for Pertisk KOS.

mod config;
mod crio;
mod log_tee;
mod paths;
mod process;

pub use config::write_containerd_config;
pub use crio::{start_crio_with_sink, write_crio_config, CrioHandle, CrioPaths};
pub use log_tee::LineSink;
pub use paths::RuntimePaths;
pub use process::{start_containerd, start_containerd_with_sink, ContainerdHandle, RuntimeError};
