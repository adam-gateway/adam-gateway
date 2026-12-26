//! What a person agreed to pay for, as a budget of the ledger: a shared project's ([`crate::project`]) or an API key's
//! ([`crate::key_pledge`]). Whoever sets one has checked the signature of the statement it comes from.

use std::sync::Arc;

use adam_billing::{
    Allowed, Billing, BudgetQuestion, BudgetTerms, Caller as BillingCaller, ErrorClass, Stamp,
};

/// The terms of one signed statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Agreement {
    /// The budget's id in the ledger, a UUID.
    pub budget: String,
    /// Who pays.
    pub owner: String,
    /// The currency of the limits.
    pub currency: String,
    /// The statement's revision.
    pub revision: i64,
    /// The most a UTC month costs, millionths.
    pub cap_micros: i64,
    /// The most each member spends in a month, when there is such a limit.
    pub member_cap_micros: Option<i64>,
    /// The statement's digest.
    pub reference: String,
}

/// Why a statement was not kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeepError {
    /// Its signature does not hold, its signer is not who it names, or the ledger does not take its terms.
    Refused,
    /// The ledger holds a higher revision, or this one with other terms.
    Stale,
    /// The keys or the ledger did not answer.
    Unavailable,
}

/// The ledger did not say. Nothing of its answer is kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AskError;

/// The ledger's budgets.
#[derive(Clone)]
pub struct AgreementLedger {
    billing: Arc<dyn Billing>,
    subject: Arc<str>,
}

pub(crate) fn stamp(owner: &str, subject: &str) -> BillingCaller {
    BillingCaller::Edge(Stamp {
        owner: owner.to_owned(),
        subject: subject.to_owned(),
    })
}

impl AgreementLedger {
    /// Budgets in `billing`. `subject` is the gateway's own name there: the ledger takes a budget from the services it lists and
    /// from nobody else.
    #[must_use]
    pub fn new(billing: Arc<dyn Billing>, subject: &str) -> Self {
        Self {
            billing,
            subject: subject.into(),
        }
    }

    /// The ledger itself.
    #[must_use]
    pub fn billing(&self) -> &dyn Billing {
        self.billing.as_ref()
    }

    /// Set the budget. The caller has checked who signed the statement. Safe to repeat.
    ///
    /// # Errors
    /// [`KeepError`].
    pub async fn set(&self, terms: &Agreement) -> Result<(), KeepError> {
        let asked = BudgetTerms {
            budget: terms.budget.clone(),
            owner: terms.owner.clone(),
            currency: terms.currency.clone(),
            revision: terms.revision,
            cap_micros: terms.cap_micros,
            member_cap_micros: terms.member_cap_micros,
            reference: terms.reference.clone(),
        };
        let error = match self
            .billing
            .set_budget(&stamp(&terms.owner, &self.subject), &asked)
            .await
        {
            Ok(_replayed) => return Ok(()),
            Err(error) => error,
        };
        tracing::warn!(
            class = error.word(),
            rule = error.rule(),
            "adam-treasury did not take a budget"
        );
        Err(match (error.class(), error.rule()) {
            (_, Some("budget_revision")) => KeepError::Stale,
            // The ledger read the terms and does not take them: a currency it does not count in.
            (ErrorClass::Invalid, Some(_)) => KeepError::Refused,
            _ => KeepError::Unavailable,
        })
    }

    /// Whether `member` may spend on the budget now, if its terms are these.
    ///
    /// # Errors
    /// [`AskError`].
    pub async fn ask(&self, member: &str, terms: &Agreement) -> Result<Allowed, AskError> {
        let question = BudgetQuestion {
            budget: terms.budget.clone(),
            owner: terms.owner.clone(),
            currency: terms.currency.clone(),
            revision: terms.revision,
            reference: terms.reference.clone(),
            member: member.to_owned(),
        };
        self.billing
            .budget_allowed(&stamp(&terms.owner, member), &question)
            .await
            .map_err(|error| {
                tracing::warn!(
                    class = error.word(),
                    rule = error.rule(),
                    "a budget could not be read from adam-treasury"
                );
                AskError
            })
    }
}
