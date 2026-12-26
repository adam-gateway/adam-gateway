//! The person's statement: "this API key may spend up to this much of mine a month, until then". Pure: it reads bytes, and asks
//! nobody.
//!
//! It has the form of a prompt envelope (an untagged `COSE_Sign1` with its payload attached, for the same audience) and a `use` of
//! its own ([`USE_KEY_PLEDGE`]), so it never passes as a prompt or as a project's statement, nor they as one. The payload is
//! deterministic CBOR:
//!
//! `["key-pledge/v1", key id, person, device, revision, end, monthly limit, currency]`
//!
//! `person` is the subject the calls are billed to and `device` the id of the device that signs: both must be those of the signer's
//! certificate. `end` is in seconds since the epoch, the limit in millionths of the currency.

use adam_request_verify::cbor::{as_int, strict};
use adam_request_verify::cose::{self, Msg, sha256};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ciborium::Value;

/// A key statement's `use` in the signature's context (ADR-0034, B3): 2 to 7 are taken.
pub const USE_KEY_PLEDGE: i64 = 8;
/// The first element of the payload.
pub const VERSION: &str = "key-pledge/v1";
/// The longest statement read (base64url characters), as for a prompt envelope: it travels in the same header.
pub const MAX_STATEMENT_B64: usize = 1024;
/// How far a revision may be ahead of the statement's own time, seconds.
const REVISION_AHEAD_SECS: i64 = 60;
/// The longest a statement runs, seconds: a key's longest life, and a day for the clocks.
const MAX_LIFE_SECS: i64 = 366 * 86_400;

/// A statement that reads. **Its signature is not checked here**: [`super::KeyGate`] does that.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyPledge {
    /// The key's id, `key_...`.
    pub key: String,
    /// Who pays: the person whose key it is.
    pub person: String,
    /// The device that signed.
    pub device: String,
    /// A number that only grows over the key's life.
    pub revision: i64,
    /// The first second the statement no longer holds.
    pub end: i64,
    /// The most the key spends in a UTC month, millionths. Zero ends the statement.
    pub monthly_limit: i64,
    /// The currency's code.
    pub currency: String,
    /// When it was signed.
    pub signed_at: i64,
    /// The statement as it was signed.
    pub statement: Vec<u8>,
}

impl KeyPledge {
    /// Read a statement from its base64url text, or `None` for anything that is not exactly one.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        if text.len() > MAX_STATEMENT_B64 {
            return None;
        }
        let statement = URL_SAFE_NO_PAD.decode(text).ok()?;
        let msg = cose::parse(&statement, true).ok()?;
        Self::read(&msg, statement)
    }

    /// The statement `msg` is, from its bytes.
    #[must_use]
    pub fn read(msg: &Msg, statement: Vec<u8>) -> Option<Self> {
        let Some(Value::Array(fields)) = strict(msg.payload.as_deref()?) else {
            return None;
        };
        let [
            Value::Text(version),
            Value::Text(key),
            Value::Text(person),
            Value::Text(device),
            revision,
            end,
            monthly,
            Value::Text(currency),
        ] = &fields[..]
        else {
            return None;
        };
        let (revision, end, monthly_limit) = (as_int(revision)?, as_int(end)?, as_int(monthly)?);
        let reads = version == VERSION
            && is_key_id(key)
            && is_part(person)
            && is_part(device)
            && (1..=msg.iat.saturating_add(REVISION_AHEAD_SECS)).contains(&revision)
            && end > msg.iat
            && end <= msg.iat.saturating_add(MAX_LIFE_SECS)
            && monthly_limit >= 0
            && currency.len() == 3
            && currency.bytes().all(|b| b.is_ascii_uppercase());
        reads.then(|| Self {
            key: key.clone(),
            person: person.clone(),
            device: device.clone(),
            revision,
            end,
            monthly_limit,
            currency: currency.clone(),
            signed_at: msg.iat,
            statement,
        })
    }

    /// The statement's name in the ledger: the SHA-256 of its bytes, hex.
    #[must_use]
    pub fn reference(&self) -> String {
        hex::encode(sha256(&self.statement))
    }

    /// The key's budget in the ledger, which knows budgets by a UUID.
    #[must_use]
    pub fn budget(&self) -> String {
        budget_of(&self.key)
    }
}

/// The UUID of a key's budget: the first 16 bytes of the SHA-256 of `key-pledge/v1:<key id>`, marked as a version 8 UUID. A project's
/// id is a random one, so the two never meet.
#[must_use]
pub fn budget_of(key: &str) -> String {
    let digest = sha256(format!("{VERSION}:{key}").as_bytes());
    let mut id = [0_u8; 16];
    for (to, from) in id.iter_mut().zip(digest) {
        *to = from;
    }
    uuid::Builder::from_custom_bytes(id)
        .into_uuid()
        .hyphenated()
        .to_string()
}

/// `key_` and 1 to 60 lowercase letters and digits, as the identity provider makes them. It is part of a Redis key.
#[must_use]
pub fn is_key_id(id: &str) -> bool {
    id.strip_prefix("key_").is_some_and(|rest| {
        (1..=60).contains(&rest.len())
            && rest
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    })
}

/// An id that is billed, logged and part of a Redis key: nothing in it can end a hash tag or begin another part of the key.
fn is_part(id: &str) -> bool {
    crate::identity::usable(id) && !id.contains(['{', '}', ':'])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_keys_budget_is_one_uuid_that_no_project_has() {
        let id = budget_of("key_a1");
        assert_eq!(id, budget_of("key_a1"));
        assert_ne!(id, budget_of("key_a2"));
        assert!(crate::project::pledge::is_uuid(&id));
        assert_eq!(id.as_bytes().get(14), Some(&b'8'), "{id}");
    }

    #[test]
    fn an_id_that_could_name_another_redis_key_is_none() {
        assert!(is_key_id("key_tz4a98"));
        for bad in ["", "key_", "tz4a", "key_A", "key_a:b", "key_a}"] {
            assert!(!is_key_id(bad), "{bad:?}");
        }
        assert!(is_part("device-1"));
        for bad in ["", "a}b", "a{b", "a:b", "a b"] {
            assert!(!is_part(bad), "{bad:?}");
        }
    }
}
