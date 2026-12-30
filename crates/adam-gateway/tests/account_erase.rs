//! The internal API that erases an account: who may call it, what goes, what stays, and the `accountErase` section of the file.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use adam_gateway::account_erase::{Kept, TokenDigest, router};
use adam_gateway::config::{Config, FileConfig};
use adam_gateway::debit::Batch;
use adam_gateway::debit_outbox::{Entry, MemoryOutbox, OutboxStore, Reason};
use adam_gateway::store::{MemoryResponseStore, ResponseStore, StoredResponse};
use adam_gateway::testkit::FailingResponseStore;
use adam_gateway::usage::UsageEvent;
use adam_service::config::file::{FileError, ProcessResolver, load_str};
use axum::body::Body;
use axum::http::Request;
use chrono::Utc;
use serde_json::json;
use tower::ServiceExt as _;

const TOKEN: &str = "a-made-up-token-of-this-test-only";

/// The id of an account's one debit.
fn debit_id(account: &str) -> String {
    account.replace(':', "-")
}

struct World {
    responses: Arc<MemoryResponseStore>,
    outbox: Arc<MemoryOutbox>,
}

impl World {
    /// Two made-up accounts, one id the start of the other, each with a response and a debit that waits.
    async fn new() -> Self {
        let world = Self {
            responses: Arc::new(MemoryResponseStore::new(Duration::from_secs(600))),
            outbox: Arc::new(MemoryOutbox::new()),
        };
        let record = StoredResponse {
            response: json!({"id": "resp_1", "object": "response"}),
            instructions: None,
            model: "m".to_owned(),
            provider: "p".to_owned(),
            provider_model: None,
            background: false,
            previous: None,
            tools: None,
        };
        let now = Utc::now();
        for account in ["acc_a", "acc_a:b"] {
            world
                .responses
                .put(account, "resp_1", &record, &[])
                .await
                .unwrap();
            let entry = Entry::new(
                batch(&debit_id(account), account),
                Reason::Dropped,
                None,
                now,
            );
            world
                .outbox
                .put(&entry, None, now, Duration::from_secs(600))
                .await
                .unwrap();
        }
        world
    }

    async fn delete(&self, account: &str, authorization: Option<&str>) -> u16 {
        let kept = Kept::new(self.responses.clone(), Some(self.outbox.clone()));
        let mut request = Request::delete(format!("/internal/accounts/{account}"));
        if let Some(value) = authorization {
            request = request.header("authorization", value);
        }
        router(kept, TokenDigest::of(TOKEN))
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    /// Whether the account still has its response and its debit.
    async fn holds(&self, account: &str) -> (bool, bool) {
        (
            self.responses
                .get(account, "resp_1")
                .await
                .unwrap()
                .is_some(),
            self.outbox.get(&debit_id(account)).await.unwrap().is_some(),
        )
    }
}
fn event(id: &str, account: &str) -> UsageEvent {
    UsageEvent {
        billing: adam_gateway::catalogue::Billing::Priced,
        account_id: account.into(),
        model: "m-json".into(),
        azp: None,
        app: None,
        thread_id: None,
        message_id: None,
        project: None,
        member_id: None,
        event_id: id.into(),
        occurred_at: chrono::Utc::now(),
        operation: "responses",
        provider: "p".into(),
        duration_ms: 1,
        first_token_ms: None,
        prompt_tokens: 1000,
        completion_tokens: 500,
        total_tokens: 1500,
        cached_tokens: 400,
        cache_write_tokens: 0,
        reasoning_tokens: None,
        trace: None,
        audio_ms: None,
        billed_seconds: None,
        upstream_audio_ms: None,
        segments: None,
        first_partial_ms: None,
        input_chars: None,
        audio_bytes: None,
        voice: None,
    }
}

fn batch(id: &str, account: &str) -> Batch {
    Batch::of(&event(id, account), Utc::now()).unwrap()
}

#[tokio::test]
async fn an_erased_account_leaves_nothing_and_every_other_stays() {
    let world = World::new().await;
    let bearer = format!("Bearer {TOKEN}");
    assert_eq!(world.delete("acc_a", Some(&bearer)).await, 202);
    assert_eq!(world.holds("acc_a").await, (false, false));
    assert_eq!(world.holds("acc_a:b").await, (true, true));
    assert_eq!(
        world.delete("acc_a", Some(&bearer)).await,
        202,
        "a second call finds nothing and is as good"
    );
}

#[tokio::test]
async fn nobody_erases_without_the_token() {
    let world = World::new().await;
    for sent in [
        None,
        Some(String::new()),
        Some("Bearer ".to_owned()),
        Some(TOKEN.to_owned()),
        Some(format!("Basic {TOKEN}")),
        Some(format!("Bearer {TOKEN}x")),
        Some(format!("Bearer {}", &TOKEN[2..])),
    ] {
        assert_eq!(
            world.delete("acc_a", sent.as_deref()).await,
            401,
            "{sent:?}"
        );
    }
    assert_eq!(world.holds("acc_a").await, (true, true));
}

#[tokio::test]
async fn an_id_no_account_can_have_is_refused() {
    let world = World::new().await;
    let bearer = format!("Bearer {TOKEN}");
    for id in ["-", "acc%2Fa", "acc_*", "%20"] {
        assert_eq!(world.delete(id, Some(&bearer)).await, 400, "{id}");
    }
    assert_eq!(world.holds("acc_a").await, (true, true));
}

#[tokio::test]
async fn a_store_that_does_not_answer_is_never_an_erased_account() {
    let world = World::new().await;
    let bearer = format!("Bearer {TOKEN}");
    world.outbox.down.store(true, Ordering::SeqCst);
    assert_eq!(world.delete("acc_a", Some(&bearer)).await, 503);
    world.outbox.down.store(false, Ordering::SeqCst);
    assert_eq!(world.delete("acc_a", Some(&bearer)).await, 202);
    assert_eq!(world.holds("acc_a").await, (false, false));

    let kept = Kept::new(Arc::new(FailingResponseStore), None);
    let status = router(kept, TokenDigest::of(TOKEN))
        .oneshot(
            Request::delete("/internal/accounts/acc_a")
                .header("authorization", bearer)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
        .status();
    assert_eq!(status.as_u16(), 503);
}

/// The example with `section` at the top level, its secrets in `dir`, and `token` as the caller's.
fn load(dir: &std::path::Path, section: &str, token: &str) -> Result<Config, Vec<FileError>> {
    let at = dir.display().to_string();
    let text = format!("{}\n{section}", include_str!("../config.example.yaml"))
        .replace("/secrets/", &format!("{at}/"));
    for path in text.split(|c: char| c.is_whitespace() || "{},\"".contains(c)) {
        if path.starts_with(&at) {
            std::fs::create_dir_all(std::path::Path::new(path).parent().unwrap()).unwrap();
            std::fs::write(path, "redis://127.0.0.1:6379/\n").unwrap();
        }
    }
    std::fs::create_dir_all(dir.join("account-erase")).unwrap();
    std::fs::write(dir.join("account-erase/token"), token).unwrap();
    load_str::<FileConfig>("test.yaml", &text, &ProcessResolver)
        .and_then(|loaded| Config::from_file(&loaded))
}

const STORE: &str = "responses: { store: { memory: {} } }\n";

fn section(internal: &str) -> String {
    format!(
        "{STORE}accountErase:\n  token: {{ file: /secrets/account-erase/token }}\n  {internal}\n"
    )
}

#[test]
fn it_is_off_when_absent_and_has_a_port_of_its_own() {
    let dir = tempfile::tempdir().unwrap();
    assert!(
        load(dir.path(), STORE, TOKEN)
            .unwrap()
            .account_erase
            .is_none()
    );
    let on = load(dir.path(), &section(""), TOKEN).unwrap();
    let on = on.account_erase.unwrap();
    assert_eq!(on.internal.port(), 3014);
    assert_eq!(on.token, TokenDigest::of(TOKEN));
}

#[test]
fn a_section_that_could_not_erase_or_would_let_others_in_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let refused = |section: &str, token: &str| {
        load(dir.path(), section, token)
            .expect_err("refused")
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    };
    let words = refused(&section("").replace(STORE, ""), TOKEN);
    assert!(words.contains("responses.store"), "{words}");
    let words = refused(&section(""), &TOKEN[2..]);
    assert!(words.contains("at least 32 characters"), "{words}");
    assert!(!words.contains(&TOKEN[2..]), "{words}");
    let words = refused(&section("internal: { host: nowhere }"), TOKEN);
    assert!(words.contains("accountErase.internal.host"), "{words}");
    for port in [0, 3010] {
        let words = refused(&section(&format!("internal: {{ port: {port} }}")), TOKEN);
        assert!(
            words.contains("accountErase.internal.port"),
            "{port}: {words}"
        );
    }
}
