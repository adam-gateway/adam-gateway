//! What ends a key's statement before its time: the denials the identity provider writes in the edge's Redis.
//!
//! | Key | Value |
//! |---|---|
//! | `<prefix>deny:sub:{<person>}` | present while the person is blocked |
//! | `<prefix>deny:{<person>}:key:<key id>` | present once the key is revoked |
//! | `<prefix>deny:{<person>}:device:<device>` | the second the device was removed: what it signed until then no longer holds |

use async_trait::async_trait;

use super::pledge::KeyPledge;
use crate::redis_store::RedisStore;

/// The denials could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the denials of a key could not be read")]
pub struct RevocationsUnavailable;

/// Whether a statement was ended.
#[async_trait]
pub trait Revocations: Send + Sync {
    /// Whether the person is blocked, the key revoked, or the device that signed removed since.
    ///
    /// # Errors
    /// [`RevocationsUnavailable`]: the caller then refuses the call.
    async fn ended(&self, pledge: &KeyPledge) -> Result<bool, RevocationsUnavailable>;
}

/// The three names, all in the person's slot.
#[must_use]
pub fn deny_keys(prefix: &str, pledge: &KeyPledge) -> [String; 3] {
    let person = &pledge.person;
    [
        format!("{prefix}deny:sub:{{{person}}}"),
        format!("{prefix}deny:{{{person}}}:key:{}", pledge.key),
        format!("{prefix}deny:{{{person}}}:device:{}", pledge.device),
    ]
}

/// Whether the values under [`deny_keys`] end `pledge`. A device's value that is no number ends it.
#[must_use]
pub fn ends(pledge: &KeyPledge, person: bool, key: bool, device: Option<&str>) -> bool {
    person
        || key
        || device.is_some_and(|at| {
            at.parse::<i64>()
                .map_or(true, |removed_at| pledge.signed_at <= removed_at)
        })
}

/// The edge's Redis.
#[derive(Clone)]
pub struct RedisRevocations {
    redis: RedisStore,
    prefix: String,
}

impl RedisRevocations {
    /// The denials in `redis` under `prefix`: the edge's, which the identity provider writes under.
    #[must_use]
    pub fn new(redis: RedisStore, prefix: String) -> Self {
        Self { redis, prefix }
    }
}

#[async_trait]
impl Revocations for RedisRevocations {
    async fn ended(&self, pledge: &KeyPledge) -> Result<bool, RevocationsUnavailable> {
        let names = deny_keys(&self.prefix, pledge);
        let [person, key, device] = self
            .redis
            .get_three(&names)
            .await
            .map_err(|_| RevocationsUnavailable)?;
        Ok(ends(
            pledge,
            person.is_some(),
            key.is_some(),
            device.as_deref(),
        ))
    }
}
