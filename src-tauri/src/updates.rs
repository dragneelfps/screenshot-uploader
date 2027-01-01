//! Checks GitHub Releases for a newer application version.
//!
//! The application only notifies the user and opens the release page in the
//! default browser; it never downloads or executes an installer.

use std::fmt;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::header::ACCEPT;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use url::Url;

const LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/dragneelfps/screenshot-uploader/releases/latest";
const RELEASE_PATH_PREFIX: &str = "/dragneelfps/screenshot-uploader/releases/";
const CHECK_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStatus {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub release_url: String,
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
}

pub async fn check_for_updates(http: &Client, current_version: &str) -> Result<UpdateStatus> {
    let response = http
        .get(LATEST_RELEASE_API)
        .header(ACCEPT, "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .timeout(CHECK_TIMEOUT)
        .send()
        .await
        .context("contact GitHub for the latest release")?;
    let status = response.status();
    let bytes = response
        .bytes()
        .await
        .context("read GitHub release response")?;
    if status.is_success() {
        return parse_latest_release(&bytes, current_version);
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
    Ok(UpdateStatus {
        current_version: current.to_string(),
        latest_version: latest.to_string(),
        update_available: latest > current,
        release_url: release.html_url,
    })
}

fn validate_release_url(raw: &str) -> Result<()> {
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
    if !url.path().starts_with(RELEASE_PATH_PREFIX) {
        bail!("release link does not point to this project's GitHub releases");
    }
    Ok(())
}

pub fn open_release_page(raw: &str) -> Result<()> {
    validate_release_url(raw)?;
    open::that(raw).with_context(|| format!("open {raw} in default browser"))?;
    Ok(())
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
}
