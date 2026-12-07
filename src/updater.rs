//! In-app update checking, streaming download, SHA-256 verification and one-click restart.
//!
//! Everything version-related lives here so the engine, DAO and UI layers stay untouched. The
//! network half is compiled only with the `update-check` feature (which reuses the crate's
//! optional `reqwest`). `--no-default-features` builds therefore stay 100% offline and the public
//! entry points return a clear "update check is not enabled in this build" error.
//!
//! Security invariants:
//! - every URL (initial or redirect hop) must be HTTPS on a GitHub-controlled host; loopback is
//!   permitted only behind an explicit test-only flag;
//! - the installer is installed only after its SHA-256 matches `SHA256SUMS.txt` in constant time;
//! - the macOS helper script receives every path as a positional argv value, never interpolated
//!   into shell source, so a crafted release asset name cannot inject commands.

use std::path::{Path, PathBuf};

use tokio_util::sync::CancellationToken;

#[cfg(feature = "update-check")]
use sha2::{Digest, Sha256};
#[cfg(feature = "update-check")]
use std::time::{Duration, Instant};
#[cfg(feature = "update-check")]
use subtle::ConstantTimeEq;

use crate::config::UpdateConfig;

/// Default GitHub API origin.
pub const DEFAULT_API_BASE: &str = "https://api.github.com";

/// Maximum time to wait for a single streamed body chunk before declaring the download stalled.
#[cfg(feature = "update-check")]
const CHUNK_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Progress callbacks fire at most this often (or after this many bytes).
#[cfg(feature = "update-check")]
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
#[cfg(feature = "update-check")]
const PROGRESS_BYTES: u64 = 256 * 1024;

/// Hosts allowed to serve update metadata or installer bytes.
const ALLOWED_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "api.github.com",
];

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors surfaced by the updater. Kept separate from [`crate::error::YaniaError`] so callers can
/// distinguish a user cancellation from a genuine failure without string matching.
#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    #[error("当前构建未启用更新检查")]
    FeatureDisabled,
    #[error("检查更新失败: {0}")]
    Check(String),
    #[error("下载已取消")]
    Cancelled,
    #[error("下载更新失败: {0}")]
    Download(String),
    #[error("SHA-256 校验失败，安装包可能已损坏或被篡改")]
    ChecksumMismatch,
    #[error("缺少 SHA256SUMS.txt 校验条目")]
    MissingChecksum,
    #[error("安装更新失败: {0}")]
    Install(String),
}

pub type UpdateResult<T> = std::result::Result<T, UpdateError>;

// ---------------------------------------------------------------------------
// Minimal SemVer (zero extra crates)
// ---------------------------------------------------------------------------

/// `v?MAJOR.MINOR.PATCH[-PRERELEASE]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    /// `None` for a final release; `Some("rc.1")` for a prerelease.
    pub prerelease: Option<String>,
}

impl std::fmt::Display for SemVer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if let Some(pre) = &self.prerelease {
            write!(f, "-{pre}")?;
        }
        Ok(())
    }
}

impl SemVer {
    /// Parse `v?MAJOR.MINOR.PATCH[-PRERELEASE]`. Build metadata (`+...`) is not used by Yania
    /// releases and is rejected rather than silently mis-compared.
    pub fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        let raw = raw
            .strip_prefix('v')
            .or_else(|| raw.strip_prefix('V'))
            .unwrap_or(raw);
        if raw.is_empty() || raw.contains('+') {
            return None;
        }
        let (core, prerelease) = match raw.split_once('-') {
            Some((core, pre)) => {
                if pre.is_empty() {
                    return None;
                }
                (core, Some(pre.to_string()))
            }
            None => (raw, None),
        };
        let mut parts = core.split('.');
        let major = parts.next()?.parse::<u64>().ok()?;
        let minor = parts.next()?.parse::<u64>().ok()?;
        let patch = parts.next()?.parse::<u64>().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            major,
            minor,
            patch,
            prerelease,
        })
    }

    /// The version this binary was compiled from (`CARGO_PKG_VERSION`).
    pub fn current_version() -> Self {
        Self::parse(env!("CARGO_PKG_VERSION"))
            .expect("CARGO_PKG_VERSION is always valid SemVer for this crate")
    }

    /// Whether `remote` should trigger an update over `current`.
    ///
    /// Numeric components compare first; at equal numbers a final release beats a prerelease
    /// (`0.2.0 > 0.2.0-rc.1 > 0.1.0`). Two prereleases compare lexically (sufficient for the
    /// `rc.N` naming Yania uses and deliberately not a full SemVer precedence implementation).
    pub fn is_newer(remote: &Self, current: &Self) -> bool {
        let core = (remote.major, remote.minor, remote.patch).cmp(&(
            current.major,
            current.minor,
            current.patch,
        ));
        match core {
            std::cmp::Ordering::Greater => true,
            std::cmp::Ordering::Less => false,
            std::cmp::Ordering::Equal => match (&remote.prerelease, &current.prerelease) {
                (None, None) => false,
                (None, Some(_)) => true,
                (Some(_), None) => false,
                (Some(remote_pre), Some(current_pre)) => remote_pre > current_pre,
            },
        }
    }
}

/// `CARGO_PKG_VERSION` as a display string.
pub fn current_version_string() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

// ---------------------------------------------------------------------------
// Release metadata
// ---------------------------------------------------------------------------

/// Everything the UI needs to describe and download an available release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    /// Remote version without the leading `v` (e.g. `0.2.0`).
    pub version: String,
    /// Local version at the time of the check.
    pub current_version: String,
    pub release_name: String,
    /// Release notes (Markdown). UI truncates for display.
    pub notes: String,
    pub asset_name: String,
    pub download_url: String,
    /// Same-release `SHA256SUMS.txt` asset; required before downloading.
    pub sha256_url: Option<String>,
    pub asset_size: Option<u64>,
    pub published_at: Option<String>,
}

/// Asset suffix for one supported build target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum UpdateTarget {
    MacosArm64,
    MacosX86_64,
    WindowsArm64,
    WindowsX86_64,
}

impl UpdateTarget {
    pub(crate) fn suffix(self) -> &'static str {
        match self {
            Self::MacosArm64 => "-macos-arm64.dmg",
            Self::MacosX86_64 => "-macos-x86_64.dmg",
            Self::WindowsArm64 => "-windows-arm64.msi",
            Self::WindowsX86_64 => "-windows-x86_64.msi",
        }
    }
}

/// The asset suffix matching the current compile target, when self-update is supported.
pub fn host_asset_suffix() -> Option<&'static str> {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        return Some(UpdateTarget::MacosArm64.suffix());
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        return Some(UpdateTarget::MacosX86_64.suffix());
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        return Some(UpdateTarget::WindowsArm64.suffix());
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        return Some(UpdateTarget::WindowsX86_64.suffix());
    }
    #[allow(unreachable_code)]
    None
}

// ---------------------------------------------------------------------------
// Pure helpers (always compiled, used by tests in every feature combination)
// ---------------------------------------------------------------------------

/// Optional read-only GitHub token. `YANIA_GITHUB_TOKEN` wins over `[update].token`.
///
/// The value is never logged or embedded in an error message.
pub fn resolve_token(cfg: &UpdateConfig) -> Option<String> {
    let env = std::env::var("YANIA_GITHUB_TOKEN").ok();
    env.into_iter()
        .chain(cfg.token.clone())
        .map(|value| value.trim().to_string())
        .find(|value| !value.is_empty())
}

/// Cooldown gate for the silent startup check.
pub fn should_auto_check(cfg: &UpdateConfig, now_unix_secs: i64) -> bool {
    if !cfg.auto_check {
        return false;
    }
    let interval_hours = cfg.check_interval_hours.max(1) as i64;
    let interval_secs = interval_hours.saturating_mul(3_600);
    now_unix_secs.saturating_sub(cfg.last_checked_at) >= interval_secs
}

/// Whether an available release should actually raise a prompt. An automatic check stays silent
/// for a version the user chose to ignore; a manual check always reports.
pub fn should_alert(info: &UpdateInfo, ignored_version: Option<&str>, manual: bool) -> bool {
    if manual {
        return true;
    }
    ignored_version.map(str::trim) != Some(info.version.trim())
}

/// Parse `SHA256SUMS.txt` for `filename`. Accepts both `hash  file` and `hash *file` forms.
pub fn parse_sha256_sums(text: &str, filename: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next()?;
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let name = name.strip_prefix('*').unwrap_or(name);
        if name == filename {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

/// URL allow-list: HTTPS on a GitHub-controlled host. Loopback HTTP(S) is accepted only when
/// `allow_loopback_for_test` is set (used by the offline `hyper` mock-server tests).
pub fn url_allowed(raw: &str, allow_loopback_for_test: bool) -> bool {
    let Ok(url) = reqwest_url(raw) else {
        return false;
    };
    let host = url.0.to_ascii_lowercase();
    if allow_loopback_for_test && is_loopback_host(&host) {
        return true;
    }
    url.1 && ALLOWED_HOSTS.contains(&host.as_str())
}

/// Tiny URL splitter: returns `(host, is_https)`. Deliberately avoids parsing userinfo/ports
/// ambiguously; anything that does not look like `scheme://host[/...]` is rejected.
fn reqwest_url(raw: &str) -> std::result::Result<(String, bool), ()> {
    let (scheme, rest) = raw.split_once("://").ok_or(())?;
    let is_https = match scheme.to_ascii_lowercase().as_str() {
        "https" => true,
        "http" => false,
        _ => return Err(()),
    };
    let authority = rest
        .split(['/', '?', '#'])
        .next()
        .filter(|a| !a.is_empty())
        .ok_or(())?;
    if authority.contains('@') {
        return Err(());
    }
    // Strip the port (IPv6 literals are not used by GitHub or the loopback tests).
    let host = authority
        .rsplit_once(':')
        .map(|(host, port)| {
            if port.bytes().all(|b| b.is_ascii_digit()) {
                host
            } else {
                authority
            }
        })
        .unwrap_or(authority);
    if host.is_empty() {
        return Err(());
    }
    Ok((host.to_string(), is_https))
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "::1" | "[::1]" | "localhost")
}

// ---------------------------------------------------------------------------
// Download location helpers
// ---------------------------------------------------------------------------

/// `<cache_dir>/yania/updates`.
pub fn default_updates_root() -> PathBuf {
    dirs::cache_dir()
        .or_else(dirs::data_local_dir)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("yania")
        .join("updates")
}

/// Replace path separators and traversal sequences so a hostile release field cannot escape the
/// updates directory.
fn safe_component(raw: &str) -> String {
    let mut cleaned: String = raw
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c == ':' || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    while cleaned.contains("..") {
        cleaned = cleaned.replace("..", "_");
    }
    let cleaned = cleaned.trim().trim_matches('.').to_string();
    if cleaned.is_empty() {
        "update".to_string()
    } else {
        cleaned
    }
}

/// Deterministic final path for an update: `<root>/<version>/<asset_name>`.
pub fn expected_install_path(info: &UpdateInfo) -> PathBuf {
    default_updates_root()
        .join(safe_component(&info.version))
        .join(safe_component(&info.asset_name))
}

// ---------------------------------------------------------------------------
// GitHub Releases check (requires `update-check`)
// ---------------------------------------------------------------------------

#[cfg(feature = "update-check")]
mod net {
    use super::*;

    #[derive(Debug, serde::Deserialize)]
    pub(super) struct ReleaseResponse {
        pub tag_name: String,
        pub name: Option<String>,
        pub body: Option<String>,
        pub draft: bool,
        pub prerelease: bool,
        pub published_at: Option<String>,
        pub assets: Vec<ReleaseAsset>,
    }

    #[derive(Debug, Clone, serde::Deserialize)]
    pub(super) struct ReleaseAsset {
        pub name: String,
        pub browser_download_url: String,
        pub size: Option<u64>,
    }

    /// Pick the asset whose name ends with the target suffix. Exact `yania-{version}-...` names
    /// also end with the suffix, so this single rule covers both documented forms.
    pub(super) fn find_asset<'a>(
        assets: &'a [ReleaseAsset],
        suffix: &str,
    ) -> Option<&'a ReleaseAsset> {
        assets.iter().find(|asset| asset.name.ends_with(suffix))
    }

    pub(super) fn find_sums(assets: &[ReleaseAsset]) -> Option<&ReleaseAsset> {
        assets
            .iter()
            .find(|asset| asset.name == "SHA256SUMS.txt")
            .or_else(|| {
                assets
                    .iter()
                    .find(|asset| asset.name.ends_with("SHA256SUMS.txt"))
            })
    }

    pub(super) fn redirect_policy(allow_loopback_for_test: bool) -> reqwest::redirect::Policy {
        reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= 10 {
                attempt.error("too many redirects")
            } else if url_allowed(attempt.url().as_str(), allow_loopback_for_test) {
                attempt.follow()
            } else {
                let url = attempt.url().to_string();
                attempt.error(format!("redirect to disallowed URL: {url}"))
            }
        })
    }

    pub(super) fn client(
        allow_loopback_for_test: bool,
        total_timeout: Option<Duration>,
    ) -> UpdateResult<reqwest::Client> {
        let mut builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .redirect(redirect_policy(allow_loopback_for_test))
            .user_agent(format!("yania/{}", current_version_string()));
        if let Some(timeout) = total_timeout {
            builder = builder.timeout(timeout);
        }
        builder
            .build()
            .map_err(|e| UpdateError::Check(format!("无法创建 HTTP 客户端: {e}")))
    }

    /// Check `api_base/repos/{repo}/releases/latest` and map a strictly-newer final release onto
    /// an [`UpdateInfo`]. Returns `Ok(None)` when up to date, draft/prerelease, or no release.
    pub(crate) async fn check_with_base(
        cfg: &UpdateConfig,
        api_base: &str,
        allow_loopback_for_test: bool,
    ) -> UpdateResult<Option<UpdateInfo>> {
        let repo = cfg.repo.trim().trim_matches('/');
        if repo.is_empty() {
            return Err(UpdateError::Check("[update].repo 不能为空".into()));
        }
        let endpoint = format!(
            "{}/repos/{repo}/releases/latest",
            api_base.trim_end_matches('/')
        );
        if !url_allowed(&endpoint, allow_loopback_for_test) {
            return Err(UpdateError::Check(
                "更新检查地址不在允许的 GitHub 域名白名单内".into(),
            ));
        }

        let client = client(allow_loopback_for_test, Some(Duration::from_secs(10)))?;
        let mut request = client
            .get(&endpoint)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json");
        if let Some(token) = resolve_token(cfg) {
            request = request.bearer_auth(token);
        }
        let response = request
            .send()
            .await
            .map_err(|e| UpdateError::Check(format!("无法访问 GitHub Releases: {e}")))?;

        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(UpdateError::Check(format!(
                "GitHub Releases 返回 HTTP {}",
                response.status()
            )));
        }
        let release: ReleaseResponse = response
            .json()
            .await
            .map_err(|e| UpdateError::Check(format!("无法解析 GitHub Releases 响应: {e}")))?;

        if release.draft || release.prerelease {
            return Ok(None);
        }
        let remote = SemVer::parse(&release.tag_name)
            .ok_or_else(|| UpdateError::Check(format!("无效的发布标签 '{}'", release.tag_name)))?;
        let current = SemVer::current_version();
        if !SemVer::is_newer(&remote, &current) {
            return Ok(None);
        }
        let suffix = host_asset_suffix()
            .ok_or_else(|| UpdateError::Check("当前构建目标不支持应用内更新".into()))?;
        let asset = find_asset(&release.assets, suffix).ok_or_else(|| {
            UpdateError::Check(format!(
                "版本 {} 缺少适用于当前平台的安装资产 ({suffix})",
                remote
            ))
        })?;
        let sha256_url = find_sums(&release.assets).map(|a| a.browser_download_url.clone());

        Ok(Some(UpdateInfo {
            version: remote.to_string(),
            current_version: current.to_string(),
            release_name: release
                .name
                .clone()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| format!("v{remote}")),
            notes: release.body.unwrap_or_default(),
            asset_name: asset.name.clone(),
            download_url: asset.browser_download_url.clone(),
            sha256_url,
            asset_size: asset.size,
            published_at: release.published_at,
        }))
    }
}

/// Check GitHub Releases for a strictly newer final release.
#[cfg(feature = "update-check")]
pub async fn check_for_update(cfg: &UpdateConfig) -> UpdateResult<Option<UpdateInfo>> {
    net::check_with_base(cfg, DEFAULT_API_BASE, false).await
}

/// Test seam: injectable API origin and an explicit loopback allowance.
#[cfg(feature = "update-check")]
#[allow(dead_code)] // only the offline mock-server tests inject a custom origin
pub(crate) async fn check_for_update_with_base(
    cfg: &UpdateConfig,
    api_base: &str,
    allow_loopback_for_test: bool,
) -> UpdateResult<Option<UpdateInfo>> {
    net::check_with_base(cfg, api_base, allow_loopback_for_test).await
}

/// Offline build: the update surface exists so the UI can report a clear message.
#[cfg(not(feature = "update-check"))]
pub async fn check_for_update(_cfg: &UpdateConfig) -> UpdateResult<Option<UpdateInfo>> {
    Err(UpdateError::FeatureDisabled)
}

// ---------------------------------------------------------------------------
// Streaming download + SHA-256 verification (requires `update-check`)
// ---------------------------------------------------------------------------

#[cfg(feature = "update-check")]
mod download {
    use super::*;

    async fn cleanup_part(part: &Path) {
        let _ = tokio::fs::remove_file(part).await;
    }

    fn sha256_file(path: &Path) -> UpdateResult<String> {
        use std::io::Read;
        let mut file = std::fs::File::open(path)
            .map_err(|e| UpdateError::Download(format!("无法读取缓存文件: {e}")))?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            let read = file
                .read(&mut buffer)
                .map_err(|e| UpdateError::Download(format!("读取缓存文件失败: {e}")))?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        let digest = hasher.finalize();
        let mut out = String::with_capacity(64);
        for byte in digest {
            out.push_str(&format!("{byte:02x}"));
        }
        Ok(out)
    }

    fn hex_decode_32(hex: &str) -> Option<[u8; 32]> {
        if hex.len() != 64 {
            return None;
        }
        let mut out = [0u8; 32];
        for (index, slot) in out.iter_mut().enumerate() {
            *slot = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).ok()?;
        }
        Some(out)
    }

    async fn fetch_expected_sha(
        client: &reqwest::Client,
        url: &str,
        token: Option<&str>,
        filename: &str,
    ) -> UpdateResult<String> {
        let mut request = client.get(url);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let response = tokio::time::timeout(Duration::from_secs(15), request.send())
            .await
            .map_err(|_| UpdateError::Download("读取 SHA256SUMS.txt 超时".into()))?
            .map_err(|e| UpdateError::Download(format!("读取 SHA256SUMS.txt 失败: {e}")))?;
        if !response.status().is_success() {
            return Err(UpdateError::Download(format!(
                "SHA256SUMS.txt 返回 HTTP {}",
                response.status()
            )));
        }
        let text = response
            .text()
            .await
            .map_err(|e| UpdateError::Download(format!("读取 SHA256SUMS.txt 失败: {e}")))?;
        parse_sha256_sums(&text, filename).ok_or(UpdateError::MissingChecksum)
    }

    pub(crate) async fn download_with_options<F>(
        info: &UpdateInfo,
        updates_root: &Path,
        token: Option<&str>,
        cancel: CancellationToken,
        mut progress: F,
        allow_loopback_for_test: bool,
    ) -> UpdateResult<PathBuf>
    where
        F: FnMut(u64, Option<u64>) + Send,
    {
        if cancel.is_cancelled() {
            return Err(UpdateError::Cancelled);
        }
        if info.asset_name.trim().is_empty()
            || info.asset_name.contains('/')
            || info.asset_name.contains('\\')
        {
            return Err(UpdateError::Download("安装资产名称非法".into()));
        }
        let checksum_url = info
            .sha256_url
            .as_deref()
            .ok_or(UpdateError::MissingChecksum)?;
        if !url_allowed(checksum_url, allow_loopback_for_test)
            || !url_allowed(&info.download_url, allow_loopback_for_test)
        {
            return Err(UpdateError::Download(
                "下载地址不在允许的 GitHub 域名白名单内".into(),
            ));
        }

        let client = net::client(allow_loopback_for_test, None)?;
        let expected = fetch_expected_sha(&client, checksum_url, token, &info.asset_name).await?;

        let dir = updates_root.join(safe_component(&info.version));
        std::fs::create_dir_all(&dir)
            .map_err(|e| UpdateError::Download(format!("无法创建更新缓存目录: {e}")))?;
        let final_path = dir.join(safe_component(&info.asset_name));

        if final_path.is_file() {
            if sha256_file(&final_path).is_ok_and(|actual| actual == expected) {
                let size = std::fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
                progress(size, Some(size));
                return Ok(final_path);
            }
            let _ = std::fs::remove_file(&final_path);
        }

        let mut part_os = final_path.clone().into_os_string();
        part_os.push(".part");
        let part = PathBuf::from(part_os);
        let _ = std::fs::remove_file(&part);

        let mut request = client.get(&info.download_url);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let mut response = request
            .send()
            .await
            .map_err(|e| UpdateError::Download(format!("下载安装包失败: {e}")))?;
        if !response.status().is_success() {
            return Err(UpdateError::Download(format!(
                "下载安装包返回 HTTP {}",
                response.status()
            )));
        }
        let total = response.content_length().or(info.asset_size);

        let mut file = tokio::fs::File::create(&part)
            .await
            .map_err(|e| UpdateError::Download(format!("无法创建下载临时文件: {e}")))?;
        let mut hasher = Sha256::new();
        let mut downloaded: u64 = 0;
        let mut last_emit = Instant::now();
        let mut since_emit: u64 = 0;

        loop {
            let next = tokio::select! {
                _ = cancel.cancelled() => {
                    drop(file);
                    cleanup_part(&part).await;
                    return Err(UpdateError::Cancelled);
                }
                timed = tokio::time::timeout(CHUNK_READ_TIMEOUT, response.chunk()) => timed,
            };
            let chunk = match next {
                Err(_) => {
                    drop(file);
                    cleanup_part(&part).await;
                    return Err(UpdateError::Download("读取安装包数据超时".into()));
                }
                Ok(Err(err)) => {
                    drop(file);
                    cleanup_part(&part).await;
                    return Err(UpdateError::Download(format!("读取安装包数据失败: {err}")));
                }
                Ok(Ok(chunk)) => chunk,
            };
            let Some(chunk) = chunk else {
                break;
            };
            if let Err(err) = tokio::io::AsyncWriteExt::write_all(&mut file, &chunk).await {
                drop(file);
                cleanup_part(&part).await;
                return Err(UpdateError::Download(format!("写入安装包失败: {err}")));
            }
            hasher.update(&chunk);
            downloaded += chunk.len() as u64;
            since_emit += chunk.len() as u64;
            if since_emit >= PROGRESS_BYTES || last_emit.elapsed() >= PROGRESS_INTERVAL {
                progress(downloaded, total);
                last_emit = Instant::now();
                since_emit = 0;
            }
        }

        if let Err(err) = tokio::io::AsyncWriteExt::flush(&mut file).await {
            drop(file);
            cleanup_part(&part).await;
            return Err(UpdateError::Download(format!("写入安装包失败: {err}")));
        }
        drop(file);

        if cancel.is_cancelled() {
            cleanup_part(&part).await;
            return Err(UpdateError::Cancelled);
        }

        let actual = hasher.finalize();
        let expected_bytes = hex_decode_32(&expected).ok_or(UpdateError::MissingChecksum)?;
        if actual.as_slice().ct_eq(&expected_bytes).unwrap_u8() != 1 {
            cleanup_part(&part).await;
            return Err(UpdateError::ChecksumMismatch);
        }

        tokio::fs::rename(&part, &final_path)
            .await
            .map_err(|e| UpdateError::Download(format!("无法完成下载文件重命名: {e}")))?;
        let final_total = total.or(Some(downloaded));
        progress(downloaded, final_total);
        Ok(final_path)
    }
}

/// Download `info` into `updates_root`, verify SHA-256 in constant time and atomically rename.
#[cfg(feature = "update-check")]
pub async fn download_update<F>(
    info: &UpdateInfo,
    updates_root: &Path,
    token: Option<&str>,
    cancel: CancellationToken,
    progress: F,
) -> UpdateResult<PathBuf>
where
    F: FnMut(u64, Option<u64>) + Send,
{
    download::download_with_options(info, updates_root, token, cancel, progress, false).await
}

/// Test seam with explicit loopback allowance.
#[cfg(feature = "update-check")]
#[cfg(test)]
pub(crate) async fn download_update_for_test<F>(
    info: &UpdateInfo,
    updates_root: &Path,
    token: Option<&str>,
    cancel: CancellationToken,
    progress: F,
) -> UpdateResult<PathBuf>
where
    F: FnMut(u64, Option<u64>) + Send,
{
    download::download_with_options(info, updates_root, token, cancel, progress, true).await
}

#[cfg(not(feature = "update-check"))]
pub async fn download_update<F>(
    _info: &UpdateInfo,
    _updates_root: &Path,
    _token: Option<&str>,
    _cancel: CancellationToken,
    _progress: F,
) -> UpdateResult<PathBuf>
where
    F: FnMut(u64, Option<u64>) + Send,
{
    Err(UpdateError::FeatureDisabled)
}

// ---------------------------------------------------------------------------
// macOS `.app` detection and one-click install
// ---------------------------------------------------------------------------

/// Return `<...>/Yania.app` when `exe` is exactly `<bundle>/Contents/MacOS/<binary>`.
pub fn app_bundle_from_exe(exe: &Path) -> Option<PathBuf> {
    let macos_dir = exe.parent()?;
    if macos_dir.file_name()? != "MacOS" {
        return None;
    }
    let contents = macos_dir.parent()?;
    if contents.file_name()? != "Contents" {
        return None;
    }
    let bundle = contents.parent()?;
    if !bundle
        .file_name()?
        .to_string_lossy()
        .to_ascii_lowercase()
        .ends_with(".app")
    {
        return None;
    }
    Some(bundle.to_path_buf())
}

/// Outcome of asking the platform helper to apply an update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// A detached helper is waiting for this PID to exit before replacing the app.
    Restarting,
    /// The verified installer was opened for the user to complete manually.
    OpenedInstaller(String),
}

/// Spawn the platform update helper. On `Restarting` the caller must shut down gracefully so the
/// helper can replace the binary and relaunch it.
pub fn spawn_apply_and_restart(installer_path: &Path) -> UpdateResult<ApplyOutcome> {
    if !installer_path.is_file() {
        return Err(UpdateError::Install(format!(
            "安装包不存在: {}",
            installer_path.display()
        )));
    }
    #[cfg(target_os = "macos")]
    {
        return spawn_macos(installer_path);
    }
    #[cfg(target_os = "windows")]
    {
        return spawn_windows(installer_path);
    }
    #[allow(unreachable_code)]
    Err(UpdateError::Install(
        "当前平台不支持应用内重启安装".to_string(),
    ))
}

#[cfg(target_os = "macos")]
const MACOS_APPLY_SCRIPT: &str = r#"#!/bin/bash
# Args: wait_pid dmg_path target_app. Every path arrives via argv; none is interpolated here.
set -u
pid="$1"; dmg="$2"; target="$3"
mnt="$(mktemp -d /tmp/yania-update.XXXXXX)" || exit 1
cleanup() {
  hdiutil detach "$mnt" -force >/dev/null 2>&1 || true
  rm -rf -- "$mnt"
  rm -f -- "$dmg"
  rm -f -- "$0"
}
trap cleanup EXIT
i=0
while kill -0 "$pid" 2>/dev/null; do
  i=$((i + 1))
  [ "$i" -ge 60 ] && break
  sleep 0.5
done
hdiutil attach "$dmg" -nobrowse -readonly -mountpoint "$mnt" >/dev/null 2>&1 || exit 1
[ -f "$mnt/Yania.app/Contents/MacOS/yania" ] || exit 1
rm -rf -- "$target.new"
ditto "$mnt/Yania.app" "$target.new" || exit 1
rm -rf -- "$target.bak"
mv "$target" "$target.bak" || { rm -rf -- "$target.new"; exit 1; }
if mv "$target.new" "$target"; then
  xattr -dr com.apple.quarantine "$target" >/dev/null 2>&1 || true
  rm -rf -- "$target.bak"
else
  rm -rf -- "$target"
  mv "$target.bak" "$target"
  exit 1
fi
open "$target"
"#;

#[cfg(target_os = "windows")]
const WINDOWS_APPLY_SCRIPT: &str = r#"param(
  [Parameter(Mandatory=$true)][int]$WaitPid,
  [Parameter(Mandatory=$true)][string]$MsiPath,
  [Parameter(Mandatory=$true)][string]$ExePath,
  [Parameter(Mandatory=$true)][string]$DefaultExe
)
$ErrorActionPreference = 'SilentlyContinue'
for ($i = 0; $i -lt 60; $i++) {
  if (-not (Get-Process -Id $WaitPid -ErrorAction SilentlyContinue)) { break }
  Start-Sleep -Milliseconds 500
}
$proc = Start-Process -FilePath 'msiexec.exe' -ArgumentList '/i', $MsiPath, '/passive', '/norestart' -Wait -PassThru
if ($proc -and ($proc.ExitCode -eq 0 -or $proc.ExitCode -eq 3010)) {
  $target = if (Test-Path -LiteralPath $ExePath) { $ExePath } else { $DefaultExe }
  if (Test-Path -LiteralPath $target) { Start-Process -FilePath $target }
}
Remove-Item -LiteralPath $MsiPath -Force -ErrorAction SilentlyContinue
Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue
"#;

#[cfg(target_os = "macos")]
fn dir_is_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(
        ".yania-write-probe-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

#[cfg(target_os = "macos")]
fn spawn_macos(installer_path: &Path) -> UpdateResult<ApplyOutcome> {
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};

    let exe = std::env::current_exe()
        .map_err(|e| UpdateError::Install(format!("无法确定当前可执行文件: {e}")))?;
    let bundle = app_bundle_from_exe(&exe);
    let writable = bundle
        .as_deref()
        .and_then(Path::parent)
        .is_some_and(dir_is_writable);

    if let Some(bundle) = bundle.filter(|_| writable) {
        let script = installer_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("apply-update.sh");
        std::fs::write(&script, MACOS_APPLY_SCRIPT)
            .map_err(|e| UpdateError::Install(format!("无法写入更新脚本: {e}")))?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| UpdateError::Install(format!("无法设置更新脚本权限: {e}")))?;
        let pid = std::process::id().to_string();
        Command::new("/bin/bash")
            .arg(&script)
            .arg(&pid)
            .arg(installer_path)
            .arg(&bundle)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| UpdateError::Install(format!("无法启动更新助手: {e}")))?;
        return Ok(ApplyOutcome::Restarting);
    }

    // Bare-binary development builds and read-only install locations cannot replace the bundle;
    // open the verified DMG for a manual drag-install instead of pretending otherwise.
    let status = Command::new("/usr/bin/open")
        .arg(installer_path)
        .status()
        .map_err(|e| UpdateError::Install(format!("无法打开安装镜像: {e}")))?;
    if !status.success() {
        return Err(UpdateError::Install("无法打开安装镜像".into()));
    }
    Ok(ApplyOutcome::OpenedInstaller(
        "已打开已校验的安装镜像，请将 Yania.app 拖入「应用程序」完成更新".to_string(),
    ))
}

#[cfg(target_os = "windows")]
fn spawn_windows(installer_path: &Path) -> UpdateResult<ApplyOutcome> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const DEFAULT_EXE: &str = r"C:\Program Files\Yania\yania.exe";

    let script = installer_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("apply-update.ps1");
    std::fs::write(&script, WINDOWS_APPLY_SCRIPT)
        .map_err(|e| UpdateError::Install(format!("无法写入更新脚本: {e}")))?;
    let exe = std::env::current_exe()
        .map_err(|e| UpdateError::Install(format!("无法确定当前可执行文件: {e}")))?;
    let pid = std::process::id().to_string();

    let mut command = Command::new("powershell.exe");
    command
        .arg("-NoProfile")
        .arg("-ExecutionPolicy")
        .arg("Bypass")
        .arg("-File")
        .arg(&script)
        .arg("-WaitPid")
        .arg(&pid)
        .arg("-MsiPath")
        .arg(installer_path)
        .arg("-ExePath")
        .arg(&exe)
        .arg("-DefaultExe")
        .arg(DEFAULT_EXE)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    command
        .spawn()
        .map_err(|e| UpdateError::Install(format!("无法启动更新助手: {e}")))?;
    Ok(ApplyOutcome::Restarting)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_parses_and_orders_like_the_release_policy() {
        let parse = |raw: &str| SemVer::parse(raw).unwrap();
        assert_eq!(parse("0.1.0"), parse("v0.1.0"));
        assert_eq!(parse("V1.2.3").to_string(), "1.2.3");
        assert_eq!(parse("0.2.0-rc.1").to_string(), "0.2.0-rc.1");

        assert!(SemVer::is_newer(&parse("0.2.0"), &parse("0.1.9")));
        assert!(SemVer::is_newer(&parse("0.2.0"), &parse("0.2.0-rc.1")));
        assert!(SemVer::is_newer(&parse("0.2.0-rc.2"), &parse("0.2.0-rc.1")));
        assert!(!SemVer::is_newer(&parse("0.2.0-rc.1"), &parse("0.2.0")));
        assert!(!SemVer::is_newer(&parse("0.1.0"), &parse("0.1.0")));
        assert!(!SemVer::is_newer(&parse("0.0.9"), &parse("0.1.0")));

        for invalid in [
            "",
            "1",
            "1.2",
            "1.2.3.4",
            "1.2.x",
            "v",
            "1.2.3-",
            "1.2.3+abc",
        ] {
            assert!(
                SemVer::parse(invalid).is_none(),
                "{invalid} should be rejected"
            );
        }
        assert_eq!(current_version_string(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn checksum_manifest_accepts_both_gnu_and_bsd_forms() {
        let hash = "a".repeat(64);
        let text = format!(
            "{}  other.dmg\n{hash}  yania-0.2.0-macos-arm64.dmg\n{hash} *yania-0.2.0-windows-x86_64.msi\n",
            "b".repeat(64)
        );
        assert_eq!(
            parse_sha256_sums(&text, "yania-0.2.0-macos-arm64.dmg").as_deref(),
            Some(hash.as_str())
        );
        assert_eq!(
            parse_sha256_sums(&text, "yania-0.2.0-windows-x86_64.msi").as_deref(),
            Some(hash.as_str())
        );
        assert!(parse_sha256_sums(&text, "missing.dmg").is_none());
        assert!(parse_sha256_sums("not-a-hash file.dmg\n", "file.dmg").is_none());
    }

    #[test]
    fn url_allow_list_rejects_plain_http_and_foreign_hosts() {
        assert!(url_allowed("https://github.com/a/b", false));
        assert!(url_allowed(
            "https://objects.githubusercontent.com/x",
            false
        ));
        assert!(url_allowed("https://api.github.com/repos/x", false));
        assert!(!url_allowed("http://github.com/a/b", false));
        assert!(!url_allowed("https://evil.example/x", false));
        assert!(!url_allowed("https://github.com.evil.example/x", false));
        assert!(!url_allowed("ftp://github.com/x", false));
        assert!(!url_allowed("https://user@github.com/x", false));

        // Loopback is only reachable behind the explicit test flag.
        assert!(!url_allowed("http://127.0.0.1:8080/x", false));
        assert!(url_allowed("http://127.0.0.1:8080/x", true));
        assert!(url_allowed("https://localhost:8443/x", true));
    }

    #[test]
    fn cooldown_and_ignored_version_filters_match_the_policy() {
        let mut cfg = UpdateConfig::default();
        let now = 1_000_000_i64;
        assert!(should_auto_check(&cfg, now), "never checked => check");
        cfg.last_checked_at = now - 3_600;
        assert!(!should_auto_check(&cfg, now));
        cfg.last_checked_at = now - 24 * 3_600;
        assert!(should_auto_check(&cfg, now));
        cfg.auto_check = false;
        assert!(!should_auto_check(&cfg, now));

        let info = UpdateInfo {
            version: "0.2.0".into(),
            current_version: "0.1.0".into(),
            release_name: "v0.2.0".into(),
            notes: String::new(),
            asset_name: "yania-0.2.0-macos-arm64.dmg".into(),
            download_url: "https://github.com/x".into(),
            sha256_url: None,
            asset_size: None,
            published_at: None,
        };
        assert!(!should_alert(&info, Some("0.2.0"), false));
        assert!(should_alert(&info, Some("0.2.0"), true));
        assert!(should_alert(&info, None, false));
    }

    #[test]
    fn macos_bundle_detection_is_strict() {
        assert_eq!(
            app_bundle_from_exe(Path::new("/Applications/Yania.app/Contents/MacOS/yania")),
            Some(PathBuf::from("/Applications/Yania.app"))
        );
        assert_eq!(
            app_bundle_from_exe(Path::new(
                "/Users/me/Applications/My Yania.app/Contents/MacOS/yania"
            )),
            Some(PathBuf::from("/Users/me/Applications/My Yania.app"))
        );
        assert_eq!(app_bundle_from_exe(Path::new("target/debug/yania")), None);
        assert_eq!(
            app_bundle_from_exe(Path::new("/tmp/not-a-bundle/Contents/MacOS/yania")),
            None
        );
        assert_eq!(
            app_bundle_from_exe(Path::new(
                "/Applications/Yania.app/Contents/Resources/yania"
            )),
            None
        );
    }

    #[test]
    fn expected_install_path_stays_inside_the_cache() {
        let info = UpdateInfo {
            version: "../0.2.0".into(),
            current_version: "0.1.0".into(),
            release_name: String::new(),
            notes: String::new(),
            asset_name: "../../evil.dmg".into(),
            download_url: String::new(),
            sha256_url: None,
            asset_size: None,
            published_at: None,
        };
        let path = expected_install_path(&info);
        assert!(path.starts_with(default_updates_root()));
        assert!(!path.to_string_lossy().contains(".."));
    }

    // -----------------------------------------------------------------------
    // Network tests — offline loopback `hyper` mock server only.
    // -----------------------------------------------------------------------

    #[cfg(feature = "update-check")]
    mod network {
        use super::*;
        use sha2::{Digest, Sha256};
        use std::convert::Infallible;
        use std::sync::{Arc, Mutex};

        use bytes::Bytes;
        use http::{Request, Response, StatusCode};
        use http_body_util::combinators::BoxBody;
        use http_body_util::{BodyExt, Full, StreamBody};
        use hyper::body::{Frame, Incoming};
        use hyper::service::service_fn;
        use hyper_util::rt::TokioIo;
        use serde_json::json;
        use std::net::SocketAddr;
        use std::sync::LazyLock;
        use tokio::net::TcpListener;

        const PAYLOAD: &[u8] = b"yania-update-payload-v0.2.0";

        /// The mock server advertises a release one patch above the build under test, so
        /// the update-check tests stay valid whenever `Cargo.toml`'s version is bumped.
        fn mock_version() -> String {
            let current = current_version_string();
            let mut parts = current.split('.');
            let major = parts.next().unwrap_or("0");
            let minor = parts.next().unwrap_or("0");
            let patch = parts.next().unwrap_or("0").split('-').next().unwrap_or("0");
            let patch: u64 = patch.parse().unwrap_or(0);
            format!("{major}.{minor}.{}", patch + 1)
        }

        // The update checker only accepts the asset matching the host target, so the mock
        // release has to advertise the platform's real artifact name.
        static ASSET: LazyLock<String> = LazyLock::new(|| {
            let name = if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
                "windows-arm64.msi"
            } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
                "windows-x86_64.msi"
            } else {
                "macos-arm64.dmg"
            };
            format!("yania-{}-{name}", mock_version())
        });

        fn full(
            status: StatusCode,
            bytes: impl Into<Bytes>,
        ) -> Response<BoxBody<Bytes, Infallible>> {
            Response::builder()
                .status(status)
                .header("content-type", "application/octet-stream")
                .body(
                    Full::new(bytes.into())
                        .map_err(|never| match never {})
                        .boxed(),
                )
                .unwrap()
        }

        fn slow_body(bytes: Vec<u8>) -> BoxBody<Bytes, Infallible> {
            let stream = futures::stream::once(async move {
                tokio::time::sleep(Duration::from_secs(2)).await;
                Ok::<_, Infallible>(Frame::data(Bytes::from(bytes)))
            });
            BodyExt::boxed(StreamBody::new(stream))
        }

        struct Mock {
            addr: SocketAddr,
            task: tokio::task::JoinHandle<()>,
            requests: Arc<Mutex<usize>>,
        }

        impl Drop for Mock {
            fn drop(&mut self) {
                self.task.abort();
            }
        }

        async fn start_mock(mode: &'static str, payload: &'static [u8]) -> Mock {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let requests = Arc::new(Mutex::new(0usize));
            let counter = Arc::clone(&requests);
            let task = tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let counter = Arc::clone(&counter);
                    tokio::spawn(async move {
                        let service = service_fn(move |req: Request<Incoming>| {
                            let counter = Arc::clone(&counter);
                            async move { respond(req, counter, mode, payload, addr).await }
                        });
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), service)
                            .await;
                    });
                }
            });
            Mock {
                addr,
                task,
                requests,
            }
        }

        async fn respond(
            req: Request<Incoming>,
            counter: Arc<Mutex<usize>>,
            mode: &'static str,
            payload: &'static [u8],
            addr: SocketAddr,
        ) -> Result<Response<BoxBody<Bytes, Infallible>>, Infallible> {
            *counter.lock().unwrap() += 1;
            let base = format!("http://{addr}");
            let path = req.uri().path().to_string();
            let hash = match mode {
                "tampered" => "0".repeat(64),
                _ => test_sha256(payload),
            };
            let sums = match mode {
                "missing-sums" => format!("{}  some-other-file.dmg\n", test_sha256(payload)),
                _ => format!("{hash}  {}\n", ASSET.as_str()),
            };
            let response = match path.as_str() {
                p if p.ends_with("/releases/latest") => {
                    let version = mock_version();
                    let body = json!({
                        "tag_name": format!("v{version}"),
                        "name": format!("Yania {version}"),
                        "body": "release notes",
                        "draft": false,
                        "prerelease": false,
                        "published_at": "2026-01-01T00:00:00Z",
                        "assets": [
                            {
                                "name": ASSET.as_str(),
                                "browser_download_url": format!("{base}/download/{}", ASSET.as_str()),
                                "size": payload.len(),
                            },
                            {
                                "name": "SHA256SUMS.txt",
                                "browser_download_url": format!("{base}/download/SHA256SUMS.txt"),
                                "size": sums.len(),
                            }
                        ]
                    })
                    .to_string();
                    full(StatusCode::OK, body)
                }
                "/download/SHA256SUMS.txt" => full(StatusCode::OK, sums.into_bytes()),
                p if p == format!("/download/{}", ASSET.as_str()) => {
                    if mode == "slow" {
                        Response::builder()
                            .status(StatusCode::OK)
                            .header("content-length", payload.len().to_string())
                            .body(slow_body(payload.to_vec()))
                            .unwrap()
                    } else {
                        full(StatusCode::OK, payload.to_vec())
                    }
                }
                "/redirect-evil" => Response::builder()
                    .status(StatusCode::FOUND)
                    .header("location", "http://evil.example/payload")
                    .body(
                        Full::new(Bytes::new())
                            .map_err(|never| match never {})
                            .boxed(),
                    )
                    .unwrap(),
                "/redirect-http-github" => Response::builder()
                    .status(StatusCode::FOUND)
                    .header("location", "http://github.com/payload")
                    .body(
                        Full::new(Bytes::new())
                            .map_err(|never| match never {})
                            .boxed(),
                    )
                    .unwrap(),
                _ => full(StatusCode::NOT_FOUND, Bytes::new()),
            };
            Ok(response)
        }

        fn test_sha256(bytes: &[u8]) -> String {
            let digest = Sha256::digest(bytes);
            let mut out = String::with_capacity(64);
            for byte in digest {
                out.push_str(&format!("{byte:02x}"));
            }
            out
        }

        fn update_info(mock: &Mock) -> UpdateInfo {
            let version = mock_version();
            UpdateInfo {
                version: version.clone(),
                current_version: "0.1.0".into(),
                release_name: format!("Yania {version}"),
                notes: "release notes".into(),
                asset_name: ASSET.clone(),
                download_url: format!("http://{}/download/{}", mock.addr, ASSET.as_str()),
                sha256_url: Some(format!("http://{}/download/SHA256SUMS.txt", mock.addr)),
                asset_size: Some(PAYLOAD.len() as u64),
                published_at: None,
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn check_download_progress_checksum_and_cache_reuse() {
            let mock = start_mock("ok", PAYLOAD).await;
            let mut cfg = UpdateConfig::default();
            cfg.repo = "v39lfy/yania".into();
            let info = check_for_update_with_base(&cfg, &format!("http://{}", mock.addr), true)
                .await
                .unwrap()
                .expect("a newer release is detected");
            assert_eq!(info.version, mock_version());
            assert_eq!(info.current_version, current_version_string());
            assert_eq!(info.asset_name, *ASSET);
            assert!(info.sha256_url.is_some());

            let temp = tempfile::tempdir().unwrap();
            let progress: Arc<Mutex<Vec<(u64, Option<u64>)>>> = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&progress);
            let path = download_update_for_test(
                &info,
                temp.path(),
                None,
                CancellationToken::new(),
                move |downloaded, total| sink.lock().unwrap().push((downloaded, total)),
            )
            .await
            .unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), PAYLOAD);
            assert!(
                !path
                    .with_file_name(format!("{}.part", ASSET.as_str()))
                    .exists()
            );
            assert!(
                !progress.lock().unwrap().is_empty(),
                "streaming reports progress"
            );
            assert_eq!(
                progress.lock().unwrap().last().unwrap().0,
                PAYLOAD.len() as u64
            );

            // A second call reuses the verified cache without downloading again.
            let requests_before = *mock.requests.lock().unwrap();
            let progress: Arc<Mutex<Vec<(u64, Option<u64>)>>> = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&progress);
            let cached = download_update_for_test(
                &info,
                temp.path(),
                None,
                CancellationToken::new(),
                move |downloaded, total| sink.lock().unwrap().push((downloaded, total)),
            )
            .await
            .unwrap();
            assert_eq!(cached, path);
            assert_eq!(
                progress.lock().unwrap().last().unwrap().0,
                PAYLOAD.len() as u64
            );
            let requests_after = *mock.requests.lock().unwrap();
            assert_eq!(
                requests_after - requests_before,
                1,
                "cache reuse still fetches SHA256SUMS exactly once"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn tampered_payload_fails_checksum_and_removes_part_file() {
            let mock = start_mock("tampered", PAYLOAD).await;
            let info = update_info(&mock);
            let temp = tempfile::tempdir().unwrap();
            let err = download_update_for_test(
                &info,
                temp.path(),
                None,
                CancellationToken::new(),
                |_, _| {},
            )
            .await
            .unwrap_err();
            assert!(matches!(err, UpdateError::ChecksumMismatch), "{err}");
            let dir = temp.path().join(mock_version());
            assert!(!dir.join(format!("{}.part", ASSET.as_str())).exists());
            assert!(!dir.join(ASSET.as_str()).exists());
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn missing_checksum_entry_is_refused() {
            let mock = start_mock("missing-sums", PAYLOAD).await;
            let info = update_info(&mock);
            let temp = tempfile::tempdir().unwrap();
            let err = download_update_for_test(
                &info,
                temp.path(),
                None,
                CancellationToken::new(),
                |_, _| {},
            )
            .await
            .unwrap_err();
            assert!(matches!(err, UpdateError::MissingChecksum), "{err}");
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn cancellation_removes_the_part_file() {
            let mock = start_mock("slow", PAYLOAD).await;
            let info = update_info(&mock);
            let temp = tempfile::tempdir().unwrap();
            let cancel = CancellationToken::new();
            let temp_path = temp.path().to_path_buf();
            let canceller = cancel.clone();
            let download = tokio::spawn(async move {
                download_update_for_test(&info, &temp_path, None, canceller, |_, _| {}).await
            });

            // Wait until the `.part` file exists, then cancel while the server is still holding
            // the body back.
            let part = temp
                .path()
                .join(mock_version())
                .join(format!("{}.part", ASSET.as_str()));
            for _ in 0..100 {
                if part.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(part.exists(), "the download starts writing to .part");
            cancel.cancel();
            let err = download.await.unwrap().unwrap_err();
            assert!(matches!(err, UpdateError::Cancelled), "{err}");
            assert!(!part.exists(), "cancellation cleans up the .part file");
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn redirects_to_non_github_or_plain_http_are_blocked() {
            let mock = start_mock("ok", PAYLOAD).await;
            let temp = tempfile::tempdir().unwrap();
            for route in ["redirect-evil", "redirect-http-github"] {
                let info = UpdateInfo {
                    version: mock_version(),
                    current_version: "0.1.0".into(),
                    release_name: String::new(),
                    notes: String::new(),
                    asset_name: ASSET.clone(),
                    download_url: format!("http://{}/{route}", mock.addr),
                    sha256_url: Some(format!("http://{}/download/SHA256SUMS.txt", mock.addr)),
                    asset_size: None,
                    published_at: None,
                };
                let err = download_update_for_test(
                    &info,
                    temp.path(),
                    None,
                    CancellationToken::new(),
                    |_, _| {},
                )
                .await
                .unwrap_err();
                assert!(
                    matches!(err, UpdateError::Download(_)),
                    "{route} must be rejected, got {err}"
                );
            }
        }
    }
}
