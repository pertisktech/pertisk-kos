//! `pertiskctl` — node + cluster management CLI.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use pertisk_bootstrap::{
    gen_config_ha_with_network, gen_config_with_network, patch_worker_ca, sanitize_kubeconfig,
    write_gen_config, write_gen_config_ha, GenNetworkOpts, DEFAULT_K8S_VERSION, DEFAULT_POD_SUBNET,
    DEFAULT_SERVICE_SUBNET,
};
use pertisk_config::Cluster;
use pertisk_proto::machine_service_client::MachineServiceClient;
use pertisk_proto::{
    ApplyConfigurationRequest, AttestRequest, BootstrapRequest, ContainersRequest,
    DiskInspectRequest, EtcdRestoreRequest, EtcdSnapshotRequest, GetJoinConfigRequest,
    GrowDiskRequest, HealthRequest, JoinControlPlaneRequest, KubeconfigRequest, LogsRequest,
    MarkBootGoodRequest, NetInspectRequest, QuoteRequest, RebootRequest, ResetRequest,
    ServiceListRequest, ShutdownRequest, UpgradeRequest, UpgradeStatusRequest, VersionRequest,
};
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint, Identity};
use tonic::Request;

#[derive(Parser)]
#[command(name = "pertiskctl", about = "Pertisk KOS management CLI")]
struct Cli {
    /// gRPC endpoint (host:port).
    #[arg(
        long,
        short = 'e',
        env = "PERTISK_ENDPOINTS",
        default_value = "127.0.0.1:50000"
    )]
    endpoints: String,

    /// CA certificate (PEM) for mTLS.
    #[arg(long, env = "PERTISK_TLS_CA")]
    ca: Option<PathBuf>,

    /// Client certificate (PEM).
    #[arg(long, env = "PERTISK_TLS_CERT")]
    cert: Option<PathBuf>,

    /// Client private key (PEM).
    #[arg(long, env = "PERTISK_TLS_KEY")]
    key: Option<PathBuf>,

    /// TLS server name / SNI (must match certificate).
    #[arg(long, default_value = "pertiskd")]
    tls_server_name: String,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    Version,
    Health,
    /// Read TPM PCR digests (sysfs) + active boot slot.
    Attest,
    /// List containers via containerd (`ctr` / k8s.io namespace).
    Containers,
    /// Host network interfaces + addresses.
    Interfaces,
    /// STATE / EPHEMERAL volume mount + capacity.
    Disks,
    /// TPM2 Quote (persistent ECC AK) + optional local verify + EK endorsement.
    Quote {
        /// Hex-encoded qualifyingData nonce (default: random 32 bytes).
        #[arg(long)]
        nonce: Option<String>,
        /// Verify signature, nonce, and PCR digest locally.
        #[arg(long, default_value_t = false)]
        verify: bool,
        /// Directory of manufacturer EK CA PEMs (`*.pem`/`*.crt`); also
        /// `PERTISK_TPM_EK_CAS`. With `--verify`, require `ek_chain_status=ok`.
        #[arg(long)]
        ek_cas: Option<PathBuf>,
    },
    /// etcd DB snapshot / restore (control-plane).
    Etcd {
        #[command(subcommand)]
        command: EtcdCommands,
    },
    Services,
    Validate {
        #[arg(short = 'f', long)]
        file: PathBuf,
    },
    Apply {
        #[arg(short = 'f', long)]
        file: PathBuf,
    },
    /// Generate machine configs.
    Gen {
        #[command(subcommand)]
        command: GenCommands,
    },
    /// Alias for `gen config`.
    #[command(name = "gen-config", hide = true)]
    GenConfig {
        /// Cluster name (DNS-1123 label).
        cluster_name: String,
        /// Kubernetes API endpoint, e.g. https://10.1.1.210:6443
        endpoint: String,
        #[arg(short = 'o', long, default_value = ".")]
        output: PathBuf,
        /// Kubernetes version written into machine configs (e.g. v1.36.3).
        #[arg(short = 'k', long, default_value = DEFAULT_K8S_VERSION)]
        kubernetes_version: String,
        #[arg(long, default_value = DEFAULT_POD_SUBNET)]
        pod_subnet: String,
        #[arg(long, default_value = DEFAULT_SERVICE_SUBNET)]
        service_subnet: String,
        /// Number of control-plane YAMLs to emit (HA). Default 1.
        #[arg(long, default_value_t = 1)]
        controlplanes: u32,
        /// Opt-in dual-stack (IPv4+IPv6) networking.
        #[arg(long, default_value_t = false)]
        dual_stack: bool,
        /// IPv6 pod CIDR when `--dual-stack` (default 2001:db8:10:0::/56).
        #[arg(long)]
        pod_cidr_ipv6: Option<String>,
        /// IPv6 service CIDR when `--dual-stack` (default 2001:db8:96:1::/112).
        #[arg(long)]
        service_cidr_ipv6: Option<String>,
        /// Optional IPv6 API VIP (HA dual-stack); added to certSANs.
        #[arg(long)]
        vip6: Option<String>,
        /// kubelet maxPods (machine.kubelet.extraConfig.maxPods).
        #[arg(long)]
        max_pods: Option<u32>,
        /// Public management URL → machine.dashboard.mgmt_url (serial console).
        #[arg(long)]
        mgmt_url: Option<String>,
        /// CRI written into cluster.containerRuntime (`containerd` or `cri-o`).
        #[arg(long, default_value = "containerd")]
        container_runtime: String,
    },
    /// Bootstrap the first control-plane (PKI + static pods).
    Bootstrap {
        /// Optional advertise address (node IPv4).
        #[arg(long)]
        advertise_address: Option<String>,
    },
    /// Join this node as an additional stacked control plane.
    JoinControlplane {
        /// Optional advertise address (node IPv4).
        #[arg(long)]
        advertise_address: Option<String>,
        /// Existing etcd member client URL(s), e.g. https://10.1.1.10:2379
        #[arg(long = "etcd-endpoints", required = true)]
        etcd_endpoints: Vec<String>,
    },
    /// Fetch admin kubeconfig from a bootstrapped control-plane.
    Kubeconfig {
        #[arg(short = 'f', long, default_value = "admin.conf")]
        file: PathBuf,
    },
    /// Patch worker.yaml with the cluster CA from a bootstrapped CP.
    JoinConfig {
        /// Worker machine config to patch (must already contain token + endpoint).
        #[arg(short = 'f', long)]
        file: PathBuf,
    },
    /// Fetch join configs (worker and/or controlplane with shared secrets).
    GetJoinConfig {
        /// Also emit controlplane-join YAML with caKey/saKey.
        #[arg(long)]
        controlplane: bool,
        /// CP index for hostname (default 2 when --controlplane).
        #[arg(long, default_value_t = 0)]
        controlplane_index: u32,
        /// Cluster name prefix (default: strip -cp-N from applied hostname).
        #[arg(long, default_value = "")]
        cluster_name: String,
        /// Write worker YAML here (optional).
        #[arg(long)]
        worker_out: Option<PathBuf>,
        /// Write controlplane-join YAML here (requires --controlplane).
        #[arg(short = 'o', long)]
        output: Option<PathBuf>,
    },
    /// Soft reset: clear STATE identity + EPHEMERAL runtime (keep GPT). Requires --force.
    Reset {
        /// Required — destroys node identity and local cluster data.
        #[arg(long)]
        force: bool,
        /// Skip reboot after clear (default: reboot).
        #[arg(long, default_value_t = false)]
        no_reboot: bool,
    },
    Reboot,
    Shutdown,
    /// Grow EPHEMERAL (/var) to fill a resized Proxmox disk.
    GrowDisk,
    Upgrade {
        #[arg(long)]
        bundle: String,
        #[arg(long, default_value_t = false)]
        reboot: bool,
    },
    UpgradeStatus,
    MarkBootGood,
    Logs {
        /// pertiskd | containerd | crio | kubelet | dmesg | container:<id>
        #[arg(default_value = "pertiskd")]
        service: String,
        #[arg(long, short = 'n', default_value_t = 100)]
        tail: u32,
        /// Keep streaming new lines (like `kubectl logs -f`).
        #[arg(long, short = 'f', default_value_t = false)]
        follow: bool,
    },
}

#[derive(Subcommand)]
enum EtcdCommands {
    /// Write a live etcd snapshot on the node.
    Snapshot {
        /// Destination path on the node (default: /var/lib/pertisk/etcd-snapshots/…).
        #[arg(short = 'o', long)]
        output: Option<PathBuf>,
    },
    /// Offline restore into /var/lib/etcd (destructive; requires --force).
    Restore {
        /// Snapshot path on the node.
        #[arg(short = 'f', long)]
        file: PathBuf,
        /// Required — replaces local etcd data.
        #[arg(long, default_value_t = false)]
        force: bool,
        #[arg(long)]
        member_name: Option<String>,
        #[arg(long)]
        initial_cluster: Option<String>,
        #[arg(long)]
        peer_url: Option<String>,
        #[arg(long)]
        advertise_address: Option<String>,
    },
    /// Recover a one-member cluster from the existing data dir (no snapshot).
    ///
    /// Use when HA etcd has no leader (DHCP reassigned CP IPs). Requires a guest
    /// that implements `force_new_cluster` (not 0.3.10).
    Recover {
        /// Run etcd --force-new-cluster on /var/lib/etcd (required).
        #[arg(long, default_value_t = false)]
        force_new_cluster: bool,
        /// Required — acknowledges single-member promotion / possible data loss.
        #[arg(long, default_value_t = false)]
        force: bool,
        #[arg(long)]
        member_name: Option<String>,
        #[arg(long)]
        advertise_address: Option<String>,
    },
}

#[derive(Subcommand)]
enum GenCommands {
    /// Generate controlplane.yaml + worker.yaml.
    Config {
        /// Cluster name (DNS-1123 label).
        cluster_name: String,
        /// Kubernetes API endpoint, e.g. https://10.1.1.210:6443
        endpoint: String,
        #[arg(short = 'o', long, default_value = ".")]
        output: PathBuf,
        /// Kubernetes version written into machine configs (e.g. v1.36.3).
        #[arg(short = 'k', long, default_value = DEFAULT_K8S_VERSION)]
        kubernetes_version: String,
        #[arg(long, default_value = DEFAULT_POD_SUBNET)]
        pod_subnet: String,
        #[arg(long, default_value = DEFAULT_SERVICE_SUBNET)]
        service_subnet: String,
        /// Number of control-plane YAMLs to emit (HA). Default 1.
        #[arg(long, default_value_t = 1)]
        controlplanes: u32,
        /// Opt-in dual-stack (IPv4+IPv6) networking.
        #[arg(long, default_value_t = false)]
        dual_stack: bool,
        /// IPv6 pod CIDR when `--dual-stack` (default 2001:db8:10:0::/56).
        #[arg(long)]
        pod_cidr_ipv6: Option<String>,
        /// IPv6 service CIDR when `--dual-stack` (default 2001:db8:96:1::/112).
        #[arg(long)]
        service_cidr_ipv6: Option<String>,
        /// Optional IPv6 API VIP (HA dual-stack); added to certSANs.
        #[arg(long)]
        vip6: Option<String>,
        /// kubelet maxPods (machine.kubelet.extraConfig.maxPods).
        #[arg(long)]
        max_pods: Option<u32>,
        /// Public management URL → machine.dashboard.mgmt_url (serial console).
        #[arg(long)]
        mgmt_url: Option<String>,
        /// CRI written into cluster.containerRuntime (`containerd` or `cri-o`).
        #[arg(long, default_value = "containerd")]
        container_runtime: String,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Version => {
            println!(
                "pertiskctl {}",
                option_env!("PERTISK_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
            );
            match connect(&cli).await {
                Ok(mut client) => {
                    let resp = client.version(VersionRequest {}).await?.into_inner();
                    if resp.hostname.is_empty() {
                        println!(
                            "node {} (api {} / {})",
                            resp.version, resp.api_version, resp.platform
                        );
                    } else {
                        println!(
                            "node {} hostname={} (api {} / {})",
                            resp.version, resp.hostname, resp.api_version, resp.platform
                        );
                    }
                }
                Err(err) => {
                    println!("node: unreachable ({err})");
                    println!("api: v1alpha1");
                }
            }
        }
        Commands::Health => {
            let mut client = connect(&cli).await?;
            let resp = client.health(HealthRequest {}).await?.into_inner();
            println!(
                "ready={} containerd={} kubelet={} — {}",
                resp.ready, resp.containerd, resp.kubelet, resp.message
            );
        }
        Commands::Attest => {
            let mut client = connect(&cli).await?;
            let resp = client.attest(AttestRequest {}).await?.into_inner();
            println!(
                "available={} slot={} version={} — {}",
                resp.available, resp.active_slot, resp.version, resp.message
            );
            if !resp.pcrs.is_empty() {
                println!("{:<6} {:<8} {}", "PCR", "ALGO", "DIGEST");
                for p in resp.pcrs {
                    println!("{:<6} {:<8} {}", p.index, p.algo, p.digest_hex);
                }
            }
        }
        Commands::Containers => {
            let mut client = connect(&cli).await?;
            let resp = client.containers(ContainersRequest {}).await?.into_inner();
            println!("available={} — {}", resp.available, resp.message);
            if !resp.containers.is_empty() {
                println!(
                    "{:<14} {:<10} {:<20} {:<24} {:<16} {:<12} {}",
                    "ID", "KIND", "POD", "NAME", "NS", "STATE", "IMAGE"
                );
                for c in resp.containers {
                    let id = if c.id.len() > 12 { &c.id[..12] } else { &c.id };
                    let pod = if c.pod_name.is_empty() {
                        "—"
                    } else {
                        &c.pod_name
                    };
                    let ns = if c.pod_namespace.is_empty() {
                        "—"
                    } else {
                        &c.pod_namespace
                    };
                    let kind = if c.kind.is_empty() {
                        "unknown"
                    } else {
                        &c.kind
                    };
                    println!(
                        "{:<14} {:<10} {:<20} {:<24} {:<16} {:<12} {}",
                        id,
                        truncate(kind, 10),
                        truncate(pod, 20),
                        truncate(&c.name, 24),
                        truncate(ns, 16),
                        c.state,
                        c.image
                    );
                }
            }
        }
        Commands::Interfaces => {
            let mut client = connect(&cli).await?;
            let resp = client.net_inspect(NetInspectRequest {}).await?.into_inner();
            println!("available={} — {}", resp.available, resp.message);
            if !resp.interfaces.is_empty() {
                println!("{:<12} {:<10} {}", "IFACE", "STATE", "ADDRESSES");
                for i in resp.interfaces {
                    let addrs = if i.addresses.is_empty() {
                        "—".into()
                    } else {
                        i.addresses.join(", ")
                    };
                    println!("{:<12} {:<10} {}", i.name, i.operstate, addrs);
                }
            }
        }
        Commands::Disks => {
            let mut client = connect(&cli).await?;
            let resp = client
                .disk_inspect(DiskInspectRequest {})
                .await?
                .into_inner();
            println!("available={} — {}", resp.available, resp.message);
            if !resp.volumes.is_empty() {
                println!(
                    "{:<10} {:<16} {:<8} {:>10} {:>10} {}",
                    "LABEL", "MOUNT", "MOUNTED", "USED", "TOTAL", "DEVICE"
                );
                for v in resp.volumes {
                    println!(
                        "{:<10} {:<16} {:<8} {:>10} {:>10} {}",
                        v.label,
                        v.mountpoint,
                        if v.mounted { "yes" } else { "no" },
                        human_bytes(v.used_bytes),
                        human_bytes(v.total_bytes),
                        if v.device.is_empty() {
                            "—"
                        } else {
                            &v.device
                        }
                    );
                }
            }
        }
        Commands::Quote {
            ref nonce,
            verify,
            ref ek_cas,
        } => {
            let nonce_bytes = match nonce {
                Some(h) => hex_decode(h).context("invalid --nonce hex")?,
                None => random_nonce_32(),
            };
            let mut client = connect(&cli).await?;
            let resp = client
                .quote(QuoteRequest {
                    nonce: nonce_bytes.clone(),
                })
                .await?
                .into_inner();
            println!(
                "available={} slot={} version={} — {}",
                resp.available, resp.active_slot, resp.version, resp.message
            );
            println!("nonce={}", hex_encode(&resp.nonce));
            if !resp.quoted.is_empty() {
                println!(
                    "quoted_b64={} ({} bytes)",
                    base64::Engine::encode(
                        &base64::engine::general_purpose::STANDARD,
                        &resp.quoted
                    ),
                    resp.quoted.len()
                );
                println!(
                    "signature_b64={} ({} bytes)",
                    base64::Engine::encode(
                        &base64::engine::general_purpose::STANDARD,
                        &resp.signature
                    ),
                    resp.signature.len()
                );
                println!(
                    "ak_public_b64={} ({} bytes)",
                    base64::Engine::encode(
                        &base64::engine::general_purpose::STANDARD,
                        &resp.ak_public
                    ),
                    resp.ak_public.len()
                );
            }
            if !resp.ek_cert_der.is_empty() || !resp.ek_chain_status.is_empty() {
                println!(
                    "ek_nv=0x{:08x} chain={} fingerprint={}",
                    resp.ek_nv_index,
                    if resp.ek_chain_status.is_empty() {
                        "—"
                    } else {
                        &resp.ek_chain_status
                    },
                    if resp.ek_fingerprint.is_empty() {
                        "—"
                    } else {
                        &resp.ek_fingerprint
                    }
                );
                if !resp.ek_subject.is_empty() {
                    println!("ek_subject={}", resp.ek_subject);
                }
                if !resp.ek_issuer.is_empty() {
                    println!("ek_issuer={}", resp.ek_issuer);
                }
                if !resp.ek_chain_message.is_empty() {
                    println!("ek_chain_message={}", resp.ek_chain_message);
                }
                if !resp.ek_cert_der.is_empty() {
                    println!(
                        "ek_cert_b64={} ({} bytes)",
                        base64::Engine::encode(
                            &base64::engine::general_purpose::STANDARD,
                            &resp.ek_cert_der
                        ),
                        resp.ek_cert_der.len()
                    );
                }
            }
            if !resp.pcrs.is_empty() {
                println!("{:<6} {:<8} {}", "PCR", "ALGO", "DIGEST");
                for p in &resp.pcrs {
                    println!("{:<6} {:<8} {}", p.index, p.algo, p.digest_hex);
                }
            }
            if verify {
                if !resp.available {
                    anyhow::bail!("cannot --verify: Quote unavailable ({})", resp.message);
                }
                let pcrs: Vec<pertisk_tpm::PcrDigest> = resp
                    .pcrs
                    .iter()
                    .map(|p| pertisk_tpm::PcrDigest {
                        index: p.index,
                        digest_hex: p.digest_hex.clone(),
                    })
                    .collect();
                pertisk_tpm::verify_quote(
                    &resp.quoted,
                    &resp.signature,
                    &resp.ak_public,
                    &resp.nonce,
                    &pcrs,
                )
                .map_err(|e| anyhow::anyhow!("quote verify failed: {e}"))?;
                println!("verify=ok");

                // Optional manufacturer EK chain check (local re-verify of DER).
                let ca_resolved = pertisk_tpm::resolve_ca_dir(ek_cas.as_deref());
                if let Some(dir) = ca_resolved {
                    if resp.ek_cert_der.is_empty() {
                        anyhow::bail!(
                            "EK chain required (--ek-cas / PERTISK_TPM_EK_CAS) but Quote has no EK cert"
                        );
                    }
                    let ca_subject = pertisk_tpm::verify_ek_chain(&resp.ek_cert_der, &dir)
                        .map_err(|e| anyhow::anyhow!("EK chain verify failed: {e}"))?;
                    println!("ek_chain=ok ca={ca_subject}");
                } else if ek_cas.is_some() {
                    anyhow::bail!("--ek-cas path is not a directory");
                }
            }
        }
        Commands::Etcd { ref command } => match command {
            EtcdCommands::Snapshot { output } => {
                let mut client = connect(&cli).await?;
                let mut req = Request::new(EtcdSnapshotRequest {
                    output_path: output
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default(),
                });
                req.set_timeout(Duration::from_secs(25));
                let resp = client.etcd_snapshot(req).await?.into_inner();
                println!(
                    "available={} path={} size={} revision={} — {}",
                    resp.available, resp.path, resp.size_bytes, resp.revision, resp.message
                );
                if !resp.available {
                    anyhow::bail!("{}", resp.message);
                }
            }
            EtcdCommands::Restore {
                file,
                force,
                member_name,
                initial_cluster,
                peer_url,
                advertise_address,
            } => {
                if !force {
                    anyhow::bail!("etcd restore requires --force (destroys /var/lib/etcd)");
                }
                let mut client = connect(&cli).await?;
                let resp = client
                    .etcd_restore(EtcdRestoreRequest {
                        snapshot_path: file.display().to_string(),
                        force: *force,
                        member_name: member_name.clone().unwrap_or_default(),
                        initial_cluster: initial_cluster.clone().unwrap_or_default(),
                        peer_url: peer_url.clone().unwrap_or_default(),
                        advertise_address: advertise_address.clone().unwrap_or_default(),
                        force_new_cluster: false,
                    })
                    .await?
                    .into_inner();
                println!("ok={} — {}", resp.ok, resp.message);
                if !resp.ok {
                    anyhow::bail!("{}", resp.message);
                }
            }
            EtcdCommands::Recover {
                force_new_cluster,
                force,
                member_name,
                advertise_address,
            } => {
                if !force_new_cluster {
                    anyhow::bail!("etcd recover requires --force-new-cluster");
                }
                if !force {
                    anyhow::bail!("etcd recover requires --force");
                }
                let mut client = connect(&cli).await?;
                let mut req = Request::new(EtcdRestoreRequest {
                    snapshot_path: String::new(),
                    force: *force,
                    member_name: member_name.clone().unwrap_or_default(),
                    initial_cluster: String::new(),
                    peer_url: String::new(),
                    advertise_address: advertise_address.clone().unwrap_or_default(),
                    force_new_cluster: true,
                });
                req.set_timeout(Duration::from_secs(240));
                let resp = client.etcd_restore(req).await?.into_inner();
                println!("ok={} — {}", resp.ok, resp.message);
                if !resp.ok {
                    anyhow::bail!("{}", resp.message);
                }
            }
        },
        Commands::Services => {
            let mut client = connect(&cli).await?;
            let resp = client
                .service_list(ServiceListRequest {})
                .await?
                .into_inner();
            for svc in resp.services {
                if svc.pid > 0 {
                    println!("{:<12} {:<8} pid={}", svc.name, svc.state, svc.pid);
                } else {
                    println!("{:<12} {}", svc.name, svc.state);
                }
            }
        }
        Commands::Validate { ref file } => {
            let yaml = std::fs::read_to_string(file)
                .with_context(|| format!("read {}", file.display()))?;
            let mut client = connect(&cli).await?;
            let resp = client
                .validate_configuration(ApplyConfigurationRequest { yaml })
                .await?
                .into_inner();
            if resp.ok {
                println!("ok: {}", resp.message);
            } else {
                anyhow::bail!("invalid: {}", resp.message);
            }
        }
        Commands::Apply { ref file } => {
            let yaml = std::fs::read_to_string(file)
                .with_context(|| format!("read {}", file.display()))?;
            let mut client = connect(&cli).await?;
            let resp = client
                .apply_configuration(ApplyConfigurationRequest { yaml })
                .await?
                .into_inner();
            if resp.ok {
                println!("applied → {} ({})", resp.path, resp.message);
            } else {
                anyhow::bail!("apply failed: {}", resp.message);
            }
        }
        Commands::Gen {
            command:
                GenCommands::Config {
                    ref cluster_name,
                    ref endpoint,
                    ref output,
                    ref kubernetes_version,
                    ref pod_subnet,
                    ref service_subnet,
                    controlplanes,
                    dual_stack,
                    ref pod_cidr_ipv6,
                    ref service_cidr_ipv6,
                    ref vip6,
                    max_pods,
                    ref mgmt_url,
                    ref container_runtime,
                },
        }
        | Commands::GenConfig {
            ref cluster_name,
            ref endpoint,
            ref output,
            ref kubernetes_version,
            ref pod_subnet,
            ref service_subnet,
            controlplanes,
            dual_stack,
            ref pod_cidr_ipv6,
            ref service_cidr_ipv6,
            ref vip6,
            max_pods,
            ref mgmt_url,
            ref container_runtime,
        } => {
            let container_runtime = pertisk_config::ContainerRuntime::parse(container_runtime)
                .map_err(anyhow::Error::msg)?;
            let net = GenNetworkOpts {
                dual_stack,
                pod_cidr_ipv6: pod_cidr_ipv6
                    .clone()
                    .or_else(|| dual_stack.then(|| Cluster::DEFAULT_POD_CIDR_IPV6.into())),
                service_cidr_ipv6: service_cidr_ipv6
                    .clone()
                    .or_else(|| dual_stack.then(|| Cluster::DEFAULT_SERVICE_CIDR_IPV6.into())),
                vip6: vip6.clone(),
                max_pods,
                mgmt_url: mgmt_url
                    .clone()
                    .or_else(|| std::env::var("MGMT_PUBLIC_URL").ok())
                    .filter(|s| !s.trim().is_empty()),
                container_runtime,
            };
            if controlplanes <= 1 {
                let gen = gen_config_with_network(
                    cluster_name,
                    endpoint,
                    kubernetes_version,
                    pod_subnet,
                    service_subnet,
                    &net,
                )?;
                write_gen_config(output, &gen)?;
                println!(
                    "wrote {}/controlplane.yaml + worker.yaml (token {}){}",
                    output.display(),
                    gen.token,
                    if dual_stack { " [dual-stack]" } else { "" }
                );
            } else {
                let gen = gen_config_ha_with_network(
                    cluster_name,
                    endpoint,
                    controlplanes,
                    kubernetes_version,
                    pod_subnet,
                    service_subnet,
                    &net,
                )?;
                write_gen_config_ha(output, &gen)?;
                println!(
                    "wrote {} control-plane YAMLs + worker.yaml (token {}) endpoint {}{}",
                    gen.controlplane_yamls.len(),
                    gen.token,
                    gen.endpoint,
                    if dual_stack { " [dual-stack]" } else { "" }
                );
            }
        }
        Commands::Bootstrap {
            ref advertise_address,
        } => {
            let mut client = connect(&cli).await?;
            let mut req = Request::new(BootstrapRequest {
                advertise_address: advertise_address.clone().unwrap_or_default(),
            });
            // Finalize waits up to PERTISK_BOOTSTRAP_FINALIZE_SECS (default 900)
            // plus registry.k8s.io pulls after a soft-reset.
            req.set_timeout(long_rpc_timeout());
            let resp = client.bootstrap(req).await?.into_inner();
            if resp.ok {
                println!(
                    "bootstrap ok already={} — {}",
                    resp.already_bootstrapped, resp.message
                );
            } else {
                anyhow::bail!("{}", resp.message);
            }
        }
        Commands::JoinControlplane {
            ref advertise_address,
            ref etcd_endpoints,
        } => {
            let mut client = connect(&cli).await?;
            let mut req = Request::new(JoinControlPlaneRequest {
                advertise_address: advertise_address.clone().unwrap_or_default(),
                etcd_endpoints: etcd_endpoints.clone(),
            });
            // Local etcd wait + finalize /readyz (default 600s) + image pulls.
            req.set_timeout(long_rpc_timeout());
            let resp = client.join_control_plane(req).await?.into_inner();
            if resp.ok {
                println!(
                    "join-controlplane ok already={} — {}",
                    resp.already_joined, resp.message
                );
            } else {
                anyhow::bail!("{}", resp.message);
            }
        }
        Commands::Kubeconfig { ref file } => {
            let mut client = connect(&cli).await?;
            let resp = client.kubeconfig(KubeconfigRequest {}).await?.into_inner();
            let kc = sanitize_kubeconfig(&resp.kubeconfig);
            std::fs::write(file, &kc).with_context(|| format!("write {}", file.display()))?;
            println!("wrote {}", file.display());
        }
        Commands::JoinConfig { ref file } => {
            let mut client = connect(&cli).await?;
            let resp = client.kubeconfig(KubeconfigRequest {}).await?.into_inner();
            let kc = sanitize_kubeconfig(&resp.kubeconfig);
            let ca = extract_ca_from_kubeconfig(&kc)
                .context("CA missing from kubeconfig; is the CP bootstrapped?")?;
            let yaml = std::fs::read_to_string(file)
                .with_context(|| format!("read {}", file.display()))?;
            let patched = patch_worker_ca(&yaml, &ca)?;
            std::fs::write(file, patched).with_context(|| format!("write {}", file.display()))?;
            println!("patched CA into {}", file.display());
        }
        Commands::GetJoinConfig {
            controlplane,
            controlplane_index,
            ref cluster_name,
            ref worker_out,
            ref output,
        } => {
            let mut client = connect(&cli).await?;
            let resp = client
                .get_join_config(GetJoinConfigRequest {
                    controlplane,
                    controlplane_index,
                    cluster_name: cluster_name.clone(),
                })
                .await?
                .into_inner();
            if !resp.ok {
                anyhow::bail!("{}", resp.message);
            }
            if let Some(path) = worker_out {
                std::fs::write(path, &resp.worker_yaml)
                    .with_context(|| format!("write {}", path.display()))?;
                println!("wrote worker {}", path.display());
            }
            if controlplane {
                let path = output
                    .clone()
                    .unwrap_or_else(|| PathBuf::from("controlplane-join.yaml"));
                std::fs::write(&path, &resp.controlplane_yaml)
                    .with_context(|| format!("write {}", path.display()))?;
                println!("wrote controlplane {}", path.display());
            }
            if !resp.etcd_endpoints.is_empty() {
                println!("etcd_endpoints={}", resp.etcd_endpoints.join(","));
            }
        }
        Commands::Reset { force, no_reboot } => {
            if !force {
                anyhow::bail!(
                    "reset requires --force (clears STATE identity + EPHEMERAL runtime; GPT kept)"
                );
            }
            let mut client = connect(&cli).await?;
            let resp = client
                .reset(ResetRequest {
                    force,
                    reboot: !no_reboot,
                })
                .await?
                .into_inner();
            println!(
                "ok={} reboot_scheduled={} — {}",
                resp.ok, resp.reboot_scheduled, resp.message
            );
            if !resp.ok {
                anyhow::bail!("{}", resp.message);
            }
        }
        Commands::Reboot => {
            let mut client = connect(&cli).await?;
            let resp = client
                .reboot(RebootRequest { graceful: true })
                .await?
                .into_inner();
            println!("reboot: {} — {}", resp.accepted, resp.message);
        }
        Commands::Shutdown => {
            let mut client = connect(&cli).await?;
            let resp = client
                .shutdown(ShutdownRequest { graceful: true })
                .await?
                .into_inner();
            println!("shutdown: {} — {}", resp.accepted, resp.message);
        }
        Commands::GrowDisk => {
            let mut client = connect(&cli).await?;
            let resp = client.grow_disk(GrowDiskRequest {}).await?.into_inner();
            println!(
                "grow-disk: ok={} partition_grew={} filesystem_grew={} — {}",
                resp.ok, resp.partition_grew, resp.filesystem_grew, resp.message
            );
            if !resp.ok {
                anyhow::bail!("{}", resp.message);
            }
        }
        Commands::Upgrade { ref bundle, reboot } => {
            let mut client = connect(&cli).await?;
            let resp = client
                .upgrade(UpgradeRequest {
                    bundle_path: bundle.clone(),
                    reboot,
                })
                .await?
                .into_inner();
            if resp.ok {
                println!(
                    "upgrade ok slot={} version={} — {}",
                    resp.target_slot, resp.version, resp.message
                );
            } else {
                anyhow::bail!("{}", resp.message);
            }
        }
        Commands::UpgradeStatus => {
            let mut client = connect(&cli).await?;
            let resp = client
                .upgrade_status(UpgradeStatusRequest {})
                .await?
                .into_inner();
            println!(
                "active={} next={} previous_good={} boot_ok={} attempts={} version={} pending={}",
                resp.active_slot,
                resp.next_slot,
                resp.previous_good,
                resp.boot_ok,
                resp.boot_attempts,
                resp.active_version,
                resp.pending_version
            );
        }
        Commands::MarkBootGood => {
            let mut client = connect(&cli).await?;
            let resp = client
                .mark_boot_good(MarkBootGoodRequest {})
                .await?
                .into_inner();
            println!(
                "mark-boot-good: ok={} slot={} — {}",
                resp.ok, resp.active_slot, resp.message
            );
        }
        Commands::Logs {
            ref service,
            tail,
            follow,
        } => {
            let mut client = connect(&cli).await?;
            let mut stream = client
                .logs(LogsRequest {
                    service: service.clone(),
                    tail_lines: tail,
                    follow,
                })
                .await?
                .into_inner();
            let mut header = false;
            while let Some(resp) = stream.message().await? {
                if !header {
                    eprintln!("# {} from {}", resp.service, resp.source);
                    header = true;
                }
                for line in resp.lines {
                    println!("{line}");
                }
            }
        }
    }
    Ok(())
}

fn extract_ca_from_kubeconfig(kc: &str) -> Option<String> {
    use base64::{engine::general_purpose::STANDARD as B64, Engine};
    for line in kc.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("certificate-authority-data:") {
            let b64 = rest.trim();
            if let Ok(bytes) = B64.decode(b64) {
                return String::from_utf8(bytes).ok();
            }
        }
    }
    None
}

/// Bootstrap / join-controlplane wait for local etcd + apiserver /readyz.
/// Soft-reset wipes containerd, so registry.k8s.io pulls can exceed 12 minutes.
/// Override with `PERTISKCTL_LONG_RPC_SECS` (minimum 120).
fn long_rpc_timeout() -> Duration {
    let secs = std::env::var("PERTISKCTL_LONG_RPC_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(1800);
    Duration::from_secs(secs.max(120))
}

fn configure_endpoint(endpoint: Endpoint) -> Endpoint {
    // Do not enable HTTP/2 PING keep-alives. Bootstrap/join are long unary RPCs
    // and pertiskd blocks the connection while pulling images; a 10s PING timeout
    // shows up as `http2 error: keep-alive timed out`. TCP keepalive is enough.
    endpoint
        .connect_timeout(Duration::from_secs(15))
        .tcp_keepalive(Some(Duration::from_secs(60)))
}

async fn connect(cli: &Cli) -> Result<MachineServiceClient<Channel>> {
    match (&cli.ca, &cli.cert, &cli.key) {
        (Some(ca), Some(cert), Some(key)) => {
            let ca_pem = std::fs::read(ca).with_context(|| format!("read {}", ca.display()))?;
            let cert_pem =
                std::fs::read(cert).with_context(|| format!("read {}", cert.display()))?;
            let key_pem = std::fs::read(key).with_context(|| format!("read {}", key.display()))?;
            let tls = ClientTlsConfig::new()
                .domain_name(cli.tls_server_name.clone())
                .ca_certificate(Certificate::from_pem(ca_pem))
                .identity(Identity::from_pem(cert_pem, key_pem));
            let endpoint = format!("https://{}", cli.endpoints);
            let channel = configure_endpoint(Channel::from_shared(endpoint.clone())?)
                .tls_config(tls)?
                .connect()
                .await
                .with_context(|| format!("connect {endpoint}"))?;
            Ok(MachineServiceClient::new(channel))
        }
        (None, None, None) => {
            let endpoint =
                if cli.endpoints.starts_with("http://") || cli.endpoints.starts_with("https://") {
                    cli.endpoints.clone()
                } else {
                    format!("http://{}", cli.endpoints)
                };
            let channel = configure_endpoint(Channel::from_shared(endpoint.clone())?)
                .connect()
                .await
                .with_context(|| format!("connect {endpoint}"))?;
            Ok(MachineServiceClient::new(channel))
        }
        _ => anyhow::bail!("mTLS requires --ca, --cert, and --key together"),
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n}{}", UNITS[i])
    } else {
        format!("{v:.1}{}", UNITS[i])
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hex_decode(s: &str) -> Result<Vec<u8>> {
    let s = s.trim();
    if s.len() % 2 != 0 {
        anyhow::bail!("odd hex length");
    }
    (0..s.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&s[i..i + 2], 16).map_err(|e| anyhow::anyhow!("hex digit: {e}"))
        })
        .collect()
}

fn random_nonce_32() -> Vec<u8> {
    use std::fs::File;
    use std::io::Read;
    let mut buf = vec![0u8; 32];
    if File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .is_err()
    {
        // Best-effort fallback for hosts without /dev/urandom (should not happen on Linux nodes).
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(31).wrapping_add(0xA5);
        }
    }
    buf
}
