//! Browser-based sign-in to the Sakana AI console.
//!
//! `login()` starts a loopback HTTP server, opens the console's `/cli-auth`
//! page, and waits for the page to POST the freshly created API key back.
//! Storage is [`crate::credentials`]'s business; this module only obtains
//! the key.

use anyhow::{Context, Result};
use std::borrow::Cow;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::client::LlmError;
use crate::constants::login::{LOGIN_TIMEOUT, MAX_REQUEST_BYTES};
use crate::error::CodedError;
use crate::providers::{self, Account};
use crate::sliceutils::find_subslice;

/// Error returned when obtaining or storing an API key during login fails.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LoginError {
    ProviderNotSupported,
    StoreKey,
    LoadKey,
    EmptyKey,
    Timeout,
    StartSession,
}

impl std::fmt::Display for LoginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ProviderNotSupported => {
                write!(f, "current provider does not support login flow.")
            }
            Self::StoreKey => {
                write!(f, "failed to store API key")
            }
            Self::LoadKey => {
                write!(f, "failed to load API key")
            }
            Self::EmptyKey => {
                write!(f, "empty key is not allowed")
            }
            Self::Timeout => {
                write!(f, "timeout while waiting an API key")
            }
            Self::StartSession => {
                write!(f, "failed to start login session")
            }
        }
    }
}

impl std::error::Error for LoginError {}

impl CodedError for LoginError {
    fn code(&self) -> Cow<'_, str> {
        match self {
            Self::ProviderNotSupported => Cow::Borrowed("login.not_supported"),
            Self::StoreKey => Cow::Borrowed("login.store_key"),
            Self::LoadKey => Cow::Borrowed("login.load_key"),
            Self::EmptyKey => Cow::Borrowed("login.empty_key"),
            Self::Timeout => Cow::Borrowed("login.timeout"),
            Self::StartSession => Cow::Borrowed("login.start_session"),
        }
    }

    fn params(&self) -> Cow<'_, serde_json::Map<String, serde_json::Value>> {
        Cow::Owned(serde_json::Map::new())
    }
}

/// What the console page delivers to the loopback listener.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowserCallback {
    pub api_key: String,
    /// The callback's fields besides `state` and `api_key`, untouched.
    /// Callers read the ones they know.
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Run the interactive login flow and persist the key. `manual` skips the
/// loopback server: the console page just displays the key for pasting
/// (headless / SSH / browsers that block localhost requests).
///
/// Returns the callback's other fields ([`BrowserCallback::extra`]); the
/// manual flow has none.
pub async fn login(manual: bool) -> Result<serde_json::Map<String, serde_json::Value>, LoginError> {
    // Keep the original error contract for callers matching on LoginError.
    login_with_details(manual).await.map_err(|error| {
        error
            .downcast::<LoginError>()
            .unwrap_or(LoginError::LoadKey)
    })
}

/// Sign in and save the key, preserving model discovery errors for the caller.
///
/// # Errors
/// Returns an error if login, required discovery or credential storage fails.
pub async fn login_with_details(
    manual: bool,
) -> Result<serde_json::Map<String, serde_json::Value>> {
    let callback = request_key(manual).await?;
    let account = Account::active();
    validate_login(account, &callback.api_key).await?;
    let store = account
        .store_api_key(&callback.api_key)
        .map_err(|_| LoginError::StoreKey)?;
    eprintln!("Logged in. Key saved to {store}.");
    Ok(callback.extra)
}

async fn request_key(manual: bool) -> Result<BrowserCallback, LoginError> {
    let provider = providers::active();
    let console = provider.sakana_console_url();

    if manual {
        if let Some(console) = console {
            let host = hostname();
            let url = format!("{console}/cli-auth?manual=1&host={}", percent_encode(&host));
            eprintln!(
                "Open this URL in a browser, sign in, then paste the API key below:\n\n  {url}\n"
            );
        } else if let Some(url) = provider.api_key_url() {
            eprintln!(
                "Paste an API key for {} from {url}:",
                provider.display_name()
            );
        } else {
            eprintln!("Paste your API key below:");
        }
        eprint!("API key: ");
        let key = read_line_from_stdin()
            .await
            .map_err(|_| LoginError::LoadKey)?;
        let key = key.trim();
        if key.is_empty() {
            return Err(LoginError::EmptyKey);
        }
        return Ok(BrowserCallback {
            api_key: key.to_owned(),
            extra: serde_json::Map::new(),
        });
    }

    let console = console.ok_or(LoginError::ProviderNotSupported)?;
    let login = BrowserLogin::start(&console)
        .await
        .map_err(|_| LoginError::StartSession)?;

    eprintln!("Opening browser to complete login:\n\n  {}\n", login.url);
    eprintln!(
        "(If the browser does not open, copy the URL above. Stuck? Try `sakana login --manual`.)"
    );
    open_browser(&login.url);

    login.finish().await.map_err(|_| LoginError::Timeout)
}

/// Check a candidate key and return the model list when discovery is required.
///
/// # Errors
/// Returns an error if the key is empty, discovery fails or no models are available.
pub async fn validate_login(account: Account, key: &str) -> Result<Option<Vec<String>>> {
    anyhow::ensure!(!key.trim().is_empty(), LoginError::EmptyKey);
    let provider = account.provider();
    if !provider.requires_model_discovery() {
        return Ok(None);
    }
    let models = crate::model_catalog::refresh_for(account, key)
        .await
        .map_err(|error| discovery_error(provider.display_name(), error))?;
    anyhow::ensure!(
        !models.is_empty(),
        "No models available for {} with this API key",
        provider.display_name()
    );
    Ok(Some(models))
}

fn discovery_error(name: &str, error: LlmError) -> anyhow::Error {
    // A provider can echo an API key in a response. Retain the status for
    // callers that offer another sign-in attempt, never the response body.
    if let LlmError::Http {
        status,
        retry_after,
        ..
    } = error
    {
        let message = match status {
            401 => format!("{name} rejected this API key. Check the key and try again."),
            _ => format!("Could not check the API key for {name} (HTTP {status})."),
        };
        return anyhow::Error::new(LlmError::Http {
            status,
            body: String::new(),
            retry_after,
        })
        .context(message);
    }
    anyhow::anyhow!("Could not check the API key for {name}. Check your connection and try again.")
}

/// A browser login in progress: the console URL to open and the loopback
/// wait for the callback.
///
/// Persists nothing — the caller stores the key, so a full-screen UI can
/// render the URL and own the whole flow.
pub struct BrowserLogin {
    listener: TcpListener,
    state: String,
    console: String,
    /// The console page that creates the key and POSTs it back.
    pub url: String,
}

impl BrowserLogin {
    /// Bind the loopback port and build the console URL; opens no browser.
    ///
    /// # Errors
    /// When the loopback port cannot be bound.
    pub async fn start(console: &str) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .context("bind loopback")?;
        let port = listener.local_addr()?.port();
        let state = random_state();
        let url = format!(
            "{console}/cli-auth?port={port}&state={state}&host={}",
            percent_encode(&hostname())
        );
        Ok(Self {
            listener,
            state,
            console: console.to_owned(),
            url,
        })
    }

    /// Wait for the console to POST the key back; returns it unstored.
    ///
    /// # Errors
    /// After 5 minutes without a valid key.
    pub async fn finish(self) -> Result<BrowserCallback> {
        tokio::time::timeout(
            LOGIN_TIMEOUT,
            wait_for_key(self.listener, &self.state, &self.console),
        )
        .await
        .context("login timed out after 5 minutes")?
    }
}

/// Accept loopback connections until the console page delivers a key POST
/// whose state matches. Wrong-state or malformed requests are rejected and
/// the wait continues.
async fn wait_for_key(
    listener: TcpListener,
    state: &str,
    console: &str,
) -> Result<BrowserCallback> {
    loop {
        let (stream, _) = listener
            .accept()
            .await
            .context("accept loopback connection")?;
        if let Some(callback) = handle_connection(stream, state, console).await {
            return Ok(callback);
        }
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    state: &str,
    console: &str,
) -> Option<BrowserCallback> {
    let req = read_request(&mut stream).await?;
    let (method, path) = request_line(&req)?;

    // Preflight: Chrome sends OPTIONS with Private Network Access headers
    // before an HTTPS page may POST to 127.0.0.1.
    if method == "OPTIONS" {
        respond(&mut stream, "204 No Content", console, "").await;
        return None;
    }
    if method != "POST" || path != "/callback" {
        respond(&mut stream, "404 Not Found", console, "not found").await;
        return None;
    }

    let body = req.split("\r\n\r\n").nth(1).unwrap_or("");
    let Ok(mut json) = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(body)
    else {
        respond(&mut stream, "400 Bad Request", console, "bad json").await;
        return None;
    };
    let got_state = json.remove("state");
    let api_key = json.remove("api_key");
    let got_state = got_state.as_ref().and_then(|v| v.as_str()).unwrap_or("");
    let api_key = api_key.as_ref().and_then(|v| v.as_str()).unwrap_or("");
    if got_state != state || api_key.is_empty() {
        respond(&mut stream, "403 Forbidden", console, "state mismatch").await;
        return None;
    }
    respond(&mut stream, "200 OK", console, "ok").await;
    Some(BrowserCallback {
        api_key: api_key.to_owned(),
        extra: json,
    })
}

/// Read one HTTP request: headers, then exactly Content-Length body bytes.
async fn read_request(stream: &mut TcpStream) -> Option<String> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let head_end = find_subslice(&buf, b"\r\n\r\n");
        if let Some(end) = head_end {
            let head = std::str::from_utf8(&buf[..end]).ok()?;
            let content_length: usize = head
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|v| v.trim().to_owned())
                })
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let total = end + 4 + content_length;
            if total > MAX_REQUEST_BYTES {
                return None;
            }
            if buf.len() >= total {
                return String::from_utf8(buf).ok();
            }
        } else if buf.len() > MAX_REQUEST_BYTES {
            return None;
        }
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return String::from_utf8(buf).ok();
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

fn request_line(req: &str) -> Option<(&str, &str)> {
    let mut parts = req.lines().next()?.split_whitespace();
    Some((parts.next()?, parts.next()?))
}

async fn respond(stream: &mut TcpStream, status: &str, console: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\n\
         Access-Control-Allow-Origin: {console}\r\n\
         Access-Control-Allow-Methods: POST, OPTIONS\r\n\
         Access-Control-Allow-Headers: content-type\r\n\
         Access-Control-Allow-Private-Network: true\r\n\
         Content-Type: text/plain\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    // Best-effort: key already accepted/rejected; never abort login over a failed write.
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.shutdown().await;
}

fn random_state() -> String {
    let bytes: [u8; 16] = rand::random();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hostname() -> String {
    std::process::Command::new("hostname")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_owned())
}

/// Keep alphanumerics, dash, dot, underscore; percent-encode the rest.
const QUERY_ENCODE_SET: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_');

pub(crate) fn percent_encode(s: &str) -> String {
    percent_encoding::utf8_percent_encode(s, QUERY_ENCODE_SET).to_string()
}

/// Open `url` in the OS default browser (best-effort).
pub fn open_browser(url: &str) {
    let _ = open::that_detached(url);
}

async fn read_line_from_stdin() -> Result<String> {
    use tokio::io::AsyncBufReadExt;
    let mut line = String::new();
    tokio::io::BufReader::new(tokio::io::stdin())
        .read_line(&mut line)
        .await
        .context("read stdin")?;
    Ok(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_errors_keep_auth_status_without_echoing_untrusted_responses() {
        for status in [401, 403, 503] {
            let error = discovery_error(
                "Example",
                LlmError::from_http_status(status, "sensitive-key".to_owned(), None),
            );
            assert!(!format!("{error:#}").contains("sensitive-key"));
            assert!(error.to_string().contains("Example"));
            assert!(matches!(
                error.downcast_ref::<LlmError>(),
                Some(LlmError::Http { status: actual, .. }) if *actual == status
            ));
        }
    }

    #[tokio::test]
    async fn optional_discovery_never_requires_network_during_sign_in() {
        let default = Account::default_account();
        assert!(!default.provider().requires_model_discovery());
        assert!(validate_login(default, "   ").await.is_err());
        assert_eq!(validate_login(default, "test-key").await.unwrap(), None);
    }

    fn url_param<'a>(url: &'a str, name: &str) -> &'a str {
        url.split(&format!("{name}="))
            .nth(1)
            .and_then(|s| s.split('&').next())
            .unwrap()
    }

    async fn post(port: u16, body: String) {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let req = format!(
            "POST /callback HTTP/1.1\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out).await;
    }

    /// The loopback wait rejects a wrong-state POST and keeps waiting, then
    /// returns the key from a valid one — without persisting anything.
    #[tokio::test]
    async fn browser_login_returns_the_posted_key() {
        let login = BrowserLogin::start("http://console").await.unwrap();
        let port: u16 = url_param(&login.url, "port").parse().unwrap();
        let state = url_param(&login.url, "state").to_owned();

        let poster = tokio::spawn(async move {
            post(port, r#"{"state":"wrong","api_key":"evil"}"#.to_owned()).await;
            post(port, format!(r#"{{"state":"{state}","api_key":"k-123"}}"#)).await;
        });

        let callback = login.finish().await.unwrap();
        assert_eq!(
            callback,
            BrowserCallback {
                api_key: "k-123".to_owned(),
                extra: serde_json::Map::new(),
            }
        );
        poster.await.unwrap();
    }

    /// Fields besides `state` and `api_key` come back as sent, unparsed.
    #[tokio::test]
    async fn browser_login_returns_the_other_fields_untouched() {
        let login = BrowserLogin::start("http://console").await.unwrap();
        let port: u16 = url_param(&login.url, "port").parse().unwrap();
        let state = url_param(&login.url, "state").to_owned();
        let poster = tokio::spawn(post(
            port,
            format!(r#"{{"state":"{state}","api_key":"k-123","grant":{{"amount":"5"}},"n":null}}"#),
        ));

        let callback = login.finish().await.unwrap();
        poster.await.unwrap();
        assert_eq!(callback.api_key, "k-123");
        assert_eq!(
            serde_json::Value::Object(callback.extra),
            serde_json::json!({ "grant": { "amount": "5" }, "n": null })
        );
    }
}
