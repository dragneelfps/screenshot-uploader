use std::time::Duration;

use base64::Engine as _;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use url::Url;
use uuid::Uuid;

use crate::credentials::{OAuthToken, token_from_response};
use crate::oauth_config::ResolvedClient;

pub const DRIVE_FILE_SCOPE: &str = "https://www.googleapis.com/auth/drive.file";
const AUTH_ENDPOINT: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Error)]
pub enum OAuthError {
    #[error("{0}")]
    AuthRequired(String),
    #[error("{0}")]
    Transient(String),
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct TokenErrorEnvelope {
    error: Option<String>,
    error_description: Option<String>,
}

/// Runs Google's installed-application OAuth flow with a loopback listener and
/// PKCE. The returned token is not persisted here; the caller validates it and
/// stores it only after a successful Drive request.
pub async fn authorize(
    http: &reqwest::Client,
    client: &ResolvedClient,
) -> Result<OAuthToken, OAuthError> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|err| OAuthError::Transient(format!("start OAuth callback listener: {err}")))?;
    let port = listener
        .local_addr()
        .map_err(|err| OAuthError::Transient(format!("read OAuth callback address: {err}")))?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}/oauth2/callback");

    let state = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let verifier = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(Sha256::digest(verifier.as_bytes()));

    let mut url = Url::parse(AUTH_ENDPOINT).expect("valid Google auth URL");
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("client_id", &client.client_id);
        query.append_pair("redirect_uri", &redirect_uri);
        query.append_pair("response_type", "code");
        query.append_pair("scope", DRIVE_FILE_SCOPE);
        query.append_pair("access_type", "offline");
        query.append_pair("prompt", "consent");
        query.append_pair("state", &state);
        query.append_pair("code_challenge", &challenge);
        query.append_pair("code_challenge_method", "S256");
    }

    open::that(url.as_str())
        .map_err(|err| OAuthError::Transient(format!("open the system browser: {err}")))?;

    let code = tokio::time::timeout(CALLBACK_TIMEOUT, wait_for_callback(listener, &state))
        .await
        .map_err(|_| {
            OAuthError::Transient("timed out waiting for Google sign-in in the browser".into())
        })??;

    let token = exchange_code(http, client, &code, &verifier, &redirect_uri).await?;
    if token.refresh_token.is_empty() {
        return Err(OAuthError::AuthRequired(
            "Google did not return a refresh token; remove the app's access at myaccount.google.com/permissions and try again".into(),
        ));
    }
    Ok(token)
}

async fn wait_for_callback(
    listener: TcpListener,
    expected_state: &str,
) -> Result<String, OAuthError> {
    loop {
        let (mut stream, _) = listener
            .accept()
            .await
            .map_err(|err| OAuthError::Transient(format!("accept OAuth callback: {err}")))?;
        let mut buffer = vec![0u8; 16 * 1024];
        let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buffer))
            .await
            .ok()
            .and_then(|result| result.ok())
            .unwrap_or(0);
        if read == 0 {
            continue;
        }
        let request = String::from_utf8_lossy(&buffer[..read]);
        let target = request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("/");
        let callback = Url::parse(&format!("http://127.0.0.1{target}"));
        let Ok(callback) = callback else {
            let _ = write_http_response(&mut stream, 404, "Not found", "Not found").await;
            continue;
        };
        if callback.path() != "/oauth2/callback" {
            let _ = write_http_response(&mut stream, 404, "Not found", "Not found").await;
            continue;
        }

        let mut code: Option<String> = None;
        let mut oauth_error: Option<String> = None;
        let mut state: Option<String> = None;
        for (key, value) in callback.query_pairs() {
            match key.as_ref() {
                "code" => code = Some(value.into_owned()),
                "error" => oauth_error = Some(value.into_owned()),
                "error_description" => {
                    if oauth_error.as_deref().map(str::is_empty).unwrap_or(true) {
                        oauth_error = Some(value.into_owned());
                    } else {
                        oauth_error =
                            Some(format!("{}: {}", oauth_error.unwrap_or_default(), value));
                    }
                }
                "state" => state = Some(value.into_owned()),
                _ => {}
            }
        }

        if state.as_deref() != Some(expected_state) {
            let _ = write_http_response(
                &mut stream,
                400,
                "Screenshot Uploader could not connect",
                "The authorization response could not be verified. You can close this tab and try again.",
            )
            .await;
            continue;
        }
        if let Some(err) = oauth_error {
            let message = format!("Google authorization failed: {err}");
            let _ = write_http_response(
                &mut stream,
                400,
                "Screenshot Uploader could not connect",
                &format!("{message}. You can close this tab and try again."),
            )
            .await;
            return Err(OAuthError::AuthRequired(message));
        }
        let Some(code) = code else {
            let _ = write_http_response(
                &mut stream,
                400,
                "Screenshot Uploader could not connect",
                "No authorization code was returned. You can close this tab and try again.",
            )
            .await;
            return Err(OAuthError::AuthRequired(
                "Google authorization returned no code".into(),
            ));
        };

        let _ = write_http_response(
            &mut stream,
            200,
            "Screenshot Uploader connected",
            "You can close this tab and return to the application.",
        )
        .await;
        return Ok(code);
    }
}

async fn write_http_response(
    stream: &mut tokio::net::TcpStream,
    status: u16,
    title: &str,
    message: &str,
) -> std::io::Result<()> {
    let reason = if status == 200 { "OK" } else { "Bad Request" };
    let title = html_escape(title);
    let message = html_escape(message);
    let body = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{title}</title><style>body{{font-family:system-ui,sans-serif;max-width:36rem;margin:15vh auto;padding:0 1.5rem;color:#17202a}}h1{{font-size:1.4rem}}p{{line-height:1.5}}</style></head><body><h1>{title}</h1><p>{message}</p></body></html>"
    );
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await
}

fn html_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

pub async fn exchange_code(
    http: &reqwest::Client,
    client: &ResolvedClient,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<OAuthToken, OAuthError> {
    let form = [
        ("client_id", client.client_id.as_str()),
        ("client_secret", client.client_secret.as_str()),
        ("code", code),
        ("code_verifier", verifier),
        ("grant_type", "authorization_code"),
        ("redirect_uri", redirect_uri),
    ];
    let response = http
        .post(TOKEN_ENDPOINT)
        .form(&form)
        .send()
        .await
        .map_err(|err| {
            OAuthError::Transient(format!("exchange Google authorization code: {err}"))
        })?;
    parse_token_response(response, None).await
}

pub async fn refresh_access_token(
    http: &reqwest::Client,
    client: &ResolvedClient,
    refresh_token: &str,
) -> Result<OAuthToken, OAuthError> {
    if refresh_token.is_empty() {
        return Err(OAuthError::AuthRequired(
            "Google Drive needs to be reconnected (no refresh token is stored)".into(),
        ));
    }
    let form = [
        ("client_id", client.client_id.as_str()),
        ("client_secret", client.client_secret.as_str()),
        ("refresh_token", refresh_token),
        ("grant_type", "refresh_token"),
    ];
    let response = http
        .post(TOKEN_ENDPOINT)
        .form(&form)
        .send()
        .await
        .map_err(|err| OAuthError::Transient(format!("refresh Google access token: {err}")))?;
    parse_token_response(response, Some(refresh_token)).await
}

async fn parse_token_response(
    response: reqwest::Response,
    previous_refresh_token: Option<&str>,
) -> Result<OAuthToken, OAuthError> {
    let status = response.status();
    let bytes = response
        .bytes()
        .await
        .map_err(|err| OAuthError::Transient(format!("read Google token response: {err}")))?;
    if !status.is_success() {
        let raw = String::from_utf8_lossy(&bytes);
        let parsed: Result<TokenErrorEnvelope, _> = serde_json::from_slice(&bytes);
        let (code, description) = match parsed {
            Ok(err) => (
                err.error.unwrap_or_default(),
                err.error_description.unwrap_or_default(),
            ),
            Err(_) => (String::new(), raw.trim().to_string()),
        };
        let text = if description.is_empty() {
            if code.is_empty() {
                format!("Google token endpoint returned HTTP {}", status.as_u16())
            } else {
                format!("Google token endpoint returned {code}")
            }
        } else if code.is_empty() {
            format!(
                "Google token endpoint returned HTTP {}: {description}",
                status.as_u16()
            )
        } else {
            format!("Google token endpoint returned {code}: {description}")
        };
        return if status.is_client_error() {
            Err(OAuthError::AuthRequired(text))
        } else {
            Err(OAuthError::Transient(text))
        };
    }
    let parsed: TokenResponse = serde_json::from_slice(&bytes)
        .map_err(|err| OAuthError::Transient(format!("decode Google token response: {err}")))?;
    Ok(token_from_response(
        parsed.access_token,
        parsed.refresh_token,
        parsed.expires_in,
        previous_refresh_token,
    ))
}
