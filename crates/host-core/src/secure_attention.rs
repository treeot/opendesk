//! Delivering the secure attention sequence (Ctrl+Alt+Del) on the host.
//!
//! A viewer sends `Control::RequestSecureAttention` and the host calls
//! [`deliver`]. Windows takes a simulated one (`SendSAS`) only from a service,
//! so the host hands it to the sign-in service that started it (see
//! `docs/WINDOWS_SERVICE.md`) through the [`Broker`] set with [`use_broker`].
//! Every other host reports [`SecureAttentionError::Unsupported`].

use std::sync::OnceLock;

/// Why the secure attention sequence could not be delivered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecureAttentionError {
    /// This platform has no secure attention sequence, or OpenDesk cannot
    /// reach it from where it runs.
    Unsupported,
    /// An administrator's policy forbids it.
    Blocked,
    Failed(String),
}

impl std::fmt::Display for SecureAttentionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported => write!(f, "secure attention is not available on this host"),
            Self::Blocked => write!(f, "blocked by this computer's policy \"Disable or enable software Secure Attention Sequence\""),
            Self::Failed(reason) => write!(f, "{reason}"),
        }
    }
}

impl std::error::Error for SecureAttentionError {}

/// Windows' `SoftwareSASGeneration` policy: who may simulate Ctrl+Alt+Del.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SasPolicy {
    /// Services may.
    Allowed,
    /// Not configured, which means services may not. OpenDesk allows it for
    /// the moment it takes.
    Unset,
    /// Set to something that leaves services out, which stays that way.
    Blocked,
}

impl SasPolicy {
    /// From the registry value: `None` if there is none, `Some(None)` if it
    /// isn't a number.
    pub fn from_value(value: Option<Option<u32>>) -> Self {
        match value {
            None => Self::Unset,
            // 1: services, 3: services and ease of access applications.
            Some(Some(1 | 3)) => Self::Allowed,
            Some(_) => Self::Blocked,
        }
    }
}

/// How the service's host reaches the service.
pub struct Broker {
    pub policy: fn() -> SasPolicy,
    pub send: fn() -> Result<(), SecureAttentionError>,
}

static BROKER: OnceLock<Broker> = OnceLock::new();

/// Called once by the host the sign-in service starts.
pub fn use_broker(broker: Broker) { let _ = BROKER.set(broker); }

/// Whether this host can deliver the secure attention sequence. Only then is
/// the viewer offered a Ctrl+Alt+Del control.
pub fn available() -> bool { BROKER.get().is_some_and(|broker| (broker.policy)() != SasPolicy::Blocked) }

/// Deliver Ctrl+Alt+Del on this host. May block for a moment.
pub fn deliver() -> Result<(), SecureAttentionError> { deliver_through(BROKER.get()) }

fn deliver_through(broker: Option<&Broker>) -> Result<(), SecureAttentionError> {
    let broker = broker.ok_or(SecureAttentionError::Unsupported)?;
    if (broker.policy)() == SasPolicy::Blocked { return Err(SecureAttentionError::Blocked); }
    (broker.send)()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ordinary_host_has_no_secure_attention() {
        assert_eq!(deliver(), Err(SecureAttentionError::Unsupported));
        assert!(!available());
    }

    #[test]
    fn an_explicit_policy_is_never_overridden() {
        assert_eq!(SasPolicy::from_value(None), SasPolicy::Unset);
        for (value, policy) in [(0, SasPolicy::Blocked), (1, SasPolicy::Allowed), (2, SasPolicy::Blocked), (3, SasPolicy::Allowed), (4, SasPolicy::Blocked)] {
            assert_eq!(SasPolicy::from_value(Some(Some(value))), policy, "{value}");
        }
        assert_eq!(SasPolicy::from_value(Some(None)), SasPolicy::Blocked);
        let send = || Ok(());
        assert_eq!(deliver_through(Some(&Broker { policy: || SasPolicy::Blocked, send })), Err(SecureAttentionError::Blocked));
        assert_eq!(deliver_through(Some(&Broker { policy: || SasPolicy::Unset, send })), Ok(()));
        assert!(deliver_through(Some(&Broker { policy: || SasPolicy::Allowed, send: || Err(SecureAttentionError::Failed("no".into())) })).is_err());
    }
}
