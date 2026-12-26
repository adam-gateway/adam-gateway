//! API keys that write to a person's chats: the person pays, up to the limit their own device signed for that key. Off when
//! the file has no `keyPledges` section: a call that carries such a statement is then refused.
//!
//! A script that holds a key has no device, so nobody signed the message it sends. The agent's call therefore carries the key's
//! statement ([`pledge`]) in `Prompt-User-Signature`, where a person's prompt envelope would be. `Prompt-Binding` still says which
//! agent, chat and message it is for, on the word of the workload that signs the call. So a workload that lies can spend up to the
//! limit of a key, and no more.
//!
//! A call with a statement passes when, in this order:
//!
//! 1. the workload's signature holds, as for every signed call ([`crate::signed_agents`]);
//! 2. the statement runs today, and nothing ended it: the person is not blocked, the key not revoked, the device that signed not
//!    removed since ([`revocations`]);
//! 3. the ledger holds exactly this statement ([`gate`]). The ledger learns a statement only after its signature was checked, and
//!    then refuses any other person, currency, revision or digest. A device's certificate ends days after it was issued, so the
//!    orchestrator shows a statement here as soon as it takes one ([`internal`]);
//! 4. for a metered call, neither the month's limit nor the person's balance is spent: else a 402.
//!
//! The first three hold for every call, a free one too: the statement names the person, and nothing of theirs is served on the
//! workload's word.

pub mod config;
pub mod gate;
pub mod internal;
pub mod pledge;
pub mod revocations;

use pledge::KeyPledge;

/// The key a call was made with, once the statement holds. Only [`gate::KeyGate`] makes one for a real call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyCall {
    /// The statement.
    pub pledge: KeyPledge,
    /// Why the key does not spend now, when it does not: read with the statement, and answered when the call is metered.
    pub stop: Option<KeyStop>,
}

/// Why a key does not spend now. Each is a 402.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyStop {
    /// The key's limit of the month is reached.
    Limit,
    /// The person's own balance is spent.
    Balance,
}

/// Why a statement does not hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyRefusal {
    /// It has ended, was ended, is not the one in force, or nobody signed it.
    Refused,
    /// The denials, the keys or the ledger did not answer.
    Unavailable,
}
