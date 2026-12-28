//! The port that says who is a member of an account (`accounts.members`): the suite every adapter runs, and what the HTTP
//! adapter does with an identity provider that answers badly or not at all.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use adam_gateway::account::members::{AccountMembers as _, HttpAccountMembers, MembersUnavailable};
use adam_gateway::testkit::FakeAccountMembers;
use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use ciborium::Value;

const PATH: &str = "/rpc/procedure.isOrganisationMember";

async fn fake() -> Arc<FakeAccountMembers> {
    let fake = FakeAccountMembers::new();
    fake.join("person", "account").await;
    fake
}

fn adapter(base: &str) -> HttpAccountMembers {
    HttpAccountMembers::new(
        &format!("{base}{PATH}"),
        "svc:gateway",
        Duration::from_millis(500),
    )
    .unwrap()
}

/// An identity provider that answers with `reply`, and the adapter that asks it.
async fn http(reply: fn(&HeaderMap, &[u8]) -> Response) -> HttpAccountMembers {
    let app = Router::new().route(
        PATH,
        axum::routing::post(move |headers: HeaderMap, body: Bytes| async move {
            reply(&headers, &body)
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    adapter(&base)
}

fn cbor(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    ciborium::into_writer(value, &mut out).unwrap();
    out
}

fn map(entries: &[(&str, Value)]) -> Value {
    Value::Map(
        entries
            .iter()
            .map(|(key, value)| (Value::Text((*key).to_owned()), value.clone()))
            .collect(),
    )
}

/// What an identity provider that knows one membership answers, to the gateway alone.
fn provider(headers: &HeaderMap, body: &[u8]) -> Response {
    let header = |name: &str| headers.get(name).unwrap().to_str().unwrap().to_owned();
    if header("x-edge-verified") != "1"
        || header("x-edge-sub") != "svc:gateway"
        || header("x-edge-kind") != "svc"
        || header("content-type") != "application/cbor"
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let args = map(&[
        ("personId", Value::Text("person".to_owned())),
        ("accountId", Value::Text("account".to_owned())),
    ]);
    let member = body == cbor(&map(&[("args", args)]));
    cbor(&map(&[("member", Value::Bool(member))])).into_response()
}

adam_gateway::account_members_conformance!(
    the_fake_conforms,
    members = fake().await,
    person = "person",
    account = "account",
);

adam_gateway::account_members_conformance!(
    the_http_adapter_conforms,
    members = http(provider).await,
    person = "person",
    account = "account",
);

#[tokio::test]
async fn an_answer_that_is_not_one_is_neither_yes_nor_no() {
    let replies: [fn(&HeaderMap, &[u8]) -> Response; 8] = [
        |_, _| StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        |_, _| StatusCode::FORBIDDEN.into_response(),
        |_, _| StatusCode::NOT_FOUND.into_response(),
        |_, _| (StatusCode::FOUND, [("location", "/elsewhere")]).into_response(),
        |_, _| "not cbor".into_response(),
        |_, _| cbor(&map(&[])).into_response(),
        |_, _| cbor(&map(&[("member", Value::Text("true".to_owned()))])).into_response(),
        |_, _| vec![0_u8; 20_000].into_response(),
    ];
    for (index, reply) in replies.into_iter().enumerate() {
        assert_eq!(
            http(reply).await.is_member("person", "account").await,
            Err(MembersUnavailable),
            "reply {index}"
        );
    }
    assert_eq!(
        adapter("http://127.0.0.1:1")
            .is_member("person", "account")
            .await,
        Err(MembersUnavailable),
        "nobody listens"
    );
}
