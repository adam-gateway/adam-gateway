//! The internal API of the key statements: one caller, the orchestrator. It is served as the own keys' internal API is
//! ([`crate::own_keys::internal`]): on a listener the edge never reaches, for the orchestrator's workload signature alone, with
//! CBOR both ways and failures as `{class, message}`.
//!
//! | Route | Body | Answer |
//! |---|---|---|
//! | `PUT /internal/keys/{key}/pledge` | `{statement, ownerSubject}` | 204: the ledger holds the key's limit |
//! | `POST /internal/keys/{key}/pledge/check` | `{statement}` | 204: a call that carried the statement now would not be refused for it |
//!
//! The orchestrator sends a statement here as soon as it takes one, while the device's certificate can still be checked. The
//! gateway checks the signature all the same: no limit is set that the person did not sign.
//!
//! The check is for work that starts while its person is away: the orchestrator asks before it starts, and asks the person to sign
//! again when the statement was ended, for example with the device that signed it. It answers what the next call would meet, so a
//! device's certificate that ran out ends nothing. A limit that is used up is not the statement's end.
//! The end the person signed is in the statement, and the orchestrator reads it there.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::Response;
use axum::routing::{post, put};
use axum::{Extension, Router};
use serde_json::Value;

use super::KeyRefusal;
use super::gate::{KeyGate as _, KeyLedger};
use super::pledge::KeyPledge;
use crate::agreement::KeepError;
use crate::own_keys::internal::{Authenticator, Inner, admit_signed, failure, no_content, read};

#[derive(Clone)]
struct Shared {
    ledger: KeyLedger,
    auth: Arc<dyn Authenticator>,
}

/// The statement for `key` in `body`.
fn statement(key: &str, body: Option<&Value>) -> Option<KeyPledge> {
    let text = body?.get("statement")?.as_str()?;
    KeyPledge::parse(text).filter(|pledge| pledge.key == key)
}

/// The router of the internal listener.
pub fn router(ledger: KeyLedger, auth: Arc<dyn Authenticator>) -> Router {
    let state = Shared { ledger, auth };
    Router::new()
        .route("/internal/keys/{key}/pledge", put(keep))
        .route("/internal/keys/{key}/pledge/check", post(check))
        .layer(axum::middleware::from_fn_with_state(state.clone(), admit))
        .with_state(state)
}

async fn admit(State(state): State<Shared>, request: Request, next: Next) -> Response {
    admit_signed(state.auth.as_ref(), request, next).await
}

async fn keep(
    State(state): State<Shared>,
    Path(key): Path<String>,
    Extension(kind): Extension<Inner>,
    body: Body,
) -> Response {
    let body = read(&kind, body).await;
    let owner = body.as_ref().and_then(|b| b.get("ownerSubject"));
    let (Some(pledge), Some(owner)) = (
        statement(&key, body.as_ref()),
        owner.and_then(Value::as_str),
    ) else {
        return failure(StatusCode::BAD_REQUEST, "bad_request");
    };
    // The signature decides who pays; this says that the orchestrator took the statement from that very person.
    if pledge.person != owner {
        return failure(StatusCode::UNPROCESSABLE_ENTITY, "pledge_refused");
    }
    match state.ledger.keep(&pledge).await {
        Ok(()) => no_content(),
        Err(KeepError::Refused) => failure(StatusCode::UNPROCESSABLE_ENTITY, "pledge_refused"),
        Err(KeepError::Stale) => failure(StatusCode::CONFLICT, "stale_revision"),
        Err(KeepError::Unavailable) => {
            failure(StatusCode::SERVICE_UNAVAILABLE, "ledger_unavailable")
        }
    }
}

async fn check(
    State(state): State<Shared>,
    Path(key): Path<String>,
    Extension(kind): Extension<Inner>,
    body: Body,
) -> Response {
    let body = read(&kind, body).await;
    let Some(pledge) = statement(&key, body.as_ref()) else {
        return failure(StatusCode::BAD_REQUEST, "bad_request");
    };
    match state.ledger.check(&pledge).await {
        Ok(_limit) => no_content(),
        Err(KeyRefusal::Refused) => failure(StatusCode::UNPROCESSABLE_ENTITY, "pledge_refused"),
        Err(KeyRefusal::Unavailable) => {
            failure(StatusCode::SERVICE_UNAVAILABLE, "ledger_unavailable")
        }
    }
}
