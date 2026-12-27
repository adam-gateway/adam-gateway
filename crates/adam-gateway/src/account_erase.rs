//! The internal API that erases an account (ADR-AG-0001, decision 6): the call of the service that deletes accounts, for what
//! `adam-gateway purge-account` does by hand. It is served on a listener of its own, which the edge never reaches, for whoever holds
//! the token of the file.
//!
//! | Route | Answer |
//! |---|---|
//! | `DELETE /internal/accounts/{account}` | 202: no stored response and no waiting debit of the account is left |
//!
//! Only `202` means erased. `401` is a caller without the token, `400` an id no account can have, and `503` a store that did not answer:
//! some keys may be gone, so the caller asks again. A call can repeat.
//!
//! ```yaml
//! accountErase:
//!   internal: { port: 3014 }                       # default 3014
//!   token: { file: /secrets/account-erase/token }  # at least 32 characters
//! ```

use std::net::SocketAddr;
use std::sync::Arc;

use adam_service::config::file::{FileError, ProcessResolver, SecretRef};
use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::delete;
use schemars::JsonSchema;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use crate::config::FileConfig;
use crate::debit_outbox::OutboxStore;
use crate::store::ResponseStore;

/// The default port of the internal listener.
pub const DEFAULT_INTERNAL_PORT: u16 = 3014;

/// The shortest token, in characters.
const MIN_TOKEN: usize = 32;

/// `accountErase`.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct AccountEraseSection {
    /// The internal API's listener.
    #[serde(default)]
    pub internal: AccountEraseInternalSection,
    /// What the caller sends as its bearer token: at least 32 characters.
    pub token: SecretRef,
}

/// `accountErase.internal`.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct AccountEraseInternalSection {
    /// Default `0.0.0.0`.
    pub host: Option<String>,
    /// Default 3014.
    pub port: Option<u16>,
}

/// `accountErase`, resolved.
#[derive(Clone, Debug)]
pub struct AccountEraseSettings {
    /// Where the internal API listens.
    pub internal: SocketAddr,
    /// The token's digest.
    pub token: TokenDigest,
}

/// The SHA-256 of the token. Two digests are compared, never two tokens, so the time a comparison takes says nothing of the token.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct TokenDigest([u8; 32]);

impl std::fmt::Debug for TokenDigest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TokenDigest(<redacted>)")
    }
}

impl TokenDigest {
    /// The digest of `token`.
    #[must_use]
    pub fn of(token: &str) -> Self {
        Self(Sha256::digest(token.as_bytes()).into())
    }
}

fn listener(section: &AccountEraseInternalSection) -> Option<SocketAddr> {
    let host = section.host.as_deref().unwrap_or("0.0.0.0");
    let port = section.port.unwrap_or(DEFAULT_INTERNAL_PORT);
    Some(SocketAddr::new(host.parse().ok()?, port))
}

/// The rules of the section.
pub(crate) fn rules(file: &FileConfig) -> Vec<FileError> {
    let mut errors = Vec::new();
    let Some(section) = &file.account_erase else {
        return errors;
    };
    let mut rule = |at: &str, why: &str| {
        errors.push(FileError::rule(format!("accountErase{at}"), why.to_owned()));
    };
    if file.responses.store.is_none() {
        rule(
            "",
            "without responses.store the gateway keeps nothing of an account: there is nothing to erase",
        );
    }
    if listener(&section.internal).is_none() {
        rule(".internal.host", "expected an IP address");
    }
    let port = section.internal.port.unwrap_or(DEFAULT_INTERNAL_PORT);
    let taken = [
        Some(file.listen.port.unwrap_or(crate::config::DEFAULT_PORT)),
        file.own_keys.as_ref().map(|own| {
            own.internal
                .port
                .unwrap_or(crate::own_keys::config::DEFAULT_INTERNAL_PORT)
        }),
        file.projects.as_ref().map(|projects| {
            projects
                .internal
                .port
                .unwrap_or(crate::project::config::DEFAULT_INTERNAL_PORT)
        }),
        file.key_pledges.as_ref().map(|keys| {
            keys.internal
                .port
                .unwrap_or(crate::key_pledge::config::DEFAULT_INTERNAL_PORT)
        }),
    ];
    if port == 0 || taken.contains(&Some(port)) {
        rule(
            ".internal.port",
            "the internal API listens on a port of its own, from 1 to 65535: the edge must never reach it",
        );
    }
    errors
}

/// The settings of a file whose rules passed; the token is read here.
pub(crate) fn resolve(
    file: &FileConfig,
    errors: &mut Vec<FileError>,
) -> Option<AccountEraseSettings> {
    let section = file.account_erase.as_ref()?;
    let key = "accountErase.token";
    let token = match section.token.resolve(&ProcessResolver) {
        Ok(token) => token,
        Err(FileError::Secret { reason, .. }) => {
            errors.push(FileError::Secret {
                key: key.to_owned(),
                reason,
            });
            return None;
        }
        Err(other) => {
            errors.push(other);
            return None;
        }
    };
    if token.expose().len() < MIN_TOKEN {
        errors.push(FileError::rule(key, "expected at least 32 characters"));
        return None;
    }
    Some(AccountEraseSettings {
        internal: listener(&section.internal)?,
        token: TokenDigest::of(token.expose()),
    })
}

/// A store did not answer. Some of the account's keys may be gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum EraseError {
    /// The response store.
    #[error("the response store did not answer")]
    Responses,
    /// The debit outbox.
    #[error("the debit outbox did not answer")]
    Outbox,
}

/// What the gateway keeps under an account's name: its stored responses, and its debits waiting in the outbox (ADR-AG-0003).
#[derive(Clone)]
pub struct Kept {
    responses: Arc<dyn ResponseStore>,
    outbox: Option<Arc<dyn OutboxStore>>,
}

impl Kept {
    /// Over the store, and the outbox when the file has one.
    #[must_use]
    pub fn new(responses: Arc<dyn ResponseStore>, outbox: Option<Arc<dyn OutboxStore>>) -> Self {
        Self { responses, outbox }
    }

    /// Delete everything of `account`. How many went.
    ///
    /// # Errors
    /// [`EraseError`].
    pub async fn erase(&self, account: &str) -> Result<u64, EraseError> {
        let mut removed = self
            .responses
            .purge_account(account)
            .await
            .map_err(|_| EraseError::Responses)?;
        if let Some(outbox) = &self.outbox {
            removed += outbox
                .purge_account(account)
                .await
                .map_err(|_| EraseError::Outbox)?;
        }
        Ok(removed)
    }
}

#[derive(Clone)]
struct Shared {
    kept: Kept,
    token: TokenDigest,
}

/// The router of the internal listener.
pub fn router(kept: Kept, token: TokenDigest) -> Router {
    Router::new()
        .route("/internal/accounts/{account}", delete(erase))
        .with_state(Shared { kept, token })
}

async fn erase(
    State(state): State<Shared>,
    Path(account): Path<String>,
    headers: HeaderMap,
) -> StatusCode {
    let sent = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    if sent.map(TokenDigest::of) != Some(state.token) {
        return StatusCode::UNAUTHORIZED;
    }
    if !crate::identity::usable(&account) {
        return StatusCode::BAD_REQUEST;
    }
    // No line names the account: what is left of an erased person must not be a log line.
    match state.kept.erase(&account).await {
        Ok(removed) => {
            tracing::info!("an account was erased: {removed} keys went");
            StatusCode::ACCEPTED
        }
        Err(error) => {
            tracing::warn!("an account is not erased yet: {error}");
            StatusCode::SERVICE_UNAVAILABLE
        }
    }
}
