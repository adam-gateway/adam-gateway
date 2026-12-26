//! Whether a key's statement holds, and whether the key may spend: the port, and its adapter over the ledger.

use std::sync::Arc;
use std::time::Duration;

use adam_billing::{Allowed, Billing};
use async_trait::async_trait;

use super::pledge::KeyPledge;
use super::revocations::Revocations;
use super::{KeyRefusal, KeyStop};
use crate::agreement::{Agreement, AgreementLedger, KeepError};

/// Decides on a key's statement.
#[async_trait]
pub trait KeyGate: Send + Sync {
    /// Whether the statement holds now, and what stops the key from spending if anything does.
    ///
    /// # Errors
    /// [`KeyRefusal`].
    async fn check(&self, pledge: &KeyPledge) -> Result<Option<KeyStop>, KeyRefusal>;
}

/// Names the person and the device that signed a statement. [`crate::signed_agents::SignedAgents`] gives the adapter
/// ([`crate::signed_agents::StatementKeys`]).
#[async_trait]
pub trait KeyPledgeVerifier: Send + Sync {
    /// Whether the statement's signature holds under a key of the person and the device it names.
    ///
    /// # Errors
    /// [`KeyRefusal`].
    async fn verify(&self, pledge: &KeyPledge) -> Result<(), KeyRefusal>;
}

/// The keys' budgets in the ledger, set only from statements whose signature holds.
#[derive(Clone)]
pub struct KeyLedger {
    ledger: AgreementLedger,
    verifier: Arc<dyn KeyPledgeVerifier>,
    revocations: Arc<dyn Revocations>,
    timeout: Duration,
}

fn agreement(pledge: &KeyPledge) -> Agreement {
    Agreement {
        budget: pledge.budget(),
        owner: pledge.person.clone(),
        currency: pledge.currency.clone(),
        revision: pledge.revision,
        cap_micros: pledge.monthly_limit,
        member_cap_micros: None,
        reference: pledge.reference(),
    }
}

impl KeyLedger {
    /// Budgets in `billing`, set under the gateway's own name there, `subject`. A check takes at most `timeout`.
    #[must_use]
    pub fn new(
        billing: Arc<dyn Billing>,
        subject: &str,
        verifier: Arc<dyn KeyPledgeVerifier>,
        revocations: Arc<dyn Revocations>,
        timeout: Duration,
    ) -> Self {
        Self {
            ledger: AgreementLedger::new(billing, subject),
            verifier,
            revocations,
            timeout,
        }
    }

    /// Check the statement and set the key's budget from it. Safe to repeat.
    ///
    /// # Errors
    /// [`KeepError`].
    pub async fn keep(&self, pledge: &KeyPledge) -> Result<(), KeepError> {
        let kept = async {
            self.not_ended(pledge).await?;
            self.verifier.verify(pledge).await
        };
        kept.await.map_err(|refusal| match refusal {
            KeyRefusal::Refused => KeepError::Refused,
            KeyRefusal::Unavailable => KeepError::Unavailable,
        })?;
        self.ledger.set(&agreement(pledge)).await
    }

    async fn not_ended(&self, pledge: &KeyPledge) -> Result<(), KeyRefusal> {
        match self.revocations.ended(pledge).await {
            Ok(false) => Ok(()),
            Ok(true) => Err(KeyRefusal::Refused),
            Err(_) => Err(KeyRefusal::Unavailable),
        }
    }

    async fn decide(&self, pledge: &KeyPledge) -> Result<Option<KeyStop>, KeyRefusal> {
        self.not_ended(pledge).await?;
        let terms = agreement(pledge);
        let ask = || async {
            self.ledger
                .ask(&pledge.person, &terms)
                .await
                .map_err(|_| KeyRefusal::Unavailable)
        };
        let mut answer = ask().await?;
        if answer == Allowed::Refused("budget_unset".to_owned()) {
            match self.keep(pledge).await {
                Ok(()) => {}
                Err(KeepError::Refused | KeepError::Stale) => return Err(KeyRefusal::Refused),
                Err(KeepError::Unavailable) => return Err(KeyRefusal::Unavailable),
            }
            answer = ask().await?;
        }
        let Allowed::Refused(check) = answer else {
            return Ok(None);
        };
        tracing::debug!(check, "adam-treasury refused a key's spend");
        match check.as_str() {
            // Not the statement the ledger holds: an older one, or one nobody signed that copies the revision of a real one.
            "budget_superseded" => Err(KeyRefusal::Refused),
            "budget_unset" => Err(KeyRefusal::Unavailable),
            "budget_cap" | "budget_member_cap" => Ok(Some(KeyStop::Limit)),
            // The person's own account, and any word this build does not know, which is a refusal too.
            _ => Ok(Some(KeyStop::Balance)),
        }
    }
}

#[async_trait]
impl KeyGate for KeyLedger {
    async fn check(&self, pledge: &KeyPledge) -> Result<Option<KeyStop>, KeyRefusal> {
        tokio::time::timeout(self.timeout, self.decide(pledge))
            .await
            .unwrap_or_else(|_elapsed| {
                tracing::warn!("a key's statement was not decided in time");
                Err(KeyRefusal::Unavailable)
            })
    }
}
