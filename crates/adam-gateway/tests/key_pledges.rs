//! API keys that write to a person's chats: the person pays, only by a statement their own device signed for that key, up to its
//! limit. Whatever is wrong with the statement, nothing is served and nobody is charged.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use adam_billing::{Call, ErrorClass, FakeBilling};
use adam_gateway::budget::BudgetMode;
use adam_gateway::budget_treasury::TreasuryBudget;
use adam_gateway::debit::{DebitQueue, DebitSettings, DebitingSink};
use adam_gateway::key_pledge::gate::KeyLedger;
use adam_gateway::key_pledge::pledge::{KeyPledge, USE_KEY_PLEDGE, budget_of};
use adam_gateway::key_pledge::revocations::RedisRevocations;
use adam_gateway::redis_store::RedisStore;
use adam_gateway::signed_agents::{SignedAgents, SignedAgentsSettings};
use adam_gateway::store::MemoryResponseStore;
use adam_gateway::telemetry::Pipelines;
use adam_gateway::testkit::{MemoryRevocations, MemoryUsageSink, key_revocations_conformance};
use adam_request_verify::cbor::{bytes, encode, int, text};
use adam_request_verify::cose::{Key, USE_PROMPT, aad, sha256, to_be_signed};
use adam_request_verify::ports::Clock as _;
use adam_request_verify::sign::{Signer, prompt_binding, seal};
use adam_request_verify::testkit::{FixedClock, MemoryStore};
use adam_request_verify::verify::{Limits, Verifier};
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{
    ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, Ed25519KeyPair, KeyPair,
};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ciborium::Value as Cbor;
use common::{Harness, Options, start};
use serde_json::{Value, json};
use tower::ServiceExt as _;

const NOW: i64 = 1_900_000_000;
const AUDIENCE: &str = "gateway";
const PROMPT_AUDIENCE: &str = "https://api.example.invalid";
const PATH: &str = "/openai/v1/responses";
const THREAD: &str = "thread-0001";
const KEY: &str = "key_a1b2c3";
const PERSON: &str = "acc_person";
const STRANGER: &str = "acc_stranger";
const DEVICE: &str = "device-1";

/// A person's device: its prompt key, which also signs a key's statement.
struct Device {
    signer: Signer,
    pair: EcdsaKeyPair,
}

/// What a statement says; a test changes one thing at a time.
#[derive(Clone)]
struct Terms {
    key: &'static str,
    person: &'static str,
    device: &'static str,
    revision: i64,
    end: i64,
    monthly: i64,
    purpose: i64,
    audience: &'static str,
    signed_at: i64,
}

const TERMS: Terms = Terms {
    key: KEY,
    person: PERSON,
    device: DEVICE,
    revision: NOW,
    end: NOW + 86_400,
    monthly: 5_000_000,
    purpose: USE_KEY_PLEDGE,
    audience: PROMPT_AUDIENCE,
    signed_at: NOW,
};

fn fields(terms: &Terms) -> Vec<Cbor> {
    vec![
        text("key-pledge/v1"),
        text(terms.key),
        text(terms.person),
        text(terms.device),
        int(terms.revision),
        int(terms.end),
        int(terms.monthly),
        text("EXA"),
    ]
}

impl Device {
    fn pledge(&self, terms: &Terms) -> String {
        self.sign(terms, Cbor::Array(fields(terms)))
    }

    /// `payload` in the envelope of a statement.
    fn sign(&self, terms: &Terms, payload: Cbor) -> String {
        let payload = encode(&payload).unwrap();
        let prot = encode(&Cbor::Map(vec![
            (int(4), bytes(&self.signer.kid)),
            (
                int(15),
                Cbor::Map(vec![
                    (int(6), int(terms.signed_at)),
                    (int(7), bytes(&[7; 8])),
                ]),
            ),
        ]))
        .unwrap();
        let context = aad(terms.purpose, -9, vec![text(terms.audience)]);
        let signature = self
            .pair
            .sign(
                &SystemRandom::new(),
                &to_be_signed(&prot, &context, &payload),
            )
            .unwrap();
        let message = Cbor::Array(vec![
            bytes(&prot),
            Cbor::Map(vec![]),
            bytes(&payload),
            bytes(signature.as_ref()),
        ]);
        URL_SAFE_NO_PAD.encode(encode(&message).unwrap())
    }
}

struct World {
    harness: Harness,
    keys: Arc<MemoryStore>,
    idp: Ed25519KeyPair,
    clock: Arc<FixedClock>,
    agent: Signer,
    phone: Device,
    billing: Arc<FakeBilling>,
    denied: Arc<MemoryRevocations>,
    log: Arc<MemoryUsageSink>,
    queue: DebitQueue,
    ledger: KeyLedger,
    signed: Arc<SignedAgents>,
}

/// The identity provider's record of a device's prompt key, for the person `sub`.
async fn device(keys: &MemoryStore, idp: &Ed25519KeyPair, sub: &str, kind: &str) -> Device {
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
    let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref()).unwrap();
    let kid: [u8; 8] = sha256(pair.public_key().as_ref())[..8].try_into().unwrap();
    let signer = Signer::from_pkcs8(false, pkcs8.as_ref(), kid);
    let record = signer.prompt_record(sub, DEVICE, kind, NOW - 100, NOW + 10_000);
    keys.put(&signer.kid, &seal(idp, &signer.kid, &record))
        .await;
    Device { signer, pair }
}

async fn world() -> World {
    world_with(true).await
}

async fn world_with(keys_on: bool) -> World {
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
    let signed = SignedAgents::new(
        verifier,
        SignedAgentsSettings {
            audience: AUDIENCE.to_owned(),
            prompt_audience: PROMPT_AUDIENCE.to_owned(),
            max_age_secs: 3_600,
            max_body: 1 << 20,
            verify_timeout: Duration::from_secs(2),
            any_agent_workloads: vec![],
        },
    );
    let billing = Arc::new(FakeBilling::new());
    let denied = MemoryRevocations::new();
    let timeout = Duration::from_secs(5);
    let ledger = KeyLedger::new(
        billing.clone(),
        "svc-gateway",
        Arc::new(signed.statement_keys()),
        denied.clone(),
        timeout,
    );
    let signed = Arc::new(if keys_on {
        signed.with_keys(Arc::new(ledger.clone()))
    } else {
        signed
    });
    let queue = DebitQueue::spawn(
        billing.clone(),
        DebitSettings::default(),
        Pipelines::without_export("test").telemetry(),
    );
    let log = Arc::new(MemoryUsageSink::default());
    let agent = Signer::generate(true);
    let record = agent.record("workload", "chat", "agent", NOW - 100, NOW + 100_000);
    keys.put(&agent.kid, &seal(&idp, &agent.kid, &record)).await;
    let harness = start(Options {
        signed_agents: Some(signed.clone()),
        budget: Some((
            BudgetMode::Enforce,
            Arc::new(TreasuryBudget::new(billing.clone(), timeout)),
        )),
        usage: Some(Arc::new(DebitingSink::new(log.clone(), queue.clone()))),
        responses: Some(Arc::new(MemoryResponseStore::new(Duration::from_secs(600)))),
        ..Options::default()
    })
    .await;
    World {
        phone: device(&keys, &idp, PERSON, "phone").await,
        harness,
        keys,
        idp,
        clock,
        agent,
        billing,
        denied,
        log,
        queue,
        ledger,
        signed,
    }
}

impl World {
    /// A call of the agent whose person part is `statement`.
    fn call(
        &self,
        method: &str,
        path: &str,
        body: &[u8],
        statement: &str,
    ) -> reqwest::RequestBuilder {
        let binding = prompt_binding("chat", &sha256(b"\"hi\""), "msg-1", &sha256(b"{}"), THREAD);
        let method_ = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
        self.harness
            .client
            .request(method_, format!("{}{path}", self.harness.base))
            .header(
                "request-signature",
                self.agent
                    .request_signature(AUDIENCE, method, path, None, body, self.clock.now()),
            )
            .header("content-type", "application/json")
            .header("prompt-user-signature", statement)
            .header("prompt-binding", URL_SAFE_NO_PAD.encode(binding))
            .body(body.to_vec())
    }

    fn ask(&self, statement: &str) -> reqwest::RequestBuilder {
        let body = serde_json::to_vec(&json!({"model": "m-json", "input": "hi"})).unwrap();
        self.call("POST", PATH, &body, statement)
    }

    /// `request` is refused, the provider is not called, and nobody is charged.
    async fn assert_nobody_pays(&self, request: reqwest::RequestBuilder, status: u16, code: &str) {
        let calls = self.harness.stub.seen.lock().await.len();
        let charged = self.billing.recorded().await.len();
        assert_eq!(answer(request).await, (status, code.to_owned()));
        assert_eq!(
            self.harness.stub.seen.lock().await.len(),
            calls,
            "the provider was called"
        );
        self.queue.flush().await;
        assert_eq!(self.billing.recorded().await.len(), charged, "{code}");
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

async fn orchestrator(world: &World) -> Signer {
    let leaf = Signer::generate(true);
    let record = leaf.record("sa", "ns/sa", "orchestrator", NOW - 100, NOW + 100_000);
    world
        .keys
        .put(&leaf.kid, &seal(&world.idp, &leaf.kid, &record))
        .await;
    leaf
}

/// One call to the internal API: its status and its answer.
async fn internally(
    world: &World,
    signer: &Signer,
    method: &str,
    path: &str,
    query: Option<&str>,
    body: &Value,
) -> (u16, Value) {
    let mut data = Vec::new();
    if !body.is_null() {
        ciborium::into_writer(body, &mut data).unwrap();
    }
    let uri = query.map_or_else(|| path.to_owned(), |q| format!("{path}?{q}"));
    let mut request = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header(
            "request-signature",
            signer.request_signature(AUDIENCE, method, path, query, &data, world.clock.now()),
        );
    if !data.is_empty() {
        request = request.header("content-type", "application/cbor");
    }
    let response =
        adam_gateway::key_pledge::internal::router(world.ledger.clone(), world.signed.clone())
            .oneshot(request.body(axum::body::Body::from(data)).unwrap())
            .await
            .unwrap();
    let status = response.status().as_u16();
    let body = axum::body::to_bytes(response.into_body(), 1 << 16)
        .await
        .unwrap();
    (
        status,
        ciborium::from_reader(body.as_ref()).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn the_person_pays_within_the_keys_limit_and_the_record_names_the_key() {
    let world = world().await;
    let statement = world.phone.pledge(&TERMS);
    assert_eq!(answer(world.ask(&statement)).await.0, 200);
    assert_eq!(answer(world.ask(&statement)).await.0, 200);

    let budget = budget_of(KEY);
    for event in &world.log.wait_for(2).await {
        assert_eq!(event.account_id, PERSON);
        let used = event.project.as_ref().unwrap();
        assert_eq!(used.api_key_id.as_deref(), Some(KEY));
        assert_eq!(
            (used.project_id.as_str(), used.member_id.as_str()),
            (budget.as_str(), PERSON)
        );
        assert_eq!(event.thread_id.as_deref(), Some(THREAD));
    }
    world.queue.flush().await;
    let recorded = world.billing.recorded().await;
    assert_eq!(recorded.len(), 6);
    for event in recorded {
        assert_eq!(
            (event.owner.as_str(), event.member.as_str()),
            (PERSON, PERSON)
        );
        assert_eq!(event.budget.unwrap().budget, budget);
    }

    // The ledger learned the limit once, from the signature, under the gateway's own name.
    let terms = world.billing.budget(&budget).await.unwrap();
    assert_eq!(
        (terms.owner.as_str(), terms.revision, terms.cap_micros),
        (PERSON, NOW, 5_000_000)
    );
    assert_eq!(
        terms.reference,
        KeyPledge::parse(&statement).unwrap().reference()
    );
    let calls = world.billing.calls().await;
    let set: Vec<_> = calls
        .iter()
        .filter_map(|c| match c {
            Call::SetBudget(_, stamp) => stamp.as_ref(),
            _ => None,
        })
        .collect();
    assert_eq!(set.len(), 1);
    assert_eq!(set[0].subject, "svc-gateway");
}

#[tokio::test]
async fn the_limit_and_the_balance_are_a_402_and_a_limit_of_zero_ends_it() {
    let world = world().await;
    let statement = world.phone.pledge(&TERMS);
    assert_eq!(answer(world.ask(&statement)).await.0, 200);
    let budget = budget_of(KEY);
    for (check, code) in [
        ("budget_cap", "key_limit_reached"),
        ("balance", "budget_exhausted"),
        ("a_new_word", "budget_exhausted"),
    ] {
        world.billing.refuse_budget(&budget, Some(check)).await;
        world
            .assert_nobody_pays(world.ask(&statement), 402, code)
            .await;
    }
    world.billing.refuse_budget(&budget, None).await;
    assert_eq!(answer(world.ask(&statement)).await.0, 200);
    let none = world.phone.pledge(&Terms {
        revision: NOW + 1,
        monthly: 0,
        ..TERMS
    });
    world
        .assert_nobody_pays(world.ask(&none), 402, "key_limit_reached")
        .await;
    world
        .assert_nobody_pays(world.ask(&statement), 403, "key_refused")
        .await;
}

#[tokio::test]
async fn a_statement_nobody_signed_opens_nothing_not_even_a_free_call() {
    let world = world().await;
    let stranger = device(&world.keys, &world.idp, STRANGER, "phone").await;
    let hook = device(&world.keys, &world.idp, PERSON, "webhook").await;
    let terms = |change: fn(&mut Terms)| {
        let mut terms = TERMS;
        change(&mut terms);
        terms
    };
    let forged = [
        ("another person's device", stranger.pledge(&TERMS)),
        ("a webhook key", hook.pledge(&TERMS)),
        (
            "another device's name",
            world.phone.pledge(&terms(|t| t.device = "device-2")),
        ),
        (
            "another purpose",
            world.phone.pledge(&terms(|t| t.purpose = USE_PROMPT)),
        ),
        (
            "another audience",
            world
                .phone
                .pledge(&terms(|t| t.audience = "https://other.example.invalid")),
        ),
        (
            "it ended",
            world.phone.pledge(&terms(|t| {
                t.signed_at = NOW - 100;
                t.revision = NOW - 100;
                t.end = NOW;
            })),
        ),
        (
            "it is from tomorrow",
            world.phone.pledge(&terms(|t| t.signed_at = NOW + 61)),
        ),
    ];
    for real_one_first in [false, true] {
        if real_one_first {
            assert_eq!(answer(world.ask(&world.phone.pledge(&TERMS))).await.0, 200);
        }
        for (why, statement) in &forged {
            assert!(KeyPledge::parse(statement).is_some(), "{why}");
            world
                .assert_nobody_pays(world.ask(statement), 403, "key_refused")
                .await;
            // Reading what the person's account keeps costs nothing, and names the person all the same.
            let read = world.call("GET", "/openai/v1/responses/resp_1", b"", statement);
            assert_eq!(answer(read).await, (403, "key_refused".to_owned()), "{why}");
        }
        assert_eq!(
            world.billing.budget(&budget_of(KEY)).await.is_some(),
            real_one_first
        );
    }
    // The ledger's digest is of the bytes: another signature over the same terms, once the real one is known, is not it.
    world
        .assert_nobody_pays(world.ask(&world.phone.pledge(&TERMS)), 403, "key_refused")
        .await;
}

#[tokio::test]
async fn a_denial_ends_the_statement_at_the_next_call() {
    for (name, value, ended) in [
        (format!("deny:sub:{{{PERSON}}}"), "1".to_owned(), true),
        (format!("deny:{{{PERSON}}}:key:{KEY}"), "1".to_owned(), true),
        (
            format!("deny:{{{PERSON}}}:device:{DEVICE}"),
            NOW.to_string(),
            true,
        ),
        (
            format!("deny:{{{PERSON}}}:device:{DEVICE}"),
            (NOW - 1).to_string(),
            false,
        ),
        (
            format!("deny:{{{PERSON}}}:device:{DEVICE}"),
            "soon".to_owned(),
            true,
        ),
        (
            format!("deny:{{{PERSON}}}:key:key_other"),
            "1".to_owned(),
            false,
        ),
    ] {
        let world = world().await;
        let statement = world.phone.pledge(&TERMS);
        assert_eq!(answer(world.ask(&statement)).await.0, 200);
        world.denied.deny(&name, &value).await;
        if ended {
            world
                .assert_nobody_pays(world.ask(&statement), 403, "key_refused")
                .await;
        } else {
            assert_eq!(answer(world.ask(&statement)).await.0, 200, "{name} {value}");
        }
    }
}

#[tokio::test]
async fn what_cannot_be_read_is_a_503() {
    let world = world().await;
    let statement = world.phone.pledge(&TERMS);
    world.denied.set_down(true);
    world
        .assert_nobody_pays(world.ask(&statement), 503, "key_unavailable")
        .await;
    world.denied.set_down(false);
    *world.billing.failure.lock().await = Some(ErrorClass::Unavailable);
    world
        .assert_nobody_pays(world.ask(&statement), 503, "key_unavailable")
        .await;
}

#[tokio::test]
async fn a_key_reaches_no_project_and_opens_no_socket() {
    let world = world().await;
    let statement = world.phone.pledge(&TERMS);
    let project = world.ask(&statement).header("project-pledge", "x");
    world.assert_nobody_pays(project, 403, "key_refused").await;
    for path in ["/openai/v1/responses", "/speech/v1/stream"] {
        let request = world
            .call("GET", path, b"", &statement)
            .header("connection", "upgrade")
            .header("upgrade", "websocket")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==");
        world.assert_nobody_pays(request, 403, "key_refused").await;
    }
}

#[tokio::test]
async fn it_is_off_without_the_section() {
    let world = world_with(false).await;
    world
        .assert_nobody_pays(world.ask(&world.phone.pledge(&TERMS)), 403, "key_refused")
        .await;
}

#[tokio::test]
async fn a_statement_sent_ahead_is_checked_and_holds_after_the_certificate_ended() {
    let world = world().await;
    let leaf = orchestrator(&world).await;
    let path = format!("/internal/keys/{KEY}/pledge");
    let put = async |path: &str, signer: &Signer, statement: &str, owner: &str| {
        let body = json!({"statement": statement, "ownerSubject": owner});
        let (status, answer) = internally(&world, signer, "PUT", path, None, &body).await;
        (status, answer["class"].as_str().unwrap_or("").to_owned())
    };
    let class = |status: u16, class: &str| (status, class.to_owned());
    let good = world.phone.pledge(&TERMS);
    assert_eq!(put(&path, &world.agent, &good, PERSON).await.0, 403);
    assert_eq!(
        put(&path, &leaf, &good, STRANGER).await,
        class(422, "pledge_refused")
    );
    assert_eq!(
        put("/internal/keys/key_other/pledge", &leaf, &good, PERSON).await,
        class(400, "bad_request")
    );
    assert_eq!(
        put(&path, &leaf, "nothing", PERSON).await,
        class(400, "bad_request")
    );
    assert!(world.billing.budget(&budget_of(KEY)).await.is_none());
    assert_eq!(put(&path, &leaf, &good, PERSON).await, class(204, ""));
    assert_eq!(
        put(&path, &leaf, &good, PERSON).await,
        class(204, ""),
        "a repeat"
    );

    // The device's certificate runs out within days, and its record with it: the ledger's digest stands for the signature.
    world.clock.set(NOW + 20_000);
    assert_eq!(answer(world.ask(&good)).await.0, 200);
    let newer = world.phone.pledge(&Terms {
        revision: NOW + 20_000,
        signed_at: NOW + 20_000,
        ..TERMS
    });
    assert_eq!(
        put(&path, &leaf, &newer, PERSON).await,
        class(422, "pledge_refused"),
        "a new one needs a certificate that runs"
    );
}

#[tokio::test]
async fn the_orchestrator_learns_whether_a_statement_still_holds() {
    let device = format!("deny:{{{PERSON}}}:device:{DEVICE}");
    let world = world().await;
    let leaf = orchestrator(&world).await;
    let check = async |signer: &Signer, key: &str, statement: &str| {
        let body = json!({"statement": statement});
        let path = format!("/internal/keys/{key}/pledge/check");
        let (status, answer) = internally(&world, signer, "POST", &path, None, &body).await;
        (status, answer["class"].as_str().unwrap_or("").to_owned())
    };
    let class = |status: u16, class: &str| (status, class.to_owned());
    let good = world.phone.pledge(&TERMS);
    assert_eq!(answer(world.ask(&good)).await.0, 200);

    assert_eq!(check(&world.agent, KEY, &good).await.0, 403);
    assert_eq!(
        check(&leaf, "key_other", &good).await,
        class(400, "bad_request")
    );
    assert_eq!(
        check(&leaf, KEY, "nothing").await,
        class(400, "bad_request")
    );
    assert_eq!(check(&leaf, KEY, &good).await, class(204, ""));
    // The certificate of the device runs out within days, which ends nothing it signed.
    world.clock.set(NOW + 20_000);
    assert_eq!(check(&leaf, KEY, &good).await, class(204, ""));

    world.denied.set_down(true);
    assert_eq!(
        check(&leaf, KEY, &good).await,
        class(503, "ledger_unavailable")
    );
    world.denied.set_down(false);
    world.denied.deny(&device, &NOW.to_string()).await;
    assert_eq!(check(&leaf, KEY, &good).await, class(422, "pledge_refused"));
}

#[tokio::test]
async fn an_older_statement_is_refused_once_a_newer_one_is_kept() {
    let world = world().await;
    let leaf = orchestrator(&world).await;
    let path = format!("/internal/keys/{KEY}/pledge");
    let old = world.phone.pledge(&TERMS);
    let new = world.phone.pledge(&Terms {
        revision: NOW + 5,
        monthly: 1,
        ..TERMS
    });
    for (statement, status) in [(&old, 204), (&new, 204), (&old, 409)] {
        let body = json!({"statement": statement, "ownerSubject": PERSON});
        assert_eq!(
            internally(&world, &leaf, "PUT", &path, None, &body).await.0,
            status
        );
    }
    world
        .assert_nobody_pays(world.ask(&old), 403, "key_refused")
        .await;
    assert_eq!(answer(world.ask(&new)).await.0, 200);
}

#[tokio::test]
async fn a_statement_reads_only_in_its_one_form() {
    let world = world().await;
    let read = |change: Option<(usize, Cbor)>| {
        let mut fields = fields(&TERMS);
        if let Some((at, value)) = change {
            fields[at] = value;
        }
        KeyPledge::parse(&world.phone.sign(&TERMS, Cbor::Array(fields)))
    };
    let good = read(None).unwrap();
    assert_eq!(
        (
            good.key.as_str(),
            good.person.as_str(),
            good.device.as_str()
        ),
        (KEY, PERSON, DEVICE)
    );
    assert!(read(Some((4, int(NOW + 60)))).is_some());
    for (at, value) in [
        (0, text("key-pledge/v2")),
        (1, text("a1b2c3")),
        (1, text("key_a:b")),
        (2, text("a}b")),
        (2, text("")),
        (3, text("a:b")),
        (4, int(0)),
        (4, int(NOW + 61)),
        (5, int(NOW)),
        (5, int(NOW + 367 * 86_400)),
        (6, int(-1)),
        (7, text("exa")),
    ] {
        assert!(read(Some((at, value.clone()))).is_none(), "{at} {value:?}");
    }
    let mut long = fields(&TERMS);
    long.push(int(1));
    let long = world.phone.sign(&TERMS, Cbor::Array(long));
    assert!(KeyPledge::parse(&long).is_none(), "one more field");
}

#[tokio::test]
async fn the_memory_revocations_conform() {
    let world = world().await;
    let pledge = KeyPledge::parse(&world.phone.pledge(&TERMS)).unwrap();
    let denied = MemoryRevocations::new();
    key_revocations_conformance(denied.as_ref(), &pledge, async |name, value| {
        denied.deny(&name, &value).await;
    })
    .await;
}

/// As the other Redis tests of the repository: skipped without a server, unless `ANOTHER_TEST_REQUIRE_REDIS` is set.
async fn redis_conforms(url: String, cluster: bool) {
    let prefix = format!("gwtest-keys-{}-{cluster}:", std::process::id());
    let timeout = Duration::from_millis(500);
    let Ok(store) = RedisStore::connect(&url, &prefix, timeout, None, cluster).await else {
        assert!(
            std::env::var("ANOTHER_TEST_REQUIRE_REDIS").is_err(),
            "ANOTHER_TEST_REQUIRE_REDIS is set and Redis does not answer at {url}"
        );
        eprintln!("skipped: no Redis at {url}");
        return;
    };
    let world = world().await;
    let pledge = KeyPledge::parse(&world.phone.pledge(&TERMS)).unwrap();
    let adapter = RedisRevocations::new(store.clone(), prefix.clone());
    key_revocations_conformance(&adapter, &pledge, async |name, value| {
        store
            .set_ex(&format!("{prefix}{name}"), value.as_bytes(), 60)
            .await
            .unwrap();
    })
    .await;
}

#[tokio::test]
async fn the_redis_revocations_conform() {
    let url = std::env::var("ANOTHER_TEST_REDIS_URL")
        .unwrap_or_else(|_| "redis://127.0.0.1:6379/".to_owned());
    redis_conforms(url, false).await;
}

#[tokio::test]
async fn the_redis_revocations_conform_on_a_cluster() {
    if let Ok(url) = std::env::var("ANOTHER_TEST_REDIS_CLUSTER_URL") {
        redis_conforms(url, true).await;
    }
}
