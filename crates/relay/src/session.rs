use crate::private::{OrgSession, Private};
use crate::registry::{Claim, CloseOutbound, Outbound, PairedViewer, Registration, Registry};
use protocol::{control::{Control, IceServer}, frame, Tag};
use std::collections::BTreeMap;
use tokio::sync::oneshot;

pub const SUPPORTED_VERSION: u32 = 1;

#[derive(Debug, PartialEq, Eq)]
pub enum ClassifyError {
    InvalidControl,
    InvalidRegistration,
    /// The ID is leased to a different token.
    IdTaken,
    /// Two live connections with the same token keep displacing each other.
    IdInUse,
    RegistryFull,
    NewIdRateLimited,
    InvalidConnect,
    /// The target ID is not registered right now.
    PeerUnavailable,
    ConnectRateLimited,
    /// A private relay got no pass.
    PassRequired,
    PassInvalid,
    /// The company has as many sessions open as it may.
    OrgLimit,
}

pub fn valid_peer_id(value: &str) -> bool {
    value.len() == 9 && value.bytes().all(|byte| byte.is_ascii_digit())
}

pub fn decode_token(value: &str) -> Option<[u8; 32]> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()) { return None; }
    let mut token = [0u8; 32];
    for (index, [high, low]) in value.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        token[index] = (hex_value(*high)? << 4) | hex_value(*low)?;
    }
    Some(token)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

/// Result of classifying the first message received on a fresh connection.
/// Pairing rule: a `register` parks the sender in the registry (this
/// connection is a host waiting to be taken); a matching `connect` takes it
/// and bridges both directions immediately.
pub enum Bridge {
    /// This connection is a host that just parked its sender. Resolves to
    /// the viewer's sender once a matching `connect` takes it.
    HostRegistered { peer_id: String, notify_rx: oneshot::Receiver<PairedViewer>, claim: Option<Claim> },
    /// This connection is a viewer bridged to the given host sender. The host
    /// holds its traffic until `ice_tx` delivers the session's TURN servers.
    /// `member` is set on a private relay: the viewer and its company's session.
    ViewerPaired { host_tx: Outbound, host_close_tx: CloseOutbound, requester_id: String, ice_tx: oneshot::Sender<Vec<IceServer>>, member: Option<(Claim, OrgSession)> },
    /// This connection asked which IDs are online. The relay answers and closes
    /// it; no pairing happens.
    /// `round_trips_ms` is only filled in on a private relay.
    Presence { online: Vec<String>, round_trips_ms: BTreeMap<String, u32> },
}

/// Reads the classification of the first frame. Returns `None` when the
/// frame is not a valid Control frame, or a `connect` targets an unknown
/// peer_id. Either way the connection should be dropped. Passes matter only
/// with `private`.
pub(crate) fn classify(msg: &[u8], me: Outbound, me_close_tx: CloseOutbound, reg: &Registry, source: std::net::IpAddr, private: Option<&Private>) -> Result<Bridge, ClassifyError> {
    let (tag, body) = frame::unwrap(msg).ok_or(ClassifyError::InvalidControl)?;
    if tag != Tag::Control { return Err(ClassifyError::InvalidControl); }
    match Control::from_bytes(body).ok_or(ClassifyError::InvalidControl)? {
        Control::Register { peer_id, token, ver, pass } => {
            let token = decode_token(&token).ok_or(ClassifyError::InvalidRegistration)?;
            if !valid_peer_id(&peer_id) || ver != SUPPORTED_VERSION { return Err(ClassifyError::InvalidRegistration); }
            let (notify_tx, notify_rx) = oneshot::channel();
            let claim = private.map(|private| private.check_host(pass.as_deref(), &peer_id)).transpose()?;
            let released = |held: &Claim, online| private.is_none_or(|private| private.released(held, online));
            match reg.register_claimed(peer_id.clone(), token, source, (me, me_close_tx, notify_tx), claim, released) {
                Registration::Accepted => {}
                Registration::IdTaken => return Err(ClassifyError::IdTaken),
                Registration::InUse => return Err(ClassifyError::IdInUse),
                Registration::Full => return Err(ClassifyError::RegistryFull),
                Registration::RateLimited => return Err(ClassifyError::NewIdRateLimited),
            }
            Ok(Bridge::HostRegistered { peer_id, notify_rx, claim })
        }
        Control::Connect { target, peer_id, ver, pass } => {
            if !valid_peer_id(&target) || !valid_peer_id(&peer_id) || ver != SUPPORTED_VERSION { return Err(ClassifyError::InvalidConnect); }
            let ((host_tx, host_close_tx, notify), member) = match private {
                None => {
                    if !reg.allow_connect(source, &target) { return Err(ClassifyError::ConnectRateLimited); }
                    (reg.take(&target).ok_or(ClassifyError::PeerUnavailable)?, None)
                }
                Some(private) => {
                    if !reg.allow_connect_from(source, &target) { return Err(ClassifyError::ConnectRateLimited); }
                    let claim = private.check(pass.as_deref(), Some(&peer_id))?;
                    // The target's own bucket is per company, and spent only
                    // with a good pass: others can neither use up a host's
                    // connects nor notice that somebody else did.
                    if !reg.allow_connect_to(format!("{}/{target}", claim.org)) { return Err(ClassifyError::ConnectRateLimited); }
                    // A host the viewer may not have stays registered, and
                    // the answer is the one for an offline ID.
                    let taken = reg.take_if(&target, |host| match host {
                        Some(host) if host.org == claim.org && private.stands(host) => private.admit(claim.org).ok_or(ClassifyError::OrgLimit),
                        _ => Err(ClassifyError::PeerUnavailable),
                    })?;
                    let (parked, session) = taken.ok_or(ClassifyError::PeerUnavailable)?;
                    (parked, Some((claim, session)))
                }
            };
            let (ice_tx, ice_rx) = oneshot::channel();
            let _ = notify.send(PairedViewer { tx: me, close_tx: me_close_tx, peer_id: peer_id.clone(), ice_rx, meter: member.as_ref().map(|(_, session)| session.meter()) });
            Ok(Bridge::ViewerPaired { host_tx, host_close_tx, requester_id: peer_id, ice_tx, member })
        }
        Control::Presence { ids, pass } => {
            // Bounded and valid-only, so this cannot scan the ID space: each
            // query costs one rate-limited connection and asks about at most
            // MAX_PRESENCE_IDS well-formed IDs.
            let claim = private.map(|private| Ok::<_, ClassifyError>((private, private.check(pass.as_deref(), None)?.org))).transpose()?;
            let online = |id: &str| match claim {
                None => reg.is_online(id),
                Some((private, org)) => reg.is_online_for(id, |host| host.org == org && !private.revoked(host)),
            };
            let online: Vec<String> = ids
                .into_iter()
                .take(protocol::control::MAX_PRESENCE_IDS)
                .filter(|id| valid_peer_id(id) && online(id))
                .collect();
            // Where a host is stays between it and its company.
            let round_trips_ms = online.iter().filter(|_| private.is_some())
                .filter_map(|id| Some((id.clone(), u32::try_from(reg.round_trip(id)?.as_millis()).unwrap_or(u32::MAX)))).collect();
            Ok(Bridge::Presence { online, round_trips_ms })
        }
        _ => Err(ClassifyError::InvalidControl),
    }
}

/// The `PresenceResult` frame sent in answer to a `Presence` query.
pub fn presence_frame(online: Vec<String>, round_trips_ms: BTreeMap<String, u32>) -> Vec<u8> {
    frame::wrap(Tag::Control, &Control::PresenceResult { online, round_trips_ms }.to_bytes())
}

/// Builds the `error` Control frame sent before closing a rejected socket.
pub fn error_frame(code: &str) -> Vec<u8> {
    frame::wrap(Tag::Control, &Control::Error { code: code.into() }.to_bytes())
}

/// Builds the `paired` Control frame sent to each side once bridged.
/// `viewer_verified` is for the host of a private relay only.
pub fn paired_frame(peer_role: &str, peer_id: &str, ice_servers: &[IceServer], viewer_verified: Option<bool>) -> Vec<u8> {
    frame::wrap(
        Tag::Control,
        &Control::Paired {
            session: "s1".into(),
            peer_role: peer_role.into(),
            peer_id: peer_id.into(),
            ice_servers: ice_servers.to_vec(),
            viewer_verified,
        }
        .to_bytes(),
    )
}

#[cfg(test)]
mod tests {
    use super::{decode_token, paired_frame, valid_peer_id};
    use protocol::{control::Control, frame, Tag};

    #[test]
    fn pairing_frame_carries_requester_id() {
        let bytes = paired_frame("host", "viewer-1", &[], None);
        let (tag, body) = frame::unwrap(&bytes).unwrap();
        assert_eq!(tag, Tag::Control);
        assert_eq!(Control::from_bytes(body), Some(Control::Paired {
            session: "s1".into(), peer_role: "host".into(), peer_id: "viewer-1".into(), ice_servers: Vec::new(), viewer_verified: None,
        }));
    }

    #[test]
    fn register_validation_accepts_only_bounded_wire_values() {
        assert!(valid_peer_id("123456789"));
        assert!(!valid_peer_id("123-456-789"));
        assert!(!valid_peer_id("12345678"));
        assert!(decode_token(&"ab".repeat(32)).is_some());
        assert!(decode_token(&"AB".repeat(32)).is_none());
        assert!(decode_token(&"gg".repeat(32)).is_none());
        assert!(decode_token("00").is_none());
    }

    #[test]
    fn presence_frame_carries_the_online_ids() {
        let bytes = super::presence_frame(vec!["123456789".into()], Default::default());
        let (tag, body) = frame::unwrap(&bytes).unwrap();
        assert_eq!(tag, Tag::Control);
        assert_eq!(Control::from_bytes(body), Some(Control::PresenceResult { online: vec!["123456789".into()], round_trips_ms: Default::default() }));
    }

    #[test]
    fn presence_reports_only_registered_online_ids() {
        use crate::registry::{Registration, Registry, RegistryConfig};
        use std::net::{IpAddr, Ipv4Addr};
        use tokio::sync::{mpsc, oneshot, watch};

        let source = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7));
        let reg = Registry::new(RegistryConfig::default());
        let (htx, _hrx) = mpsc::channel(1);
        let htx = crate::registry::Outbound::for_test(htx);
        let (hclose, _hclose_rx) = watch::channel(None);
        let (hnotify, _hwait) = oneshot::channel();
        assert!(matches!(reg.register("123456789".into(), [1u8; 32], source, htx, hclose, hnotify), Registration::Accepted));

        // Asks about the online id, an offline id, and a malformed one.
        let query = frame::wrap(Tag::Control, &Control::Presence {
            ids: vec!["123456789".into(), "987654321".into(), "bad".into()],
            pass: None,
        }.to_bytes());
        let (me, _me_rx) = mpsc::channel(1);
        let me = crate::registry::Outbound::for_test(me);
        let (me_close, _me_close_rx) = watch::channel(None);
        match super::classify(&query, me, me_close, &reg, source, None).expect("presence classifies") {
            super::Bridge::Presence { online, .. } => assert_eq!(online, vec!["123456789".to_string()]),
            _ => panic!("expected a presence bridge"),
        }
    }

    #[test]
    fn a_foreign_viewer_learns_nothing_and_costs_the_host_nothing() {
        use super::{classify, Bridge, ClassifyError};
        use crate::private::tests::{pass, private};
        use crate::registry::{Registry, RegistryConfig};
        use std::net::{IpAddr, Ipv4Addr};
        use tokio::sync::{mpsc, watch};

        let private = private();
        let reg = Registry::new(RegistryConfig { connect_burst: 2, connect_refill: std::time::Duration::from_secs(3600), ..RegistryConfig::default() });
        let send = |message: Control, source: u8| {
            let me = crate::registry::Outbound::for_test(mpsc::channel(1).0);
            classify(&frame::wrap(Tag::Control, &message.to_bytes()), me, watch::channel(None).0, &reg, IpAddr::V4(Ipv4Addr::new(198, 51, 100, source)), Some(&private))
        };
        let connect = |target: &str, pass: Option<String>, source| send(Control::Connect { target: target.into(), peer_id: "987654321".into(), ver: 1, pass }, source).err();
        let host = send(Control::Register { peer_id: "123456789".into(), token: "00".repeat(32), ver: 1, pass: Some(pass(1, 2, "123456789", 1000)) }, 1);
        let Ok(Bridge::HostRegistered { mut notify_rx, .. }) = host else { panic!("not registered") };

        // Another company's viewer, from as many addresses as it likes, gets
        // the same answers for this host as for one that does not exist.
        let foreign = || Some(pass(9, 8, "987654321", 1000));
        for (source, expected) in [(2, ClassifyError::PeerUnavailable), (3, ClassifyError::PeerUnavailable), (4, ClassifyError::ConnectRateLimited)] {
            for target in ["123456789", "555555555"] { assert_eq!(connect(target, foreign(), source).as_ref(), Some(&expected), "{source} {target}"); }
        }
        for source in 5..9 { assert_eq!(connect("123456789", None, source), Some(ClassifyError::PassRequired)); }
        assert!(reg.is_online("123456789") && notify_rx.try_recv().is_err());
        // The per-source limit comes before the signature.
        assert_eq!([(); 3].map(|()| connect("123456789", Some("junk".into()), 20)), [Some(ClassifyError::PassInvalid), Some(ClassifyError::PassInvalid), Some(ClassifyError::ConnectRateLimited)]);

        // None of that used up the host's own colleagues' connects.
        assert_eq!(connect("123456789", Some(pass(1, 3, "987654321", 1000)), 10), None);
        assert_eq!(notify_rx.try_recv().unwrap().peer_id, "987654321");
    }
}
