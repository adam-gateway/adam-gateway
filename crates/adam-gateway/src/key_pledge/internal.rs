//! The internal API of the key statements: one route, one caller, the orchestrator. It is served as the own keys' internal API is
//! ([`crate::own_keys::internal`]): on a listener the edge never reaches, for the orchestrator's workload signature alone, with
//! CBOR both ways and failures as `{class, message}`.
//!
//! | Route | Body | Answer |
//! |---|---|---|
//! | `PUT /internal/keys/{key}/pledge` | `{statement, ownerSubject}` | 204: the ledger holds the key's limit |
//!
//! The orchestrator sends a statement here as soon as it takes one, while the device's certificate can still be checked. The
//! gateway checks the signature all the same: this route sets no limit the person did not sign.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::Response;
use axum::routing::put;
use axum::{Extension, Router};
use serde_json::Value;

use super::gate::KeyLedger;
use super::pledge::KeyPledge;
use crate::agreement::KeepError;
use crate::own_keys::internal::{Authenticator, Inner, admit_signed, failure, no_content, read};

#[derive(Clone)]
struct Shared {
    ledger: KeyLedger,
    auth: Arc<dyn Authenticator>,
}

/// The router of the internal listener.
pub fn router(ledger: KeyLedger, auth: Arc<dyn Authenticator>) -> Router {
    let state = Shared { ledger, auth };
    Router::new()
        .route("/internal/keys/{key}/pledge", put(keep))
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
    let text = |name: &str| {
        body.as_ref()
            .and_then(|b| b.get(name))
            .and_then(Value::as_str)
    };
    let pledge = text("statement")
        .and_then(KeyPledge::parse)
        .filter(|p| p.key == key);
    let (Some(pledge), Some(owner)) = (pledge, text("ownerSubject")) else {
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
