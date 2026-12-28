//! The `accounts` section of the file: off when absent.
//!
//! ```yaml
//! accounts:
//!   members:
//!     url: "http://identity.example.invalid:8080/rpc/procedure.isOrganisationMember"
//!     service: svc:gateway  # the gateway's name there (default svc:gateway)
//!     timeoutMs: 1000       # the longest a call waits for the answer (default 1000)
//! ```
//!
//! It needs everything that makes a charge whole: `identity.signedAgents` (who signed), `budget.mode: enforce` with
//! `budget.treasury` (may the account pay) and its `debit` (the account is charged).

use std::time::Duration;

use adam_service::config::file::FileError;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::config::FileConfig;

/// The default of `accounts.members.service`.
pub const DEFAULT_SERVICE: &str = "svc:gateway";
/// The default of `accounts.members.timeoutMs`.
const DEFAULT_TIMEOUT_MS: u64 = 1000;

/// `accounts`.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct AccountsSection {
    /// Where the identity provider says who is a member of an account.
    pub members: MembersSection,
}

/// `accounts.members`.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct MembersSection {
    /// The whole address of the question.
    pub url: String,
    /// The gateway's name there, `svc:<name>`. Default `svc:gateway`.
    pub service: Option<String>,
    /// The longest a call waits for the answer, milliseconds (1 to 10000, default 1000).
    pub timeout_ms: Option<u64>,
}

/// `accounts`, resolved.
#[derive(Clone, Debug)]
pub struct AccountsSettings {
    /// The whole address of the question.
    pub members_url: String,
    /// The gateway's name there.
    pub service: String,
    /// The longest a call waits for the answer.
    pub timeout: Duration,
}

fn service_reads(name: &str) -> bool {
    name.strip_prefix("svc:").is_some_and(|rest| {
        (1..=63).contains(&rest.len())
            && rest
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}

/// The rules of the section.
pub(crate) fn rules(file: &FileConfig) -> Vec<FileError> {
    let mut errors = Vec::new();
    let Some(section) = &file.accounts else {
        return errors;
    };
    let mut rule = |at: &str, why: &str| {
        errors.push(FileError::rule(format!("accounts{at}"), why.to_owned()));
    };
    if file.identity.signed_agents.is_none() {
        rule(
            "",
            "the account is part of what a person's device signs: turn on identity.signedAgents",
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
            "the members' limits are the ledger's: set budget.mode enforce and budget.treasury",
        );
    }
    if !treasury.is_some_and(|t| t.debit.is_some()) {
        rule(
            "",
            "without budget.treasury.debit nothing is charged to an account and no limit is ever reached",
        );
    }
    let members = &section.members;
    if !(members.url.starts_with("http://") || members.url.starts_with("https://")) {
        rule(".members.url", "expected an http:// or https:// address");
    }
    if members
        .service
        .as_deref()
        .is_some_and(|name| !service_reads(name))
    {
        rule(
            ".members.service",
            "expected svc:<name>, in lower case letters, digits and -",
        );
    }
    if members.timeout_ms.is_some_and(|ms| ms == 0 || ms > 10_000) {
        rule(
            ".members.timeoutMs",
            "expected a whole number from 1 to 10000",
        );
    }
    errors
}

/// The settings of a file whose rules passed.
pub(crate) fn resolve(file: &FileConfig) -> Option<AccountsSettings> {
    let members = &file.accounts.as_ref()?.members;
    Some(AccountsSettings {
        members_url: members.url.clone(),
        service: members
            .service
            .clone()
            .unwrap_or_else(|| DEFAULT_SERVICE.to_owned()),
        timeout: Duration::from_millis(members.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS)),
    })
}
