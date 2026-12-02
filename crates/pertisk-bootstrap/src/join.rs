//! Additional control-plane join + join-config export for HA.

use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use etcd_client::{
    Certificate as EtcdCert, Client, ConnectOptions, Identity as EtcdIdentity, MemberAddOptions,
};
use pertisk_config::{
    Cluster, ClusterNetwork, CniMode, Dashboard, Interface, Machine, MachineConfig, MachineType,
    Network, CONFIG_VERSION,
};
use tracing::info;

use crate::kube_vip;
use crate::kubeconfig;
use crate::paths::BootstrapPaths;
use crate::pki;
use crate::static_pods;
use crate::{
    chrono_like_now, copy_dir, detect_advertise_ip, endpoint_host, finalize_bootstrap_when_ready,
    kubernetes_service_ip, publish_kubelet_credentials, DEFAULT_ETCD_IMAGE, DEFAULT_K8S_VERSION,
};

pub struct JoinControlPlaneResult {
    pub already_joined: bool,
    pub message: String,
}

pub struct JoinConfigResult {
    pub worker_yaml: String,
    pub controlplane_yaml: String,
    pub etcd_endpoints: Vec<String>,
    pub ca_pem: String,
}

/// Join this node as an additional stacked control plane.
///
/// Requires applied machine config with `ca`/`caKey`/`saKey` (from GetJoinConfig).
/// `etcd_endpoints` are existing member client URLs (e.g. `https://cp1:2379`).
pub async fn join_control_plane(
    state_root: &Path,
    cfg: &MachineConfig,
    advertise_address: Option<&str>,
    etcd_endpoints: &[String],
) -> Result<JoinControlPlaneResult> {
    if cfg.machine.machine_type != MachineType::Controlplane {
        bail!("join-controlplane requires machine.type: controlplane");
    }
    let cluster = cfg
        .cluster
        .as_ref()
        .context("cluster block required for join-controlplane")?;
    let ca = cluster
        .ca
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .context("cluster.ca required for control-plane join")?;
    let ca_key = cluster
        .ca_key
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .context("cluster.caKey required for control-plane join")?;
    let sa_key = cluster
        .sa_key
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .context("cluster.saKey required for control-plane join")?;
    if etcd_endpoints.is_empty() {
        bail!("etcd_endpoints required (existing member https://<ip>:2379)");
    }

    let paths = BootstrapPaths::default_state(state_root);
    let hostname = cfg
        .machine
        .network
        .hostname
        .clone()
        .unwrap_or_else(|| "pertisk-cp".into());
    if paths.is_bootstrapped() {
        let _ = crate::restore_control_plane(state_root);
        let endpoint_host = endpoint_host(&cluster.endpoint);
        let advertise = advertise_address
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
            .or_else(detect_advertise_ip)
            .unwrap_or_default();
        if !endpoint_host.is_empty() && !advertise.is_empty() && advertise == endpoint_host {
            bail!(
                "already-joined node advertise {advertise} equals cluster.endpoint VIP — \
DHCP assigned the kube-vip to this guest. Delete the cluster and recreate with a VIP \
outside the DHCP pool"
            );
        }
        let peer_url = format!("https://{advertise}:2380");
        if !advertise.is_empty() && !local_etcd_listening() {
            // CP1 --force-new-cluster may have dropped this peer after a failed join.
            wipe_etcd_datadir();
            let ca_pem = fs::read_to_string(paths.etcd_pki().join("ca.crt")).unwrap_or_default();
            let cert_pem =
                fs::read_to_string(paths.etcd_pki().join("server.crt")).unwrap_or_default();
            let key_pem =
                fs::read_to_string(paths.etcd_pki().join("server.key")).unwrap_or_default();
            if !ca_pem.is_empty() && !cert_pem.is_empty() && !key_pem.is_empty() {
                match etcd_member_add(
                    etcd_endpoints,
                    &hostname,
                    &peer_url,
                    &ca_pem,
                    &cert_pem,
                    &key_pem,
                )
                .await
                {
                    Ok(initial) => info!(%initial, "re-added etcd learner after failed join"),
                    Err(err) => tracing::warn!(error = %err, "etcd re-add after failed join"),
                }
                let _ = crate::restore_control_plane(state_root);
                if !wait_local_etcd_async(Duration::from_secs(600)).await {
                    tracing::warn!("local etcd :2379 not up after re-add");
                }
                if let Err(err) = etcd_promote_learner_retry(
                    etcd_endpoints,
                    &peer_url,
                    &ca_pem,
                    &cert_pem,
                    &key_pem,
                    Duration::from_secs(360),
                )
                .await
                {
                    tracing::warn!(error = %err, "etcd learner promote after re-add");
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
        let admin_path = paths.admin_kubeconfig();
        let defer_addons = matches!(cluster.cni, pertisk_config::CniMode::None);
        info!(hostname = %hostname, "already joined; waiting for local apiserver /readyz then finalize");
        if let Err(err) =
            finalize_join_async(admin_path, hostname.clone(), defer_addons, true).await
        {
            tracing::warn!(error = %err, hostname = %hostname, "already-joined finalize still pending");
            return Ok(JoinControlPlaneResult {
                already_joined: true,
                message: format!("already bootstrapped / joined (finalize pending: {err:#})"),
            });
        }
        return Ok(JoinControlPlaneResult {
            already_joined: true,
            message: "already bootstrapped / joined".into(),
        });
    }

    paths.ensure_dirs()?;
    let advertise = advertise_address
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
        .or_else(detect_advertise_ip)
        .context("could not determine advertise address")?;
    let endpoint_host = endpoint_host(&cluster.endpoint);
    // DHCP sometimes hands a CP the kube-vip address. That breaks ARP + node registration.
    if !endpoint_host.is_empty() && advertise == endpoint_host {
        bail!(
            "advertise address {advertise} equals cluster.endpoint host (VIP) — \
this guest was given the kube-vip IP by DHCP. Pick a VIP outside the DHCP pool, \
delete the cluster, and recreate (do not reuse this node)"
        );
    }
    let k8s_ver = cluster
        .kubernetes_version
        .as_deref()
        .unwrap_or(DEFAULT_K8S_VERSION);
    let service_subnet = cluster.ipv4_service_subnet();
    let service_cidr = cluster.service_cluster_ip_range();
    let cluster_cidr = cluster.cluster_cidr();
    let sans = cluster.pki_extra_sans();
    let kubernetes_svc_ip = kubernetes_service_ip(&service_subnet);

    info!(%advertise, %hostname, "joining control-plane (shared CA)");
    // Resolve NIC before MemberAdd so a netlink failure cannot leave a
    // stuck etcd learner on CP1.
    let vip_iface = kube_vip::detect_vip_interface(&advertise);
    let pki = pki::generate_pki_from_existing(
        ca,
        ca_key,
        Some(sa_key),
        &advertise,
        &hostname,
        &endpoint_host,
        &kubernetes_svc_ip,
        &sans,
    )?;
    pki::write_pki(&paths.pki(), &paths.etcd_pki(), &pki)?;

    // MemberAdd as learner so CP1 keeps quorum until this etcd process is up.
    // A voting add + delayed joiner made *-cp-1 --force-new-cluster and drop us.
    let peer_url = format!("https://{advertise}:2380");
    let initial_cluster = etcd_member_add(
        etcd_endpoints,
        &hostname,
        &peer_url,
        &pki.ca_crt,
        &pki.etcd_crt,
        &pki.etcd_key,
    )
    .await?;

    let kc_name = cluster
        .name
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("pertisk");
    let admin = kubeconfig::render_kubeconfig(
        &cluster.endpoint,
        &pki.ca_crt,
        &pki.admin_crt,
        &pki.admin_key,
        "kubernetes-admin",
        kc_name,
    );
    let local_admin = kubeconfig::render_kubeconfig(
        "https://127.0.0.1:6443",
        &pki.ca_crt,
        &pki.admin_crt,
        &pki.admin_key,
        "kubernetes-admin",
        kc_name,
    );
    let cm_conf = kubeconfig::render_kubeconfig(
        "https://127.0.0.1:6443",
        &pki.ca_crt,
        &pki.cm_crt,
        &pki.cm_key,
        "system:kube-controller-manager",
        kc_name,
    );
    let sched_conf = kubeconfig::render_kubeconfig(
        "https://127.0.0.1:6443",
        &pki.ca_crt,
        &pki.sched_crt,
        &pki.sched_key,
        "system:kube-scheduler",
        kc_name,
    );
    let kubelet_conf = kubeconfig::render_kubeconfig(
        "https://127.0.0.1:6443",
        &pki.ca_crt,
        &pki.kubelet_crt,
        &pki.kubelet_key,
        &format!("system:node:{hostname}"),
        kc_name,
    );

    fs::write(paths.admin_kubeconfig(), &admin)?;
    fs::write(paths.admin_local_kubeconfig(), &local_admin)?;
    fs::write(
        paths.kubeconfig_dir().join("controller-manager.conf"),
        &cm_conf,
    )?;
    fs::write(paths.kubeconfig_dir().join("scheduler.conf"), &sched_conf)?;
    fs::write(paths.kubeconfig_dir().join("kubelet.conf"), &kubelet_conf)?;

    let live = Path::new("/etc/kubernetes");
    fs::create_dir_all(live)?;
    fs::write(live.join("admin.conf"), &local_admin)?;
    fs::write(live.join("controller-manager.conf"), &cm_conf)?;
    fs::write(live.join("scheduler.conf"), &sched_conf)?;
    fs::write(live.join("kubelet.conf"), &kubelet_conf)?;
    publish_kubelet_credentials(&kubelet_conf, &pki.ca_crt)?;

    let pki_live = live.join("pki");
    static_pods::write_static_pods(
        &paths.manifests(),
        &static_pods::StaticPodParams {
            advertise_ip: &advertise,
            hostname: &hostname,
            kubernetes_version: k8s_ver,
            etcd_image: DEFAULT_ETCD_IMAGE,
            service_cidr: &service_cidr,
            pod_subnet: &cluster_cidr,
            pki_host_path: "/etc/kubernetes/pki",
            etcd_initial_cluster: &initial_cluster,
            etcd_initial_cluster_state: "existing",
        },
    )?;
    let vip = kube_vip::vip_from_endpoint_host(&endpoint_host);
    let _ = kube_vip::maybe_write_kube_vip(
        &paths.manifests(),
        vip,
        cluster.vip6.as_deref(),
        &advertise,
        &vip_iface,
        &hostname,
    )?;
    paths.link_live()?;
    if !pki_live.exists() {
        copy_dir(&paths.pki(), &pki_live)?;
    }

    wipe_etcd_datadir();
    paths.write_advertise(&advertise)?;
    // Marker after join material is on disk so reboot restore works; finalize may
    // still fail (slow CP3). Retries hit already_joined and re-run finalize/label.
    fs::write(
        paths.marker(),
        format!("joined control-plane at {}\n", chrono_like_now()),
    )?;

    // Cert kubeconfig is on disk; wait briefly for pertiskd to restart kubelet
    // (via /run/pertisk/kubelet-reload) so the Node object appears before finalize.
    info!("waiting for kubelet credential reload before etcd promote");
    tokio::time::sleep(Duration::from_secs(8)).await;
    if !wait_local_etcd_async(Duration::from_secs(480)).await {
        bail!(
            "local etcd :2379 not up within 480s after join \
(static pod / registry.k8s.io pull). Not returning success: etcd allows only one learner"
        );
    }
    etcd_promote_learner_retry(
        etcd_endpoints,
        &peer_url,
        &pki.ca_crt,
        &pki.etcd_crt,
        &pki.etcd_key,
        Duration::from_secs(300),
    )
    .await
    .context(
        "etcd learner not promoted — another control-plane cannot join until this member votes",
    )?;

    // Label this CP node once local apiserver is up (skip token/RBAC/addons).
    // Must succeed: unlabeled joined CPs show ROLES=<none> in `kubectl get nodes`.
    let admin_path = paths.admin_kubeconfig();
    let node_name = hostname.clone();
    let defer_addons = matches!(cluster.cni, pertisk_config::CniMode::None);
    if let Err(err) = finalize_join_async(admin_path, node_name, defer_addons, false).await {
        // Marker + etcd learner already promoted. Lab-up waits for :6443/readyz
        // and labels the node; do not fail the RPC after image pulls.
        tracing::warn!(error = %err, hostname = %hostname, "post-join finalize still pending");
        return Ok(JoinControlPlaneResult {
            already_joined: false,
            message: format!(
                "control-plane joined advertise={advertise} etcd_initial_cluster={initial_cluster} (finalize pending: {err:#})"
            ),
        });
    }

    Ok(JoinControlPlaneResult {
        already_joined: false,
        message: format!(
            "control-plane joined advertise={advertise} etcd_initial_cluster={initial_cluster}"
        ),
    })
}

async fn etcd_member_add(
    endpoints: &[String],
    name: &str,
    peer_url: &str,
    ca_pem: &str,
    cert_pem: &str,
    key_pem: &str,
) -> Result<String> {
    let ca = EtcdCert::from_pem(ca_pem.as_bytes());
    let identity = EtcdIdentity::from_pem(cert_pem.as_bytes(), key_pem.as_bytes());
    let opts = ConnectOptions::new().with_tls(
        etcd_client::TlsOptions::new()
            .ca_certificate(ca)
            .identity(identity),
    );

    // Retry: first CP etcd may still be starting when lab races ahead.
    // etcd allows only one learner; a previous joiner may still be catching up.
    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 1..=90 {
        match Client::connect(endpoints, Some(opts.clone())).await {
            Ok(mut client) => {
                if let Ok(list) = client.member_list().await {
                    if list
                        .members()
                        .iter()
                        .any(|m| m.peer_urls().iter().any(|u| u == peer_url))
                    {
                        let initial = initial_cluster_from_members(list.members(), name, peer_url);
                        info!(%initial, attempt, "etcd member already present");
                        return Ok(initial);
                    }
                    if list.members().iter().any(|m| m.is_learner()) {
                        let _ = promote_ready_learners(&mut client).await;
                    }
                }
                match client
                    .member_add(
                        [peer_url.to_string()],
                        Some(MemberAddOptions::new().with_is_learner()),
                    )
                    .await
                {
                    Ok(_) => {
                        let list = client.member_list().await.context("etcd member_list")?;
                        let initial = initial_cluster_from_members(list.members(), name, peer_url);
                        info!(%initial, attempt, "etcd MemberAdd ok (learner)");
                        return Ok(initial);
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        let lower = msg.to_ascii_lowercase();
                        if lower.contains("peerurl") || lower.contains("already") {
                            if let Ok(list) = client.member_list().await {
                                return Ok(initial_cluster_from_members(
                                    list.members(),
                                    name,
                                    peer_url,
                                ));
                            }
                        }
                        if lower.contains("learner") {
                            let _ = promote_ready_learners(&mut client).await;
                            last_err = Some(anyhow::anyhow!("member_add: {err}"));
                            tokio::time::sleep(Duration::from_secs(5)).await;
                            continue;
                        }
                        last_err = Some(anyhow::anyhow!("member_add: {err}"));
                    }
                }
            }
            Err(err) => {
                last_err = Some(anyhow::anyhow!("connect: {err}"));
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("etcd MemberAdd failed")))
}

fn initial_cluster_from_members(
    members: &[etcd_client::Member],
    name: &str,
    peer_url: &str,
) -> String {
    let mut parts = Vec::new();
    for m in members {
        let peer = m
            .peer_urls()
            .first()
            .cloned()
            .unwrap_or_else(|| peer_url.to_string());
        let n = m.name();
        if n.is_empty() {
            if m.peer_urls().iter().any(|u| u == peer_url) {
                parts.push(format!("{name}={peer_url}"));
            } else {
                parts.push(format!("{}={peer}", m.id()));
            }
        } else {
            parts.push(format!("{n}={peer}"));
        }
    }
    if !parts.iter().any(|p| p.starts_with(&format!("{name}="))) {
        parts.push(format!("{name}={peer_url}"));
    }
    parts.sort();
    parts.dedup();
    parts.join(",")
}

fn wipe_etcd_datadir() {
    let p = Path::new("/var/lib/etcd");
    if p.exists() {
        let _ = fs::remove_dir_all(p);
    }
    let _ = fs::create_dir_all(p);
}

fn local_etcd_listening() -> bool {
    std::net::TcpStream::connect_timeout(
        &"127.0.0.1:2379".parse().expect("addr"),
        Duration::from_secs(1),
    )
    .is_ok()
}

fn wait_local_etcd(timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if local_etcd_listening() {
            info!("local etcd :2379 is up");
            return true;
        }
        thread::sleep(Duration::from_secs(2));
    }
    tracing::warn!(
        "local etcd :2379 not listening within {}s",
        timeout.as_secs()
    );
    false
}

async fn wait_local_etcd_async(timeout: Duration) -> bool {
    tokio::task::spawn_blocking(move || wait_local_etcd(timeout))
        .await
        .unwrap_or(false)
}

async fn finalize_join_async(
    admin_path: PathBuf,
    node_name: String,
    defer_addons: bool,
    already: bool,
) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        finalize_bootstrap_when_ready(&admin_path, None, &node_name, defer_addons).with_context(
            || {
                if already {
                    format!("already-joined control-plane missing finalize/label for {node_name}")
                } else {
                    format!("post-join finalize failed for {node_name}")
                }
            },
        )
    })
    .await
    .map_err(|e| anyhow::anyhow!("finalize join task: {e}"))?
}

async fn promote_ready_learners(client: &mut Client) -> Result<usize> {
    let list = client.member_list().await.context("etcd member_list")?;
    let mut n = 0usize;
    for m in list.members() {
        if !m.is_learner() {
            continue;
        }
        match client.member_promote(m.id()).await {
            Ok(_) => {
                info!(id = m.id(), "etcd learner promoted to voting member");
                n += 1;
            }
            Err(err) => {
                tracing::debug!(id = m.id(), error = %err, "learner not in sync yet");
            }
        }
    }
    Ok(n)
}

async fn etcd_promote_learner_retry(
    endpoints: &[String],
    peer_url: &str,
    ca_pem: &str,
    cert_pem: &str,
    key_pem: &str,
    timeout: Duration,
) -> Result<()> {
    let deadline = std::time::Instant::now() + timeout;
    let mut last_err: Option<anyhow::Error> = None;
    while std::time::Instant::now() < deadline {
        match etcd_promote_learner(endpoints, peer_url, ca_pem, cert_pem, key_pem).await {
            Ok(()) => return Ok(()),
            Err(err) => last_err = Some(err),
        }
        tokio::time::sleep(Duration::from_secs(4)).await;
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("etcd learner promote timed out")))
}

async fn etcd_promote_learner(
    endpoints: &[String],
    peer_url: &str,
    ca_pem: &str,
    cert_pem: &str,
    key_pem: &str,
) -> Result<()> {
    let ca = EtcdCert::from_pem(ca_pem.as_bytes());
    let identity = EtcdIdentity::from_pem(cert_pem.as_bytes(), key_pem.as_bytes());
    let opts = ConnectOptions::new().with_tls(
        etcd_client::TlsOptions::new()
            .ca_certificate(ca)
            .identity(identity),
    );
    let mut client = Client::connect(endpoints, Some(opts))
        .await
        .context("connect etcd to promote learner")?;
    let list = client.member_list().await.context("etcd member_list")?;
    for m in list.members() {
        if !m.peer_urls().iter().any(|u| u == peer_url) {
            continue;
        }
        if !m.is_learner() {
            return Ok(());
        }
        client
            .member_promote(m.id())
            .await
            .with_context(|| format!("promote learner {}", m.id()))?;
        info!(id = m.id(), %peer_url, "etcd learner promoted to voting member");
        return Ok(());
    }
    bail!("etcd member {peer_url} not in member list yet")
}

/// Export worker + controlplane-join YAML (with shared secrets) from a bootstrapped CP.
pub fn get_join_config(
    state_root: &Path,
    applied: &MachineConfig,
    cluster_name: &str,
    controlplane_index: u32,
) -> Result<JoinConfigResult> {
    let paths = BootstrapPaths::default_state(state_root);
    if !paths.is_bootstrapped() {
        bail!("node is not bootstrapped; run bootstrap first");
    }
    let cluster = applied
        .cluster
        .as_ref()
        .context("applied config missing cluster")?;
    let ca = fs::read_to_string(paths.pki().join("ca.crt")).context("read ca.crt")?;
    let ca_key = fs::read_to_string(paths.pki().join("ca.key")).context("read ca.key")?;
    let sa_key = fs::read_to_string(paths.pki().join("sa.key")).context("read sa.key")?;
    let token = cluster
        .token
        .clone()
        .context("applied config missing cluster.token")?;
    let endpoint = cluster.endpoint.clone();
    let cert_sans = cluster.cert_sans.clone();
    let network = Some(ClusterNetwork {
        pod_subnets: cluster.effective_pod_subnets(),
        service_subnets: cluster.effective_service_subnets(),
    });
    let network_mode = cluster.network_mode;
    let vip6 = cluster.vip6.clone();
    let k8s_ver = cluster
        .kubernetes_version
        .clone()
        .unwrap_or_else(|| DEFAULT_K8S_VERSION.into());
    let cni = cluster.cni;

    let advertise = paths
        .read_advertise()
        .or_else(detect_advertise_ip)
        .unwrap_or_else(|| "127.0.0.1".into());
    let etcd_endpoints = vec![format!("https://{advertise}:2379")];

    let cp_hostname = if controlplane_index == 0 {
        format!("{cluster_name}-cp-join")
    } else {
        format!("{cluster_name}-cp-{controlplane_index}")
    };

    let cp = MachineConfig {
        version: CONFIG_VERSION.into(),
        machine: Machine {
            machine_type: MachineType::Controlplane,
            network: Network {
                hostname: Some(cp_hostname),
                interfaces: vec![Interface {
                    interface: "eth0".into(),
                    dhcp: true,
                    addresses: vec![],
                    gateway: None,
                }],
                nameservers: vec!["1.1.1.1".into()],
            },
            install: None,
            dashboard: applied
                .machine
                .dashboard
                .clone()
                .or_else(|| Some(Dashboard::builtin())),
            kubelet: applied.machine.kubelet.clone(),
            observability: applied.machine.observability.clone(),
        },
        cluster: Some(Cluster {
            name: Some(cluster_name.into()),
            endpoint: endpoint.clone(),
            token: Some(token.clone()),
            ca: Some(ca.clone()),
            ca_key: Some(ca_key),
            sa_key: Some(sa_key),
            network: network.clone(),
            pod_subnet: None,
            service_subnet: None,
            pod_cidr_ipv6: None,
            service_cidr_ipv6: None,
            network_mode,
            vip6: vip6.clone(),
            kubernetes_version: Some(k8s_ver.clone()),
            pod_cidr: None,
            cni,
            container_runtime: cluster.container_runtime,
            cert_sans: cert_sans.clone(),
        }),
    };

    let worker = MachineConfig {
        version: CONFIG_VERSION.into(),
        machine: Machine {
            machine_type: MachineType::Worker,
            network: Network {
                hostname: Some(format!("{cluster_name}-wk-1")),
                interfaces: vec![Interface {
                    interface: "eth0".into(),
                    dhcp: true,
                    addresses: vec![],
                    gateway: None,
                }],
                nameservers: vec!["1.1.1.1".into()],
            },
            install: None,
            dashboard: applied
                .machine
                .dashboard
                .clone()
                .or_else(|| Some(Dashboard::builtin())),
            kubelet: applied.machine.kubelet.clone(),
            observability: applied.machine.observability.clone(),
        },
        cluster: Some(Cluster {
            name: Some(cluster_name.into()),
            endpoint: endpoint.clone(),
            token: Some(token),
            ca: Some(ca.clone()),
            ca_key: None,
            sa_key: None,
            network,
            pod_subnet: None,
            service_subnet: None,
            pod_cidr_ipv6: None,
            service_cidr_ipv6: None,
            network_mode,
            vip6,
            kubernetes_version: Some(k8s_ver),
            pod_cidr: None,
            cni: CniMode::None,
            container_runtime: cluster.container_runtime,
            cert_sans,
        }),
    };

    Ok(JoinConfigResult {
        worker_yaml: serde_yaml::to_string(&worker)?,
        controlplane_yaml: serde_yaml::to_string(&cp)?,
        etcd_endpoints,
        ca_pem: ca,
    })
}
