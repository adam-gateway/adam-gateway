//! An account pays for the calls its members sign for it (ADR-AG-0014). Off when the file has no `accounts` section: a call
//! signed for an account is then refused, and never charged to the person instead.
//!
//! The person's device signs the account's id with the prompt, as the sixth item of its binding. So neither the agent nor the
//! orchestrator can choose who pays. The gateway asks the identity provider whether the person is a member ([`members`]), on
//! every call, and keeps no answer: a person who was removed stops at their next call.
//!
//! The debit then names the account as the owner and the person as the member, and the ledger holds both to their limits: the
//! account's balance and the member's cap of the month. What the gateway keeps, and what it counts at once, stays the person's
//! ([`crate::identity::Caller::scope`]).
//!
//! On the edge's path the edge has checked the membership and stamps the account beside the person: the call is then the same.

pub mod config;
pub mod members;

/// Why a call signed for an account is refused before the ledger is asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountRefusal {
    /// The person is not a member, the call names something an account does not pay for, or accounts are off.
    Refused,
    /// The identity provider did not say.
    Unavailable,
}

/// Why an account does not pay for a call now. Each is a 402.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountStop {
    /// The member's cap of the month is reached.
    MemberLimit,
    /// The account's own balance is spent.
    Balance,
}

/// Whether `person` may spend for `account`.
///
/// # Errors
/// [`AccountRefusal`].
pub async fn resolve(
    members: &dyn members::AccountMembers,
    person: &str,
    account: &str,
) -> Result<String, AccountRefusal> {
    match members.is_member(person, account).await {
        Ok(true) => Ok(account.to_owned()),
        Ok(false) => Err(AccountRefusal::Refused),
        Err(members::MembersUnavailable) => Err(AccountRefusal::Unavailable),
    }
}
