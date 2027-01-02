use std::time::Duration;

use base64::Engine as _;
use reqwest::StatusCode;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use url::Url;
use uuid::Uuid;

use crate::credentials::{OAuthToken, token_from_response};
use crate::oauth_config::ResolvedClient;

pub const DRIVE_FILE_SCOPE: &str = "https://www.googleapis.com/auth/drive.file";
const AUTH_ENDPOINT: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
pub(crate) const REVOKE_ENDPOINT: &str = "https://oauth2.googleapis.com/revoke";
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
const CALLBACK_HEADER_LIMIT: usize = 16 * 1024;

#[derive(Debug, Clone, Default)]
pub struct AuthorizeOptions {
    pub login_hint: Option<String>,
    pub force_consent: bool,
}

#[derive(Debug, Error)]
pub enum OAuthError {
    #[error("{0}")]
    AuthRequired(String),
    #[error("{0}")]
    Transient(String),
    #[error("{0}")]
    ClientConfig(String),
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
#[allow(dead_code)]
pub async fn authorize(
    http: &reqwest::Client,
    client: &ResolvedClient,
) -> Result<OAuthToken, OAuthError> {
    authorize_with_options(http, client, AuthorizeOptions::default()).await
}

/// Runs Google's installed-application OAuth flow with a loopback listener and
/// PKCE. Returns the exchanged token only after the callback has been served.
pub async fn authorize_with_options(
    http: &reqwest::Client,
    client: &ResolvedClient,
    options: AuthorizeOptions,
) -> Result<OAuthToken, OAuthError> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|err| OAuthError::Transient(format!("start OAuth callback listener: {err}")))?;
    let port = listener
        .local_addr()
        .map_err(|err| OAuthError::Transient(format!("read OAuth callback address: {err}")))?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}/oauth2/callback");
    let mut force_consent = options.force_consent;
    loop {
        let state = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let verifier = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(verifier.as_bytes()));
        let url = build_auth_url(
            client,
            &redirect_uri,
            &state,
            &challenge,
            options.login_hint.as_deref(),
            force_consent,
        );
        open::that(url.as_str())
            .map_err(|err| OAuthError::Transient(format!("open the system browser: {err}")))?;

        let (code, mut callback_stream) =
            tokio::time::timeout(CALLBACK_TIMEOUT, wait_for_callback(&listener, &state))
                .await
                .map_err(|_| {
                    OAuthError::Transient(
                        "timed out waiting for Google sign-in in the browser".into(),
                    )
                })??;
        let token = match exchange_code(http, client, &code, &verifier, &redirect_uri).await {
            Ok(token) => token,
            Err(err) => {
                let _ = write_http_response(
                    &mut callback_stream,
                    400,
                    "Screenshot Uploader could not connect",
                    &format!("{err} You can close this tab and try again."),
                )
                .await;
                return Err(err);
            }
        };
        if token.refresh_token.is_empty() {
            if !force_consent {
                force_consent = true;
                let _ = write_http_response(
                    &mut callback_stream,
                    400,
                    "Screenshot Uploader needs confirmation",
                    "Google did not grant long-lived access. Returning to the browser for one confirmation step.",
                )
                .await;
                continue;
            }
            let message = "Google did not return a refresh token; remove the app's access at myaccount.google.com/permissions and try again";
            let _ = write_http_response(
                &mut callback_stream,
                400,
                "Screenshot Uploader could not connect",
                &format!("{message}. You can close this tab and try again."),
            )
            .await;
            return Err(OAuthError::AuthRequired(message.into()));
        }
        let _ = write_http_response(
            &mut callback_stream,
            200,
            "Screenshot Uploader connected",
            "You can close this tab and return to the application.",
        )
        .await;
        return Ok(token);
    }
}

fn build_auth_url(
    client: &ResolvedClient,
    redirect_uri: &str,
    state: &str,
    challenge: &str,
    login_hint: Option<&str>,
    force_consent: bool,
) -> String {
    let mut url = Url::parse(AUTH_ENDPOINT).expect("valid Google auth URL");
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("client_id", &client.client_id);
        query.append_pair("redirect_uri", redirect_uri);
        query.append_pair("response_type", "code");
        query.append_pair("scope", DRIVE_FILE_SCOPE);
        query.append_pair("access_type", "offline");
        if force_consent {
            query.append_pair("prompt", "consent");
        }
        if let Some(hint) = login_hint.map(str::trim).filter(|hint| !hint.is_empty()) {
            query.append_pair("login_hint", hint);
        }
        query.append_pair("state", state);
        query.append_pair("code_challenge", challenge);
        query.append_pair("code_challenge_method", "S256");
    }
    url.to_string()
}

async fn read_http_request(stream: &mut TcpStream) -> Option<String> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        if buffer.len() > CALLBACK_HEADER_LIMIT {
            return None;
        }
        let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk))
            .await
            .ok()?
            .ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            return Some(String::from_utf8_lossy(&buffer).into_owned());
        }
    }
}

fn constant_time_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left_byte, right_byte) in left.iter().zip(right) {
        difference |= left_byte ^ right_byte;
    }
    difference == 0
}

async fn wait_for_callback(
    listener: &TcpListener,
    expected_state: &str,
) -> Result<(String, TcpStream), OAuthError> {
    loop {
        let (mut stream, _) = listener
            .accept()
            .await
            .map_err(|err| OAuthError::Transient(format!("accept OAuth callback: {err}")))?;
        let Some(request) = read_http_request(&mut stream).await else {
            continue;
        };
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

        if !state
            .as_deref()
            .is_some_and(|state| constant_time_eq(state, expected_state))
        {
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

        return Ok((code, stream));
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
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nContent-Security-Policy: default-src 'none'; style-src 'unsafe-inline'\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\n\r\n{body}",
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
    exchange_code_at(http, client, code, verifier, redirect_uri, TOKEN_ENDPOINT).await
}

pub async fn exchange_code_at(
    http: &reqwest::Client,
    client: &ResolvedClient,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
    token_endpoint: &str,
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
        .post(token_endpoint)
        .form(&form)
        .send()
        .await
        .map_err(|err| {
            OAuthError::Transient(format!("exchange Google authorization code: {err}"))
        })?;
    parse_token_response(response, None).await
}

pub async fn refresh_access_token_at(
    http: &reqwest::Client,
    client: &ResolvedClient,
    refresh_token: &str,
    token_endpoint: &str,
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
        .post(token_endpoint)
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
        return Err(classify_token_error(status, &code, text));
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

#[allow(dead_code)]
pub async fn revoke_token(http: &reqwest::Client, token: &str) -> Result<(), OAuthError> {
    revoke_token_at(http, token, REVOKE_ENDPOINT).await
}

pub async fn revoke_token_at(
    http: &reqwest::Client,
    token: &str,
    endpoint: &str,
) -> Result<(), OAuthError> {
    if token.is_empty() {
        return Ok(());
    }
    let response = http
        .post(endpoint)
        .form(&[("token", token)])
        .send()
        .await
        .map_err(|err| OAuthError::Transient(format!("revoke Google access: {err}")))?;
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    let body = response.text().await.unwrap_or_default();
    Err(OAuthError::Transient(format!(
        "Google token revocation failed ({}): {}",
        status.as_u16(),
        body.trim()
    )))
}

fn classify_token_error(status: StatusCode, code: &str, text: String) -> OAuthError {
    if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
        return OAuthError::Transient(text);
    }
    match code.to_ascii_lowercase().as_str() {
        "invalid_grant" => OAuthError::AuthRequired(text),
        "invalid_client"
        | "unauthorized_client"
        | "invalid_request"
        | "invalid_scope"
        | "unsupported_grant_type" => OAuthError::ClientConfig(format!(
            "Google OAuth client configuration is invalid: {text}"
        )),
        // Captive portals, proxies, and other non-token 4xx responses must not
        // force the user to reconnect their Google account.
        _ => OAuthError::Transient(text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn classifies_token_endpoint_errors() {
        assert!(matches!(
            classify_token_error(StatusCode::BAD_REQUEST, "invalid_grant", "bad".into()),
            OAuthError::AuthRequired(_)
        ));
        assert!(matches!(
            classify_token_error(StatusCode::BAD_REQUEST, "invalid_client", "bad".into()),
            OAuthError::ClientConfig(_)
        ));
        assert!(matches!(
            classify_token_error(StatusCode::TOO_MANY_REQUESTS, "", "slow".into()),
            OAuthError::Transient(_)
        ));
        assert!(matches!(
            classify_token_error(StatusCode::SERVICE_UNAVAILABLE, "", "down".into()),
            OAuthError::Transient(_)
        ));
        for code in [
            "invalid_client",
            "unauthorized_client",
            "invalid_request",
            "invalid_scope",
            "unsupported_grant_type",
        ] {
            assert!(matches!(
                classify_token_error(StatusCode::BAD_REQUEST, code, "bad".into()),
                OAuthError::ClientConfig(_)
            ));
        }
        assert!(matches!(
            classify_token_error(StatusCode::FORBIDDEN, "", "<html>login</html>".into()),
            OAuthError::Transient(_)
        ));
        assert!(matches!(
            classify_token_error(
                StatusCode::BAD_REQUEST,
                "temporarily_unavailable",
                "try later".into()
            ),
            OAuthError::Transient(_)
        ));
        assert!(matches!(
            classify_token_error(
                StatusCode::BAD_REQUEST,
                "",
                "<html>captive portal</html>".into()
            ),
            OAuthError::Transient(_)
        ));
    }

    #[test]
    fn compares_state_in_constant_time() {
        assert!(constant_time_eq("abc", "abc"));
        assert!(!constant_time_eq("abc", "abd"));
        assert!(!constant_time_eq("abc", "abcd"));
    }

    #[test]
    fn escapes_html_in_callback_pages() {
        assert_eq!(
            html_escape("<script attr=\"'&>\"</script>"),
            "&lt;script attr=&quot;&#39;&amp;&gt;&quot;&lt;/script&gt;"
        );
    }

    #[tokio::test]
    async fn callback_response_sets_security_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            write_http_response(&mut stream, 200, "<Title>", "Body & more")
                .await
                .unwrap();
        });
        let mut client = TcpStream::connect(address).await.unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        server.await.unwrap();

        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(response.contains("Cache-Control: no-store\r\n"));
        assert!(response.contains(
            "Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'\r\n"
        ));
        assert!(response.contains("X-Frame-Options: DENY\r\n"));
        assert!(response.contains("Referrer-Policy: no-referrer\r\n"));
        assert!(response.contains("X-Content-Type-Options: nosniff\r\n"));
        assert!(response.contains("<h1>&lt;Title&gt;</h1>"));
        assert!(response.contains("<p>Body &amp; more</p>"));
    }

    #[tokio::test]
    async fn revoke_posts_token_to_revocation_endpoint() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 4096];
            let read = stream.read(&mut buffer).await.unwrap();
            let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            request
        });
        let client = reqwest::Client::new();
        revoke_token_at(
            &client,
            "refresh-token",
            &format!("http://{address}/revoke"),
        )
        .await
        .unwrap();
        let request = server.await.unwrap();
        assert!(request.starts_with("POST /revoke"));
        assert!(request.contains("token=refresh-token"));
    }

    #[test]
    fn reconnect_omits_consent_and_uses_login_hint() {
        let client = ResolvedClient {
            client_id: "client-id".into(),
            client_secret: "secret".into(),
            source: "test",
        };
        let url = build_auth_url(
            &client,
            "http://127.0.0.1:1234/oauth2/callback",
            "state-1",
            "challenge-1",
            Some("ada@example.com"),
            false,
        );
        let parsed = Url::parse(&url).unwrap();
        let pairs: HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        assert_eq!(
            pairs.get("login_hint").map(String::as_str),
            Some("ada@example.com")
        );
        assert!(!pairs.contains_key("prompt"));

        let forced = build_auth_url(
            &client,
            "http://127.0.0.1:1234/oauth2/callback",
            "state-1",
            "challenge-1",
            Some("ada@example.com"),
            true,
        );
        let forced = Url::parse(&forced).unwrap();
        let pairs: HashMap<_, _> = forced.query_pairs().into_owned().collect();
        assert_eq!(pairs.get("prompt").map(String::as_str), Some("consent"));
    }
}
