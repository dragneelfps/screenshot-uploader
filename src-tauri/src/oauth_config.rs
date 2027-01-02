//! Resolves the single Google OAuth application used by this build. End users
//! authenticate their own Google account and never provide client credentials.

use thiserror::Error;

pub const ENV_CLIENT_ID: &str = "SU_GOOGLE_CLIENT_ID";
pub const ENV_CLIENT_SECRET: &str = "SU_GOOGLE_CLIENT_SECRET";

// Captured by rustc at compile time. Build scripts set SU_GOOGLE_CLIENT_ID and
// SU_GOOGLE_CLIENT_SECRET before invoking cargo. These are application
// credentials, not per-user secrets, and are extractable from desktop binaries.
const BUILT_CLIENT_ID: &str = match option_env!("SU_GOOGLE_CLIENT_ID") {
    Some(value) => value,
    None => "",
};
const BUILT_CLIENT_SECRET: &str = match option_env!("SU_GOOGLE_CLIENT_SECRET") {
    Some(value) => value,
    None => "",
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedClient {
    pub client_id: String,
    pub client_secret: String,
    pub source: &'static str,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum OAuthConfigError {
    #[error(
        "this build does not include a Google OAuth client; the application distributor must configure one at build time"
    )]
    NotConfigured,
    #[error("both {0} and {1} must be set")]
    IncompleteEnvironment(&'static str, &'static str),
    #[error("the build has an incomplete Google OAuth client configuration")]
    IncompleteBuild,
    #[error("the stored Google OAuth client configuration is incomplete")]
    IncompleteLegacy,
}

#[cfg(debug_assertions)]
fn runtime_env_overrides() -> (String, String) {
    (
        std::env::var(ENV_CLIENT_ID).unwrap_or_default(),
        std::env::var(ENV_CLIENT_SECRET).unwrap_or_default(),
    )
}

#[cfg(not(debug_assertions))]
fn runtime_env_overrides() -> (String, String) {
    (String::new(), String::new())
}

fn select_runtime_override<'a>(
    debug_build: bool,
    env_id: &'a str,
    env_secret: &'a str,
) -> (&'a str, &'a str) {
    if debug_build {
        (env_id, env_secret)
    } else {
        ("", "")
    }
}

/// Runtime environment overrides are intended for development and are only
/// honored by debug builds. Release builds use compile-time values, and legacy
/// configuration remains a final fallback.
pub fn resolve(
    legacy_client_id: &str,
    legacy_client_secret: &str,
) -> Result<ResolvedClient, OAuthConfigError> {
    let (env_id, env_secret) = runtime_env_overrides();
    let (env_id, env_secret) =
        select_runtime_override(cfg!(debug_assertions), env_id.trim(), env_secret.trim());
    choose(
        env_id,
        env_secret,
        BUILT_CLIENT_ID.trim(),
        BUILT_CLIENT_SECRET.trim(),
        legacy_client_id.trim(),
        legacy_client_secret.trim(),
    )
}

fn choose(
    env_id: &str,
    env_secret: &str,
    built_id: &str,
    built_secret: &str,
    legacy_id: &str,
    legacy_secret: &str,
) -> Result<ResolvedClient, OAuthConfigError> {
    if !env_id.is_empty() || !env_secret.is_empty() {
        if env_id.is_empty() || env_secret.is_empty() {
            return Err(OAuthConfigError::IncompleteEnvironment(
                ENV_CLIENT_ID,
                ENV_CLIENT_SECRET,
            ));
        }
        return Ok(ResolvedClient {
            client_id: env_id.to_owned(),
            client_secret: env_secret.to_owned(),
            source: "environment",
        });
    }
    if !built_id.is_empty() || !built_secret.is_empty() {
        if built_id.is_empty() || built_secret.is_empty() {
            return Err(OAuthConfigError::IncompleteBuild);
        }
        return Ok(ResolvedClient {
            client_id: built_id.to_owned(),
            client_secret: built_secret.to_owned(),
            source: "build",
        });
    }
    if !legacy_id.is_empty() || !legacy_secret.is_empty() {
        if legacy_id.is_empty() || legacy_secret.is_empty() {
            return Err(OAuthConfigError::IncompleteLegacy);
        }
        return Ok(ResolvedClient {
            client_id: legacy_id.to_owned(),
            client_secret: legacy_secret.to_owned(),
            source: "legacy configuration",
        });
    }
    Err(OAuthConfigError::NotConfigured)
}

pub fn is_configured(legacy_client_id: &str, legacy_client_secret: &str) -> bool {
    resolve(legacy_client_id, legacy_client_secret).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precedence_is_env_then_build_then_legacy() {
        let client = choose(
            "env-id",
            "env-secret",
            "build-id",
            "build-secret",
            "legacy-id",
            "legacy-secret",
        )
        .unwrap();
        assert_eq!(client.source, "environment");
        assert_eq!(client.client_id, "env-id");

        let client = choose(
            "",
            "",
            "build-id",
            "build-secret",
            "legacy-id",
            "legacy-secret",
        )
        .unwrap();
        assert_eq!(client.source, "build");
        assert_eq!(client.client_id, "build-id");

        let client = choose("", "", "", "", "legacy-id", "legacy-secret").unwrap();
        assert_eq!(client.source, "legacy configuration");
    }

    #[test]
    fn runtime_environment_overrides_apply_only_to_debug_builds() {
        assert_eq!(
            select_runtime_override(true, "env-id", "env-secret"),
            ("env-id", "env-secret")
        );
        assert_eq!(
            select_runtime_override(false, "env-id", "env-secret"),
            ("", "")
        );
        let release_client = choose(
            select_runtime_override(false, "env-id", "env-secret").0,
            select_runtime_override(false, "env-id", "env-secret").1,
            "build-id",
            "build-secret",
            "",
            "",
        )
        .unwrap();
        assert_eq!(release_client.source, "build");
        assert_eq!(release_client.client_id, "build-id");
    }

    #[test]
    fn missing_and_partial_values_are_rejected() {
        assert_eq!(
            choose("", "", "", "", "", ""),
            Err(OAuthConfigError::NotConfigured)
        );
        assert!(matches!(
            choose("env-id", "", "", "", "", ""),
            Err(OAuthConfigError::IncompleteEnvironment(_, _))
        ));
        assert!(matches!(
            choose("", "", "build-id", "", "", ""),
            Err(OAuthConfigError::IncompleteBuild)
        ));
        assert!(matches!(
            choose("", "", "", "", "legacy-id", ""),
            Err(OAuthConfigError::IncompleteLegacy)
        ));
    }
}
