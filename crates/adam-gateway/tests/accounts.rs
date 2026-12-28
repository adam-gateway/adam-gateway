//! Accounts of several members (ADR-AG-0014): the account a person's device signed the prompt for pays, only while the person
//! is a member of it. Whatever is wrong, the person is never charged instead.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use adam_billing::{Allowed, Call, FakeBilling};
use adam_gateway::budget::BudgetMode;
use adam_gateway::budget_treasury::TreasuryBudget;
use adam_gateway::debit::{DebitQueue, DebitSettings, DebitingSink};
use adam_gateway::in_flight::InFlight;
use adam_gateway::signed_agents::{SignedAgents, SignedAgentsSettings};
use adam_gateway::store::MemoryResponseStore;
use adam_gateway::telemetry::Pipelines;
use adam_gateway::testkit::{
    FakeAccountMembers, FakeProjectAccess, MemoryInFlight, MemoryUsageSink,
};
use adam_request_verify::cose::{Key, sha256};
use adam_request_verify::sign::{Signer, prompt_binding, prompt_binding_for, seal};
use adam_request_verify::testkit::{FixedClock, MemoryStore};
use adam_request_verify::verify::{Limits, Verifier};
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ciborium::Value as Cbor;
use common::{Harness, Options, start};
use serde_json::{Value, json};

const NOW: i64 = 1_900_000_000;
const AUDIENCE: &str = "gateway";
const PROMPT_AUDIENCE: &str = "https://api.example.invalid";
const PATH: &str = "/openai/v1/responses";
const THREAD: &str = "thread-0001";
const ALICE: &str = "acc_alice";
const BOB: &str = "acc_bob";
const TEAM: &str = "00000000-0000-4000-8000-0000000000f1";

struct World {
    harness: Harness,
    agent: Signer,
    alice: Signer,
    bob: Signer,
    members: Arc<FakeAccountMembers>,
    billing: Arc<FakeBilling>,
    log: Arc<MemoryUsageSink>,
    queue: DebitQueue,
    slots: Arc<MemoryInFlight>,
}

async fn device(keys: &MemoryStore, idp: &Ed25519KeyPair, sub: &str) -> Signer {
    let signer = Signer::generate(false);
    let record = signer.prompt_record(sub, "device-1", "desktop", NOW - 100, NOW + 10_000);
    keys.put(&signer.kid, &seal(idp, &signer.kid, &record))
        .await;
    signer
}

async fn world() -> World {
    world_with(true).await
}

async fn world_with(accounts_on: bool) -> World {
    let rng = SystemRandom::new();
    let idp =
        Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&rng).unwrap().as_ref()).unwrap();
    let keys = MemoryStore::new();
    let clock = FixedClock::at(NOW);
    let verifier = Verifier::new(
        keys.clone(),
        keys.clone(),
        keys.clone(),
        clock.clone(),
        Key {
            ed25519: true,
            public: idp.public_key().as_ref().to_vec(),
        },
        Limits::default(),
    );
    let members = FakeAccountMembers::new();
    let mut signed = SignedAgents::new(
        verifier,
        SignedAgentsSettings {
            audience: AUDIENCE.to_owned(),
            prompt_audience: PROMPT_AUDIENCE.to_owned(),
            max_age_secs: 86_400,
            max_body: 1 << 20,
            verify_timeout: Duration::from_secs(2),
            any_agent_workloads: vec![],
        },
    )
    .with_projects(FakeProjectAccess::new());
    if accounts_on {
        signed = signed.with_accounts(members.clone());
    }
    let billing = Arc::new(FakeBilling::new());
    let queue = DebitQueue::spawn(
        billing.clone(),
        DebitSettings::default(),
        Pipelines::without_export("test").telemetry(),
    );
    let log = Arc::new(MemoryUsageSink::default());
    let slots = MemoryInFlight::new();
    let agent = Signer::generate(true);
    let record = agent.record("workload", "chat", "agent", NOW - 100, NOW + 10_000);
    keys.put(&agent.kid, &seal(&idp, &agent.kid, &record)).await;
    let harness = start(Options {
        signed_agents: Some(Arc::new(signed)),
        budget: Some((
            BudgetMode::Enforce,
            Arc::new(TreasuryBudget::new(billing.clone(), Duration::from_secs(5))),
        )),
        usage: Some(Arc::new(DebitingSink::new(log.clone(), queue.clone()))),
        responses: Some(Arc::new(MemoryResponseStore::new(Duration::from_secs(600)))),
        in_flight: Some(InFlight::new(1, slots.clone(), clock)),
        ..Options::default()
    })
    .await;
    members.join(ALICE, TEAM).await;
    members.join(BOB, TEAM).await;
    billing.set_allowed(TEAM, None, Allowed::Yes).await;
    World {
        alice: device(&keys, &idp, ALICE).await,
        bob: device(&keys, &idp, BOB).await,
        harness,
        agent,
        members,
        billing,
        log,
        queue,
        slots,
    }
}

impl World {
    /// A call of the agent for a message `person` signed, for `account` when there is one.
    fn call(
        &self,
        person: &Signer,
        account: Option<&str>,
        method: &str,
        path: &str,
        body: &[u8],
    ) -> reqwest::RequestBuilder {
        let (content, props) = (sha256(b"\"hi\""), sha256(b"{}"));
        let binding = match account {
            None => prompt_binding("chat", &content, "msg-1", &props, THREAD),
            Some(account) => prompt_binding_for(account, "chat", &content, "msg-1", &props, THREAD),
        };
        let method_ = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
        self.harness
            .client
            .request(method_, format!("{}{path}", self.harness.base))
            .header(
                "request-signature",
                self.agent
                    .request_signature(AUDIENCE, method, path, None, body, NOW),
            )
            .header("content-type", "application/json")
            .header(
                "prompt-user-signature",
                person.prompt_envelope(PROMPT_AUDIENCE, &sha256(&binding), NOW),
            )
            .header("prompt-binding", URL_SAFE_NO_PAD.encode(binding))
            .body(body.to_vec())
    }

    fn ask(&self, person: &Signer, account: Option<&str>) -> reqwest::RequestBuilder {
        let body = serde_json::to_vec(&json!({"model": "m-json", "input": "hi"})).unwrap();
        self.call(person, account, "POST", PATH, &body)
    }

    /// `request` is refused, the provider is not called, and nobody is charged: above all not the person.
    async fn assert_nobody_pays(&self, request: reqwest::RequestBuilder, status: u16, code: &str) {
        assert_eq!(answer(request).await, (status, code.to_owned()));
        assert!(
            self.harness.stub.seen.lock().await.is_empty(),
            "the provider was called"
        );
        self.queue.flush().await;
        assert!(self.billing.recorded().await.is_empty(), "{code}");
        assert!(
            !self.billing.calls().await.iter().any(
                |call| matches!(call, Call::Allowed(_, _, _, Some(stamp)) if stamp.owner != TEAM)
            ),
            "the person's own account was asked"
        );
    }
}

/// The status and the gateway's own code ("" for a success).
async fn answer(request: reqwest::RequestBuilder) -> (u16, String) {
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    if status < 400 {
        return (status, String::new());
    }
    let body = response.bytes().await.unwrap();
    let mut reader = body.as_ref();
    let _head: Cbor = ciborium::from_reader(&mut reader).unwrap();
    let error: Value = ciborium::from_reader(&mut reader).unwrap();
    let code = error["details"]["error_code"].as_str().unwrap().to_owned();
    (status, code)
}

#[tokio::test]
async fn the_account_pays_and_the_ledger_knows_which_member_spent() {
    let world = world().await;
    assert_eq!(answer(world.ask(&world.alice, Some(TEAM))).await.0, 200);

    // The record is the account's, says who made the call, and does not say in which chat.
    let event = &world.log.wait_for(1).await[0];
    assert_eq!(event.account_id, TEAM);
    assert_eq!(event.member_id.as_deref(), Some(ALICE));
    assert_eq!(event.project, None);
    assert_eq!((&event.thread_id, &event.message_id), (&None, &None));

    world.queue.flush().await;
    let recorded = world.billing.recorded().await;
    assert!(!recorded.is_empty());
    for usage in recorded {
        assert_eq!((usage.owner.as_str(), usage.member.as_str()), (TEAM, ALICE));
        assert_eq!(usage.budget, None);
    }
    // The ledger is asked, and told, as the member of the account.
    let calls = world.billing.calls().await;
    assert!(calls.iter().any(|call| matches!(call,
        Call::Allowed(_, _, _, Some(stamp)) if stamp.owner == TEAM && stamp.subject == ALICE)));
    assert!(calls.iter().any(|call| matches!(call,
        Call::RecordUsage(_, Some(stamp)) if stamp.owner == TEAM && stamp.subject == ALICE)));
}

#[tokio::test]
async fn a_prompt_with_no_account_still_counts_for_its_person() {
    let world = world().await;
    world.billing.set_allowed(ALICE, None, Allowed::Yes).await;
    assert_eq!(answer(world.ask(&world.alice, None)).await.0, 200);
    let event = &world.log.wait_for(1).await[0];
    assert_eq!(event.account_id, ALICE);
    assert_eq!(event.member_id, None);
    assert_eq!(event.thread_id.as_deref(), Some(THREAD));
    assert_eq!(
        world.members.asked(),
        0,
        "nobody asks who is a member of nothing"
    );
}

#[tokio::test]
async fn a_person_who_is_not_a_member_is_refused_from_the_next_call() {
    let world = world().await;
    world.members.leave(ALICE).await;
    world
        .assert_nobody_pays(world.ask(&world.alice, Some(TEAM)), 403, "account_refused")
        .await;
    // Their own id is no account of several, and one nobody knows is none.
    for account in [ALICE, "00000000-0000-4000-8000-0000000000ff"] {
        world
            .assert_nobody_pays(
                world.ask(&world.alice, Some(account)),
                403,
                "account_refused",
            )
            .await;
    }
}

#[tokio::test]
async fn no_answer_about_the_members_is_a_503() {
    let world = world().await;
    world.members.set_down(true);
    world
        .assert_nobody_pays(
            world.ask(&world.alice, Some(TEAM)),
            503,
            "account_unavailable",
        )
        .await;
}

#[tokio::test]
async fn an_account_is_refused_when_accounts_are_off() {
    let world = world_with(false).await;
    world
        .assert_nobody_pays(world.ask(&world.alice, Some(TEAM)), 403, "account_refused")
        .await;
}

#[tokio::test]
async fn the_binding_cannot_be_changed_after_the_device_signed_it() {
    let world = world().await;
    let (content, props) = (sha256(b"\"hi\""), sha256(b"{}"));
    let signed = prompt_binding("chat", &content, "msg-1", &props, THREAD);
    let sent = prompt_binding_for(TEAM, "chat", &content, "msg-1", &props, THREAD);
    let body = serde_json::to_vec(&json!({"model": "m-json", "input": "hi"})).unwrap();
    let request = world
        .harness
        .client
        .post(format!("{}{PATH}", world.harness.base))
        .header(
            "request-signature",
            world
                .agent
                .request_signature(AUDIENCE, "POST", PATH, None, &body, NOW),
        )
        .header("content-type", "application/json")
        .header(
            "prompt-user-signature",
            world
                .alice
                .prompt_envelope(PROMPT_AUDIENCE, &sha256(&signed), NOW),
        )
        .header("prompt-binding", URL_SAFE_NO_PAD.encode(sent))
        .body(body);
    world
        .assert_nobody_pays(request, 403, "prompt_signature_invalid")
        .await;
}

#[tokio::test]
async fn a_members_cap_and_an_empty_account_say_which_of_them_it_is() {
    let world = world().await;
    for (check, code) in [
        ("member_cap", "account_member_limit_reached"),
        ("balance", "account_exhausted"),
        ("debt_limit", "account_exhausted"),
        ("unknown_account", "account_exhausted"),
        ("a_word_of_a_later_version", "account_exhausted"),
    ] {
        world
            .billing
            .set_allowed(TEAM, None, Allowed::Refused(check.to_owned()))
            .await;
        world
            .assert_nobody_pays(world.ask(&world.alice, Some(TEAM)), 402, code)
            .await;
    }
}

#[tokio::test]
async fn a_project_is_not_paid_by_an_account() {
    let world = world().await;
    let request = world
        .ask(&world.alice, Some(TEAM))
        .header("project-pledge", "c3RhdGVtZW50");
    world
        .assert_nobody_pays(request, 403, "account_refused")
        .await;
}

#[tokio::test]
async fn a_stored_answer_is_the_members_own_in_that_account() {
    let world = world().await;
    world.billing.set_allowed(ALICE, None, Allowed::Yes).await;
    let made: Value = world
        .ask(&world.alice, Some(TEAM))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let path = format!("{PATH}/{}", made["id"].as_str().unwrap());
    let read = |person, account| world.call(person, account, "GET", &path, b"");
    let missing = (404, "response_not_found".to_owned());
    assert_eq!(answer(read(&world.alice, Some(TEAM))).await.0, 200);
    assert_eq!(answer(read(&world.alice, None)).await, missing);
    assert_eq!(
        answer(read(&world.bob, Some(TEAM))).await,
        missing,
        "another member's answer"
    );
}

#[tokio::test]
async fn the_calls_at_once_are_counted_for_each_member() {
    let world = world().await;
    world.slots.plant(ALICE, "a", NOW + 60).await;
    assert_eq!(
        answer(world.ask(&world.alice, Some(TEAM))).await,
        (429, "too_many_in_flight".to_owned())
    );
    assert_eq!(answer(world.ask(&world.bob, Some(TEAM))).await.0, 200);
}

#[tokio::test]
async fn a_socket_cannot_be_opened_for_an_account() {
    let world = world().await;
    for path in ["/openai/v1/responses", "/speech/v1/stream"] {
        let request = world
            .call(&world.alice, Some(TEAM), "GET", path, b"")
            .header("connection", "upgrade")
            .header("upgrade", "websocket")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==");
        assert_eq!(
            answer(request).await,
            (403, "account_refused".to_owned()),
            "{path}"
        );
    }
}
