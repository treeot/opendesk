//! Relay settings, read from environment variables and checked up front. A
//! bad value stops the relay at startup with a message naming the variable,
//! rather than being silently replaced by a default.

use crate::client_ip::{TrustedProxies, DEFAULT_TRUSTED_PROXIES};
use crate::private::PrivateConfig;
use crate::registry::RegistryConfig;
use crate::turn::TurnConfig;
use crate::RelayConfig;
use protocol::pass::{PassKey, Uuid};
use std::net::SocketAddr;
use std::time::Duration;

const DEFAULT_PORT: u16 = 8080;
const DEFAULT_MAX_CONNECTIONS: usize = 10_000;
const DEFAULT_MAX_CONNECTIONS_PER_IP: usize = 50;
/// Under Docker's default 10 s stop timeout, so sessions get their close
/// frames and the state file is saved before a SIGKILL.
const DEFAULT_SHUTDOWN_GRACE_SECS: u64 = 8;
const DEFAULT_TURN_TTL_SECS: u64 = 12 * 3600;
/// Cloudflare refuses a longer credential lifetime.
const MAX_TURN_TTL_SECS: u64 = 48 * 3600;
const DEFAULT_TURN_MAX_SESSIONS: usize = 100;
/// Every key may be tried for each pass.
const MAX_PASS_KEYS: usize = 8;
// A private relay admits only devices with a pass, and a whole office often
// shares one address, so its per-IP defaults are higher.
const PRIVATE_MAX_CONNECTIONS_PER_IP: usize = 1000;
const PRIVATE_NEW_ID_BURST: u32 = 1000;
const PRIVATE_ATTEMPT_BURST: u32 = 200;
const CONSOLE_INTERVAL: Duration = Duration::from_secs(60);

/// Every variable the relay reads, so a typo can be pointed out.
const KNOWN: &[&str] = &[
    "RELAY_SESSION_CONTROL_BURST", "RELAY_SESSION_CONTROL_PER_SEC", "RELAY_MAX_BYTES_PER_SEC", "RELAY_BYTE_BURST",
    "RELAY_HANDSHAKE_TIMEOUT_SECS", "RELAY_PAIR_TIMEOUT_SECS", "RELAY_IDLE_TIMEOUT_SECS", "RELAY_MAX_SIGNAL_MESSAGE_BYTES",
    "RELAY_CONNECTION_ATTEMPT_BURST", "RELAY_CONNECTION_ATTEMPT_REFILL_SECS", "RELAY_SWEEP_SECS",
    "RELAY_ID_LEASE_SECS", "RELAY_OWNERSHIP_GRACE_SECS", "RELAY_UNPAIRED_ID_LEASE_SECS", "RELAY_MAX_ID_BINDINGS",
    "RELAY_MAX_RATE_ENTRIES", "RELAY_CONNECT_BURST", "RELAY_CONNECT_REFILL_SECS", "RELAY_NEW_ID_BURST",
    "RELAY_NEW_ID_REFILL_SECS", "RELAY_STATE_FILE", "RELAY_MAX_CONNECTIONS", "RELAY_MAX_CONNECTIONS_PER_IP",
    "RELAY_TRUSTED_PROXIES", "RELAY_SHUTDOWN_GRACE_SECS", "RELAY_METRICS_ADDR",
    "RELAY_TURN_KEY_ID", "RELAY_TURN_KEY_API_TOKEN", "RELAY_TURN_TTL_SECS", "RELAY_TURN_MAX_SESSIONS",
    "RELAY_CONSOLE_URL", "RELAY_CONSOLE_TOKEN", "RELAY_ID", "RELAY_PASS_KEYS",
];

/// Validated relay settings.
#[derive(Clone)]
pub struct Settings {
    pub(crate) relay: RelayConfig,
    pub(crate) registry: RegistryConfig,
    pub(crate) max_connections: usize,
    pub(crate) max_connections_per_ip: usize,
    pub(crate) proxies: TrustedProxies,
    /// `None` leaves TURN off.
    pub(crate) turn: Option<TurnConfig>,
    /// `None` serves everyone and ignores passes.
    pub(crate) private: Option<PrivateConfig>,
    port: u16,
    shutdown_grace: Duration,
    metrics_addr: Option<SocketAddr>,
}

/// Every problem found in the environment, one per line.
#[derive(Debug)]
pub struct ConfigError(Vec<String>);

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid relay configuration:")?;
        for problem in &self.0 { write!(f, "\n  {problem}")?; }
        Ok(())
    }
}

impl std::error::Error for ConfigError {}

impl Settings {
    /// Reads the process environment. Unknown `RELAY_*` variables are logged,
    /// not rejected.
    pub fn from_env() -> Result<Self, ConfigError> {
        for (name, _) in std::env::vars_os() {
            let Some(name) = name.to_str() else { continue };
            if name.starts_with("RELAY_") && !KNOWN.contains(&name) { log::warn!("ignoring unknown setting {name}"); }
        }
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// Reads settings through `lookup` instead of the process environment.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let mut env = Env { lookup: &lookup, errors: Vec::new() };
        let private = env.private();
        let mut defaults = RelayConfig::default();
        if private.is_some() { defaults.connection_attempt_burst = PRIVATE_ATTEMPT_BURST; }
        let relay = RelayConfig {
            session_control_burst: env.u64("RELAY_SESSION_CONTROL_BURST", defaults.session_control_burst),
            session_control_per_sec: env.u64("RELAY_SESSION_CONTROL_PER_SEC", defaults.session_control_per_sec),
            bytes_per_sec: env.u64("RELAY_MAX_BYTES_PER_SEC", defaults.bytes_per_sec),
            byte_burst: env.u64("RELAY_BYTE_BURST", defaults.byte_burst),
            handshake_timeout: env.secs("RELAY_HANDSHAKE_TIMEOUT_SECS", defaults.handshake_timeout),
            pair_timeout: env.secs("RELAY_PAIR_TIMEOUT_SECS", defaults.pair_timeout),
            idle_timeout: env.secs("RELAY_IDLE_TIMEOUT_SECS", defaults.idle_timeout),
            max_signal_message: env.usize("RELAY_MAX_SIGNAL_MESSAGE_BYTES", defaults.max_signal_message),
            connection_attempt_burst: env.u32("RELAY_CONNECTION_ATTEMPT_BURST", defaults.connection_attempt_burst),
            connection_attempt_refill: env.secs("RELAY_CONNECTION_ATTEMPT_REFILL_SECS", defaults.connection_attempt_refill),
            sweep_interval: env.secs("RELAY_SWEEP_SECS", defaults.sweep_interval),
        };
        if relay.byte_burst < relay.max_signal_message as u64 {
            env.errors.push(format!(
                "RELAY_BYTE_BURST ({}) must be at least RELAY_MAX_SIGNAL_MESSAGE_BYTES ({}), or the largest frames can never be forwarded",
                relay.byte_burst, relay.max_signal_message,
            ));
        }

        let mut defaults = RegistryConfig::default();
        if private.is_some() { defaults.new_id_burst = PRIVATE_NEW_ID_BURST; }
        // RELAY_OWNERSHIP_GRACE_SECS is the older name for the lease.
        let old_lease = env.secs("RELAY_OWNERSHIP_GRACE_SECS", defaults.lease);
        let registry = RegistryConfig {
            lease: env.secs("RELAY_ID_LEASE_SECS", old_lease),
            unpaired_lease: env.secs("RELAY_UNPAIRED_ID_LEASE_SECS", defaults.unpaired_lease),
            max_bindings: env.usize("RELAY_MAX_ID_BINDINGS", defaults.max_bindings),
            max_rate_entries: env.usize("RELAY_MAX_RATE_ENTRIES", defaults.max_rate_entries),
            connect_burst: env.u32("RELAY_CONNECT_BURST", defaults.connect_burst),
            connect_refill: env.secs("RELAY_CONNECT_REFILL_SECS", defaults.connect_refill),
            new_id_burst: env.u32("RELAY_NEW_ID_BURST", defaults.new_id_burst),
            new_id_refill: env.secs("RELAY_NEW_ID_REFILL_SECS", defaults.new_id_refill),
            takeover_limit: defaults.takeover_limit,
            takeover_window: defaults.takeover_window,
            state_file: env.raw("RELAY_STATE_FILE").map(Into::into),
        };

        let proxy_list = env.raw("RELAY_TRUSTED_PROXIES").unwrap_or_else(|| DEFAULT_TRUSTED_PROXIES.to_owned());
        let (proxies, invalid) = TrustedProxies::parse(&proxy_list);
        if !invalid.is_empty() {
            env.errors.push(format!("RELAY_TRUSTED_PROXIES has invalid entries {invalid:?}; expected CIDRs like 10.0.0.0/8, or `none`"));
        }

        let port = match env.raw("PORT") {
            None => DEFAULT_PORT,
            Some(value) => match value.parse::<u16>() {
                Ok(port) if port > 0 => port,
                _ => { env.errors.push(format!("PORT must be a port number from 1 to 65535, got {value:?}")); DEFAULT_PORT }
            },
        };
        let metrics_addr = env.raw("RELAY_METRICS_ADDR").and_then(|value| match value.parse::<SocketAddr>() {
            Ok(addr) => Some(addr),
            Err(_) => { env.errors.push(format!("RELAY_METRICS_ADDR must be an address and port such as 127.0.0.1:9100, got {value:?}")); None }
        });

        let turn = env.turn();
        let per_ip = if private.is_some() { PRIVATE_MAX_CONNECTIONS_PER_IP } else { DEFAULT_MAX_CONNECTIONS_PER_IP };

        let settings = Self {
            relay,
            registry,
            max_connections: env.usize("RELAY_MAX_CONNECTIONS", DEFAULT_MAX_CONNECTIONS),
            max_connections_per_ip: env.usize("RELAY_MAX_CONNECTIONS_PER_IP", per_ip),
            proxies,
            turn,
            private,
            port,
            shutdown_grace: env.secs("RELAY_SHUTDOWN_GRACE_SECS", Duration::from_secs(DEFAULT_SHUTDOWN_GRACE_SECS)),
            metrics_addr,
        };
        if env.errors.is_empty() { Ok(settings) } else { Err(ConfigError(env.errors)) }
    }

    /// The port the WebSocket and health endpoints listen on (`PORT`).
    pub fn port(&self) -> u16 { self.port }

    /// How long shutdown waits for sessions to close (`RELAY_SHUTDOWN_GRACE_SECS`).
    pub fn shutdown_grace(&self) -> Duration { self.shutdown_grace }

    /// Where to serve `/metrics`, if anywhere (`RELAY_METRICS_ADDR`).
    pub fn metrics_addr(&self) -> Option<SocketAddr> { self.metrics_addr }

    /// How long a new connection has to finish its HTTP request and send its
    /// first WebSocket message.
    pub fn handshake_timeout(&self) -> Duration { self.relay.handshake_timeout }

    /// Points the TURN API at a local mock server. For tests only.
    #[doc(hidden)]
    pub fn set_turn_api_base(&mut self, base: &str) {
        if let Some(turn) = &mut self.turn { turn.api_base = base.to_owned(); }
    }

    /// Syncs with the console this often instead of every minute. For tests only.
    #[doc(hidden)]
    pub fn set_console_interval(&mut self, interval: Duration) {
        if let Some(private) = &mut self.private { private.interval = interval; }
    }
}

impl Default for Settings {
    fn default() -> Self { Self::from_lookup(|_| None).expect("defaults are valid") }
}

struct Env<'a> {
    lookup: &'a dyn Fn(&str) -> Option<String>,
    errors: Vec<String>,
}

impl Env<'_> {
    /// The trimmed value, treating an empty one as unset.
    fn raw(&self, name: &str) -> Option<String> {
        (self.lookup)(name).map(|value| value.trim().to_owned()).filter(|value| !value.is_empty())
    }

    fn u64(&mut self, name: &str, default: u64) -> u64 { self.bounded(name, default, u64::MAX) }

    fn u32(&mut self, name: &str, default: u32) -> u32 { self.bounded(name, default as u64, u32::MAX as u64) as u32 }

    fn usize(&mut self, name: &str, default: usize) -> usize { self.bounded(name, default as u64, usize::MAX as u64) as usize }

    fn secs(&mut self, name: &str, default: Duration) -> Duration {
        // Ten years: far beyond any sensible value, and safe to add to an Instant.
        Duration::from_secs(self.bounded(name, default.as_secs(), 10 * 365 * 24 * 3600))
    }

    /// The Cloudflare TURN key, if both halves are set. Problems are reported
    /// without the values: either variable may hold the secret by mistake.
    fn turn(&mut self) -> Option<TurnConfig> {
        let ttl_secs = self.bounded("RELAY_TURN_TTL_SECS", DEFAULT_TURN_TTL_SECS, MAX_TURN_TTL_SECS);
        let max_sessions = self.usize("RELAY_TURN_MAX_SESSIONS", DEFAULT_TURN_MAX_SESSIONS);
        let (key_id, token) = match (self.raw("RELAY_TURN_KEY_ID"), self.raw("RELAY_TURN_KEY_API_TOKEN")) {
            (None, None) => return None,
            (Some(key_id), Some(token)) => (key_id, token),
            (key_id, _) => {
                let (set, missing) = if key_id.is_some() { ("RELAY_TURN_KEY_ID", "RELAY_TURN_KEY_API_TOKEN") } else { ("RELAY_TURN_KEY_API_TOKEN", "RELAY_TURN_KEY_ID") };
                self.errors.push(format!("{set} is set but {missing} is not; set both to enable TURN, or neither"));
                return None;
            }
        };
        if !crate::turn::url_safe(&key_id) { self.errors.push("RELAY_TURN_KEY_ID must be the key's ID from the Cloudflare dashboard (letters and digits)".into()); return None; }
        if !token.bytes().all(|byte| byte.is_ascii_graphic()) { self.errors.push("RELAY_TURN_KEY_API_TOKEN contains spaces or other characters a token can't have".into()); return None; }
        Some(TurnConfig::new(key_id, token, ttl_secs, max_sessions))
    }

    /// Private mode, if all four of its settings are there. Like `turn`, this
    /// never repeats a value: the token may be in the wrong variable.
    fn private(&mut self) -> Option<PrivateConfig> {
        const NAMES: [&str; 4] = ["RELAY_CONSOLE_URL", "RELAY_CONSOLE_TOKEN", "RELAY_ID", "RELAY_PASS_KEYS"];
        let values = NAMES.map(|name| self.raw(name));
        if values.iter().all(Option::is_none) { return None; }
        let missing: Vec<&str> = NAMES.into_iter().zip(&values).filter(|(_, value)| value.is_none()).map(|(name, _)| name).collect();
        let [Some(url), Some(token), Some(id), Some(keys)] = values else {
            self.errors.push(format!("{} missing; set all of {} for a private relay, or none", missing.join(", "), NAMES.join(", ")));
            return None;
        };
        let errors = self.errors.len();
        let endpoint = crate::console::sync_endpoint(&url);
        if endpoint.is_none() { self.errors.push("RELAY_CONSOLE_URL must be the console's address, such as https://console.example.com (http:// only for localhost)".into()); }
        if !token.bytes().all(|byte| byte.is_ascii_graphic()) { self.errors.push("RELAY_CONSOLE_TOKEN contains spaces or other characters a token can't have".into()); }
        let id = id.parse::<Uuid>();
        if id.is_err() { self.errors.push("RELAY_ID must be this relay's UUID from the console".into()); }
        let keys: Option<Vec<PassKey>> = keys.split(',').map(str::trim).filter(|key| !key.is_empty()).map(PassKey::parse).collect();
        let keys = keys.filter(|keys| (1..=MAX_PASS_KEYS).contains(&keys.len()));
        if keys.is_none() { self.errors.push(format!("RELAY_PASS_KEYS must be 1 to {MAX_PASS_KEYS} public keys from the console, separated by commas")); }
        if self.errors.len() > errors { return None; }
        Some(PrivateConfig { endpoint: endpoint?, token, relay_id: id.ok()?, keys: keys?, interval: CONSOLE_INTERVAL })
    }

    /// A whole number from 1 to `max`. Zero is refused rather than read as
    /// "off": none of these settings has an off switch.
    fn bounded(&mut self, name: &str, default: u64, max: u64) -> u64 {
        let Some(value) = self.raw(name) else { return default };
        match value.parse::<u64>() {
            Ok(number) if (1..=max).contains(&number) => number,
            _ => {
                self.errors.push(format!("{name} must be a whole number from 1 to {max}, got {value:?}"));
                default
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Settings;
    use std::time::Duration;

    fn with(pairs: &[(&str, &str)]) -> Result<Settings, super::ConfigError> {
        let pairs: Vec<(String, String)> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Settings::from_lookup(move |name| pairs.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()))
    }

    #[test]
    fn defaults_are_valid() {
        let settings = with(&[]).unwrap();
        assert_eq!(settings.port(), 8080);
        assert_eq!(settings.metrics_addr(), None);
        assert!(settings.shutdown_grace() < Duration::from_secs(10), "fits Docker's stop timeout");
    }

    #[test]
    fn values_are_read_and_blank_means_unset() {
        let settings = with(&[("PORT", "9000"), ("RELAY_IDLE_TIMEOUT_SECS", " 90 "), ("RELAY_MAX_ID_BINDINGS", ""), ("RELAY_METRICS_ADDR", "127.0.0.1:9100")]).unwrap();
        assert_eq!(settings.port(), 9000);
        assert_eq!(settings.relay.idle_timeout, Duration::from_secs(90));
        assert_eq!(settings.registry.max_bindings, 100_000);
        assert_eq!(settings.metrics_addr(), Some("127.0.0.1:9100".parse().unwrap()));
    }

    #[test]
    fn the_old_lease_name_still_works() {
        assert_eq!(with(&[("RELAY_OWNERSHIP_GRACE_SECS", "60")]).unwrap().registry.lease, Duration::from_secs(60));
        assert_eq!(with(&[("RELAY_OWNERSHIP_GRACE_SECS", "60"), ("RELAY_ID_LEASE_SECS", "120")]).unwrap().registry.lease, Duration::from_secs(120));
    }

    #[test]
    fn bad_values_are_all_reported() {
        let error = with(&[
            ("RELAY_IDLE_TIMEOUT_SECS", "soon"),
            ("RELAY_MAX_CONNECTIONS", "0"),
            ("RELAY_NEW_ID_BURST", "5000000000"),
            ("RELAY_TRUSTED_PROXIES", "10.0.0.0/8,nonsense"),
            ("PORT", "70000"),
            ("RELAY_METRICS_ADDR", "9100"),
        ]).err().unwrap().to_string();
        for name in ["RELAY_IDLE_TIMEOUT_SECS", "RELAY_MAX_CONNECTIONS", "RELAY_NEW_ID_BURST", "nonsense", "PORT", "RELAY_METRICS_ADDR"] {
            assert!(error.contains(name), "{name} missing from: {error}");
        }
    }

    #[test]
    fn turn_needs_both_halves_of_the_key() {
        assert!(with(&[]).unwrap().turn.is_none());
        assert!(with(&[("RELAY_TURN_TTL_SECS", "60")]).unwrap().turn.is_none());
        let turn = with(&[("RELAY_TURN_KEY_ID", "abc123"), ("RELAY_TURN_KEY_API_TOKEN", "s3cret")]).unwrap().turn.unwrap();
        assert_eq!((turn.ttl_secs, turn.max_sessions), (43_200, 100));
        assert!(!format!("{turn:?}").contains("s3cret"), "{turn:?}");
        for (set, missing) in [("RELAY_TURN_KEY_ID", "RELAY_TURN_KEY_API_TOKEN"), ("RELAY_TURN_KEY_API_TOKEN", "RELAY_TURN_KEY_ID")] {
            let error = with(&[(set, "s3cret")]).err().unwrap();
            assert!(error.to_string().contains(missing), "{error}");
            assert!(!format!("{error} {error:?}").contains("s3cret"), "{error}");
        }
    }

    #[test]
    fn bad_turn_values_are_refused_without_printing_them() {
        for (id, token) in [("../s3cret", "t"), ("abc123", "s3cret with spaces"), ("abc123", "s3cret\nX: y")] {
            let error = with(&[("RELAY_TURN_KEY_ID", id), ("RELAY_TURN_KEY_API_TOKEN", token)]).err().unwrap();
            assert!(!format!("{error} {error:?}").contains("s3cret"), "{error}");
        }
        for ttl in ["0", "172801"] {
            let error = with(&[("RELAY_TURN_TTL_SECS", ttl)]).err().unwrap().to_string();
            assert!(error.contains("RELAY_TURN_TTL_SECS"), "{error}");
        }
        assert!(with(&[("RELAY_TURN_MAX_SESSIONS", "0")]).is_err());
    }

    const PRIVATE: [(&str, &str); 4] = [
        ("RELAY_CONSOLE_URL", "https://console.example.com/"), ("RELAY_CONSOLE_TOKEN", "s3cret"),
        ("RELAY_ID", "00000000-0000-4000-8000-000000000003"), ("RELAY_PASS_KEYS", "6kpsY-KcUgq-9VB7Ey7F-ZVHdq6-vnuSQh7qaRRG0iw"),
    ];

    #[test]
    fn a_private_relay_lets_an_office_share_an_address() {
        let limits = |settings: &Settings| (settings.max_connections_per_ip, settings.registry.new_id_burst, settings.relay.connection_attempt_burst);
        assert_eq!(limits(&with(&[]).unwrap()), (super::DEFAULT_MAX_CONNECTIONS_PER_IP, 20, 20));
        assert_eq!(limits(&with(&PRIVATE).unwrap()), (1000, 1000, 200));
        let mut set = PRIVATE.to_vec();
        set.extend([("RELAY_MAX_CONNECTIONS_PER_IP", "7"), ("RELAY_NEW_ID_BURST", "8"), ("RELAY_CONNECTION_ATTEMPT_BURST", "9")]);
        assert_eq!(limits(&with(&set).unwrap()), (7, 8, 9));
    }

    #[test]
    fn private_mode_needs_all_four_settings() {
        assert!(with(&[]).unwrap().private.is_none());
        let private = with(&PRIVATE).unwrap().private.unwrap();
        assert_eq!((private.endpoint.to_string().as_str(), private.keys.len()), ("https://console.example.com/api/relay/sync", 1));
        assert!(!format!("{private:?}").contains("s3cret"), "{private:?}");
        for (skipped, _) in PRIVATE {
            let some: Vec<_> = PRIVATE.into_iter().filter(|(name, _)| *name != skipped).collect();
            let error = with(&some).err().unwrap().to_string();
            assert!(error.contains(&format!("{skipped} missing")), "{error}");
        }
        let error = with(&PRIVATE[1..2]).err().unwrap().to_string();
        assert!(error.contains("RELAY_CONSOLE_URL, RELAY_ID, RELAY_PASS_KEYS missing") && !error.contains("s3cret"), "{error}");
    }

    #[test]
    fn bad_private_values_are_refused_without_printing_them() {
        let key = PRIVATE[3].1;
        for (name, value) in [
            ("RELAY_CONSOLE_URL", "http://s3cret.example.com"), ("RELAY_CONSOLE_URL", "s3cret"), ("RELAY_CONSOLE_URL", "https://u:s3cret@example.com"), ("RELAY_CONSOLE_URL", "https://example.com/?t=s3cret"),
            ("RELAY_CONSOLE_TOKEN", "s3cret with spaces"), ("RELAY_ID", "s3cret"), ("RELAY_PASS_KEYS", "s3cret"), ("RELAY_PASS_KEYS", ","),
            ("RELAY_PASS_KEYS", &format!("{key},s3cret")), ("RELAY_PASS_KEYS", &[key; 9].join(",")),
        ] {
            let pairs: Vec<_> = PRIVATE.into_iter().filter(|(other, _)| *other != name).chain([(name, value)]).collect();
            let error = with(&pairs).err().unwrap();
            assert!(error.to_string().contains(name), "{error}");
            assert!(!format!("{error} {error:?}").contains("s3cret"), "{error}");
        }
        let two = format!(" {key} , {key},");
        let pairs: Vec<_> = PRIVATE[..3].iter().copied().chain([("RELAY_PASS_KEYS", two.as_str())]).collect();
        assert_eq!(with(&pairs).unwrap().private.unwrap().keys.len(), 2);
    }

    #[test]
    fn byte_burst_must_fit_the_largest_frame() {
        let error = with(&[("RELAY_BYTE_BURST", "1000")]).err().unwrap().to_string();
        assert!(error.contains("RELAY_BYTE_BURST"), "{error}");
        assert!(with(&[("RELAY_BYTE_BURST", "1000"), ("RELAY_MAX_SIGNAL_MESSAGE_BYTES", "1000")]).is_ok());
    }
}
