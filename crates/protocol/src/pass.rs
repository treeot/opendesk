//! Passes: short-lived proof, signed by a management console, that a device
//! may use a private relay. Format: `odp1.<payload>.<signature>`, where the
//! payload is base64url (no padding) JSON and the signature is base64url
//! Ed25519 over the ASCII bytes `odp1.<payload>`.
//!
//! Verification only. The current time is passed in, so this stays pure and
//! usable on wasm.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::str::FromStr;

/// Longer passes are refused before anything in them is decoded.
pub const MAX_PASS_LEN: usize = 1024;
/// How far the console's and the relay's clocks may disagree.
pub const CLOCK_SKEW_SECS: u64 = 120;
const VERSION: &str = "odp1";

/// A UUID in its hyphenated text form. Compared by value, so letter case in
/// the text does not matter.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Uuid([u8; 16]);

impl Uuid {
    /// A version 4 UUID from 16 random bytes.
    pub fn from_random(mut bytes: [u8; 16]) -> Self {
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        Self(bytes)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidUuid;

impl fmt::Display for InvalidUuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("not a UUID") }
}

impl std::error::Error for InvalidUuid {}

impl FromStr for Uuid {
    type Err = InvalidUuid;

    fn from_str(text: &str) -> Result<Self, InvalidUuid> {
        if text.len() != 36 { return Err(InvalidUuid); }
        let mut value = 0u128;
        for (index, byte) in text.bytes().enumerate() {
            if matches!(index, 8 | 13 | 18 | 23) {
                if byte != b'-' { return Err(InvalidUuid); }
                continue;
            }
            let digit = char::from(byte).to_digit(16).ok_or(InvalidUuid)?;
            value = (value << 4) | u128::from(digit);
        }
        Ok(Self(value.to_be_bytes()))
    }
}

impl fmt::Display for Uuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, byte) in self.0.iter().enumerate() {
            if matches!(index, 4 | 6 | 8 | 10) { f.write_str("-")?; }
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Uuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { fmt::Display::fmt(self, f) }
}

impl Serialize for Uuid {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> { serializer.collect_str(self) }
}

impl<'de> Deserialize<'de> for Uuid {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?.parse().map_err(serde::de::Error::custom)
    }
}

/// What a pass says. Unknown fields are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Pass {
    /// The company.
    pub org: Uuid,
    /// The device.
    pub dev: Uuid,
    /// The device's 9-digit relay ID.
    pub id: String,
    /// The relay it is for.
    pub aud: Uuid,
    /// Issued at, unix seconds.
    pub iat: u64,
    /// Expires at, unix seconds.
    pub exp: u64,
    #[serde(default, rename = "use")]
    pub scope: Scope,
}

/// What a pass is good for (its `use` field). A value this build doesn't know
/// makes the whole pass malformed rather than being ignored.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// No `use` field: everything.
    #[default]
    #[serde(skip)]
    Any,
    /// Connecting to hosts and asking who is online, but not registering.
    Connect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassError {
    TooLong,
    Malformed,
    /// No configured key made this signature.
    BadSignature,
    WrongRelay,
    /// For another device ID than the one claimed.
    WrongId,
    NotYetValid,
    Expired,
}

/// Whether a pass with this `exp` is over at `now`, allowing for clock skew.
pub fn expired(exp: u64, now: u64) -> bool { exp.saturating_add(CLOCK_SKEW_SECS) <= now }

/// Checks passes for one relay against the console's public keys. More than
/// one key lets the console change its key without locking devices out.
#[derive(Clone)]
pub struct PassVerifier { keys: Vec<VerifyingKey>, relay: Uuid }

impl PassVerifier {
    pub fn new(relay: Uuid, keys: Vec<PassKey>) -> Self {
        Self { keys: keys.into_iter().map(|key| key.0).collect(), relay }
    }

    /// The contents of `pass` if it is genuine, for this relay, and valid at
    /// `now` (unix seconds). With `peer_id`, it must also be for that ID.
    pub fn verify(&self, pass: &str, peer_id: Option<&str>, now: u64) -> Result<Pass, PassError> {
        if pass.len() > MAX_PASS_LEN { return Err(PassError::TooLong); }
        let (signed, signature) = pass.rsplit_once('.').ok_or(PassError::Malformed)?;
        let payload = signed.strip_prefix(VERSION).and_then(|rest| rest.strip_prefix('.')).ok_or(PassError::Malformed)?;
        let signature: [u8; 64] = decode(signature).ok_or(PassError::Malformed)?.try_into().map_err(|_| PassError::Malformed)?;
        let signature = Signature::from_bytes(&signature);
        if !self.keys.iter().any(|key| key.verify_strict(signed.as_bytes(), &signature).is_ok()) { return Err(PassError::BadSignature); }
        // Only the console's own bytes get this far.
        let payload = decode(payload).ok_or(PassError::Malformed)?;
        let pass: Pass = serde_json::from_slice(&payload).map_err(|_| PassError::Malformed)?;
        if pass.aud != self.relay { return Err(PassError::WrongRelay); }
        if peer_id.is_some_and(|id| id != pass.id) { return Err(PassError::WrongId); }
        if pass.iat > now.saturating_add(CLOCK_SKEW_SECS) { return Err(PassError::NotYetValid); }
        if expired(pass.exp, now) { return Err(PassError::Expired); }
        Ok(pass)
    }
}

/// One of the console's public keys.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PassKey(VerifyingKey);

impl PassKey {
    /// Reads a base64url (no padding) 32-byte Ed25519 public key. `None` if it
    /// is not one, or is a weak key that many signatures would match.
    pub fn parse(text: &str) -> Option<Self> {
        if text.len() > 64 { return None; }
        let bytes: [u8; 32] = decode(text)?.try_into().ok()?;
        VerifyingKey::from_bytes(&bytes).ok().filter(|key| !key.is_weak()).map(Self)
    }
}

/// Strict base64url: no padding, no stray bits, no whitespace.
fn decode(text: &str) -> Option<Vec<u8>> { URL_SAFE_NO_PAD.decode(text).ok() }

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    // Copied from the console's test vector: seed 32 x 0x07 over PAYLOAD.
    const PUBLIC_KEY: &str = "6kpsY-KcUgq-9VB7Ey7F-ZVHdq6-vnuSQh7qaRRG0iw";
    const PASS: &str = "odp1.eyJvcmciOiIwMDAwMDAwMC0wMDAwLTQwMDAtODAwMC0wMDAwMDAwMDAwMDEiLCJkZXYiOiIwMDAwMDAwMC0wMDAwLTQwMDAtODAwMC0wMDAwMDAwMDAwMDIiLCJpZCI6IjEyMzQ1Njc4OSIsImF1ZCI6IjAwMDAwMDAwLTAwMDAtNDAwMC04MDAwLTAwMDAwMDAwMDAwMyIsImlhdCI6MTcwMDAwMDAwMCwiZXhwIjoxNzAwMDg2NDAwfQ.u0NniLk_M66O4AOBWDOZ2dospiHnIFVicdpygjL-k1-bXtSfaSxNS1YLoO3R2Mk6ZgZ0bb6bIjgN_51e6DWMDg";
    const PAYLOAD: &str = r#"{"org":"00000000-0000-4000-8000-000000000001","dev":"00000000-0000-4000-8000-000000000002","id":"123456789","aud":"00000000-0000-4000-8000-000000000003","iat":1700000000,"exp":1700086400}"#;
    const IAT: u64 = 1_700_000_000;
    const EXP: u64 = 1_700_086_400;
    const ID: Option<&str> = Some("123456789");

    fn uuid(last: u8) -> Uuid { format!("00000000-0000-4000-8000-0000000000{last:02x}").parse().unwrap() }

    fn key(seed: u8) -> SigningKey { SigningKey::from_bytes(&[seed; 32]) }

    fn public(seed: u8) -> PassKey { PassKey::parse(&URL_SAFE_NO_PAD.encode(key(seed).verifying_key())).unwrap() }

    fn sign(seed: u8, payload: &str) -> String {
        let signed = format!("odp1.{}", URL_SAFE_NO_PAD.encode(payload));
        let signature = key(seed).sign(signed.as_bytes()).to_bytes();
        format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature))
    }

    fn verifier() -> PassVerifier { PassVerifier::new(uuid(3), vec![PassKey::parse(PUBLIC_KEY).unwrap()]) }

    #[test]
    fn the_shared_vector_verifies() {
        assert_eq!(sign(7, PAYLOAD), PASS);
        assert_eq!(public(7), PassKey::parse(PUBLIC_KEY).unwrap());
        assert_eq!(verifier().verify(PASS, ID, IAT + 5), Ok(Pass { org: uuid(1), dev: uuid(2), id: "123456789".into(), aud: uuid(3), iat: IAT, exp: EXP, scope: Scope::Any }));
    }

    #[test]
    fn time_limits_allow_for_skew() {
        for (now, expected) in [
            (IAT - 121, Some(PassError::NotYetValid)), (IAT - 120, None), (EXP + 119, None), (EXP + 120, Some(PassError::Expired)), (u64::MAX, Some(PassError::Expired)), (0, Some(PassError::NotYetValid)),
        ] { assert_eq!(verifier().verify(PASS, ID, now).err(), expected, "{now}"); }
        let extreme = sign(7, &PAYLOAD.replace("1700086400", &u64::MAX.to_string()));
        assert!(verifier().verify(&extreme, ID, IAT).is_ok());
    }

    #[test]
    fn a_pass_is_for_one_relay_and_one_id() {
        assert_eq!(verifier().verify(PASS, Some("987654321"), IAT), Err(PassError::WrongId));
        assert!(verifier().verify(PASS, None, IAT).is_ok());
        let other = PassVerifier::new(uuid(4), vec![public(7)]);
        assert_eq!(other.verify(PASS, ID, IAT), Err(PassError::WrongRelay));
    }

    #[test]
    fn any_configured_key_will_do_and_no_other() {
        let both = PassVerifier::new(uuid(3), vec![public(8), public(7)]);
        assert!(both.verify(PASS, ID, IAT).is_ok());
        assert!(both.verify(&sign(8, PAYLOAD), ID, IAT).is_ok());
        assert_eq!(both.verify(&sign(9, PAYLOAD), ID, IAT), Err(PassError::BadSignature));
        assert_eq!(PassVerifier::new(uuid(3), Vec::new()).verify(PASS, ID, IAT), Err(PassError::BadSignature));
    }

    #[test]
    fn tampering_is_caught() {
        let (signed, signature) = PASS.rsplit_once('.').unwrap();
        let forged = format!("odp1.{}.{signature}", URL_SAFE_NO_PAD.encode(PAYLOAD.replace("123456789", "987654321")));
        assert_eq!(verifier().verify(&forged, Some("987654321"), IAT), Err(PassError::BadSignature));
        // The same signature with the group order added to its scalar: what a
        // strict check refuses.
        let mut bytes = URL_SAFE_NO_PAD.decode(signature).unwrap();
        let order = [0xed, 0xd3, 0xf5, 0x5c, 0x1a, 0x63, 0x12, 0x58, 0xd6, 0x9c, 0xf7, 0xa2, 0xde, 0xf9, 0xde, 0x14, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x10u8];
        let mut carry = 0u16;
        for (byte, add) in bytes[32..].iter_mut().zip(order) {
            carry += u16::from(*byte) + u16::from(add);
            *byte = carry as u8;
            carry >>= 8;
        }
        let malleated = format!("{signed}.{}", URL_SAFE_NO_PAD.encode(bytes));
        assert_eq!(verifier().verify(&malleated, ID, IAT), Err(PassError::BadSignature));
    }

    #[test]
    fn malformed_passes_are_refused() {
        let (signed, signature) = PASS.rsplit_once('.').unwrap();
        for pass in [
            String::new(), ".".into(), "odp1".into(), "odp1.".into(), "odp1..".into(), signed.into(), format!("{PASS}="), format!("{PASS} "), format!("{PASS}."),
            PASS.replacen("odp1", "odp2", 1), format!("{signed}.{}", &signature[..40]), format!("{signed}.é"),
        ] { assert_eq!(verifier().verify(&pass, ID, IAT), Err(PassError::Malformed), "{pass}"); }
        assert_eq!(verifier().verify(&"a".repeat(MAX_PASS_LEN + 1), ID, IAT), Err(PassError::TooLong));
        // Properly signed, but not a pass.
        for payload in ["", "{}", "null", &PAYLOAD.replace("1700000000", "-1"), &PAYLOAD.replace("00000001", "0000000g"), &PAYLOAD.replace(r#""dev""#, r#""device""#)] {
            assert_eq!(verifier().verify(&sign(7, payload), ID, IAT), Err(PassError::Malformed), "{payload}");
        }
    }

    #[test]
    fn unknown_fields_are_ignored() {
        assert!(verifier().verify(&sign(7, &PAYLOAD.replacen('{', r#"{"new":[1],"#, 1)), ID, IAT).is_ok());
    }

    #[test]
    fn the_use_field_narrows_a_pass_and_must_be_known() {
        let with_use = |value: &str| verifier().verify(&sign(7, &PAYLOAD.replacen('{', &format!(r#"{{"use":{value},"#), 1)), ID, IAT).map(|pass| pass.scope);
        assert_eq!(with_use(r#""connect""#), Ok(Scope::Connect));
        for bad in [r#""any""#, r#""Any""#, r#""Connect""#, r#""register""#, r#""""#, "null", "true", "1", r#"["connect"]"#] {
            assert_eq!(with_use(bad), Err(PassError::Malformed), "{bad}");
        }
    }

    #[test]
    fn keys_must_be_real_ed25519_keys() {
        let weak = URL_SAFE_NO_PAD.encode({ let mut bytes = [0u8; 32]; bytes[0] = 1; bytes });
        for bad in ["", "abc", &format!("{PUBLIC_KEY}="), &PUBLIC_KEY.replace('-', "+"), &weak, &"A".repeat(5000)] { assert!(PassKey::parse(bad).is_none(), "{bad}"); }
    }

    #[test]
    fn uuids_round_trip_and_ignore_case() {
        let text = "0a1b2c3d-4e5f-4789-abcd-ef0123456789";
        let uuid: Uuid = text.parse().unwrap();
        assert_eq!(uuid.to_string(), text);
        assert_eq!(text.to_uppercase().parse(), Ok(uuid));
        assert_eq!(serde_json::from_str::<Uuid>(&serde_json::to_string(&uuid).unwrap()).unwrap(), uuid);
        for bad in ["", "0a1b2c3d4e5f4789abcdef0123456789", "0a1b2c3d-4e5f-4789-abcd-ef012345678", "0a1b2c3d-4e5f-4789-abcd-ef012345678g", "0a1b2c3d-4e5f-4789-abcd_ef0123456789", "é1b2c3d-4e5f-4789-abcd-ef0123456789"] {
            assert!(bad.parse::<Uuid>().is_err(), "{bad}");
        }
        assert_eq!(Uuid::from_random([0xff; 16]).to_string(), "ffffffff-ffff-4fff-bfff-ffffffffffff");
    }
}
