//! MyAnimeList OAuth login, token storage and refresh, and the
//! authenticated-HTTP surface `sync.rs` builds on.
//!
//! Linking, matching and episode merging live in `sync.rs`; this module
//! never fetches the user's list or pushes episode numbers.
//!
//! Tokens are never printed or logged: `TokenRecord` redacts both fields in
//! `Debug`, and `TokenStatus` carries no credential.
//!
//! All network access goes through the [`MalHttpClient`] trait; only
//! [`CurlClient`] touches the network, so everything else is testable with a
//! fake client.

use std::collections::HashMap;
use std::fmt;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::state::atomic_write;

pub const AUTHORIZE_URL: &str = "https://myanimelist.net/v1/oauth2/authorize";
pub const TOKEN_URL: &str = "https://myanimelist.net/v1/oauth2/token";

/// Tsuzuki's registered MAL client_id. Public on purpose: this is a
/// PKCE/no-secret app type, so `client_id` is not confidential and no
/// `client_secret` exists. Do not remove or redact it.
///
/// The app must be registered as a type that issues no secret. After
/// rotating, POST a fake code to `TOKEN_URL`: it must fail with
/// `invalid_request`/`invalid_grant`, never `invalid_client`.
pub(crate) const DEFAULT_CLIENT_ID: &str = "1c0e2546c3b0f9e8cfd215ba17fd0b15";

/// The `[mal] client_id` override when set, `DEFAULT_CLIENT_ID` otherwise.
/// Callers go through this rather than reading the config field.
pub(crate) fn resolve_client_id(config: &Config) -> &str {
    if config.mal.client_id.is_empty() {
        DEFAULT_CLIENT_ID
    } else {
        &config.mal.client_id
    }
}

/// A token expiring within this many seconds is refreshed first.
const EXPIRY_SAFETY_MARGIN_SECS: u64 = 60;

/// How long `sync login`'s local callback listener waits for MAL to redirect
/// back before giving up.
pub const LOGIN_TIMEOUT: Duration = Duration::from_secs(120);

// --- Token storage: ~/.local/share/tsuzuki/mal_token.toml ---

/// A stored MAL OAuth token pair, written atomically with `0600` permissions
/// on Unix since it holds live credentials.
///
/// `Debug` is hand-written to redact both tokens; serde still writes them.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenRecord {
    pub access_token: String,
    pub refresh_token: String,
    /// Unix seconds at which `access_token` expires.
    pub expires_at: u64,
}

impl fmt::Debug for TokenRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenRecord")
            .field("access_token", &"<redacted>")
            .field("refresh_token", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// `mal_token.toml` in the same data directory as the state file.
pub fn mal_token_path() -> io::Result<PathBuf> {
    let base = dirs::data_dir().ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "could not resolve data directory")
    })?;
    Ok(base.join("tsuzuki").join("mal_token.toml"))
}

/// Reads the stored token. A missing file is `Ok(None)`: never logged in.
pub fn read_token(path: &Path) -> io::Result<Option<TokenRecord>> {
    match std::fs::read_to_string(path) {
        Ok(contents) => {
            let record = toml::from_str(&contents)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            Ok(Some(record))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Writes `token` to `path` through the shared atomic write, `0600` on Unix.
pub fn write_token(path: &Path, token: &TokenRecord) -> io::Result<()> {
    let contents =
        toml::to_string_pretty(token).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    atomic_write(path, contents.as_bytes(), Some(0o600))
}

// --- PKCE (RFC 7636), plain method — MAL does not support S256 ---

pub struct Pkce {
    pub code_verifier: String,
    /// Identical to `code_verifier` under `code_challenge_method=plain`.
    pub code_challenge: String,
}

/// A fresh verifier/challenge pair for one login attempt: 64 characters from
/// `[A-Za-z0-9]`, within RFC 7636's charset and 43–128 length bound.
pub fn generate_pkce() -> io::Result<Pkce> {
    let verifier = random_alphanumeric(64)?;
    Ok(Pkce {
        code_challenge: verifier.clone(),
        code_verifier: verifier,
    })
}

/// Generates a fresh CSRF `state` value for one login attempt.
pub fn generate_state() -> io::Result<String> {
    random_alphanumeric(32)
}

fn random_alphanumeric(len: usize) -> io::Result<String> {
    alphanumeric_from(len, |buf| {
        getrandom::getrandom(buf).map_err(|e| io::Error::other(e.to_string()))
    })
}

const ALPHABET: &[u8; 62] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

/// Maps bytes from `fill` onto `[A-Za-z0-9]`. Bytes of 248 and above (the
/// tail past the last multiple of 62) are dropped so every symbol is equally likely.
fn alphanumeric_from(
    len: usize,
    mut fill: impl FnMut(&mut [u8]) -> io::Result<()>,
) -> io::Result<String> {
    let mut out = String::with_capacity(len);
    let mut buf = [0u8; 64];
    while out.len() < len {
        fill(&mut buf)?;
        for &b in buf.iter().filter(|&&b| b < 248) {
            if out.len() == len {
                break;
            }
            out.push(ALPHABET[(b % 62) as usize] as char);
        }
    }
    Ok(out)
}

// --- Authorize URL ---

pub fn redirect_uri(port: u16) -> String {
    format!("http://127.0.0.1:{port}/callback")
}

/// The authorization URL `sync login` opens: code grant with PKCE `plain`.
pub fn authorize_url(client_id: &str, port: u16, code_challenge: &str, state: &str) -> String {
    format!(
        "{AUTHORIZE_URL}?response_type=code&client_id={}&code_challenge={}&code_challenge_method=plain&state={}&redirect_uri={}",
        percent_encode(client_id),
        percent_encode(code_challenge),
        percent_encode(state),
        percent_encode(&redirect_uri(port)),
    )
}

/// RFC 3986 percent-encoding: everything but unreserved characters is escaped.
fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Decodes a percent-encoded query component; `+` is a space, as in
/// `application/x-www-form-urlencoded`.
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                if let Ok(byte) = u8::from_str_radix(&input[i + 1..i + 3], 16) {
                    out.push(byte);
                    i += 3;
                    continue;
                }
                out.push(bytes[i]);
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_query(query: &str) -> HashMap<String, String> {
    query
        .split('&')
        .filter(|s| !s.is_empty())
        .filter_map(|pair| {
            let mut it = pair.splitn(2, '=');
            let key = it.next()?;
            let value = it.next().unwrap_or("");
            Some((percent_decode(key), percent_decode(value)))
        })
        .collect()
}

// --- Local OAuth-callback listener ---

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallbackOutcome {
    Code(String),
    /// The user declined on MAL's page (`error=...` on the redirect). Ends
    /// the wait immediately, unlike a state mismatch.
    Denied(String),
}

#[derive(Debug)]
pub enum ListenError {
    Bind(io::Error),
    Timeout,
}

impl fmt::Display for ListenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ListenError::Bind(e) => write!(f, "could not bind local callback listener: {e}"),
            ListenError::Timeout => write!(
                f,
                "timed out after {}s waiting for MyAnimeList to redirect back",
                LOGIN_TIMEOUT.as_secs()
            ),
        }
    }
}

enum HandleOutcome {
    Code(String),
    Denied(String),
    /// State mismatch, malformed request, or neither `code` nor `error`:
    /// reject and keep listening (CSRF guard).
    Ignore,
}

/// Waits for one valid callback (matching `state`) on `listener`. Polls a
/// non-blocking accept so `timeout` holds without a second thread.
pub fn listen_for_callback(
    listener: &TcpListener,
    expected_state: &str,
    timeout: Duration,
) -> Result<CallbackOutcome, ListenError> {
    listener.set_nonblocking(true).map_err(ListenError::Bind)?;
    let deadline = Instant::now() + timeout;
    loop {
        if Instant::now() >= deadline {
            return Err(ListenError::Timeout);
        }
        match listener.accept() {
            Ok((stream, _)) => match handle_connection(stream, expected_state) {
                HandleOutcome::Code(code) => return Ok(CallbackOutcome::Code(code)),
                HandleOutcome::Denied(reason) => return Ok(CallbackOutcome::Denied(reason)),
                HandleOutcome::Ignore => continue,
            },
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn handle_connection(stream: TcpStream, expected_state: &str) -> HandleOutcome {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let Ok(reader_stream) = stream.try_clone() else {
        return HandleOutcome::Ignore;
    };
    let mut writer_stream = stream;
    let mut reader = BufReader::new(reader_stream);

    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return HandleOutcome::Ignore;
    }
    // Skip the remaining headers up to the blank line; a GET has no body.
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) if line == "\r\n" || line == "\n" => break,
            Ok(_) => continue,
            Err(_) => break,
        }
    }

    let path = request_line.split_whitespace().nth(1).unwrap_or("/");
    let query = path.split_once('?').map(|(_, q)| q).unwrap_or("");
    let params = parse_query(query);

    let state_ok = params
        .get("state")
        .map(|s| s == expected_state)
        .unwrap_or(false);
    if !state_ok {
        let _ = write_http_response(
            &mut writer_stream,
            400,
            "State mismatch — ignored. Still waiting for a valid callback.",
        );
        return HandleOutcome::Ignore;
    }

    if let Some(code) = params.get("code") {
        let _ = write_http_response(
            &mut writer_stream,
            200,
            "You can close this tab and return to your terminal.",
        );
        return HandleOutcome::Code(code.clone());
    }

    if let Some(error) = params.get("error") {
        let _ = write_http_response(
            &mut writer_stream,
            200,
            "Authorization was not granted. You can close this tab.",
        );
        return HandleOutcome::Denied(error.clone());
    }

    let _ = write_http_response(&mut writer_stream, 400, "Missing code parameter.");
    HandleOutcome::Ignore
}

fn write_http_response(stream: &mut TcpStream, status: u16, message: &str) -> io::Result<()> {
    let status_text = if status == 200 { "OK" } else { "Bad Request" };
    let html = format!("<html><body><p>{message}</p></body></html>");
    let response = format!(
        "HTTP/1.1 {status} {status_text}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
        html.len()
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()
}

// --- HTTP client (injectable — the one seam that ever touches the network) ---

// Defined in `crate::http`; re-exported for `sync.rs`.
pub use crate::http::{HttpError, HttpResponse};
use crate::http::{Method, Request, send};

/// The MAL HTTP surface: `post_form` for the OAuth token endpoint, `get` and
/// `patch_form` for the authenticated data API.
pub trait MalHttpClient {
    fn post_form(&self, url: &str, params: &[(&str, &str)]) -> Result<HttpResponse, HttpError>;

    /// An authenticated `GET` with `query` as query-string parameters.
    fn get(
        &self,
        url: &str,
        bearer_token: &str,
        query: &[(&str, &str)],
    ) -> Result<HttpResponse, HttpError>;

    /// An authenticated `PATCH` with a form-encoded body.
    fn patch_form(
        &self,
        url: &str,
        bearer_token: &str,
        params: &[(&str, &str)],
    ) -> Result<HttpResponse, HttpError>;

    /// Whether `patch_form` makes a request, and so needs spacing from others.
    fn sends_updates(&self) -> bool {
        true
    }
}

/// The real client: one `curl` process per request through `crate::http`.
pub struct CurlClient;

impl MalHttpClient for CurlClient {
    fn post_form(&self, url: &str, params: &[(&str, &str)]) -> Result<HttpResponse, HttpError> {
        send(&Request {
            method: Method::Post,
            url,
            headers: &[],
            form: params,
        })
    }

    fn get(
        &self,
        url: &str,
        bearer_token: &str,
        query: &[(&str, &str)],
    ) -> Result<HttpResponse, HttpError> {
        let auth = format!("Bearer {bearer_token}");
        send(&Request {
            method: Method::Get,
            url,
            headers: &[("Authorization", &auth)],
            form: query,
        })
    }

    fn patch_form(
        &self,
        url: &str,
        bearer_token: &str,
        params: &[(&str, &str)],
    ) -> Result<HttpResponse, HttpError> {
        let auth = format!("Bearer {bearer_token}");
        send(&Request {
            method: Method::Patch,
            url,
            headers: &[("Authorization", &auth)],
            form: params,
        })
    }
}

/// Reads through `0` but reports every `PATCH` as accepted without sending it,
/// so `sync status` can run the real sync.
pub struct ReadOnlyClient<'a>(pub &'a dyn MalHttpClient);

impl MalHttpClient for ReadOnlyClient<'_> {
    fn post_form(&self, url: &str, params: &[(&str, &str)]) -> Result<HttpResponse, HttpError> {
        self.0.post_form(url, params)
    }

    fn get(
        &self,
        url: &str,
        bearer_token: &str,
        query: &[(&str, &str)],
    ) -> Result<HttpResponse, HttpError> {
        self.0.get(url, bearer_token, query)
    }

    fn patch_form(
        &self,
        url: &str,
        _bearer_token: &str,
        _params: &[(&str, &str)],
    ) -> Result<HttpResponse, HttpError> {
        Ok(HttpResponse {
            status: 200,
            body: String::new(),
            final_url: url.to_string(),
        })
    }

    fn sends_updates(&self) -> bool {
        false
    }
}

// --- Token exchange / refresh ---

#[derive(Debug)]
pub enum TokenExchangeError {
    /// MAL was unreachable (DNS, connection, TLS).
    Transport(String),
    /// MAL answered non-2xx, e.g. an invalid or expired `refresh_token`.
    Rejected(String),
    /// MAL answered 2xx with an unexpected body.
    Parse(String),
}

impl fmt::Display for TokenExchangeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TokenExchangeError::Transport(m) => {
                write!(f, "can't reach MyAnimeList: {m}")
            }
            TokenExchangeError::Rejected(m) => write!(f, "MyAnimeList rejected the request: {m}"),
            TokenExchangeError::Parse(m) => {
                write!(f, "could not parse MyAnimeList's response: {m}")
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: String,
    expires_in: u64,
}

fn parse_token_response(resp: &HttpResponse, now: u64) -> Result<TokenRecord, TokenExchangeError> {
    if !(200..300).contains(&resp.status) {
        return Err(TokenExchangeError::Rejected(format!(
            "HTTP {}: {}",
            resp.status, resp.body
        )));
    }
    let parsed: TokenResponse =
        serde_json::from_str(&resp.body).map_err(|e| TokenExchangeError::Parse(e.to_string()))?;
    Ok(TokenRecord {
        access_token: parsed.access_token,
        refresh_token: parsed.refresh_token,
        expires_at: now + parsed.expires_in,
    })
}

/// Exchanges an authorization `code` for a token pair. `port` must match the
/// redirect URI the code was issued for.
pub fn exchange_code(
    client: &dyn MalHttpClient,
    client_id: &str,
    code: &str,
    code_verifier: &str,
    port: u16,
    now: u64,
) -> Result<TokenRecord, TokenExchangeError> {
    let redirect = redirect_uri(port);
    let params = [
        ("client_id", client_id),
        ("grant_type", "authorization_code"),
        ("code", code),
        ("code_verifier", code_verifier),
        ("redirect_uri", redirect.as_str()),
    ];
    let resp = client
        .post_form(TOKEN_URL, &params)
        .map_err(|e| TokenExchangeError::Transport(e.to_string()))?;
    parse_token_response(&resp, now)
}

/// Gets a new token pair from `refresh_token_value`.
pub fn refresh_with_token(
    client: &dyn MalHttpClient,
    client_id: &str,
    refresh_token_value: &str,
    now: u64,
) -> Result<TokenRecord, TokenExchangeError> {
    let params = [
        ("client_id", client_id),
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token_value),
    ];
    let resp = client
        .post_form(TOKEN_URL, &params)
        .map_err(|e| TokenExchangeError::Transport(e.to_string()))?;
    parse_token_response(&resp, now)
}

// --- Token status (feeds doctor's MAL-auth check) ---

/// The MAL-auth check result, mapped to a verdict by `doctor::check_mal_auth`.
#[derive(Debug, Clone, PartialEq)]
pub enum TokenStatus {
    /// The `client_id` was empty. Defensive: `resolve_client_id` never
    /// returns an empty value.
    NotConfigured,
    /// No `mal_token.toml`, or an unreadable one; `sync login` fixes both.
    NotLoggedIn,
    Valid {
        expires_in_secs: u64,
    },
    Refreshed {
        expires_in_secs: u64,
    },
    /// MAL rejected the refresh; the stored `refresh_token` is dead.
    RefreshRejected(String),
    /// Transport problem (offline, DNS); says nothing about the token.
    NetworkError(String),
}

/// Resolves the MAL-auth status, refreshing and persisting an expiring
/// token. Touches the network only when a token exists and is within
/// `EXPIRY_SAFETY_MARGIN_SECS` of expiring. `client_id` must already be
/// resolved by the caller.
pub fn token_status(
    client: &dyn MalHttpClient,
    token_path: &Path,
    client_id: &str,
    now: u64,
) -> TokenStatus {
    if client_id.is_empty() {
        return TokenStatus::NotConfigured;
    }
    match ensure_token(client, token_path, client_id, now) {
        EnsureOutcome::Valid(t) => TokenStatus::Valid {
            expires_in_secs: t.expires_at - now,
        },
        EnsureOutcome::Refreshed(t) => TokenStatus::Refreshed {
            expires_in_secs: t.expires_at.saturating_sub(now),
        },
        EnsureOutcome::NotLoggedIn => TokenStatus::NotLoggedIn,
        EnsureOutcome::RefreshRejected(msg) => TokenStatus::RefreshRejected(msg),
        EnsureOutcome::NetworkError(msg) => TokenStatus::NetworkError(msg),
    }
}

/// Outcome of `ensure_token`, the single refresh-if-expiring path shared by
/// `token_status` and `ensure_access_token`.
enum EnsureOutcome {
    Valid(TokenRecord),
    Refreshed(TokenRecord),
    NotLoggedIn,
    RefreshRejected(String),
    NetworkError(String),
}

fn ensure_token(
    client: &dyn MalHttpClient,
    token_path: &Path,
    client_id: &str,
    now: u64,
) -> EnsureOutcome {
    let token = match read_token(token_path) {
        Ok(Some(t)) => t,
        Ok(None) => return EnsureOutcome::NotLoggedIn,
        Err(_) => return EnsureOutcome::NotLoggedIn,
    };

    if token.expires_at > now + EXPIRY_SAFETY_MARGIN_SECS {
        return EnsureOutcome::Valid(token);
    }

    match refresh_with_token(client, client_id, &token.refresh_token, now) {
        Ok(refreshed) => {
            let _ = write_token(token_path, &refreshed);
            EnsureOutcome::Refreshed(refreshed)
        }
        Err(TokenExchangeError::Rejected(msg)) => EnsureOutcome::RefreshRejected(msg),
        Err(TokenExchangeError::Transport(msg)) => EnsureOutcome::NetworkError(msg),
        Err(TokenExchangeError::Parse(msg)) => EnsureOutcome::NetworkError(msg),
    }
}

/// Wraps a client so a `401` from the data API (MAL's `expires_in` is not
/// trustworthy, so the stored expiry can claim a dead token is valid)
/// refreshes the token once and retries the call. Later calls use the
/// refreshed token; a failed refresh is not retried.
pub struct RefreshOn401Client<'a> {
    inner: &'a dyn MalHttpClient,
    token_path: PathBuf,
    client_id: String,
    state: std::cell::RefCell<RefreshState>,
}

enum RefreshState {
    Untried,
    Refreshed(String),
    Failed,
}

impl<'a> RefreshOn401Client<'a> {
    pub fn new(
        inner: &'a dyn MalHttpClient,
        token_path: PathBuf,
        client_id: impl Into<String>,
    ) -> Self {
        Self {
            inner,
            token_path,
            client_id: client_id.into(),
            state: std::cell::RefCell::new(RefreshState::Untried),
        }
    }

    /// Whether MAL answered 401 and the stored refresh token could not fix it.
    pub fn refresh_failed(&self) -> bool {
        matches!(*self.state.borrow(), RefreshState::Failed)
    }

    /// `Ok(None)` when the stored token can't be refreshed; `Err` when MAL
    /// couldn't be reached, which says nothing about the token.
    fn refresh(&self) -> Result<Option<String>, HttpError> {
        let Some(stored) = read_token(&self.token_path).ok().flatten() else {
            return Ok(None);
        };
        match refresh_with_token(
            self.inner,
            &self.client_id,
            &stored.refresh_token,
            crate::state::now_unix(),
        ) {
            Ok(refreshed) => {
                let _ = write_token(&self.token_path, &refreshed);
                Ok(Some(refreshed.access_token))
            }
            Err(TokenExchangeError::Transport(reason)) => Err(HttpError(reason)),
            Err(_) => Ok(None),
        }
    }

    fn authorized(
        &self,
        bearer_token: &str,
        call: &dyn Fn(&str) -> Result<HttpResponse, HttpError>,
    ) -> Result<HttpResponse, HttpError> {
        let current = match &*self.state.borrow() {
            RefreshState::Refreshed(token) => token.clone(),
            _ => bearer_token.to_string(),
        };
        let resp = call(&current)?;
        if resp.status != 401 || !matches!(*self.state.borrow(), RefreshState::Untried) {
            return Ok(resp);
        }
        match self.refresh()? {
            Some(token) => {
                let retried = call(&token);
                *self.state.borrow_mut() = RefreshState::Refreshed(token);
                retried
            }
            None => {
                *self.state.borrow_mut() = RefreshState::Failed;
                Ok(resp)
            }
        }
    }
}

impl MalHttpClient for RefreshOn401Client<'_> {
    fn post_form(&self, url: &str, params: &[(&str, &str)]) -> Result<HttpResponse, HttpError> {
        self.inner.post_form(url, params)
    }

    fn get(
        &self,
        url: &str,
        bearer_token: &str,
        query: &[(&str, &str)],
    ) -> Result<HttpResponse, HttpError> {
        self.authorized(bearer_token, &|t| self.inner.get(url, t, query))
    }

    fn patch_form(
        &self,
        url: &str,
        bearer_token: &str,
        params: &[(&str, &str)],
    ) -> Result<HttpResponse, HttpError> {
        self.authorized(bearer_token, &|t| self.inner.patch_form(url, t, params))
    }
}

/// Why no usable access token could be produced; fatal to a whole sync run.
#[derive(Debug)]
pub enum AccessTokenError {
    NotLoggedIn,
    RefreshRejected(String),
    NetworkError(String),
}

impl fmt::Display for AccessTokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AccessTokenError::NotLoggedIn => {
                write!(
                    f,
                    "not logged in to MyAnimeList — run `tsuzuki sync login` first"
                )
            }
            AccessTokenError::RefreshRejected(msg) => write!(
                f,
                "MyAnimeList rejected the stored refresh token — run `tsuzuki sync login` again ({msg})"
            ),
            AccessTokenError::NetworkError(msg) => {
                write!(f, "can't reach MyAnimeList: {msg}")
            }
        }
    }
}

/// A currently-valid access token, refreshing and persisting first if the
/// stored one is expiring.
pub fn ensure_access_token(
    client: &dyn MalHttpClient,
    token_path: &Path,
    client_id: &str,
    now: u64,
) -> Result<String, AccessTokenError> {
    if client_id.is_empty() {
        return Err(AccessTokenError::NotLoggedIn);
    }
    match ensure_token(client, token_path, client_id, now) {
        EnsureOutcome::Valid(t) | EnsureOutcome::Refreshed(t) => Ok(t.access_token),
        EnsureOutcome::NotLoggedIn => Err(AccessTokenError::NotLoggedIn),
        EnsureOutcome::RefreshRejected(msg) => Err(AccessTokenError::RefreshRejected(msg)),
        EnsureOutcome::NetworkError(msg) => Err(AccessTokenError::NetworkError(msg)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeSet;
    use std::net::{SocketAddr, TcpStream};
    use std::thread;

    type Reply = Result<(u16, String), String>;

    /// A 200 token-endpoint reply carrying a fresh pair.
    fn granted(access: &str, refresh: &str, expires_in: u64) -> Reply {
        Ok((
            200,
            format!(
                r#"{{"token_type":"Bearer","expires_in":{expires_in},"access_token":"{access}","refresh_token":"{refresh}"}}"#
            ),
        ))
    }

    fn rejected() -> Reply {
        Ok((400, r#"{"error":"invalid_grant"}"#.to_string()))
    }

    fn token(access: &str, refresh: &str, expires_at: u64) -> TokenRecord {
        TokenRecord {
            access_token: access.to_string(),
            refresh_token: refresh.to_string(),
            expires_at,
        }
    }

    /// Data API accepts only `valid_bearer` and otherwise answers `reject`;
    /// the token endpoint answers `refresh`. Records bearers and post count.
    struct FakeMal {
        valid_bearer: &'static str,
        reject: u16,
        refresh: Reply,
        bearers_seen: RefCell<Vec<String>>,
        posts: Cell<u32>,
    }

    impl FakeMal {
        fn new(valid_bearer: &'static str, reject: u16, refresh: Reply) -> Self {
            Self {
                valid_bearer,
                reject,
                refresh,
                bearers_seen: Default::default(),
                posts: Default::default(),
            }
        }

        fn data(&self, bearer: &str) -> Result<HttpResponse, HttpError> {
            self.bearers_seen.borrow_mut().push(bearer.to_string());
            let status = if bearer == self.valid_bearer {
                200
            } else {
                self.reject
            };
            Ok(HttpResponse {
                status,
                body: String::new(),
                final_url: String::new(),
            })
        }
    }

    impl MalHttpClient for FakeMal {
        fn post_form(&self, _: &str, _: &[(&str, &str)]) -> Result<HttpResponse, HttpError> {
            self.posts.set(self.posts.get() + 1);
            match &self.refresh {
                Ok((status, body)) => Ok(HttpResponse {
                    status: *status,
                    body: body.clone(),
                    final_url: String::new(),
                }),
                Err(m) => Err(HttpError(m.clone())),
            }
        }

        fn get(
            &self,
            _: &str,
            bearer: &str,
            _: &[(&str, &str)],
        ) -> Result<HttpResponse, HttpError> {
            self.data(bearer)
        }

        fn patch_form(
            &self,
            _: &str,
            bearer: &str,
            _: &[(&str, &str)],
        ) -> Result<HttpResponse, HttpError> {
            self.data(bearer)
        }
    }

    // --- PKCE and random generation ---

    #[test]
    fn pkce_and_state_generation_meet_rfc7636_shape_and_differ_per_call() {
        let (a, b) = (generate_pkce().unwrap(), generate_pkce().unwrap());
        for p in [&a, &b] {
            assert_eq!(p.code_verifier.len(), 64);
            assert!(
                p.code_verifier
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~'))
            );
            // `plain` method: the challenge is the verifier itself.
            assert_eq!(p.code_challenge, p.code_verifier);
        }
        assert_ne!(a.code_verifier, b.code_verifier);

        let (s1, s2) = (generate_state().unwrap(), generate_state().unwrap());
        assert_eq!(s1.len(), 32);
        assert!(s1.chars().all(|c| c.is_ascii_alphanumeric()));
        assert_ne!(s1, s2);
    }

    #[test]
    fn random_alphanumeric_has_requested_length_and_covers_all_62_symbols_unbiased() {
        for len in [0, 1, 32, 1000] {
            assert_eq!(random_alphanumeric(len).unwrap().len(), len, "len {len}");
        }
        let mut counts = std::collections::BTreeMap::new();
        for c in random_alphanumeric(62_000).unwrap().chars() {
            *counts.entry(c).or_insert(0usize) += 1;
        }
        let all: BTreeSet<char> = ('a'..='z').chain('A'..='Z').chain('0'..='9').collect();
        assert_eq!(counts.keys().copied().collect::<BTreeSet<_>>(), all);
        // ~1000 each (sd ~31); 600..1400 is >12 sd wide.
        assert!(
            counts.values().all(|n| (600..=1400).contains(n)),
            "{counts:?}"
        );
    }

    /// A byte source replaying `bytes`, cycling.
    fn replay(bytes: &[u8]) -> impl FnMut(&mut [u8]) -> io::Result<()> + '_ {
        let mut i = 0;
        move |buf: &mut [u8]| {
            for slot in buf.iter_mut() {
                *slot = bytes[i % bytes.len()];
                i += 1;
            }
            Ok(())
        }
    }

    #[test]
    fn alphanumeric_from_maps_bytes_by_rejection_sampling() {
        let mut refill = vec![255u8; 63];
        refill.push(0);
        let cases: [(&str, usize, Vec<u8>, &str); 5] = [
            // 0 -> 'A', 25 -> 'Z', 26 -> 'a', 51 -> 'z', 52 -> '0', 61 -> '9'.
            ("alphabet order", 6, vec![0, 25, 26, 51, 52, 61], "AZaz09"),
            // 247 is the last byte accepted (62 * 4 - 1).
            ("wraps at 62", 4, vec![62, 63, 124, 247], "ABA9"),
            ("drops 248 and up", 2, vec![248, 0, 255, 1, 250], "AB"),
            ("refills rejected chunks", 5, refill, "AAAAA"),
            ("stops mid-chunk at len", 3, vec![0, 1, 2, 3, 4, 5], "ABC"),
        ];
        for (name, len, bytes, want) in cases {
            assert_eq!(
                alphanumeric_from(len, replay(&bytes)).unwrap(),
                want,
                "{name}"
            );
        }
        // Zero length reads nothing; a source failure propagates.
        let mut calls = 0;
        let out = alphanumeric_from(0, |_| {
            calls += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!((out.as_str(), calls), ("", 0));
        let err = alphanumeric_from(4, |_| Err(io::Error::other("no entropy"))).unwrap_err();
        assert_eq!(err.to_string(), "no entropy");
    }

    // --- Authorize URL and client_id ---

    #[test]
    fn authorize_url_carries_pkce_plain_query_with_encoded_redirect() {
        assert_eq!(
            authorize_url("cid", 8734, "challenge", "st").strip_prefix(AUTHORIZE_URL),
            Some(
                "?response_type=code&client_id=cid&code_challenge=challenge\
                 &code_challenge_method=plain&state=st\
                 &redirect_uri=http%3A%2F%2F127.0.0.1%3A8734%2Fcallback"
            )
        );
    }

    #[test]
    fn percent_decode_inverts_percent_encode() {
        for input in ["http://127.0.0.1:8734/callback", "a b&c=d/é~-._", ""] {
            assert_eq!(percent_decode(&percent_encode(input)), input);
        }
    }

    #[test]
    fn resolve_client_id_prefers_config_override_over_public_default() {
        let mut config = Config::default();
        assert_eq!(
            resolve_client_id(&config),
            "1c0e2546c3b0f9e8cfd215ba17fd0b15"
        );
        config.mal.client_id = "users-own-registered-client-id".to_string();
        assert_eq!(resolve_client_id(&config), "users-own-registered-client-id");
    }

    // --- Local callback listener ---

    fn send_raw_callback(addr: SocketAddr, query: &str) {
        use std::io::Read;
        if let Ok(mut stream) = TcpStream::connect(addr) {
            let req = format!("GET /callback?{query} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
            let _ = stream.write_all(req.as_bytes());
            let _ = stream.read(&mut [0u8; 512]);
        }
    }

    #[test]
    fn listener_resolves_by_state_and_error_or_times_out() {
        let code = |c: &str| Some(CallbackOutcome::Code(c.to_string()));
        let cases: [(&str, Vec<&str>, Option<CallbackOutcome>); 3] = [
            // A wrong state is ignored; the listener keeps waiting for the real one.
            (
                "state mismatch",
                vec!["code=x&state=wrong", "code=real&state=expected"],
                code("real"),
            ),
            (
                "denied",
                vec!["error=access_denied&state=expected"],
                Some(CallbackOutcome::Denied("access_denied".to_string())),
            ),
            ("no callback", vec![], None),
        ];
        for (name, queries, want) in cases {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let wait = Duration::from_millis(if want.is_some() { 5000 } else { 200 });
            let start = Instant::now();
            let handle = thread::spawn(move || listen_for_callback(&listener, "expected", wait));
            for q in queries {
                send_raw_callback(addr, q);
            }
            assert_eq!(handle.join().unwrap().ok(), want, "{name}");
            if want.is_none() {
                assert!(
                    start.elapsed() >= wait,
                    "{name}: returned before the timeout"
                );
            }
        }
    }

    // --- Token storage ---

    #[test]
    fn token_file_round_trips_and_missing_file_reads_as_none() {
        let dir = crate::testutil::tempdir().unwrap();
        let path = dir.path().join("mal_token.toml");
        assert_eq!(read_token(&path).unwrap(), None);
        let t = token("fake-access", "fake-refresh", 1_700_003_600);
        write_token(&path, &t).unwrap();
        assert_eq!(read_token(&path).unwrap(), Some(t));
    }

    #[cfg(unix)]
    #[test]
    fn token_write_is_private_atomic_and_leaves_no_temp_files() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = crate::testutil::tempdir().unwrap();
        let path = dir.path().join("mal_token.toml");
        write_token(&path, &token("a1", "r1", 1)).unwrap();
        let inode_before = std::fs::metadata(&path).unwrap().ino();
        write_token(&path, &token("a2", "r2", 1)).unwrap();
        let meta = std::fs::metadata(&path).unwrap();

        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        // Replaced by rename, not mutated in place.
        assert_ne!(meta.ino(), inode_before);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn token_debug_redacts_secrets_but_shows_expiry() {
        assert_eq!(
            format!("{:?}", token("secret-a", "secret-r", 1)),
            "TokenRecord { access_token: \"<redacted>\", refresh_token: \"<redacted>\", expires_at: 1 }"
        );
    }

    // --- Expiry-triggered refresh ---

    /// What the token file holds after the call.
    #[derive(Debug, PartialEq, Clone, Copy)]
    enum Stored {
        /// The pre-existing token, untouched.
        Kept,
        /// The pair the token endpoint issued.
        Renewed,
        Absent,
    }

    struct StatusCase {
        name: &'static str,
        client_id: &'static str,
        /// Expiry of the stored token; `None` means no token file.
        expiry: Option<u64>,
        reply: Reply,
        want: TokenStatus,
        stored: Stored,
    }

    const NOW: u64 = 1_000;
    const MARGIN: u64 = EXPIRY_SAFETY_MARGIN_SECS;

    /// An expiring token whose refresh succeeds; rows override what differs.
    fn status_base() -> StatusCase {
        StatusCase {
            name: "",
            client_id: "cid",
            expiry: Some(NOW + 10),
            reply: granted("new-access", "new-refresh", 3600),
            want: TokenStatus::Refreshed {
                expires_in_secs: 3600,
            },
            stored: Stored::Renewed,
        }
    }

    #[test]
    fn token_status_refreshes_only_near_expiry_and_keeps_dead_tokens() {
        let never = || Err("must not be called".to_string());
        let cases = [
            StatusCase {
                name: "empty client id",
                client_id: "",
                expiry: Some(NOW + 500),
                reply: never(),
                want: TokenStatus::NotConfigured,
                stored: Stored::Kept,
            },
            StatusCase {
                name: "no token file",
                expiry: None,
                reply: never(),
                want: TokenStatus::NotLoggedIn,
                stored: Stored::Absent,
                ..status_base()
            },
            StatusCase {
                name: "one second beyond the margin",
                expiry: Some(NOW + MARGIN + 1),
                reply: never(),
                want: TokenStatus::Valid {
                    expires_in_secs: MARGIN + 1,
                },
                stored: Stored::Kept,
                ..status_base()
            },
            StatusCase {
                name: "exactly at the margin",
                expiry: Some(NOW + MARGIN),
                ..status_base()
            },
            StatusCase {
                name: "expiring",
                ..status_base()
            },
            // A rejected refresh never overwrites the dead token.
            StatusCase {
                name: "refresh rejected",
                expiry: Some(NOW),
                reply: rejected(),
                want: TokenStatus::RefreshRejected(String::new()),
                stored: Stored::Kept,
                ..status_base()
            },
            StatusCase {
                name: "transport failure",
                expiry: Some(NOW),
                reply: Err("refused".to_string()),
                want: TokenStatus::NetworkError(String::new()),
                stored: Stored::Kept,
                ..status_base()
            },
        ];
        for c in cases {
            let dir = crate::testutil::tempdir().unwrap();
            let path = dir.path().join("mal_token.toml");
            let old = c.expiry.map(|e| token("old-access", "old-refresh", e));
            if let Some(t) = &old {
                write_token(&path, t).unwrap();
            }
            let client = FakeMal::new("", 401, c.reply);
            // Error messages are transport detail; compare the variant only.
            let got = match token_status(&client, &path, c.client_id, NOW) {
                TokenStatus::RefreshRejected(_) => TokenStatus::RefreshRejected(String::new()),
                TokenStatus::NetworkError(_) => TokenStatus::NetworkError(String::new()),
                other => other,
            };
            assert_eq!(got, c.want, "{}", c.name);
            let stored = match c.stored {
                Stored::Kept => old,
                Stored::Renewed => Some(token("new-access", "new-refresh", NOW + 3600)),
                Stored::Absent => None,
            };
            assert_eq!(
                read_token(&path).unwrap(),
                stored,
                "{}: stored token",
                c.name
            );
        }
    }

    // --- 401 recovery: the clock says valid, MAL says expired ---

    #[derive(Clone, Copy)]
    enum Call {
        Get,
        Patch,
    }

    struct RecoveryCase {
        name: &'static str,
        /// The only bearer the data API accepts.
        valid_bearer: &'static str,
        /// Status the data API answers for any other bearer.
        reject: u16,
        reply: Reply,
        calls: Vec<Call>,
        /// Per call: the HTTP status, or the transport error message.
        results: Vec<Result<u16, &'static str>>,
        /// Bearers the data API saw, in order; `None` leaves them unchecked.
        bearers: Option<Vec<&'static str>>,
        posts: u32,
        refresh_failed: bool,
        stored: Stored,
    }

    /// One stale-bearer GET that refreshes and succeeds; rows override what differs.
    fn recovery_base() -> RecoveryCase {
        RecoveryCase {
            name: "",
            valid_bearer: "fresh",
            reject: 401,
            reply: granted("fresh", "new-refresh", 3600),
            calls: vec![Call::Get],
            results: vec![Ok(200)],
            bearers: None,
            posts: 1,
            refresh_failed: false,
            stored: Stored::Renewed,
        }
    }

    #[test]
    fn refresh_on_401_client_retries_once_and_reuses_or_keeps_the_token() {
        let cases = [
            RecoveryCase {
                name: "stale token refreshes and retries",
                bearers: Some(vec!["stale", "fresh"]),
                ..recovery_base()
            },
            RecoveryCase {
                name: "later calls reuse the refreshed token",
                calls: vec![Call::Get, Call::Patch],
                results: vec![Ok(200), Ok(200)],
                bearers: Some(vec!["stale", "fresh", "fresh"]),
                ..recovery_base()
            },
            // A dead refresh token is tried once; the 401 comes back.
            RecoveryCase {
                name: "rejected refresh",
                reply: rejected(),
                calls: vec![Call::Get, Call::Get],
                results: vec![Ok(401), Ok(401)],
                refresh_failed: true,
                stored: Stored::Kept,
                ..recovery_base()
            },
            RecoveryCase {
                name: "transport failure is not a dead token",
                reply: Err("down".to_string()),
                results: vec![Err("down")],
                stored: Stored::Kept,
                ..recovery_base()
            },
            RecoveryCase {
                name: "still 401 after a refresh",
                valid_bearer: "never-issued",
                results: vec![Ok(401)],
                bearers: Some(vec!["stale", "fresh"]),
                ..recovery_base()
            },
            RecoveryCase {
                name: "non-401 failure never refreshes",
                reject: 403,
                results: vec![Ok(403)],
                bearers: Some(vec!["stale"]),
                posts: 0,
                stored: Stored::Kept,
                ..recovery_base()
            },
        ];
        for c in cases {
            let dir = crate::testutil::tempdir().unwrap();
            let path = dir.path().join("mal_token.toml");
            // The clock claims the stored token is valid.
            write_token(&path, &token("stale", "old-refresh", u64::MAX / 2)).unwrap();
            let inner = FakeMal::new(c.valid_bearer, c.reject, c.reply);
            let client = RefreshOn401Client::new(&inner, path.clone(), "cid");

            let got: Vec<Result<u16, String>> = c
                .calls
                .iter()
                .map(|call| match call {
                    Call::Get => client.get("https://x/a", "stale", &[]),
                    Call::Patch => client.patch_form("https://x/b", "stale", &[]),
                })
                .map(|r| r.map(|r| r.status).map_err(|e| e.0))
                .collect();
            let want: Vec<Result<u16, String>> = c
                .results
                .iter()
                .map(|r| r.map_err(str::to_string))
                .collect();
            assert_eq!(got, want, "{}: results", c.name);
            if let Some(b) = &c.bearers {
                assert_eq!(*inner.bearers_seen.borrow(), *b, "{}: bearers", c.name);
            }
            assert_eq!(inner.posts.get(), c.posts, "{}: refresh posts", c.name);
            assert_eq!(client.refresh_failed(), c.refresh_failed, "{}", c.name);
            // A renewed token's expiry is clock-derived; compare the pair only.
            let stored = read_token(&path).unwrap().unwrap();
            let want_pair = match c.stored {
                Stored::Renewed => ("fresh", "new-refresh"),
                _ => ("stale", "old-refresh"),
            };
            assert_eq!(
                (stored.access_token.as_str(), stored.refresh_token.as_str()),
                want_pair,
                "{}: stored token",
                c.name
            );
        }
    }

    #[test]
    fn transport_errors_display_as_cant_reach_message() {
        assert_eq!(
            TokenExchangeError::Transport("timed out".to_string()).to_string(),
            "can't reach MyAnimeList: timed out"
        );
        assert_eq!(
            AccessTokenError::NetworkError("connection failed".to_string()).to_string(),
            "can't reach MyAnimeList: connection failed"
        );
    }

    // --- Real network smoke tests ---

    /// The real client's TLS backend works: garbage credentials still get an
    /// HTTP rejection from MAL rather than a transport error.
    #[test]
    #[ignore = "makes a real (but harmless — garbage credentials, no login) network call to MyAnimeList"]
    fn real_curl_client_actually_reaches_mal_over_https() {
        let result = CurlClient.post_form(
            TOKEN_URL,
            &[
                ("client_id", "not-a-real-client-id"),
                ("grant_type", "authorization_code"),
                ("code", "not-a-real-code"),
                ("code_verifier", "not-a-real-verifier"),
                ("redirect_uri", &redirect_uri(8734)),
            ],
        );
        match result {
            Ok(resp) => assert!(
                resp.status >= 400,
                "expected rejection, got {}",
                resp.status
            ),
            Err(e) => panic!("expected an HTTP response from MAL, got a transport failure: {e}"),
        }
    }

    /// `DEFAULT_CLIENT_ID` authenticates without a secret. MAL checks the
    /// client before the code, so a fake code must fail on the code
    /// (`invalid_request`/`invalid_grant`), never `invalid_client`.
    #[test]
    #[ignore = "makes a real (but harmless — fake code, no login) network call to MyAnimeList"]
    fn default_client_id_authenticates_without_a_client_secret() {
        let result = CurlClient
            .post_form(
                TOKEN_URL,
                &[
                    ("client_id", DEFAULT_CLIENT_ID),
                    ("grant_type", "authorization_code"),
                    ("code", "deliberately-fake-code-value"),
                    (
                        "code_verifier",
                        "deliberately-fake-verifier-value-1234567890123",
                    ),
                    ("redirect_uri", &redirect_uri(8734)),
                ],
            )
            .expect("expected an HTTP response from MAL, not a transport failure");
        assert!(
            !result.body.contains("invalid_client"),
            "DEFAULT_CLIENT_ID rejected at client authentication; it likely has a \
             client_secret assigned that this PKCE-only flow doesn't send. Got: {}",
            result.body
        );
    }
}
