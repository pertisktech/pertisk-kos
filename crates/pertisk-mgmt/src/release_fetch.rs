//! Pull a published GitHub Release onto this mgmt host.
//!
//! Operators name a version. The server downloads that release's cloud qcow2
//! and/or signed OS bundle. It does not compile the guest.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cloud_images;
use crate::db;
use crate::error::AppError;
use crate::os_upgrade;
use crate::routes::os_packages::upsert_package;
use crate::state::AppState;

const DEFAULT_REPO: &str = "pertisktech/pertisk-kos";

#[derive(Clone, Debug, Serialize)]
pub struct FetchStatus {
    pub status: String,
    pub version: String,
    pub message: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
}

impl FetchStatus {
    fn idle() -> Self {
        Self {
            status: "idle".into(),
            version: String::new(),
            message: String::new(),
            started_at: None,
            finished_at: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct FetchRequest {
    pub version: String,
    pub arches: Vec<String>,
    pub image: bool,
    pub os_bundle: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct ReleaseInfo {
    pub tag: String,
    pub version: String,
    pub name: String,
    pub published_at: Option<String>,
    pub assets: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct ReleaseAsset {
    pub name: String,
    pub url: String,
    pub size: u64,
}

static FETCH: Mutex<FetchStatus> = Mutex::new(FetchStatus {
    status: String::new(),
    version: String::new(),
    message: String::new(),
    started_at: None,
    finished_at: None,
});

fn lock() -> std::sync::MutexGuard<'static, FetchStatus> {
    FETCH.lock().unwrap_or_else(|p| p.into_inner())
}

pub fn status() -> FetchStatus {
    let mut g = lock();
    if g.status.is_empty() {
        *g = FetchStatus::idle();
    }
    g.clone()
}

pub fn start(state: AppState, req: FetchRequest) -> Result<FetchStatus, AppError> {
    let version = normalize_version(&req.version).map_err(AppError::bad)?;
    if req.arches.is_empty() {
        return Err(AppError::bad("pick at least one arch"));
    }
    if !req.image && !req.os_bundle {
        return Err(AppError::bad("pick a cloud image, an OS bundle, or both"));
    }
    let mut arches = Vec::new();
    for arch in &req.arches {
        let arch = os_upgrade::normalize_arch(arch).map_err(|e| AppError::bad(e.to_string()))?;
        if !arches.iter().any(|a: &String| a == &arch) {
            arches.push(arch);
        }
    }
    let req = FetchRequest {
        version,
        arches,
        image: req.image,
        os_bundle: req.os_bundle,
    };

    let mut g = lock();
    if g.status.is_empty() {
        *g = FetchStatus::idle();
    }
    if g.status == "running" {
        return Err(AppError::Conflict(
            "a release fetch is already running".into(),
        ));
    }
    let now = db::now_rfc3339();
    *g = FetchStatus {
        status: "running".into(),
        version: req.version.clone(),
        message: format!("looking up release {}", req.version),
        started_at: Some(now),
        finished_at: None,
    };
    let snap = g.clone();
    drop(g);

    tokio::spawn(async move {
        let result = run_fetch(&state, &req).await;
        let mut g = lock();
        g.finished_at = Some(db::now_rfc3339());
        match result {
            Ok(msg) => {
                g.status = "ok".into();
                g.message = msg;
            }
            Err(err) => {
                g.status = "error".into();
                g.message = err.to_string();
            }
        }
    });
    Ok(snap)
}

fn note(msg: impl Into<String>) {
    lock().message = msg.into();
}

async fn run_fetch(state: &AppState, req: &FetchRequest) -> anyhow::Result<String> {
    let repo = release_repo()?;
    let release = load_release(&state.inner.http, &repo, &req.version).await?;
    let assets = select_assets(
        &release.assets,
        &req.version,
        &req.arches,
        req.image,
        req.os_bundle,
    );
    if assets.is_empty() {
        bail!(
            "release {} on {repo} has no matching {}",
            req.version,
            wanted_label(req)
        );
    }

    let client = download_client()?;
    let mut saved = Vec::new();
    for asset in &assets {
        note(format!(
            "downloading {} ({})",
            asset.name,
            format_bytes(asset.size)
        ));
        let tmp = download_asset(&client, asset).await?;
        let lower = asset.name.to_ascii_lowercase();
        if lower.ends_with(".qcow2") {
            let name = install_image(state, &tmp, &asset.name)?;
            saved.push(name);
        } else if lower.ends_with(".zip") {
            let name = install_bundle(state, &tmp).await?;
            saved.push(name);
        } else {
            let _ = std::fs::remove_file(&tmp);
            bail!("unexpected asset {}", asset.name);
        }
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(format!("saved {}", saved.join(", ")))
}

fn install_image(state: &AppState, tmp: &Path, asset_name: &str) -> anyhow::Result<String> {
    cloud_images::verify_qcow2(tmp)?;
    let name = cloud_images::sanitize_filename(asset_name)?;
    let dir = &state.cfg().images_dir;
    std::fs::create_dir_all(dir)?;
    let dest = dir.join(&name);
    if dest.exists() {
        std::fs::remove_file(&dest)?;
    }
    std::fs::rename(tmp, &dest).or_else(|_| std::fs::copy(tmp, &dest).map(|_| ()))?;
    if let Some(arch) = os_upgrade::infer_arch_from_name(&name) {
        link_default_disk(dir, &dest, &arch)?;
    }
    Ok(name)
}

fn link_default_disk(dir: &Path, versioned: &Path, arch: &str) -> anyhow::Result<()> {
    let default = dir.join(format!("pertisk-cloud-{arch}.qcow2"));
    if default == *versioned {
        return Ok(());
    }
    let _ = std::fs::remove_file(&default);
    if std::fs::hard_link(versioned, &default).is_err() {
        std::fs::copy(versioned, &default)?;
    }
    Ok(())
}

async fn install_bundle(state: &AppState, zip_path: &Path) -> anyhow::Result<String> {
    let dest = state
        .cfg()
        .os_packages_dir()
        .join(format!(".fetch-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dest)?;
    let installed = async {
        let version = os_upgrade::extract_bundle_zip(zip_path, &dest)?;
        let arch = os_upgrade::resolve_upload_arch(&dest, None, "")?;
        let pkg = upsert_package(state, &dest, &version, &arch).await?;
        Ok::<_, anyhow::Error>(format!("{} {} ({})", pkg.version, pkg.arch, "os-bundle"))
    }
    .await;
    let _ = std::fs::remove_dir_all(&dest);
    installed
}

async fn download_asset(client: &reqwest::Client, asset: &ReleaseAsset) -> anyhow::Result<PathBuf> {
    let mut resp = client
        .get(&asset.url)
        .send()
        .await
        .with_context(|| format!("download {}", asset.name))?
        .error_for_status()
        .with_context(|| format!("download {}", asset.name))?;
    let tmp = std::env::temp_dir().join(format!(
        "pertisk-fetch-{}-{}",
        uuid::Uuid::new_v4(),
        sanitize_tmp(&asset.name)
    ));
    let mut file = tokio::fs::File::create(&tmp).await?;
    while let Some(chunk) = resp
        .chunk()
        .await
        .with_context(|| format!("read {}", asset.name))?
    {
        tokio::io::AsyncWriteExt::write_all(&mut file, &chunk).await?;
    }
    tokio::io::AsyncWriteExt::flush(&mut file).await?;
    Ok(tmp)
}

fn sanitize_tmp(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

struct LoadedRelease {
    assets: Vec<ReleaseAsset>,
}

async fn load_release(
    http: &reqwest::Client,
    repo: &str,
    version: &str,
) -> anyhow::Result<LoadedRelease> {
    let mut last_err = None;
    for tag in tag_candidates(version) {
        let url = format!("https://api.github.com/repos/{repo}/releases/tags/{tag}");
        let resp = github_get(http, &url).await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            last_err = Some(format!("release {tag} was not found"));
            continue;
        }
        let resp = resp.error_for_status()?;
        let body: Value = resp.json().await?;
        return Ok(LoadedRelease {
            assets: assets_from_release(&body),
        });
    }
    bail!(
        "{}",
        last_err.unwrap_or_else(|| format!("release {version} was not found on {repo}"))
    );
}

pub async fn list_releases(http: &reqwest::Client) -> anyhow::Result<(String, Vec<ReleaseInfo>)> {
    let repo = release_repo()?;
    let url = format!("https://api.github.com/repos/{repo}/releases?per_page=30");
    let resp = github_get(http, &url).await?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        bail!(
            "GitHub repository {repo} was not found. Set PERTISK_RELEASE_REPO=owner/name, or PERTISK_GITHUB_TOKEN if the repository is private"
        );
    }
    let resp = resp.error_for_status()?;
    let body: Value = resp.json().await?;
    let arr = body
        .as_array()
        .context("github releases response was not a list")?;
    let mut out = Vec::new();
    for item in arr {
        if item.get("draft").and_then(|v| v.as_bool()).unwrap_or(false) {
            continue;
        }
        let Some(tag) = item.get("tag_name").and_then(|v| v.as_str()) else {
            continue;
        };
        let version = tag.trim().trim_start_matches(['v', 'V']).to_string();
        if version.is_empty() {
            continue;
        }
        let assets = assets_from_release(item)
            .into_iter()
            .map(|a| a.name)
            .filter(|n| {
                let l = n.to_ascii_lowercase();
                (l.starts_with("pertisk-cloud-") && l.ends_with(".qcow2"))
                    || (l.starts_with("os-bundle-") && l.ends_with(".zip"))
            })
            .collect();
        out.push(ReleaseInfo {
            tag: tag.to_string(),
            version,
            name: item
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or(tag)
                .to_string(),
            published_at: item
                .get("published_at")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            assets,
        });
    }
    Ok((repo, out))
}

fn assets_from_release(item: &Value) -> Vec<ReleaseAsset> {
    item.get("assets")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|a| {
                    let name = a.get("name")?.as_str()?.to_string();
                    let url = a.get("browser_download_url")?.as_str()?.to_string();
                    let size = a.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
                    Some(ReleaseAsset { name, url, size })
                })
                .collect()
        })
        .unwrap_or_default()
}

async fn github_get(http: &reqwest::Client, url: &str) -> anyhow::Result<reqwest::Response> {
    let mut req = http
        .get(url)
        .header("User-Agent", "pertisk-mgmt")
        .header("Accept", "application/vnd.github+json");
    if let Some(token) = github_token() {
        req = req.bearer_auth(token);
    }
    Ok(req.send().await?)
}

fn download_client() -> anyhow::Result<reqwest::Client> {
    let mut b = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(60 * 60))
        .user_agent("pertisk-mgmt")
        .redirect(reqwest::redirect::Policy::limited(10));
    if let Some(token) = github_token() {
        let mut headers = reqwest::header::HeaderMap::new();
        let value = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))?;
        headers.insert(reqwest::header::AUTHORIZATION, value);
        b = b.default_headers(headers);
    }
    Ok(b.build()?)
}

fn github_token() -> Option<String> {
    for key in ["PERTISK_GITHUB_TOKEN", "GITHUB_TOKEN", "GH_TOKEN"] {
        if let Ok(v) = std::env::var(key) {
            let v = v.trim().to_string();
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

fn release_repo() -> anyhow::Result<String> {
    let repo = std::env::var("PERTISK_RELEASE_REPO").unwrap_or_else(|_| DEFAULT_REPO.to_string());
    let repo = repo.trim().trim_end_matches('/').to_string();
    let mut parts = repo.split('/');
    let owner = parts.next().unwrap_or("");
    let name = parts.next().unwrap_or("");
    if parts.next().is_some()
        || owner.is_empty()
        || name.is_empty()
        || !is_repo_part(owner)
        || !is_repo_part(name)
    {
        bail!("PERTISK_RELEASE_REPO must look like owner/name");
    }
    Ok(repo)
}

fn is_repo_part(s: &str) -> bool {
    s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

pub fn normalize_version(raw: &str) -> Result<String, String> {
    let v = raw.trim().trim_start_matches(['v', 'V']);
    if v.is_empty() || v.len() > 64 {
        return Err("version is required".into());
    }
    let ok = v
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    if !ok || !v.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        return Err("version must look like 0.3.59".into());
    }
    Ok(v.to_string())
}

fn tag_candidates(version: &str) -> Vec<String> {
    let bare = version.trim().trim_start_matches(['v', 'V']).to_string();
    let mut out = vec![bare.clone(), format!("v{bare}")];
    out.dedup();
    out
}

pub fn select_assets(
    assets: &[ReleaseAsset],
    version: &str,
    arches: &[String],
    image: bool,
    bundle: bool,
) -> Vec<ReleaseAsset> {
    assets
        .iter()
        .filter(|a| asset_wanted(&a.name, version, arches, image, bundle))
        .cloned()
        .collect()
}

fn asset_wanted(name: &str, version: &str, arches: &[String], image: bool, bundle: bool) -> bool {
    let n = name.to_ascii_lowercase();
    if !name_has_version(&n, version) {
        return false;
    }
    if !arches
        .iter()
        .any(|arch| n.contains(&arch.to_ascii_lowercase()))
    {
        return false;
    }
    (image && n.starts_with("pertisk-cloud-") && n.ends_with(".qcow2"))
        || (bundle && n.starts_with("os-bundle-") && n.ends_with(".zip"))
}

fn name_has_version(name: &str, version: &str) -> bool {
    let needle = format!("v{}", version.trim().trim_start_matches(['v', 'V']));
    let Some(at) = name.find(&needle) else {
        return false;
    };
    match name[at + needle.len()..].chars().next() {
        None => true,
        Some(c) if c.is_ascii_digit() => false,
        Some(_) => true,
    }
}

fn format_bytes(n: u64) -> String {
    if n == 0 {
        return "size unknown".into();
    }
    let mib = n as f64 / (1024.0 * 1024.0);
    if mib >= 1024.0 {
        format!("{:.1} GiB", mib / 1024.0)
    } else {
        format!("{mib:.0} MiB")
    }
}

fn wanted_label(req: &FetchRequest) -> String {
    let kind = match (req.image, req.os_bundle) {
        (true, true) => "cloud image or OS bundle",
        (true, false) => "cloud image",
        (false, true) => "OS bundle",
        (false, false) => "artifact",
    };
    format!("{kind} for {}", req.arches.join(", "))
}

#[derive(Debug, Deserialize)]
pub struct FetchBody {
    pub version: String,
    #[serde(default)]
    pub arches: Vec<String>,
    #[serde(default)]
    pub arch: Option<String>,
    #[serde(default = "default_true")]
    pub image: bool,
    #[serde(default)]
    pub os_bundle: bool,
}

fn default_true() -> bool {
    true
}

impl FetchBody {
    pub fn into_request(self) -> FetchRequest {
        let mut arches = self.arches;
        if let Some(arch) = self.arch {
            if !arch.trim().is_empty() {
                arches.push(arch);
            }
        }
        FetchRequest {
            version: self.version,
            arches,
            image: self.image,
            os_bundle: self.os_bundle,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asset(name: &str) -> ReleaseAsset {
        ReleaseAsset {
            name: name.into(),
            url: format!("https://example.test/{name}"),
            size: 10,
        }
    }

    #[test]
    fn version_rejects_path_and_accepts_v_prefix() {
        assert_eq!(normalize_version("v0.3.59").unwrap(), "0.3.59");
        assert!(normalize_version("../0.3.59").is_err());
        assert!(normalize_version("").is_err());
    }

    #[test]
    fn select_does_not_confuse_patch_prefixes() {
        let assets = vec![
            asset("pertisk-cloud-amd64-v0.3.1.qcow2"),
            asset("pertisk-cloud-amd64-v0.3.10.qcow2"),
            asset("os-bundle-arm64-v0.3.10.zip"),
            asset("pertisk-mgmt-0.3.10-1.x86_64.rpm"),
        ];
        let got = select_assets(
            &assets,
            "0.3.10",
            &["amd64".into(), "arm64".into()],
            true,
            true,
        );
        let names: Vec<_> = got.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "pertisk-cloud-amd64-v0.3.10.qcow2",
                "os-bundle-arm64-v0.3.10.zip",
            ]
        );
    }

    #[test]
    fn select_respects_arch_and_kind() {
        let assets = vec![
            asset("pertisk-cloud-amd64-v0.4.0.qcow2"),
            asset("pertisk-cloud-arm64-v0.4.0.qcow2"),
            asset("os-bundle-amd64-v0.4.0.zip"),
        ];
        let got = select_assets(&assets, "0.4.0", &["arm64".into()], true, false);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].name, "pertisk-cloud-arm64-v0.4.0.qcow2");
    }
}
