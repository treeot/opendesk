//! HTTP to the company's console.
//!
//! Everything the console sends is untrusted: responses are size-capped here
//! and checked in `company.rs` before anything uses them. Redirects are never
//! followed, so the device token only goes to the address the user typed.

use super::audit_queue::QueuedEvent;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Room for a sync with thousands of devices.
const MAX_SYNC_BYTES: usize = 4 * 1024 * 1024;
const MAX_REPLY_BYTES: usize = 64 * 1024;
/// Longest console message shown to the user.
const MAX_MESSAGE_CHARS: usize = 300;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ConsoleError {
    /// No answer: offline, wrong address, TLS failure, timeout.
    Unreachable(String),
    /// The console said no. `code` is empty when the answer wasn't one of
    /// its own errors (a proxy's page, for example).
    Refused { status: u16, code: String, message: String },
    /// An answer that makes no sense or breaks the limits.
    Invalid(String),
}

impl ConsoleError {
    /// The administrator removed this device, so the company state goes.
    /// Only the console's own 401 counts, never a proxy's or a login page's.
    pub(crate) fn is_removed(&self) -> bool {
        matches!(self, Self::Refused { status: 401, code, .. } if code == "device_removed")
    }

    /// The console itself found something wrong with the request, so sending
    /// it again can't work.
    pub(crate) fn is_bad_request(&self) -> bool {
        matches!(self, Self::Refused { status: 400 | 422, code, .. } if !code.is_empty())
    }

    /// What to tell the user.
    pub(crate) fn text(&self) -> String {
        match self {
            Self::Unreachable(message) | Self::Invalid(message) => message.clone(),
            Self::Refused { status, code, message } => match code.as_str() {
                "code_invalid" => "That enrollment code isn't valid. It may have expired or been used up. Ask your administrator for a new one.".into(),
                "seat_limit" => "The company has no free device seats. Ask your administrator to add one.".into(),
                "plan_inactive" => "The company's plan isn't active. Ask your administrator.".into(),
                "peer_id_taken" => "Another device in the console already has this ID. Ask your administrator to remove it, or get a new ID for this device.".into(),
                "leave_forbidden" => "Your company doesn't let devices leave on their own. Ask your administrator to remove this one.".into(),
                "device_removed" => "Your administrator removed this device from the company.".into(),
                _ if *status == 429 => "The company console is limiting requests from your network. Wait a minute and try again.".into(),
                "" => format!("The company console answered with an error (HTTP {status}). Check the address."),
                _ if message.is_empty() => format!("The company console refused the request ({code})."),
                _ => format!("The company console says: {message}"),
            },
        }
    }
}

/// The console address the user typed, as an origin like
/// `https://console.example.com`. Plain http only works for this computer.
pub(crate) fn console_origin(input: &str) -> Result<String, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("Enter the console address your administrator gave you.".into());
    }
    if input.len() > 300 {
        return Err("That console address is too long.".into());
    }
    let full = if input.contains("://") { input.to_owned() } else { format!("https://{input}") };
    let bad = || "That isn't a console address. It looks like https://console.example.com.".to_owned();
    let url = reqwest::Url::parse(&full).map_err(|_| bad())?;
    let host = url.host_str().ok_or_else(bad)?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("Leave the user name and password out of the console address.".into());
    }
    match url.scheme() {
        "https" => {}
        "http" if is_local(host) => {}
        "http" => return Err("The console address must start with https://.".into()),
        _ => return Err(bad()),
    }
    Ok(url.origin().ascii_serialization())
}

fn is_local(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host == "localhost" || host.parse::<std::net::IpAddr>().is_ok_and(|address| address.is_loopback())
}

/// Keeps text from the console to one short, printable line.
pub(crate) fn clean_text(text: &str, max_chars: usize) -> String {
    let line: String = text.chars().map(|c| if c.is_whitespace() { ' ' } else { c }).filter(|c| !c.is_control() && !is_invisible(*c)).collect();
    line.trim().chars().take(max_chars).collect::<String>().trim_end().to_owned()
}

/// Direction overrides and zero-width characters, which can make a name read
/// as another one.
fn is_invisible(c: char) -> bool {
    matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
}

#[derive(Serialize)]
pub(crate) struct EnrollRequest<'a> {
    pub(crate) code: &'a str,
    pub(crate) peer_id: &'a str,
    pub(crate) name: &'a str,
    pub(crate) os: &'a str,
    pub(crate) app_version: &'a str,
}

/// No `Debug`: it holds the device token.
#[derive(Deserialize)]
pub(crate) struct Enrolled {
    pub(crate) device_id: String,
    pub(crate) device_token: String,
    pub(crate) org_name: String,
}

#[derive(Serialize)]
pub(crate) struct SyncRequest<'a> {
    pub(crate) peer_id: &'a str,
    pub(crate) os: &'a str,
    pub(crate) app_version: &'a str,
    pub(crate) hostname: &'a str,
}

#[derive(Serialize)]
struct AuditRequest<'a> {
    /// Sequence numbers count per source. Absent for the signed-in app.
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<&'a str>,
    events: &'a [QueuedEvent],
}
#[derive(Deserialize)]
struct AuditReply { accepted_through: u64 }
#[derive(Deserialize)]
struct ErrorReply { error: ErrorBody }
#[derive(Deserialize)]
struct ErrorBody {
    code: String,
    #[serde(default)]
    message: String,
}

#[derive(Clone)]
pub(crate) struct Console {
    http: reqwest::Client,
    origin: String,
}

impl Console {
    /// `origin` as [`console_origin`] returns it.
    pub(crate) fn new(origin: &str) -> Result<Self, String> {
        // Checked again because it also comes from a file on disk.
        let origin = console_origin(origin)?;
        host_core::relay_client::install_crypto_provider();
        let https = origin.starts_with("https://");
        let mut http = reqwest::Client::builder()
            .https_only(https)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(TIMEOUT)
            .user_agent("OpenDesk");
        if !https {
            // A proxy would see the token in the clear.
            http = http.no_proxy();
        }
        let http = http.build().map_err(|error| format!("Couldn't prepare the console connection: {error}"))?;
        Ok(Self { http, origin })
    }

    pub(crate) async fn enroll(&self, request: &EnrollRequest<'_>) -> Result<Enrolled, ConsoleError> {
        parse(&self.post("/api/device/enroll", None, request, MAX_REPLY_BYTES).await?)
    }

    /// The raw answer; see `company::parse_sync`.
    pub(crate) async fn sync(&self, token: &str, request: &SyncRequest<'_>) -> Result<Vec<u8>, ConsoleError> {
        self.post("/api/device/sync", Some(token), request, MAX_SYNC_BYTES).await
    }

    /// Returns the highest sequence number the console now has.
    pub(crate) async fn audit(&self, token: &str, source: Option<&str>, events: &[QueuedEvent]) -> Result<u64, ConsoleError> {
        let reply: AuditReply = parse(&self.post("/api/device/audit", Some(token), &AuditRequest { source, events }, MAX_REPLY_BYTES).await?)?;
        Ok(reply.accepted_through)
    }

    pub(crate) async fn leave(&self, token: &str) -> Result<(), ConsoleError> {
        self.post("/api/device/leave", Some(token), &serde_json::json!({}), MAX_REPLY_BYTES).await.map(|_| ())
    }

    async fn post(&self, path: &str, token: Option<&str>, body: &impl Serialize, cap: usize) -> Result<Vec<u8>, ConsoleError> {
        let body = serde_json::to_vec(body).map_err(|error| ConsoleError::Invalid(error.to_string()))?;
        let mut request = self.http.post(format!("{}{path}", self.origin)).header("content-type", "application/json").body(body);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let unreachable = |error: reqwest::Error| {
            log::info!("company console request failed: {}", error.without_url());
            ConsoleError::Unreachable(format!("Couldn't reach the company console at {}. Check the address and your connection.", self.origin))
        };
        let mut response = request.send().await.map_err(unreachable)?;
        let status = response.status();
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(unreachable)? {
            if bytes.len() + chunk.len() > cap {
                return Err(ConsoleError::Invalid("The company console's answer is too big.".into()));
            }
            bytes.extend_from_slice(&chunk);
        }
        if status.is_success() {
            return Ok(bytes);
        }
        let (code, message) = serde_json::from_slice::<ErrorReply>(&bytes).map(|reply| (clean_text(&reply.error.code, 64), clean_text(&reply.error.message, MAX_MESSAGE_CHARS))).unwrap_or_default();
        Err(ConsoleError::Refused { status: status.as_u16(), code, message })
    }
}

fn parse<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, ConsoleError> {
    // The parser's own message could quote the answer, token included.
    serde_json::from_slice(bytes).map_err(|_| ConsoleError::Invalid("The company console sent an answer OpenDesk doesn't understand. Update OpenDesk, or check the address.".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::company::mock::{MockConsole, Reply};

    #[test]
    fn console_addresses_are_https_origins() {
        assert_eq!(console_origin(" console.example.com ").unwrap(), "https://console.example.com");
        assert_eq!(console_origin("https://Console.Example.com:8443/devices?x=1#y").unwrap(), "https://console.example.com:8443");
        for local in ["http://localhost:4000", "http://127.0.0.1:4000", "http://[::1]:4000"] {
            assert_eq!(console_origin(local).unwrap(), local);
        }
        for bad in ["", "http://console.example.com", "http://10.0.0.2", "http://localhost.evil.com", "ftp://x", "https://user:pw@console.example.com", "https://", "javascript://x"] {
            assert!(console_origin(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn console_text_becomes_one_plain_line() {
        assert_eq!(clean_text("  Acme\n\u{202e}Corp\u{0} ", 64), "Acme Corp");
        assert_eq!(clean_text(&"x".repeat(100), 10).len(), 10);
    }

    #[tokio::test]
    async fn redirects_are_not_followed_and_never_see_the_token() {
        let other = MockConsole::start(vec![Reply::json(200, "{}")]).await;
        let console = MockConsole::start(vec![Reply::redirect(&format!("{}/api/device/leave", other.url))]).await;
        let error = Console::new(&console.url).unwrap().leave("secret").await.unwrap_err();
        assert!(matches!(error, ConsoleError::Refused { status: 307, .. }), "{error:?}");
        assert!(other.requests().is_empty());
    }

    #[tokio::test]
    async fn oversized_and_foreign_answers_are_refused() {
        let huge = format!(r#"{{"accepted_through":1,"x":"{}"}}"#, "x".repeat(MAX_REPLY_BYTES));
        let console = MockConsole::start(vec![Reply::json(200, &huge), Reply::json(200, "<html>"), Reply::json(401, "<html>login</html>"), Reply::json(500, r#"{"error":{"code":"oops","message":"Bad\nday"}}"#)]).await;
        let client = Console::new(&console.url).unwrap();
        assert!(matches!(client.audit("t", None, &[]).await, Err(ConsoleError::Invalid(_))));
        assert!(matches!(client.audit("t", None, &[]).await, Err(ConsoleError::Invalid(_))));
        let proxy = client.audit("t", None, &[]).await.unwrap_err();
        assert!(!proxy.is_removed(), "only the console itself can remove a device");
        assert_eq!(client.audit("t", None, &[]).await.unwrap_err().text(), "The company console says: Bad day");
    }

    #[tokio::test]
    async fn an_unreachable_console_says_so() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let error = Console::new(&url).unwrap().leave("secret").await.unwrap_err();
        assert!(matches!(&error, ConsoleError::Unreachable(message) if message.contains(&url) && !message.contains("secret")), "{error:?}");
    }
}
