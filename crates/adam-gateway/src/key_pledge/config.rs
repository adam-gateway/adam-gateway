//! The `keyPledges` section of the file: off when absent.
//!
//! ```yaml
//! keyPledges:
//!   internal: { port: 3013 }     # the listener of the internal API (default 3013)
//!   ledgerSubject: adam-gateway  # the gateway's name on adam-treasury's `auth.budget_subjects` (default adam-gateway)
//! ```
//!
//! It needs everything that makes a charge whole, as `projects` does: `identity.signedAgents` (who signed, and the denials in the
//! edge's Redis), `budget.mode: enforce` with `budget.treasury` (the limit), its `debit` (what is spent) and `limits` (the cap on a
//! person's calls at once, which bounds how far a month's limit is passed).

use std::net::SocketAddr;

use adam_service::config::file::FileError;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::config::FileConfig;

/// The default port of the internal listener.
pub const DEFAULT_INTERNAL_PORT: u16 = 3013;

/// `keyPledges`.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct KeyPledgesSection {
    /// The internal API's listener.
    #[serde(default)]
    pub internal: KeyPledgesInternalSection,
    /// The name the gateway sets a budget under, listed in adam-treasury's `auth.budget_subjects`. No person may have it. Default
    /// `adam-gateway`.
    pub ledger_subject: Option<String>,
}

/// `keyPledges.internal`.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct KeyPledgesInternalSection {
    /// Default `0.0.0.0`.
    pub host: Option<String>,
    /// Default 3013.
    pub port: Option<u16>,
}

/// `keyPledges`, resolved.
#[derive(Clone, Debug)]
pub struct KeyPledgesSettings {
    /// Where the internal API listens.
    pub internal: SocketAddr,
    /// The gateway's name in the ledger.
    pub ledger_subject: String,
}

fn listener(section: &KeyPledgesInternalSection) -> Option<SocketAddr> {
    let host = section.host.as_deref().unwrap_or("0.0.0.0");
    let port = section.port.unwrap_or(DEFAULT_INTERNAL_PORT);
    Some(SocketAddr::new(host.parse().ok()?, port))
}

/// The rules of the section.
pub(crate) fn rules(file: &FileConfig) -> Vec<FileError> {
    let mut errors = Vec::new();
    let Some(section) = &file.key_pledges else {
        return errors;
    };
    let mut rule = |at: &str, why: &str| {
        errors.push(FileError::rule(format!("keyPledges{at}"), why.to_owned()));
    };
    if file.identity.signed_agents.is_none() {
        rule(
            "",
            "a key's statement comes with a signed agent's call: turn on identity.signedAgents",
        );
    }
    let treasury = file.budget.treasury_section();
    if treasury.is_none()
        || file
            .budget
            .mode
            .as_deref()
            .is_some_and(|mode| mode != "enforce")
    {
        rule(
            "",
            "a key's limit is the ledger's: set budget.mode enforce and budget.treasury",
        );
    }
    if !treasury.is_some_and(|t| t.debit.is_some()) {
        rule(
            "",
            "without budget.treasury.debit nothing is charged and no key's limit is ever reached",
        );
    }
    if file.limits.is_none() {
        rule(
            "",
            "budget.maxInFlight bounds how far a key's limit is passed, and counts in the Redis of `limits`: set it",
        );
    }
    if section.ledger_subject.as_deref().is_some_and(|name| {
        name.is_empty() || name.len() > 255 || !name.bytes().all(|b| b.is_ascii_graphic())
    }) {
        rule(
            ".ledgerSubject",
            "expected 1 to 255 visible ASCII characters",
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
    ];
    if port == 0 || taken.contains(&Some(port)) {
        rule(
            ".internal.port",
            "the internal API listens on a port of its own, from 1 to 65535: the edge must never reach it",
        );
    }
    errors
}

/// The settings of a file whose rules passed.
pub(crate) fn resolve(file: &FileConfig) -> Option<KeyPledgesSettings> {
    let section = file.key_pledges.as_ref()?;
    Some(KeyPledgesSettings {
        internal: listener(&section.internal)?,
        ledger_subject: section
            .ledger_subject
            .clone()
            .unwrap_or_else(|| crate::project::config::DEFAULT_LEDGER_SUBJECT.to_owned()),
    })
}
