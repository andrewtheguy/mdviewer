//! Single-user login: a username and bcrypt hash from `AUTH_CREDENTIAL_B64`,
//! sessions in memory (a restart logs everyone out) behind an HttpOnly cookie,
//! and a per-IP limit on login attempts.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use axum::Json;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use log::{info, warn};
use rand::RngCore;
use serde::Deserialize;
use serde_json::json;

use crate::error::AppError;
use crate::server::{ApiJson, AppState};
use crate::text::{decode_base64, encode_base64};

const COOKIE_NAME: &str = "mdviewer_session";
/// Sliding: every authenticated request extends it.
const SESSION_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const LOGIN_MAX_ATTEMPTS: u32 = 5;
const LOGIN_WINDOW: Duration = Duration::from_secs(60);
const BCRYPT_COST: u32 = 10;

#[derive(Debug, PartialEq)]
pub struct Credential {
    pub username: String,
    pub password_hash: String,
}

fn is_bcrypt_hash(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 60
        && value.starts_with("$2")
        && matches!(bytes[2], b'a' | b'b' | b'y')
        && bytes[3] == b'$'
        && bytes[4].is_ascii_digit()
        && bytes[5].is_ascii_digit()
        && bytes[6] == b'$'
        && bytes[7..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'/'))
}

/// Parse `AUTH_CREDENTIAL_B64`: base64 of `username:bcryptHash`.
pub fn parse_credential(encoded: &str) -> anyhow::Result<Credential> {
    let decoded = decode_base64(encoded.trim())
        .context("AUTH_CREDENTIAL_B64 must be valid base64")
        .and_then(|bytes| {
            String::from_utf8(bytes).context("AUTH_CREDENTIAL_B64 must decode to UTF-8 text")
        })?;
    let Some((username, hash)) = decoded.split_once(':') else {
        bail!("AUTH_CREDENTIAL_B64 must decode to username:bcryptHash");
    };
    let username = username.trim();
    ensure!(
        !username.is_empty(),
        "AUTH_CREDENTIAL_B64 contains an empty username"
    );
    ensure!(
        is_bcrypt_hash(hash),
        "AUTH_CREDENTIAL_B64 must contain a bcrypt hash ($2a$, $2b$, or $2y$)"
    );
    Ok(Credential {
        username: username.to_string(),
        password_hash: hash.to_string(),
    })
}

/// `None` when authentication is disabled.
pub struct Auth {
    credential: Option<Credential>,
    sessions: Mutex<HashMap<String, Instant>>,
    attempts: Mutex<HashMap<IpAddr, (u32, Instant)>>,
}

impl Auth {
    pub fn new(credential: Option<Credential>) -> Self {
        Self {
            credential,
            sessions: Mutex::default(),
            attempts: Mutex::default(),
        }
    }

    pub fn disabled(&self) -> bool {
        self.credential.is_none()
    }

    async fn verify(&self, username: &str, password: &str) -> bool {
        let Some(credential) = &self.credential else {
            return true;
        };
        if username != credential.username {
            return false;
        }
        let (password, hash) = (password.to_string(), credential.password_hash.clone());
        tokio::task::spawn_blocking(move || bcrypt::verify(password, &hash).unwrap_or(false))
            .await
            .unwrap_or(false)
    }

    /// Count an attempt; false once `ip` is past the limit for this window.
    fn allow_attempt(&self, ip: IpAddr, now: Instant) -> bool {
        let mut attempts = self.attempts.lock().unwrap();
        attempts.retain(|_, (_, reset_at)| *reset_at > now);
        let (count, _) = attempts.entry(ip).or_insert((0, now + LOGIN_WINDOW));
        *count += 1;
        *count <= LOGIN_MAX_ATTEMPTS
    }

    fn clear_attempts(&self, ip: IpAddr) {
        self.attempts.lock().unwrap().remove(&ip);
    }

    fn create_session(&self, now: Instant) -> String {
        let mut bytes = [0u8; 32];
        rand::rng().fill_bytes(&mut bytes);
        let token = hex::encode(bytes);
        let mut sessions = self.sessions.lock().unwrap();
        sessions.retain(|_, expires| *expires > now);
        sessions.insert(token.clone(), now + SESSION_TTL);
        token
    }

    /// Whether `token` is a live session, extending it if so.
    fn touch_session(&self, token: &str, now: Instant) -> bool {
        let mut sessions = self.sessions.lock().unwrap();
        match sessions.get_mut(token) {
            Some(expires) if *expires > now => {
                *expires = now + SESSION_TTL;
                true
            }
            Some(_) => {
                sessions.remove(token);
                false
            }
            None => false,
        }
    }

    fn end_session(&self, token: &str) {
        self.sessions.lock().unwrap().remove(token);
    }

    fn is_authenticated(&self, headers: &HeaderMap) -> bool {
        self.disabled()
            || session_token(headers).is_some_and(|token| self.touch_session(token, Instant::now()))
    }
}

fn session_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|cookies| cookies.split(';'))
        .find_map(|cookie| {
            cookie
                .trim()
                .strip_prefix(COOKIE_NAME)
                .and_then(|rest| rest.strip_prefix('='))
        })
}

fn is_secure(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .is_some_and(|proto| proto.as_bytes().eq_ignore_ascii_case(b"https"))
}

fn session_cookie(token: &str, secure: bool) -> HeaderValue {
    let secure = if secure { "; Secure" } else { "" };
    HeaderValue::from_str(&format!(
        "{COOKIE_NAME}={token}; HttpOnly; SameSite=Strict; Path=/{secure}"
    ))
    .expect("hex token is a valid header value")
}

/// Strip control characters and cap the length, for logging.
fn loggable(username: &str) -> String {
    username
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect()
}

#[derive(Deserialize)]
pub struct LoginBody {
    username: Option<String>,
    password: Option<String>,
}

pub async fn login(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<LoginBody>,
) -> Result<Response, AppError> {
    let auth = &state.auth;
    if auth.disabled() {
        return Ok(Json(json!({ "ok": true, "authDisabled": true })).into_response());
    }
    let ip = peer.ip();
    if !auth.allow_attempt(ip, Instant::now()) {
        warn!("rate-limited login from {ip}");
        return Err(AppError::status(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many attempts, try again later",
        ));
    }
    let (Some(username), Some(password)) = (body.username, body.password) else {
        return Err(AppError::bad_request("Missing username or password"));
    };
    if !auth.verify(&username, &password).await {
        warn!(
            "invalid login attempt from {ip} (user: {})",
            loggable(&username)
        );
        return Err(AppError::status(
            StatusCode::UNAUTHORIZED,
            "Invalid credentials",
        ));
    }
    auth.clear_attempts(ip);
    info!("login success for user {:?} from {ip}", loggable(&username));
    let token = auth.create_session(Instant::now());
    Ok((
        [(
            header::SET_COOKIE,
            session_cookie(&token, is_secure(&headers)),
        )],
        Json(json!({ "ok": true })),
    )
        .into_response())
}

pub async fn logout(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(token) = session_token(&headers) {
        state.auth.end_session(token);
    }
    (
        [(
            header::SET_COOKIE,
            HeaderValue::from_static(
                "mdviewer_session=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0",
            ),
        )],
        Json(json!({ "ok": true })),
    )
        .into_response()
}

pub async fn check(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if state.auth.is_authenticated(&headers) {
        Json(json!({ "authenticated": true })).into_response()
    } else {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "authenticated": false })),
        )
            .into_response()
    }
}

/// Middleware for `/api/app`: 401 without a live session.
pub async fn require_session(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    if state.auth.is_authenticated(request.headers()) {
        next.run(request).await
    } else {
        AppError::status(StatusCode::UNAUTHORIZED, "Unauthorized").into_response()
    }
}

/// `mdviewer gen-auth <username>`: prompt for a password twice and print the
/// `AUTH_CREDENTIAL_B64` value.
pub fn gen_auth(username: &str) -> anyhow::Result<()> {
    let username = username.trim();
    ensure!(!username.is_empty(), "username must not be empty");
    ensure!(!username.contains(':'), "username must not contain ':'");
    let password = rpassword::prompt_password("Password: ")?;
    ensure!(!password.is_empty(), "password must not be empty");
    let confirm = rpassword::prompt_password("Confirm password: ")?;
    ensure!(password == confirm, "passwords do not match");
    println!("{}", credential_value(username, &password)?);
    Ok(())
}

fn credential_value(username: &str, password: &str) -> anyhow::Result<String> {
    let hash = bcrypt::hash(password, BCRYPT_COST)?;
    Ok(encode_base64(format!("{username}:{hash}").as_bytes()))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A credential for `admin` / `secret`, hashed at the minimum cost.
    pub fn test_credential() -> Credential {
        Credential {
            username: "admin".into(),
            password_hash: bcrypt::hash("secret", 4).unwrap(),
        }
    }

    #[test]
    fn credentials_round_trip() {
        let value = credential_value("admin", "pw").unwrap();
        let credential = parse_credential(&value).unwrap();
        assert_eq!(credential.username, "admin");
        assert!(bcrypt::verify("pw", &credential.password_hash).unwrap());
    }

    #[test]
    fn invalid_credentials_are_rejected() {
        let encode = |s: &str| encode_base64(s.as_bytes());
        for (value, message) in [
            ("not base64!".to_string(), "valid base64"),
            (encode("no-separator"), "username:bcryptHash"),
            (encode(" :$2b$10$abc"), "empty username"),
            (encode("admin:plaintext"), "bcrypt hash"),
        ] {
            let error = parse_credential(&value).unwrap_err().to_string();
            assert!(error.contains(message), "{value}: {error}");
        }
    }

    #[test]
    fn cookie_parsing() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("other=1; mdviewer_session=abc; x=y"),
        );
        assert_eq!(session_token(&headers), Some("abc"));
        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("mdviewer_sessionx=abc"),
        );
        assert_eq!(session_token(&headers), None);
    }

    #[test]
    fn sessions_slide_and_expire() {
        let auth = Auth::new(Some(test_credential()));
        let start = Instant::now();
        let token = auth.create_session(start);
        let later = start + SESSION_TTL - Duration::from_secs(1);
        assert!(auth.touch_session(&token, later));
        // Extended from `later`, so still alive past the original expiry.
        assert!(auth.touch_session(&token, start + SESSION_TTL + Duration::from_secs(1)));
        assert!(!auth.touch_session(&token, start + SESSION_TTL * 3));
        assert!(!auth.touch_session("unknown", start));
        let token = auth.create_session(start);
        auth.end_session(&token);
        assert!(!auth.touch_session(&token, start));
    }

    #[test]
    fn login_attempts_are_limited_per_window() {
        let auth = Auth::new(Some(test_credential()));
        let ip: IpAddr = "10.0.0.1".parse().unwrap();
        let other: IpAddr = "10.0.0.2".parse().unwrap();
        let now = Instant::now();
        for _ in 0..LOGIN_MAX_ATTEMPTS {
            assert!(auth.allow_attempt(ip, now));
        }
        assert!(!auth.allow_attempt(ip, now));
        assert!(auth.allow_attempt(other, now));
        assert!(auth.allow_attempt(ip, now + LOGIN_WINDOW));
        auth.clear_attempts(ip);
        assert!(auth.allow_attempt(ip, now + LOGIN_WINDOW));
    }

    #[tokio::test]
    async fn verify_checks_username_and_password() {
        let auth = Auth::new(Some(test_credential()));
        assert!(auth.verify("admin", "secret").await);
        assert!(!auth.verify("admin", "wrong").await);
        assert!(!auth.verify("other", "secret").await);
        assert!(Auth::new(None).verify("any", "thing").await);
    }

    #[test]
    fn usernames_are_made_safe_to_log() {
        assert_eq!(loggable("a\nb\u{7f}c"), "abc");
        assert_eq!(loggable(&"x".repeat(100)).len(), 64);
    }
}
