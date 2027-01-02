//! Checks GitHub Releases for a newer application version and downloads release
//! installers when the user explicitly asks for one.
//!
//! The application never checks for or downloads updates silently. Update
//! checks only fetch metadata unless the user triggers a download, and
//! downloaded installers are verified against the release's SHA-256 checksums
//! before they are saved. The application never executes an installer.

use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use futures_util::StreamExt;
use reqwest::header::{ACCEPT, ETAG, IF_NONE_MATCH, USER_AGENT};
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::Notify;
use url::Url;

const LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/dragneelfps/screenshot-uploader/releases/latest";
const RELEASE_PATH_PREFIX: &str = "/dragneelfps/screenshot-uploader/releases/";
const RELEASE_DOWNLOAD_PATH_PREFIX: &str = "/dragneelfps/screenshot-uploader/releases/download/";
const CHECKSUM_ASSET_NAME: &str = "SHA256SUMS.txt";
const PRIVACY_POLICY_URL: &str =
    "https://github.com/dragneelfps/screenshot-uploader/blob/main/PRIVACY.md";
const CHECK_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const CHECKSUM_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_CHECKSUM_BYTES: usize = 64 * 1024;
const MAX_UPDATE_DOWNLOAD_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Generic User-Agent for release checks so background pings do not disclose
/// the installed application version.
pub const UPDATE_CHECK_USER_AGENT: &str = "ScreenshotUploader-UpdateCheck";
pub const UPDATE_STARTUP_DELAY: Duration = Duration::from_secs(5);
pub const UPDATE_TOGGLE_DELAY: Duration = Duration::from_secs(1);
pub const UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
pub const UPDATE_CHECK_JITTER: Duration = Duration::from_secs(2 * 60 * 60);

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStatus {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub release_url: String,
    pub installer_name: Option<String>,
    pub download_size: Option<u64>,
    #[serde(skip_serializing)]
    pub download_url: Option<String>,
    #[serde(skip_serializing)]
    pub checksum_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UpdateDownloadProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DownloadedUpdate {
    pub version: String,
    pub file_name: String,
    pub path: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Version {
    major: u64,
    minor: u64,
    patch: u64,
}

impl Version {
    fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        let value = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);
        let mut parts = value.split('.');
        let (Some(major), Some(minor), Some(patch), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            bail!("unsupported version '{raw}'");
        };
        Ok(Self {
            major: parse_component(major, raw)?,
            minor: parse_component(minor, raw)?,
            patch: parse_component(patch, raw)?,
        })
    }
}

impl fmt::Display for Version {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

fn parse_component(value: &str, whole: &str) -> Result<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        bail!("unsupported version '{whole}'");
    }
    value
        .parse::<u64>()
        .with_context(|| format!("unsupported version '{whole}'"))
}

#[derive(Debug, Deserialize)]
struct ReleaseResponse {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Deserialize)]
struct ReleaseAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateCheckResponse {
    /// `None` when GitHub answered `304 Not Modified`; callers reuse the cached status.
    pub status: Option<UpdateStatus>,
    pub etag: Option<String>,
    pub not_modified: bool,
}

pub async fn check_for_updates(
    http: &Client,
    current_version: &str,
    etag: Option<&str>,
) -> Result<UpdateCheckResponse> {
    check_for_updates_at(http, LATEST_RELEASE_API, current_version, etag).await
}

async fn check_for_updates_at(
    http: &Client,
    url: &str,
    current_version: &str,
    etag: Option<&str>,
) -> Result<UpdateCheckResponse> {
    let mut request = http
        .get(url)
        .header(ACCEPT, "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .header(USER_AGENT, UPDATE_CHECK_USER_AGENT)
        .timeout(CHECK_TIMEOUT);
    if let Some(etag) = etag.map(str::trim).filter(|value| !value.is_empty()) {
        request = request.header(IF_NONE_MATCH, etag);
    }
    let response = request
        .send()
        .await
        .context("contact GitHub for the latest release")?;
    let status = response.status();
    let response_etag = response
        .headers()
        .get(ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    // GitHub does not count conditional 304 responses against the API rate
    // limit, so avoid reading or decoding a body for them.
    if status == StatusCode::NOT_MODIFIED {
        return interpret_response(status, response_etag, &[], current_version, etag);
    }
    let bytes = response
        .bytes()
        .await
        .context("read GitHub release response")?;
    interpret_response(status, response_etag, &bytes, current_version, etag)
}

fn interpret_response(
    status: StatusCode,
    response_etag: Option<String>,
    body: &[u8],
    current_version: &str,
    requested_etag: Option<&str>,
) -> Result<UpdateCheckResponse> {
    if status == StatusCode::NOT_MODIFIED {
        let etag = response_etag.or_else(|| requested_etag.map(str::to_owned));
        return Ok(UpdateCheckResponse {
            status: None,
            etag,
            not_modified: true,
        });
    }
    if status.is_success() {
        let status = parse_latest_release(body, current_version)?;
        return Ok(UpdateCheckResponse {
            status: Some(status),
            etag: response_etag,
            not_modified: false,
        });
    }
    if status == StatusCode::NOT_FOUND {
        bail!(
            "No published GitHub release was found. Check that the repository is public and has a release."
        );
    }
    if status == StatusCode::FORBIDDEN || status == StatusCode::TOO_MANY_REQUESTS {
        bail!(
            "GitHub rejected or rate-limited the update check (HTTP {}). Try again later.",
            status.as_u16()
        );
    }
    bail!("GitHub update check failed (HTTP {}).", status.as_u16())
}

fn parse_latest_release(bytes: &[u8], current_version: &str) -> Result<UpdateStatus> {
    let release: ReleaseResponse =
        serde_json::from_slice(bytes).context("decode GitHub release response")?;
    if release.draft || release.prerelease {
        bail!("The latest GitHub release is not a published stable release.");
    }
    validate_release_url(&release.html_url)?;
    let current = Version::parse(current_version)
        .with_context(|| format!("invalid current version '{current_version}'"))?;
    let latest = Version::parse(&release.tag_name).with_context(|| {
        format!(
            "latest GitHub release tag '{}' is not a supported version",
            release.tag_name
        )
    })?;
    let installer_name = format!("Screenshot-Uploader-Setup-{latest}.exe");
    let mut download_url = None;
    let mut download_size = None;
    let mut checksum_url = None;
    for asset in &release.assets {
        if asset.name == installer_name {
            validate_release_asset_url(&asset.browser_download_url, &asset.name)?;
            download_url = Some(asset.browser_download_url.clone());
            download_size = asset.size.filter(|size| *size > 0);
        } else if asset.name == CHECKSUM_ASSET_NAME {
            validate_release_asset_url(&asset.browser_download_url, &asset.name)?;
            checksum_url = Some(asset.browser_download_url.clone());
        }
    }
    Ok(UpdateStatus {
        current_version: current.to_string(),
        latest_version: latest.to_string(),
        update_available: latest > current,
        release_url: release.html_url,
        installer_name: download_url.as_ref().map(|_| installer_name),
        download_size,
        download_url,
        checksum_url,
    })
}

fn validate_github_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).context("invalid release URL")?;
    if url.scheme() != "https" {
        bail!("release link must use HTTPS");
    }
    if url.host_str() != Some("github.com") {
        bail!("release link must point to github.com");
    }
    if url.port().is_some() || !url.username().is_empty() || url.password().is_some() {
        bail!("release link must be a standard github.com URL");
    }
    Ok(url)
}

fn validate_release_url(raw: &str) -> Result<()> {
    let url = validate_github_url(raw)?;
    if !url.path().starts_with(RELEASE_PATH_PREFIX) {
        bail!("release link does not point to this project's GitHub releases");
    }
    Ok(())
}

fn validate_release_asset_url(raw: &str, expected_name: &str) -> Result<()> {
    let url = validate_github_url(raw)?;
    if url.query().is_some() || url.fragment().is_some() {
        bail!("release asset link must not include a query or fragment");
    }
    let Some(rest) = url.path().strip_prefix(RELEASE_DOWNLOAD_PATH_PREFIX) else {
        bail!("release asset link does not point to this project's GitHub releases");
    };
    let mut segments = rest.split('/');
    let (Some(tag), Some(name), None) = (segments.next(), segments.next(), segments.next()) else {
        bail!("release asset link has an unexpected path");
    };
    if tag.is_empty() || name != expected_name {
        bail!("release asset link does not point to the expected asset");
    }
    Ok(())
}

pub fn open_release_page(raw: &str) -> Result<()> {
    validate_release_url(raw)?;
    open::that(raw).with_context(|| format!("open {raw} in default browser"))?;
    Ok(())
}

pub fn open_privacy_policy() -> Result<()> {
    open::that(PRIVACY_POLICY_URL)
        .with_context(|| format!("open {PRIVACY_POLICY_URL} in default browser"))?;
    Ok(())
}

fn installer_asset_name(version: &str) -> String {
    format!("Screenshot-Uploader-Setup-{version}.exe")
}

fn parse_checksum(content: &str, file_name: &str) -> Result<String> {
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let (Some(hash), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let name = name.strip_prefix('*').unwrap_or(name);
        if name != file_name {
            continue;
        }
        if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            bail!("invalid SHA-256 checksum for {file_name}");
        }
        return Ok(hash.to_ascii_lowercase());
    }
    bail!("{CHECKSUM_ASSET_NAME} does not contain a checksum for {file_name}")
}

struct DownloadSource<'a> {
    version: &'a str,
    installer_name: &'a str,
    download_url: &'a str,
    checksum_url: &'a str,
    expected_size: Option<u64>,
}

pub async fn download_update<P>(
    http: &Client,
    status: &UpdateStatus,
    destination_dir: &Path,
    progress: P,
) -> Result<DownloadedUpdate>
where
    P: FnMut(UpdateDownloadProgress) + Send,
{
    if !status.update_available {
        bail!("Screenshot Uploader is already up to date.");
    }
    let expected_name = installer_asset_name(&status.latest_version);
    let installer_name = status.installer_name.as_deref().ok_or_else(|| {
        anyhow!(
            "Release v{} does not include a downloadable Windows installer.",
            status.latest_version
        )
    })?;
    if installer_name != expected_name {
        bail!("Release installer name did not match the latest version.");
    }
    let download_url = status.download_url.as_deref().ok_or_else(|| {
        anyhow!(
            "Release v{} does not include an installer download.",
            status.latest_version
        )
    })?;
    validate_release_asset_url(download_url, installer_name)?;
    let checksum_url = status.checksum_url.as_deref().ok_or_else(|| {
        anyhow!(
            "Release v{} does not include {CHECKSUM_ASSET_NAME}.",
            status.latest_version
        )
    })?;
    validate_release_asset_url(checksum_url, CHECKSUM_ASSET_NAME)?;
    let source = DownloadSource {
        version: &status.latest_version,
        installer_name,
        download_url,
        checksum_url,
        expected_size: status.download_size,
    };
    download_update_from_source(http, &source, destination_dir, progress).await
}

async fn download_update_from_source<P>(
    http: &Client,
    source: &DownloadSource<'_>,
    destination_dir: &Path,
    mut progress: P,
) -> Result<DownloadedUpdate>
where
    P: FnMut(UpdateDownloadProgress) + Send,
{
    let checksum_response = http
        .get(source.checksum_url)
        .header(USER_AGENT, UPDATE_CHECK_USER_AGENT)
        .timeout(CHECKSUM_TIMEOUT)
        .send()
        .await
        .context("download release checksums")?;
    let checksum_status = checksum_response.status();
    if !checksum_status.is_success() {
        bail!(
            "GitHub returned HTTP {} for {CHECKSUM_ASSET_NAME}.",
            checksum_status.as_u16()
        );
    }
    if checksum_response
        .content_length()
        .is_some_and(|len| len > MAX_CHECKSUM_BYTES as u64)
    {
        bail!("{CHECKSUM_ASSET_NAME} is unexpectedly large.");
    }
    let checksum_bytes = checksum_response
        .bytes()
        .await
        .context("read release checksums")?;
    if checksum_bytes.len() > MAX_CHECKSUM_BYTES {
        bail!("{CHECKSUM_ASSET_NAME} is unexpectedly large.");
    }
    let checksum_text =
        std::str::from_utf8(&checksum_bytes).context("decode release checksums as UTF-8")?;
    let expected_hash = parse_checksum(checksum_text, source.installer_name)?;

    let response = http
        .get(source.download_url)
        .header(USER_AGENT, UPDATE_CHECK_USER_AGENT)
        .timeout(DOWNLOAD_TIMEOUT)
        .send()
        .await
        .context("start update download")?;
    let response_status = response.status();
    if !response_status.is_success() {
        bail!(
            "GitHub returned HTTP {} while downloading the update.",
            response_status.as_u16()
        );
    }
    let expected_size = source.expected_size.or_else(|| response.content_length());
    if expected_size.is_some_and(|size| size > MAX_UPDATE_DOWNLOAD_BYTES) {
        bail!("Update installer is too large to download safely.");
    }

    tokio::fs::create_dir_all(destination_dir)
        .await
        .with_context(|| format!("create download directory {}", destination_dir.display()))?;
    let temp_name = format!(".{}.{}.part", source.installer_name, uuid::Uuid::new_v4());
    let temp_path = destination_dir.join(temp_name);
    progress(UpdateDownloadProgress {
        downloaded_bytes: 0,
        total_bytes: expected_size,
    });
    let download_result: Result<(u64, String)> = async {
        let mut file = tokio::fs::File::create(&temp_path)
            .await
            .context("create temporary update file")?;
        let mut stream = response.bytes_stream();
        let mut hasher = Sha256::new();
        let mut downloaded: u64 = 0;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("read update installer")?;
            downloaded += chunk.len() as u64;
            if downloaded > MAX_UPDATE_DOWNLOAD_BYTES
                || expected_size.is_some_and(|size| downloaded > size)
            {
                bail!("Update download exceeded its expected size.");
            }
            hasher.update(&chunk);
            file.write_all(&chunk)
                .await
                .context("write update installer")?;
            progress(UpdateDownloadProgress {
                downloaded_bytes: downloaded,
                total_bytes: expected_size,
            });
        }
        file.flush().await.context("save update installer")?;
        file.sync_all().await.context("save update installer")?;
        Ok((downloaded, hex::encode(hasher.finalize())))
    }
    .await;
    let (bytes, actual_hash) = match download_result {
        Ok(result) => result,
        Err(err) => {
            let _ = tokio::fs::remove_file(&temp_path).await;
            return Err(err);
        }
    };
    if expected_hash != actual_hash {
        let _ = tokio::fs::remove_file(&temp_path).await;
        bail!("Downloaded update failed SHA-256 verification.");
    }
    if let Some(expected_size) = expected_size
        && bytes != expected_size
    {
        let _ = tokio::fs::remove_file(&temp_path).await;
        bail!("Update download was incomplete (received {bytes} of {expected_size} bytes).");
    }
    let final_path = unique_download_path(destination_dir, source.installer_name);
    if let Err(err) = tokio::fs::rename(&temp_path, &final_path).await {
        let _ = tokio::fs::remove_file(&temp_path).await;
        return Err(anyhow::Error::new(err)
            .context(format!("save update installer to {}", final_path.display())));
    }
    progress(UpdateDownloadProgress {
        downloaded_bytes: bytes,
        total_bytes: Some(bytes),
    });
    let file_name = final_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(source.installer_name)
        .to_owned();
    Ok(DownloadedUpdate {
        version: source.version.to_owned(),
        file_name,
        path: final_path.to_string_lossy().into_owned(),
        bytes,
    })
}

fn unique_download_path(directory: &Path, file_name: &str) -> PathBuf {
    let candidate = directory.join(file_name);
    if !candidate.exists() {
        return candidate;
    }
    let path = Path::new(file_name);
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or(file_name);
    let extension = path.extension().and_then(|value| value.to_str());
    for index in 1u32.. {
        let name = match extension {
            Some(extension) => format!("{stem} ({index}).{extension}"),
            None => format!("{stem} ({index})"),
        };
        let candidate = directory.join(name);
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!("unique download path loop is unbounded");
}

pub fn open_update_folder(directory: &Path) -> Result<()> {
    std::fs::create_dir_all(directory)
        .with_context(|| format!("create download directory {}", directory.display()))?;
    open::that(directory)
        .with_context(|| format!("open {} in file manager", directory.display()))?;
    Ok(())
}

/// Returns a check interval near 24 hours with up to two hours of jitter on
/// either side. The seed keeps the calculation deterministic for tests.
pub fn jittered_update_interval(seed: u64) -> Duration {
    let base_secs = UPDATE_CHECK_INTERVAL.as_secs() as i64;
    let jitter_secs = UPDATE_CHECK_JITTER.as_secs() as i64;
    let span = (jitter_secs * 2 + 1) as u64;
    let offset = (splitmix64(seed) % span) as i64 - jitter_secs;
    Duration::from_secs((base_secs + offset) as u64)
}

pub fn scheduler_jitter_seed() -> u64 {
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    time ^ (u64::from(std::process::id()).rotate_left(32))
}

fn splitmix64(mut value: u64) -> u64 {
    value = value.wrapping_add(0x9e37_79b9_7f4a_7c15);
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

/// Runs the background automatic update-check loop. The loop waits for the
/// short startup delay when enabled, then rechecks around once a day. Toggling
/// the setting wakes it immediately: off pauses automatic checks while keeping
/// manual checks available, and on triggers a prompt check.
pub async fn run_update_scheduler<E, I, C, Fut>(
    wake: Arc<Notify>,
    startup_delay: Duration,
    toggle_delay: Duration,
    mut enabled: E,
    mut next_interval: I,
    mut check: C,
) where
    E: FnMut() -> bool,
    I: FnMut() -> Duration,
    C: FnMut() -> Fut,
    Fut: Future<Output = ()>,
{
    let mut initial = true;
    let mut prompted = false;
    loop {
        if !enabled() {
            initial = false;
            wake.notified().await;
            prompted = true;
            continue;
        }
        let delay = if initial {
            initial = false;
            startup_delay
        } else if prompted {
            prompted = false;
            toggle_delay
        } else {
            next_interval()
        };
        tokio::select! {
            _ = wake.notified() => {
                prompted = true;
            }
            _ = tokio::time::sleep(delay) => {
                if enabled() {
                    check().await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn release_json(tag: &str, draft: bool, prerelease: bool) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "tag_name": tag,
            "html_url": "https://github.com/dragneelfps/screenshot-uploader/releases/tag/v0.5.0",
            "draft": draft,
            "prerelease": prerelease,
        }))
        .unwrap()
    }

    #[test]
    fn reports_newer_release_with_and_without_v_prefix() {
        let prefixed =
            parse_latest_release(&release_json("v0.5.0", false, false), "0.4.1").unwrap();
        assert!(prefixed.update_available);
        assert_eq!(prefixed.current_version, "0.4.1");
        assert_eq!(prefixed.latest_version, "0.5.0");
        assert_eq!(
            prefixed.release_url,
            "https://github.com/dragneelfps/screenshot-uploader/releases/tag/v0.5.0"
        );

        let plain = parse_latest_release(&release_json("0.5.0", false, false), "0.4.1").unwrap();
        assert!(plain.update_available);
        assert_eq!(plain.latest_version, "0.5.0");
    }

    #[test]
    fn treats_equal_or_older_versions_as_up_to_date() {
        let equal = parse_latest_release(&release_json("v0.4.1", false, false), "0.4.1").unwrap();
        assert!(!equal.update_available);

        let older = parse_latest_release(&release_json("v0.4.0", false, false), "0.4.1").unwrap();
        assert!(!older.update_available);
        assert_eq!(older.latest_version, "0.4.0");
    }

    #[test]
    fn compares_semver_components_numerically() {
        let newer = parse_latest_release(&release_json("v0.4.10", false, false), "0.4.9").unwrap();
        assert!(newer.update_available);

        let newer_minor =
            parse_latest_release(&release_json("v0.10.0", false, false), "0.9.9").unwrap();
        assert!(newer_minor.update_available);
    }

    #[test]
    fn rejects_invalid_versions_and_malformed_json() {
        for tag in ["nightly", "v1.2", "1.2.3-beta", "1.2.3.4", "1.+2.3"] {
            assert!(
                parse_latest_release(&release_json(tag, false, false), "0.4.1").is_err(),
                "tag {tag} should be rejected"
            );
        }
        assert!(parse_latest_release(&release_json("v0.5.0", false, false), "bad").is_err());
        assert!(parse_latest_release(b"{not json", "0.4.1").is_err());
    }

    #[test]
    fn rejects_draft_and_prerelease_releases() {
        assert!(parse_latest_release(&release_json("v0.5.0", true, false), "0.4.1").is_err());
        assert!(parse_latest_release(&release_json("v0.5.0", false, true), "0.4.1").is_err());
    }

    #[test]
    fn validates_release_urls() {
        assert!(
            validate_release_url(
                "https://github.com/dragneelfps/screenshot-uploader/releases/tag/v0.5.0"
            )
            .is_ok()
        );
        for url in [
            "http://github.com/dragneelfps/screenshot-uploader/releases/tag/v0.5.0",
            "https://evil.example/dragneelfps/screenshot-uploader/releases/tag/v0.5.0",
            "https://github.com/other/repo/releases/tag/v0.5.0",
            "https://github.com/dragneelfps/screenshot-uploader/issues/1",
            "https://user@github.com/dragneelfps/screenshot-uploader/releases/tag/v0.5.0",
            "javascript:alert(1)",
        ] {
            assert!(validate_release_url(url).is_err(), "URL should fail: {url}");
        }
    }

    #[test]
    fn conditional_response_parsing_handles_etag_and_not_modified() {
        let not_modified = interpret_response(
            StatusCode::NOT_MODIFIED,
            Some("\"etag-2\"".into()),
            &[],
            "0.4.1",
            Some("\"etag-1\""),
        )
        .unwrap();
        assert!(not_modified.not_modified);
        assert!(not_modified.status.is_none());
        assert_eq!(not_modified.etag.as_deref(), Some("\"etag-2\""));

        let fallback_etag = interpret_response(
            StatusCode::NOT_MODIFIED,
            None,
            &[],
            "0.4.1",
            Some("\"etag-1\""),
        )
        .unwrap();
        assert_eq!(fallback_etag.etag.as_deref(), Some("\"etag-1\""));

        let fresh = interpret_response(
            StatusCode::OK,
            Some("\"etag-3\"".into()),
            &release_json("v0.5.0", false, false),
            "0.4.1",
            Some("\"etag-2\""),
        )
        .unwrap();
        assert!(!fresh.not_modified);
        assert_eq!(fresh.etag.as_deref(), Some("\"etag-3\""));
        assert!(
            fresh
                .status
                .as_ref()
                .is_some_and(|status| status.update_available)
        );

        assert!(interpret_response(StatusCode::NOT_FOUND, None, &[], "0.4.1", None).is_err());
        assert!(
            interpret_response(StatusCode::TOO_MANY_REQUESTS, None, &[], "0.4.1", None).is_err()
        );
    }

    fn spawn_single_http_response(
        response: String,
    ) -> (
        String,
        std::sync::mpsc::Receiver<String>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = stream.read(&mut chunk).unwrap_or(0);
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..read]);
            }
            let _ = sender.send(String::from_utf8_lossy(&request).into_owned());
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        });
        (
            format!("http://{address}/releases/latest"),
            receiver,
            handle,
        )
    }

    #[tokio::test]
    async fn check_for_updates_sends_conditional_generic_request_and_parses_etag() {
        let body = String::from_utf8(release_json("v9.9.9", false, false)).unwrap();
        let response = format!(
            "HTTP/1.1 200 OK\r\nETag: \"etag-new\"\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let (url, requests, handle) = spawn_single_http_response(response);
        let http = Client::builder()
            .user_agent(format!("ScreenshotUploader/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap();
        let result = check_for_updates_at(&http, &url, "0.5.7", Some("\"etag-old\""))
            .await
            .unwrap();
        assert!(!result.not_modified);
        assert_eq!(result.etag.as_deref(), Some("\"etag-new\""));
        let status = result.status.unwrap();
        assert_eq!(status.latest_version, "9.9.9");
        assert!(status.update_available);

        let request = requests
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .to_ascii_lowercase();
        assert!(request.contains("if-none-match: \"etag-old\""));
        assert!(request.contains(&format!(
            "user-agent: {}",
            UPDATE_CHECK_USER_AGENT.to_ascii_lowercase()
        )));
        assert!(!request.contains(env!("CARGO_PKG_VERSION")));
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn check_for_updates_treats_not_modified_as_success() {
        let response =
            "HTTP/1.1 304 Not Modified\r\nETag: \"etag-same\"\r\nConnection: close\r\n\r\n";
        let (url, requests, handle) = spawn_single_http_response(response.to_owned());
        let http = Client::new();
        let result = check_for_updates_at(&http, &url, "0.5.7", Some("\"etag-same\""))
            .await
            .unwrap();
        assert!(result.not_modified);
        assert!(result.status.is_none());
        assert_eq!(result.etag.as_deref(), Some("\"etag-same\""));
        let request = requests
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .to_ascii_lowercase();
        assert!(request.contains("if-none-match: \"etag-same\""));
        handle.join().unwrap();
    }

    #[test]
    fn jittered_update_interval_stays_within_two_hours_of_a_day() {
        let base = UPDATE_CHECK_INTERVAL.as_secs();
        let jitter = UPDATE_CHECK_JITTER.as_secs();
        let mut distinct = std::collections::HashSet::new();
        for seed in 0..2000u64 {
            let seconds = jittered_update_interval(seed).as_secs();
            assert!(
                (base - jitter..=base + jitter).contains(&seconds),
                "seed {seed} produced {seconds}s"
            );
            distinct.insert(seconds);
        }
        assert_eq!(jittered_update_interval(42), jittered_update_interval(42));
        assert!(distinct.len() > 1);
    }

    #[test]
    fn selects_and_validates_installer_and_checksum_assets() {
        let release = serde_json::to_vec(&json!({
            "tag_name": "v0.5.8",
            "html_url": "https://github.com/dragneelfps/screenshot-uploader/releases/tag/v0.5.8",
            "assets": [
                {
                    "name": "Screenshot-Uploader-Setup-0.5.8.exe",
                    "browser_download_url": "https://github.com/dragneelfps/screenshot-uploader/releases/download/v0.5.8/Screenshot-Uploader-Setup-0.5.8.exe",
                    "size": 42_000_000
                },
                {
                    "name": "SHA256SUMS.txt",
                    "browser_download_url": "https://github.com/dragneelfps/screenshot-uploader/releases/download/v0.5.8/SHA256SUMS.txt",
                    "size": 120
                }
            ]
        }))
        .unwrap();
        let status = parse_latest_release(&release, "0.5.7").unwrap();
        assert_eq!(
            status.installer_name.as_deref(),
            Some("Screenshot-Uploader-Setup-0.5.8.exe")
        );
        assert_eq!(status.download_size, Some(42_000_000));
        assert_eq!(
            status.download_url.as_deref(),
            Some(
                "https://github.com/dragneelfps/screenshot-uploader/releases/download/v0.5.8/Screenshot-Uploader-Setup-0.5.8.exe"
            )
        );
        assert!(status.checksum_url.is_some());

        let malicious = serde_json::to_vec(&json!({
            "tag_name": "v0.5.8",
            "html_url": "https://github.com/dragneelfps/screenshot-uploader/releases/tag/v0.5.8",
            "assets": [{
                "name": "Screenshot-Uploader-Setup-0.5.8.exe",
                "browser_download_url": "https://evil.example/Screenshot-Uploader-Setup-0.5.8.exe",
                "size": 1
            }]
        }))
        .unwrap();
        assert!(parse_latest_release(&malicious, "0.5.7").is_err());

        let wrong_asset = serde_json::to_vec(&json!({
            "tag_name": "v0.5.8",
            "html_url": "https://github.com/dragneelfps/screenshot-uploader/releases/tag/v0.5.8",
            "assets": [{
                "name": "Screenshot-Uploader-Setup-0.5.8.exe",
                "browser_download_url": "https://github.com/dragneelfps/screenshot-uploader/releases/download/v0.5.8/SHA256SUMS.txt",
                "size": 1
            }]
        }))
        .unwrap();
        assert!(parse_latest_release(&wrong_asset, "0.5.7").is_err());

        let without_assets =
            parse_latest_release(&release_json("v0.5.8", false, false), "0.5.7").unwrap();
        assert!(without_assets.installer_name.is_none());
        assert!(without_assets.download_url.is_none());
    }

    #[test]
    fn parses_sha256_checksum_files() {
        let hash = "a".repeat(64);
        let contents = format!(
            "{}  screenshot-uploader-0.5.8.exe\n{hash} *Screenshot-Uploader-Setup-0.5.8.exe\n",
            "b".repeat(64)
        );
        assert_eq!(
            parse_checksum(&contents, "Screenshot-Uploader-Setup-0.5.8.exe").unwrap(),
            hash
        );
        assert!(parse_checksum(&contents, "missing.exe").is_err());
        assert!(
            parse_checksum(
                "not-a-hash  Screenshot-Uploader-Setup-0.5.8.exe",
                "Screenshot-Uploader-Setup-0.5.8.exe"
            )
            .is_err()
        );
    }

    #[test]
    fn picks_a_unique_download_path_without_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("Screenshot-Uploader-Setup-0.5.8.exe");
        std::fs::write(&first, b"existing").unwrap();
        let next = unique_download_path(dir.path(), "Screenshot-Uploader-Setup-0.5.8.exe");
        assert_eq!(
            next.file_name().and_then(|name| name.to_str()),
            Some("Screenshot-Uploader-Setup-0.5.8 (1).exe")
        );
        assert_eq!(std::fs::read(&first).unwrap(), b"existing");
    }

    #[tokio::test]
    async fn downloads_update_after_verifying_sha256() {
        let payload = b"pretend-update-installer-payload";
        let hash = hex::encode(Sha256::digest(payload));
        let checksum_body = format!(
            "{hash}  Screenshot-Uploader-Setup-0.5.8.exe\n{hash}  screenshot-uploader-0.5.8.exe\n"
        );
        let checksum_response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{checksum_body}",
            checksum_body.len()
        );
        let (checksum_url, _, checksum_handle) = spawn_single_http_response(checksum_response);
        let download_response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            payload.len(),
            String::from_utf8_lossy(payload)
        );
        let (download_url, _, download_handle) = spawn_single_http_response(download_response);
        let dir = tempfile::tempdir().unwrap();
        let http = Client::new();
        let source = DownloadSource {
            version: "0.5.8",
            installer_name: "Screenshot-Uploader-Setup-0.5.8.exe",
            download_url: &download_url,
            checksum_url: &checksum_url,
            expected_size: Some(payload.len() as u64),
        };
        let mut progress = Vec::new();
        let downloaded = download_update_from_source(&http, &source, dir.path(), |update| {
            progress.push(update);
        })
        .await
        .unwrap();
        checksum_handle.join().unwrap();
        download_handle.join().unwrap();

        assert_eq!(downloaded.version, "0.5.8");
        assert_eq!(downloaded.file_name, "Screenshot-Uploader-Setup-0.5.8.exe");
        assert_eq!(downloaded.bytes, payload.len() as u64);
        assert_eq!(std::fs::read(&downloaded.path).unwrap(), payload);
        assert_eq!(progress.first().unwrap().downloaded_bytes, 0);
        assert_eq!(
            progress.last().unwrap().downloaded_bytes,
            payload.len() as u64
        );
        let entries = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(entries, 1, "temporary files should be cleaned up");
    }

    #[tokio::test]
    async fn rejects_update_when_checksum_does_not_match() {
        let payload = b"tampered-update-installer-payload";
        let checksum_body = format!("{}  Screenshot-Uploader-Setup-0.5.8.exe\n", "0".repeat(64));
        let checksum_response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{checksum_body}",
            checksum_body.len()
        );
        let (checksum_url, _, checksum_handle) = spawn_single_http_response(checksum_response);
        let download_response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            payload.len(),
            String::from_utf8_lossy(payload)
        );
        let (download_url, _, download_handle) = spawn_single_http_response(download_response);
        let dir = tempfile::tempdir().unwrap();
        let http = Client::new();
        let source = DownloadSource {
            version: "0.5.8",
            installer_name: "Screenshot-Uploader-Setup-0.5.8.exe",
            download_url: &download_url,
            checksum_url: &checksum_url,
            expected_size: Some(payload.len() as u64),
        };
        let error = download_update_from_source(&http, &source, dir.path(), |_| {})
            .await
            .unwrap_err();
        checksum_handle.join().unwrap();
        download_handle.join().unwrap();
        assert!(error.to_string().contains("SHA-256"));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn scheduler_respects_enabled_setting_and_promptly_wakes_on_toggle() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let wake = Arc::new(Notify::new());
        let enabled = Arc::new(AtomicBool::new(false));
        let checks = Arc::new(AtomicUsize::new(0));
        let scheduler = {
            let wake = Arc::clone(&wake);
            let enabled = Arc::clone(&enabled);
            let checks = Arc::clone(&checks);
            tokio::spawn(async move {
                run_update_scheduler(
                    wake,
                    Duration::from_millis(15),
                    Duration::from_millis(5),
                    move || enabled.load(Ordering::SeqCst),
                    || Duration::from_millis(20),
                    move || {
                        let checks = Arc::clone(&checks);
                        async move {
                            checks.fetch_add(1, Ordering::SeqCst);
                        }
                    },
                )
                .await;
            })
        };

        // Disabled from startup: no automatic checks, even past the startup delay.
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(checks.load(Ordering::SeqCst), 0);

        // Enabling wakes the scheduler promptly without waiting for the daily interval.
        enabled.store(true, Ordering::SeqCst);
        wake.notify_one();
        tokio::time::timeout(Duration::from_secs(2), async {
            while checks.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("enabled scheduler should check promptly");

        // The periodic interval runs while enabled.
        tokio::time::timeout(Duration::from_secs(2), async {
            while checks.load(Ordering::SeqCst) < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("enabled scheduler should keep checking on its interval");

        // Disabling pauses automatic checks.
        enabled.store(false, Ordering::SeqCst);
        wake.notify_one();
        tokio::time::sleep(Duration::from_millis(60)).await;
        let stopped_at = checks.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(checks.load(Ordering::SeqCst), stopped_at);

        // Enabling again triggers another prompt check.
        enabled.store(true, Ordering::SeqCst);
        wake.notify_one();
        tokio::time::timeout(Duration::from_secs(2), async {
            while checks.load(Ordering::SeqCst) <= stopped_at {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("re-enabling scheduler should check promptly");

        scheduler.abort();
    }
}
