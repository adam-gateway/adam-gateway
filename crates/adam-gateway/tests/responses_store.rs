//! The response store (ADR-AG-0001): a create writes the answer under the caller's account, and
//! retrieve, delete, input items and `previous_response_id` read it back. Two accounts never see each other's responses.
//! The memory adapter and the stub providers stand in for Redis and the models; `responses_redis.rs` runs the Redis one.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use adam_gateway::catalogue::ModelEntry;
use adam_gateway::chat::ChatFlavour;
use adam_gateway::store::{DEFAULT_RETENTION, MemoryResponseStore, ResponseStore, StoredResponse};
use common::{Harness, Options, PROVIDER_KEY, entry, start};
use serde_json::{Value, json};

const RESPONSES: &str = "/openai/v1/responses";

fn models() -> Vec<ModelEntry> {
    vec![
        entry("m-json", "json-model", &["text"]),
        entry("m-stream", "stream-model", &["text"]),
    ]
}

async fn gateway(options: Options) -> (Harness, Arc<MemoryResponseStore>) {
    let store = Arc::new(MemoryResponseStore::new(DEFAULT_RETENTION));
    let harness = start(Options {
        responses: Some(store.clone()),
        models: Some(models()),
        ..options
    })
    .await;
    (harness, store)
}

async fn responses_upstream() -> (Harness, Arc<MemoryResponseStore>) {
    gateway(Options::default()).await
}

async fn chat_upstream() -> (Harness, Arc<MemoryResponseStore>) {
    gateway(Options {
        chat: Some(ChatFlavour::default()),
        ..Options::default()
    })
    .await
}

/// A request as `account`, whatever its method.
fn call(
    harness: &Harness,
    method: reqwest::Method,
    path: &str,
    account: &str,
) -> reqwest::RequestBuilder {
    harness
        .client
        .request(method, format!("{}{path}", harness.base))
        .header("x-edge-verified", "1")
        .header("x-account-id", account)
        .header("x-edge-kind", "phone")
}

async fn create(harness: &Harness, account: &str, body: &Value) -> reqwest::Response {
    call(harness, reqwest::Method::POST, RESPONSES, account)
        .json(body)
        .send()
        .await
        .unwrap()
}

async fn get(harness: &Harness, account: &str, path: &str) -> reqwest::Response {
    call(harness, reqwest::Method::GET, path, account)
        .send()
        .await
        .unwrap()
}

/// The store is written from a task after the answer ends: wait (up to two seconds) until `id` can be retrieved.
async fn stored(harness: &Harness, account: &str, id: &str) -> Value {
    for _ in 0..200 {
        let response = get(harness, account, &format!("{RESPONSES}/{id}")).await;
        if response.status() == 200 {
            return response.json().await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the response {id} was never stored");
}

/// Wait until the usage event of a call is in, then give a store write that would be wrongly made time to land.
async fn settle(harness: &Harness, events: usize) {
    harness.usage.wait_for(events).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
}

fn error_of(body: &Value) -> (&str, &str) {
    (
        body["error"]["code"].as_str().unwrap_or(""),
        body["error"]["type"].as_str().unwrap_or(""),
    )
}

#[tokio::test]
async fn a_json_answer_of_a_responses_upstream_is_stored_and_retrieved() {
    let (harness, store) = responses_upstream().await;
    let answer: Value = create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "hi", "metadata": {"stub_id": "resp_one"}}),
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(answer["id"], "resp_one");
    // The object is the one the caller got, unchanged.
    let got = stored(&harness, "acc_a", "resp_one").await;
    assert_eq!(got, answer);
    // `include[]` is accepted whatever it says.
    let with_include = get(
        &harness,
        "acc_a",
        &format!("{RESPONSES}/resp_one?include[]=message.output_text.logprobs&include[]=nothing.known&include_obfuscation=false"),
    )
    .await;
    assert_eq!(with_include.status(), 200);
    assert_eq!(with_include.json::<Value>().await.unwrap(), answer);
    // The key carries the account, and the items have their own key with it.
    assert_eq!(
        store.keys().await,
        [
            "gw:responses:acc_a:resp_one",
            "gw:responses:acc_a:resp_one#input"
        ]
    );
    // What is kept holds neither a provider key nor a request header.
    let record = store.get("acc_a", "resp_one").await.unwrap().unwrap();
    assert_eq!(
        (record.model.as_str(), record.provider.as_str()),
        ("m-json", "stub")
    );
    let all = serde_json::to_string(&record).unwrap();
    for secret in [PROVIDER_KEY, "x-edge-verified", "phone", "acc_a"] {
        assert!(!all.contains(secret), "{secret} is in the stored record");
    }
}

#[tokio::test]
async fn a_streamed_answer_is_stored_for_the_sse_and_the_compact_answer() {
    let (harness, _) = responses_upstream().await;
    // The SSE answer.
    harness.stub.gate.notify_one();
    let sse = create(
        &harness,
        "acc_a",
        &json!({"model": "m-stream", "input": "hi", "stream": true, "metadata": {"stub_id": "resp_sse"}}),
    )
    .await;
    assert_eq!(sse.status(), 200);
    let text = sse.text().await.unwrap();
    assert!(text.contains("response.completed"));
    let got = stored(&harness, "acc_a", "resp_sse").await;
    assert_eq!(got["id"], "resp_sse");
    assert_eq!(got["output"][0]["content"][0]["text"], "the answer");
    assert_eq!(got["usage"]["input_tokens"], 1000);
    // The compact answer.
    harness.stub.gate.notify_one();
    let compact = call(&harness, reqwest::Method::POST, RESPONSES, "acc_a")
        .header("accept", "application/cbor-seq")
        .json(&json!({"model": "m-stream", "input": "hi", "metadata": {"stub_id": "resp_compact"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(compact.status(), 200);
    compact.bytes().await.unwrap();
    assert_eq!(
        stored(&harness, "acc_a", "resp_compact").await["status"],
        "completed"
    );
}

#[tokio::test]
async fn a_chat_completions_upstream_is_stored_for_a_json_and_a_streamed_answer() {
    let (harness, _) = chat_upstream().await;
    let answer: Value = create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "hi", "instructions": "be brief", "temperature": 0.2,
            "metadata": {"k": "v"}}),
    )
    .await
    .json()
    .await
    .unwrap();
    let id = answer["id"].as_str().unwrap().to_owned();
    // The adapter gives the answer an id of its own (ADR-AG-0001, decision 5), never the provider's `chatcmpl-…`.
    assert_gateway_id(&id);
    // The answer repeats the create's settings, and OpenAI's defaults for the rest, as a Responses upstream does.
    assert_eq!(answer["instructions"], "be brief");
    assert_eq!(answer["temperature"], 0.2);
    assert_eq!(answer["metadata"], json!({"k": "v"}));
    assert_eq!(answer["tools"], json!([]));
    assert_eq!(answer["tool_choice"], "auto");
    assert_eq!(answer["parallel_tool_calls"], true);
    assert_eq!(answer["error"], Value::Null);
    assert!(answer["created_at"].as_u64().unwrap() > 1_700_000_000);
    assert_eq!(stored(&harness, "acc_a", &id).await, answer);

    harness.stub.gate.notify_one();
    let streamed = create(
        &harness,
        "acc_a",
        &json!({"model": "m-stream", "input": "hi", "stream": true}),
    )
    .await
    .text()
    .await
    .unwrap();
    let completed = streamed
        .split("\n\n")
        .find(|event| event.contains("event: response.completed"))
        .expect("a terminal event");
    let data = completed
        .lines()
        .find_map(|l| l.strip_prefix("data: "))
        .unwrap();
    let event: Value = serde_json::from_str(data).unwrap();
    let second = event["response"]["id"].as_str().unwrap();
    assert_gateway_id(second);
    // Two answers are two responses: neither overwrites the other in the store.
    assert_ne!(second, id);
    assert_eq!(stored(&harness, "acc_a", second).await, event["response"]);
    assert_eq!(stored(&harness, "acc_a", &id).await, answer);
}

#[tokio::test]
async fn a_compact_answer_names_the_id_it_is_stored_under() {
    let (harness, _) = chat_upstream().await;
    harness.stub.gate.notify_one();
    let compact = call(&harness, reqwest::Method::POST, RESPONSES, "acc_a")
        .header("accept", "application/cbor-seq")
        .json(&json!({"model": "m-stream", "input": "hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(compact.status(), 200);
    let items = adam_llm_stream::Decoder::new()
        .push(&compact.bytes().await.unwrap())
        .unwrap();
    let adam_llm_stream::Item::Header { id, .. } = &items[0] else {
        panic!("the first item is not the header");
    };
    // A caller of the compact stream sees no other id, so this is the one it continues from.
    assert_gateway_id(id);
    assert_eq!(stored(&harness, "acc_a", id).await["id"], id.as_str());
}

/// `resp_` and a simple UUID: the gateway's own id.
fn assert_gateway_id(id: &str) {
    let hex = id
        .strip_prefix("resp_")
        .unwrap_or_else(|| panic!("{id} is not a resp_ id"));
    assert!(
        hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
        "{id} is not resp_ and a simple UUID"
    );
}

#[tokio::test]
async fn another_account_cannot_read_delete_or_list_a_response() {
    let (harness, _) = responses_upstream().await;
    create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "hi", "metadata": {"stub_id": "resp_mine"}}),
    )
    .await;
    stored(&harness, "acc_a", "resp_mine").await;
    for (method, path) in [
        (reqwest::Method::GET, format!("{RESPONSES}/resp_mine")),
        (reqwest::Method::DELETE, format!("{RESPONSES}/resp_mine")),
        (
            reqwest::Method::GET,
            format!("{RESPONSES}/resp_mine/input_items"),
        ),
    ] {
        let response = call(&harness, method.clone(), &path, "acc_b")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 404, "{method} {path}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(
            error_of(&body),
            ("response_not_found", "invalid_request_error")
        );
        assert_eq!(
            body["error"]["message"],
            "No response found with id 'resp_mine'."
        );
    }
    // The owner still has it: the other account's delete did nothing.
    assert_eq!(
        stored(&harness, "acc_a", "resp_mine").await["id"],
        "resp_mine"
    );
    // An id that was never stored, and one a key could misread, are the same 404.
    for id in ["resp_nothing", "a:b", "x%23input"] {
        assert_eq!(
            get(&harness, "acc_a", &format!("{RESPONSES}/{id}"))
                .await
                .status(),
            404,
            "{id}"
        );
    }
}

#[tokio::test]
async fn store_false_stores_nothing() {
    let (harness, store) = responses_upstream().await;
    let answer = create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "hi", "store": false, "metadata": {"stub_id": "resp_no"}}),
    )
    .await;
    assert_eq!(answer.status(), 200);
    settle(&harness, 1).await;
    assert!(store.keys().await.is_empty());
    assert_eq!(
        get(&harness, "acc_a", &format!("{RESPONSES}/resp_no"))
            .await
            .status(),
        404
    );
}

#[tokio::test]
async fn delete_answers_as_openai_does_and_a_later_retrieve_is_404() {
    let (harness, _) = responses_upstream().await;
    create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "hi", "metadata": {"stub_id": "resp_del"}}),
    )
    .await;
    stored(&harness, "acc_a", "resp_del").await;
    let deleted = call(
        &harness,
        reqwest::Method::DELETE,
        &format!("{RESPONSES}/resp_del"),
        "acc_a",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(deleted.status(), 200);
    assert_eq!(
        deleted.json::<Value>().await.unwrap(),
        json!({"id": "resp_del", "object": "response", "deleted": true})
    );
    assert_eq!(
        get(&harness, "acc_a", &format!("{RESPONSES}/resp_del"))
            .await
            .status(),
        404
    );
    assert_eq!(
        get(
            &harness,
            "acc_a",
            &format!("{RESPONSES}/resp_del/input_items")
        )
        .await
        .status(),
        404
    );
    // Deleting it again is a 404.
    let again = call(
        &harness,
        reqwest::Method::DELETE,
        &format!("{RESPONSES}/resp_del"),
        "acc_a",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(again.status(), 404);
    // The provider that keeps Responses state is asked to delete it too, from a task of its own.
    let mut asked = false;
    for _ in 0..200 {
        asked = harness
            .stub
            .seen
            .lock()
            .await
            .iter()
            .any(|seen| seen.path == "DELETE /responses/resp_del");
        if asked {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(asked, "the upstream was not asked to delete the response");
    // The upstream's own key is the provider's, and the caller's headers do not go with it.
    let seen = harness.stub.seen.lock().await;
    let delete = seen
        .iter()
        .find(|s| s.path == "DELETE /responses/resp_del")
        .unwrap();
    assert_eq!(
        delete.headers.get("authorization").map(String::as_str),
        Some(format!("Bearer {PROVIDER_KEY}").as_str())
    );
    assert!(!delete.headers.contains_key("x-account-id"));
}

#[tokio::test]
async fn a_failed_upstream_delete_never_fails_the_caller() {
    let (harness, _) = responses_upstream().await;
    create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "hi", "metadata": {"stub_id": "resp_upfail"}}),
    )
    .await;
    stored(&harness, "acc_a", "resp_upfail").await;
    let deleted = call(
        &harness,
        reqwest::Method::DELETE,
        &format!("{RESPONSES}/resp_upfail"),
        "acc_a",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(deleted.status(), 200);
    assert_eq!(
        get(&harness, "acc_a", &format!("{RESPONSES}/resp_upfail"))
            .await
            .status(),
        404
    );
}

#[tokio::test]
async fn a_translated_upstream_is_not_asked_to_delete() {
    let (harness, _) = chat_upstream().await;
    let answer: Value = create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "hi"}),
    )
    .await
    .json()
    .await
    .unwrap();
    let id = answer["id"].as_str().unwrap().to_owned();
    stored(&harness, "acc_a", &id).await;
    let deleted = call(
        &harness,
        reqwest::Method::DELETE,
        &format!("{RESPONSES}/{id}"),
        "acc_a",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(deleted.status(), 200);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        harness
            .stub
            .seen
            .lock()
            .await
            .iter()
            .all(|seen| !seen.path.starts_with("DELETE")),
        "a Chat Completions provider holds no response"
    );
}

fn ids(page: &Value) -> Vec<String> {
    page["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn input_items_page_in_both_orders_and_every_item_has_an_id() {
    let (harness, _) = responses_upstream().await;
    create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "metadata": {"stub_id": "resp_items"}, "input": [
            {"id": "msg_1", "role": "user", "content": "one"},
            {"role": "user", "content": "two"},
            {"id": "msg_3", "type": "message", "role": "user", "content": [{"type": "input_text", "text": "three"}]},
        ]}),
    )
    .await;
    stored(&harness, "acc_a", "resp_items").await;
    let path = format!("{RESPONSES}/resp_items/input_items");

    // The default is newest first, 20 to a page, and nothing more.
    let page: Value = get(&harness, "acc_a", &path).await.json().await.unwrap();
    assert_eq!(page["object"], "list");
    assert_eq!(page["has_more"], false);
    let desc = ids(&page);
    assert_eq!(desc.len(), 3);
    assert_eq!(desc[0], "msg_3");
    assert_eq!(desc[2], "msg_1");
    assert!(
        desc[1].starts_with("msg_"),
        "the item with no id was given one"
    );
    assert_eq!(page["first_id"], desc[0].as_str());
    assert_eq!(page["last_id"], desc[2].as_str());
    assert_eq!(page["data"][2]["content"], "one");

    // Oldest first.
    let asc: Value = get(&harness, "acc_a", &format!("{path}?order=asc"))
        .await
        .json()
        .await
        .unwrap();
    let mut reversed = desc.clone();
    reversed.reverse();
    assert_eq!(ids(&asc), reversed);

    // Paging: two at a time, then `after` the last of a page.
    let first: Value = get(
        &harness,
        "acc_a",
        &format!("{path}?order=asc&limit=2&include[]=x"),
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(ids(&first), reversed[..2]);
    assert_eq!(first["has_more"], true);
    let next: Value = get(
        &harness,
        "acc_a",
        &format!(
            "{path}?order=asc&limit=2&after={}",
            first["last_id"].as_str().unwrap()
        ),
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(ids(&next), reversed[2..]);
    assert_eq!(next["has_more"], false);
    // After the last item: an empty page, with no ids.
    let end: Value = get(&harness, "acc_a", &format!("{path}?after={}", desc[2]))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(end["data"], json!([]));
    assert_eq!(end["first_id"], Value::Null);
    assert_eq!(end["has_more"], false);

    for bad in [
        "limit=0",
        "limit=101",
        "limit=x",
        "order=sideways",
        "after=msg_nope",
    ] {
        let response = get(&harness, "acc_a", &format!("{path}?{bad}")).await;
        assert_eq!(response.status(), 400, "{bad}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"]["type"], "invalid_request_error", "{bad}");
    }
    let hundred = get(&harness, "acc_a", &format!("{path}?limit=100")).await;
    assert_eq!(hundred.status(), 200);
}

#[tokio::test]
async fn a_string_input_is_one_user_message_item() {
    let (harness, _) = responses_upstream().await;
    create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "hello", "metadata": {"stub_id": "resp_str"}}),
    )
    .await;
    stored(&harness, "acc_a", "resp_str").await;
    let page: Value = get(
        &harness,
        "acc_a",
        &format!("{RESPONSES}/resp_str/input_items"),
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(page["data"].as_array().unwrap().len(), 1);
    assert_eq!(page["data"][0]["role"], "user");
    assert_eq!(page["data"][0]["content"][0]["text"], "hello");
    assert!(page["data"][0]["id"].as_str().unwrap().starts_with("msg_"));
}

#[tokio::test]
async fn previous_response_id_is_emulated_on_a_chat_completions_upstream() {
    let (harness, _) = chat_upstream().await;
    let first: Value = create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "hi", "instructions": "be brief"}),
    )
    .await
    .json()
    .await
    .unwrap();
    let id = first["id"].as_str().unwrap().to_owned();
    stored(&harness, "acc_a", &id).await;

    let second = create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "and then?", "previous_response_id": id}),
    )
    .await;
    assert_eq!(second.status(), 200);
    let seen = harness.stub.seen.lock().await;
    let body = &seen.last().unwrap().body;
    // The previous `instructions` are not carried, and the id never goes upstream.
    assert_eq!(
        body["messages"],
        json!([
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": "the answer"},
            {"role": "user", "content": "and then?"},
        ])
    );
    assert!(body.get("previous_response_id").is_none());
    drop(seen);
    // The new response keeps its own input only, not the chain. (The stub's Chat Completions id is always the same, so the
    // second write replaces the first: wait for it.)
    let chained: Value = second.json().await.unwrap();
    let chained_id = chained["id"].as_str().unwrap();
    let mut page = Value::Null;
    for _ in 0..200 {
        page = get(
            &harness,
            "acc_a",
            &format!("{RESPONSES}/{chained_id}/input_items"),
        )
        .await
        .json()
        .await
        .unwrap();
        if page["data"][0]["content"][0]["text"] == "and then?" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(page["data"].as_array().unwrap().len(), 1);
    assert_eq!(page["data"][0]["content"][0]["text"], "and then?");
}

#[tokio::test]
async fn an_unknown_or_foreign_previous_response_id_is_404_and_reaches_no_provider() {
    let (harness, _) = chat_upstream().await;
    let first: Value = create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "hi"}),
    )
    .await
    .json()
    .await
    .unwrap();
    let id = first["id"].as_str().unwrap().to_owned();
    stored(&harness, "acc_a", &id).await;
    let calls = harness.stub.seen.lock().await.len();
    for (account, previous) in [
        ("acc_b", id.as_str()),
        ("acc_a", "resp_unknown"),
        ("acc_a", "a:b"),
    ] {
        let response = create(
            &harness,
            account,
            &json!({"model": "m-json", "input": "x", "previous_response_id": previous}),
        )
        .await;
        assert_eq!(response.status(), 404, "{account} {previous}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(
            error_of(&body),
            ("response_not_found", "invalid_request_error")
        );
    }
    assert_eq!(harness.stub.seen.lock().await.len(), calls);
    assert_eq!(
        harness.usage.events().await.len(),
        1,
        "a refused call is not metered"
    );
}

#[tokio::test]
async fn previous_response_id_passes_through_to_the_provider_that_holds_it_and_is_emulated_for_another()
 {
    let (harness, store) = responses_upstream().await;
    create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "hi", "metadata": {"stub_id": "resp_same"}}),
    )
    .await;
    stored(&harness, "acc_a", "resp_same").await;
    create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "next", "previous_response_id": "resp_same"}),
    )
    .await;
    {
        let seen = harness.stub.seen.lock().await;
        let body = &seen.last().unwrap().body;
        assert_eq!(body["previous_response_id"], "resp_same");
        assert_eq!(body["input"], "next");
    }
    // A response another provider answered is emulated, even on a Responses upstream.
    let record = StoredResponse {
        response: json!({"id": "resp_other", "object": "response", "status": "completed",
            "output": [{"id": "msg_out", "type": "message", "role": "assistant", "status": "completed",
                "content": [{"type": "output_text", "text": "earlier answer", "annotations": []}]},
                {"id": "rs_1", "type": "reasoning", "summary": []}]}),
        instructions: Some("old".to_owned()),
        model: "m-json".to_owned(),
        provider: "another".to_owned(),
        provider_model: None,
        background: false,
        previous: None,
        tools: None,
    };
    store
        .put(
            "acc_a",
            "resp_other",
            &record,
            &[json!({"id": "msg_in", "type": "message", "role": "user", "content": "earlier question"})],
        )
        .await
        .unwrap();
    let emulated = create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "next", "previous_response_id": "resp_other", "instructions": "new"}),
    )
    .await;
    assert_eq!(emulated.status(), 200);
    let seen = harness.stub.seen.lock().await;
    let body = &seen.last().unwrap().body;
    assert!(body.get("previous_response_id").is_none());
    assert_eq!(body["instructions"], "new");
    let input = body["input"].as_array().unwrap();
    assert_eq!(
        input.len(),
        3,
        "the reasoning item of another provider is dropped: {input:?}"
    );
    assert_eq!(input[0]["content"], "earlier question");
    assert_eq!(input[1]["content"][0]["text"], "earlier answer");
    assert_eq!(input[2]["content"][0]["text"], "next");
    assert!(
        input.iter().all(|item| item.get("id").is_none()),
        "{input:?}"
    );
}

/// A Responses provider that keeps no response (`keepsResponses: false`, llama.cpp): a chained second call gets the whole
/// conversation in `input` and no `previous_response_id`, even though the same provider answered the first, and a delete
/// is not passed on to it.
#[tokio::test]
async fn previous_response_id_is_emulated_for_a_responses_provider_that_keeps_no_response() {
    let (harness, _) = gateway(Options {
        keeps_responses: false,
        ..Options::default()
    })
    .await;
    create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "hi", "metadata": {"stub_id": "resp_first"}}),
    )
    .await;
    stored(&harness, "acc_a", "resp_first").await;
    let second = create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "next", "previous_response_id": "resp_first"}),
    )
    .await;
    assert_eq!(second.status(), 200);
    {
        let seen = harness.stub.seen.lock().await;
        let body = &seen.last().unwrap().body;
        assert!(
            body.get("previous_response_id").is_none(),
            "the id never reaches a provider that keeps nothing: {body}"
        );
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 3, "the whole conversation: {input:?}");
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[0]["content"][0]["text"], "hi");
        assert_eq!(input[1]["content"][0]["type"], "output_text", "{input:?}");
        assert_eq!(input[1]["content"][0]["text"], "the answer");
        assert_eq!(input[2]["content"][0]["text"], "next");
    }
    let deleted = call(
        &harness,
        reqwest::Method::DELETE,
        &format!("{RESPONSES}/resp_first"),
        "acc_a",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(deleted.status(), 200);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        harness
            .stub
            .seen
            .lock()
            .await
            .iter()
            .all(|seen| !seen.path.starts_with("DELETE")),
        "a provider that keeps no response is not asked to delete one"
    );
}

/// A Responses provider that keeps no response renders one chat template, which can refuse a system message that is not the
/// first (llama.cpp with Qwen): every system text goes in `instructions`, in order, the ones of the kept history too.
#[tokio::test]
async fn a_responses_provider_that_keeps_no_response_gets_one_system_text() {
    let (harness, _) = gateway(Options {
        keeps_responses: false,
        ..Options::default()
    })
    .await;
    let first = create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "instructions": "be brief", "metadata": {"stub_id": "resp_first"}, "input": [
            {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "the rules"}]},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            {"role": "system", "content": "the date changed"}]}),
    )
    .await;
    assert_eq!(first.status(), 200);
    stored(&harness, "acc_a", "resp_first").await;
    let second = create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "previous_response_id": "resp_first", "instructions": "be kind", "input": "next"}),
    )
    .await;
    assert_eq!(second.status(), 200);
    let compacted = call(
        &harness,
        reqwest::Method::POST,
        &format!("{RESPONSES}/compact"),
        "acc_a",
    )
    .json(
        &json!({"model": "m-json", "instructions": "be brief", "input": [
        {"role": "user", "content": "hi"}, {"role": "developer", "content": "the rules"}]}),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(compacted.status(), 200);

    let seen = harness.stub.seen.lock().await;
    let bodies: Vec<_> = seen.iter().map(|s| &s.body).collect();
    let roles = |body: &Value| -> Vec<String> {
        let items = body["input"].as_array().unwrap().iter();
        items
            .map(|item| item["role"].as_str().unwrap_or("answer").to_owned())
            .collect()
    };
    assert_eq!(bodies.len(), 3);
    assert_eq!(
        bodies[0]["instructions"],
        "be brief\n\nthe rules\n\nthe date changed"
    );
    assert_eq!(roles(bodies[0]), ["user"]);
    assert_eq!(
        bodies[1]["instructions"],
        "be kind\n\nthe rules\n\nthe date changed"
    );
    assert_eq!(roles(bodies[1]), ["user", "answer", "user"]);
    let summarising = bodies[2]["instructions"].as_str().unwrap();
    assert!(
        summarising.ends_with("\n\nbe brief\n\nthe rules"),
        "{summarising}"
    );
    assert_eq!(roles(bodies[2]), ["user", "user"]);
}

/// llama.cpp refuses a `reasoning` item without a text in `content`, and the gateway's own translated answers (DeepSeek, say)
/// have the text in `summary`: a caller that goes on with another model sends such an item. One with no text at all is left out.
#[tokio::test]
async fn a_responses_provider_that_keeps_no_response_gets_the_text_of_a_reasoning_item_in_its_content()
 {
    let (harness, _) = gateway(Options {
        keeps_responses: false,
        ..Options::default()
    })
    .await;
    let own = json!({"type": "reasoning", "summary": [], "content": [{"type": "reasoning_text", "text": "its own"}]});
    let answer = create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": [
            {"role": "user", "content": "hi"},
            {"type": "reasoning", "summary": [{"type": "summary_text", "text": "greet"}, {"type": "summary_text", "text": " back"}]},
            {"role": "assistant", "content": "hello"},
            {"type": "reasoning", "summary": [], "content": null, "encrypted_content": "c2VjcmV0"},
            own,
            {"role": "user", "content": "again"}]}),
    )
    .await;
    assert_eq!(answer.status(), 200);
    let seen = harness.stub.seen.lock().await;
    let input = seen.last().unwrap().body["input"].as_array().unwrap();
    assert_eq!(input.len(), 5, "{input:?}");
    assert_eq!(
        input[1]["content"],
        json!([{"type": "reasoning_text", "text": "greet back"}])
    );
    assert_eq!(input[3], own);
}

/// A provider that keeps its responses reads the roles itself: nothing of the input moves.
#[tokio::test]
async fn a_responses_provider_that_keeps_its_responses_gets_every_message_in_its_place() {
    let (harness, _) = gateway(Options::default()).await;
    let input = json!([
        {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
        {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "the rules"}]}]);
    let answer = create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "instructions": "be brief", "input": input}),
    )
    .await;
    assert_eq!(answer.status(), 200);
    let seen = harness.stub.seen.lock().await;
    let body = &seen.last().unwrap().body;
    assert_eq!(body["instructions"], "be brief");
    assert_eq!(body["input"], input);
}

#[tokio::test]
async fn without_a_store_the_endpoints_answer_501_and_a_create_behaves_as_before() {
    let harness = start(Options {
        models: Some(models()),
        ..Options::default()
    })
    .await;
    for (method, path) in [
        (reqwest::Method::GET, format!("{RESPONSES}/resp_x")),
        (reqwest::Method::DELETE, format!("{RESPONSES}/resp_x")),
        (
            reqwest::Method::GET,
            format!("{RESPONSES}/resp_x/input_items"),
        ),
    ] {
        let response = call(&harness, method, &path, "acc_a").send().await.unwrap();
        assert_eq!(response.status(), 501, "{path}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "response_store_disabled");
    }
    let created = create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "hi"}),
    )
    .await;
    assert_eq!(created.status(), 200);
    // `previous_response_id` goes through to a Responses upstream untouched, as it did.
    let chained = create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "hi", "previous_response_id": "resp_upstream"}),
    )
    .await;
    assert_eq!(chained.status(), 200);
    assert_eq!(
        harness.stub.seen.lock().await.last().unwrap().body["previous_response_id"],
        "resp_upstream"
    );
}

#[tokio::test]
async fn without_a_store_a_translated_upstream_still_refuses_previous_response_id() {
    let harness = start(Options {
        chat: Some(ChatFlavour::default()),
        models: Some(models()),
        ..Options::default()
    })
    .await;
    let refused = create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "hi", "previous_response_id": "resp_x"}),
    )
    .await;
    assert_eq!(refused.status(), 400);
}

#[tokio::test]
async fn conversation_is_still_refused_on_a_translated_upstream_with_a_store() {
    let (harness, _) = chat_upstream().await;
    let refused = create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "hi", "conversation": "conv_1"}),
    )
    .await;
    assert_eq!(refused.status(), 400);
}

#[tokio::test]
async fn a_read_needs_the_identity_a_create_needs() {
    for with_store in [true, false] {
        let harness = if with_store {
            responses_upstream().await.0
        } else {
            start(Options {
                models: Some(models()),
                ..Options::default()
            })
            .await
        };
        for (method, path) in [
            (reqwest::Method::GET, format!("{RESPONSES}/resp_x")),
            (reqwest::Method::DELETE, format!("{RESPONSES}/resp_x")),
            (
                reqwest::Method::GET,
                format!("{RESPONSES}/resp_x/input_items"),
            ),
        ] {
            let response = harness
                .client
                .request(method, format!("{}{path}", harness.base))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 401, "{path}, store {with_store}");
            let body: Value = response.json().await.unwrap();
            assert_eq!(body["error"]["code"], "missing_identity");
        }
    }
}

#[tokio::test]
async fn a_stored_stream_is_not_served_yet() {
    let (harness, _) = responses_upstream().await;
    create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "hi", "metadata": {"stub_id": "resp_s"}}),
    )
    .await;
    stored(&harness, "acc_a", "resp_s").await;
    let response = get(
        &harness,
        "acc_a",
        &format!("{RESPONSES}/resp_s?stream=true"),
    )
    .await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "stream_not_supported");
    let junk = get(
        &harness,
        "acc_a",
        &format!("{RESPONSES}/resp_s?stream=maybe"),
    )
    .await;
    assert_eq!(junk.status(), 400);
    let off = get(
        &harness,
        "acc_a",
        &format!("{RESPONSES}/resp_s?stream=false"),
    )
    .await;
    assert_eq!(off.status(), 200);
}

#[tokio::test]
async fn a_read_is_not_metered_and_a_create_is() {
    let (harness, _) = responses_upstream().await;
    create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "hi", "metadata": {"stub_id": "resp_m"}}),
    )
    .await;
    stored(&harness, "acc_a", "resp_m").await;
    let events = harness.usage.wait_for(1).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].operation, "responses");
    get(&harness, "acc_a", &format!("{RESPONSES}/resp_m")).await;
    get(
        &harness,
        "acc_a",
        &format!("{RESPONSES}/resp_m/input_items"),
    )
    .await;
    call(
        &harness,
        reqwest::Method::DELETE,
        &format!("{RESPONSES}/resp_m"),
        "acc_a",
    )
    .send()
    .await
    .unwrap();
    get(&harness, "acc_b", &format!("{RESPONSES}/resp_m")).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        harness.usage.events().await.len(),
        1,
        "a read wrote a usage event"
    );
}

#[tokio::test]
async fn limits_and_the_budget_do_not_apply_to_a_read() {
    use adam_gateway::budget::{BudgetDecision, BudgetMode};
    use adam_gateway::testkit::FixedBudget;
    let store = Arc::new(MemoryResponseStore::new(DEFAULT_RETENTION));
    let record = StoredResponse {
        response: json!({"id": "resp_b", "object": "response", "status": "completed", "output": []}),
        instructions: None,
        model: "m-json".to_owned(),
        provider: "stub".to_owned(),
        provider_model: None,
        background: false,
        previous: None,
        tools: None,
    };
    store.put("acc_a", "resp_b", &record, &[]).await.unwrap();
    let harness = start(Options {
        responses: Some(store),
        models: Some(models()),
        budget: Some((
            BudgetMode::Enforce,
            Arc::new(FixedBudget(Ok(BudgetDecision::Exhausted))),
        )),
        ..Options::default()
    })
    .await;
    assert_eq!(
        get(&harness, "acc_a", &format!("{RESPONSES}/resp_b"))
            .await
            .status(),
        200
    );
    assert_eq!(
        create(
            &harness,
            "acc_a",
            &json!({"model": "m-json", "input": "hi"})
        )
        .await
        .status(),
        402,
        "a create is still refused"
    );
}

#[tokio::test]
async fn a_store_that_is_down_never_fails_a_create_and_a_read_says_503() {
    let harness = start(Options {
        responses: Some(Arc::new(adam_gateway::testkit::FailingResponseStore)),
        models: Some(models()),
        ..Options::default()
    })
    .await;
    let created = create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "hi"}),
    )
    .await;
    assert_eq!(created.status(), 200);
    assert_eq!(created.json::<Value>().await.unwrap()["id"], "resp_abc");
    assert_eq!(
        harness.usage.wait_for(1).await.len(),
        1,
        "the call is still metered"
    );
    let read = get(&harness, "acc_a", &format!("{RESPONSES}/resp_abc")).await;
    assert_eq!(read.status(), 503);
    assert_eq!(
        read.json::<Value>().await.unwrap()["error"]["code"],
        "response_store_unavailable"
    );
    // A `previous_response_id` that cannot be read is a 503, not a silent call without history.
    let chained = create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "hi", "previous_response_id": "resp_abc"}),
    )
    .await;
    assert_eq!(chained.status(), 503);
}

#[tokio::test]
async fn the_memory_store_purges_only_one_accounts_keys() {
    let store = MemoryResponseStore::new(DEFAULT_RETENTION);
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
    // What the person wrote for an account that pays, and in a shared project, is theirs too.
    let project = "acc_a:project:0198c0de-0000-7000-8000-000000000001";
    for scope in ["acc_a:account:acc_team", project] {
        store.put(scope, "resp_1", &record, &[]).await.unwrap();
        assert_eq!(store.purge_account("acc_team").await.unwrap(), 0);
        assert_eq!(store.purge_account("acc_a").await.unwrap(), 2, "{scope}");
        assert!(store.get(scope, "resp_1").await.unwrap().is_none());
    }
    for account in ["acc_a", "acc_a:b", "acc_c"] {
        store.put(account, "resp_1", &record, &[]).await.unwrap();
        store.put(account, "resp_2", &record, &[]).await.unwrap();
    }
    assert_eq!(store.purge_account("acc_a").await.unwrap(), 4);
    assert_eq!(
        store.keys().await,
        [
            "gw:responses:acc_a:b:resp_1",
            "gw:responses:acc_a:b:resp_1#input",
            "gw:responses:acc_a:b:resp_2",
            "gw:responses:acc_a:b:resp_2#input",
            "gw:responses:acc_c:resp_1",
            "gw:responses:acc_c:resp_1#input",
            "gw:responses:acc_c:resp_2",
            "gw:responses:acc_c:resp_2#input",
        ]
    );
    assert_eq!(store.purge_account("acc_a").await.unwrap(), 0);
}

#[tokio::test]
async fn a_stored_response_ends_with_the_retention() {
    // The memory adapter keeps the retention on its clock; Redis keeps it as the key's TTL (`responses_redis.rs`).
    let store = MemoryResponseStore::new(Duration::from_millis(50));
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
    store.put("acc_a", "resp_1", &record, &[]).await.unwrap();
    assert!(store.get("acc_a", "resp_1").await.unwrap().is_some());
    std::thread::sleep(Duration::from_millis(80));
    assert!(store.get("acc_a", "resp_1").await.unwrap().is_none());
    assert!(
        store
            .input_items("acc_a", "resp_1")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn previous_response_id_is_emulated_on_an_anthropic_and_a_gemini_upstream() {
    for (name, options) in [
        (
            "anthropic",
            Options {
                anthropic: Some(adam_gateway::anthropic::AnthropicSettings::default()),
                ..Options::default()
            },
        ),
        (
            "gemini",
            Options {
                gemini: Some(adam_gateway::gemini::GeminiSettings::default()),
                ..Options::default()
            },
        ),
    ] {
        let (harness, store) = gateway(options).await;
        let record = StoredResponse {
            response: json!({"id": "resp_old", "object": "response", "status": "completed",
                "output": [{"type": "message", "role": "assistant", "status": "completed",
                    "content": [{"type": "output_text", "text": "earlier answer", "annotations": []}]}]}),
            instructions: None,
            model: "m-json".to_owned(),
            provider: "stub".to_owned(),
            provider_model: None,
            background: false,
            previous: None,
            tools: None,
        };
        store
            .put(
                "acc_a",
                "resp_old",
                &record,
                &[json!({"type": "message", "role": "user", "content": "earlier question"})],
            )
            .await
            .unwrap();
        let answer = create(
            &harness,
            "acc_a",
            &json!({"model": "m-json", "input": "next", "previous_response_id": "resp_old"}),
        )
        .await;
        assert_eq!(answer.status(), 200, "{name}");
        let seen = harness.stub.seen.lock().await;
        let text = seen.last().unwrap().body.to_string();
        for part in ["earlier question", "earlier answer", "next"] {
            assert!(text.contains(part), "{name}: {part} is not in {text}");
        }
        assert!(!text.contains("previous_response_id"), "{name}");
    }
}

#[tokio::test]
async fn a_chain_of_three_turns_carries_the_whole_history_on_an_emulated_upstream() {
    let (harness, _) = chat_upstream().await;
    let mut previous: Option<String> = None;
    for input in ["one", "two", "three"] {
        let mut body = json!({"model": "m-json", "input": input});
        if let Some(id) = &previous {
            body["previous_response_id"] = json!(id);
        }
        let answer = create(&harness, "acc_a", &body).await;
        assert_eq!(answer.status(), 200, "{input}");
        let answer: Value = answer.json().await.unwrap();
        let id = answer["id"].as_str().unwrap().to_owned();
        stored(&harness, "acc_a", &id).await;
        previous = Some(id);
    }
    let seen = harness.stub.seen.lock().await;
    assert_eq!(
        seen.last().unwrap().body["messages"],
        json!([
            {"role": "user", "content": "one"},
            {"role": "assistant", "content": "the answer"},
            {"role": "user", "content": "two"},
            {"role": "assistant", "content": "the answer"},
            {"role": "user", "content": "three"},
        ])
    );
}

#[tokio::test]
async fn a_chain_with_a_deleted_link_is_response_not_found_and_reaches_no_provider() {
    let (harness, _) = chat_upstream().await;
    let mut ids: Vec<String> = Vec::new();
    for input in ["one", "two"] {
        let mut body = json!({"model": "m-json", "input": input});
        if let Some(id) = ids.last() {
            body["previous_response_id"] = json!(id);
        }
        let answer: Value = create(&harness, "acc_a", &body).await.json().await.unwrap();
        let id = answer["id"].as_str().unwrap().to_owned();
        stored(&harness, "acc_a", &id).await;
        ids.push(id);
    }
    // The first response is gone (expired or deleted): the second is no longer a whole history.
    let deleted = call(
        &harness,
        reqwest::Method::DELETE,
        &format!("{RESPONSES}/{}", ids[0]),
        "acc_a",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(deleted.status(), 200);
    let calls = harness.stub.seen.lock().await.len();
    let third = create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "three", "previous_response_id": ids[1]}),
    )
    .await;
    assert_eq!(third.status(), 404);
    let body: Value = third.json().await.unwrap();
    assert_eq!(
        error_of(&body),
        ("response_not_found", "invalid_request_error")
    );
    assert_eq!(harness.stub.seen.lock().await.len(), calls);
}

#[tokio::test]
async fn a_chain_of_three_turns_carries_the_whole_history_on_an_anthropic_upstream() {
    let (harness, _) = gateway(Options {
        anthropic: Some(adam_gateway::anthropic::AnthropicSettings::default()),
        ..Options::default()
    })
    .await;
    let mut previous: Option<String> = None;
    for input in ["one", "two", "three"] {
        let mut body = json!({"model": "m-json", "input": input});
        if let Some(id) = &previous {
            body["previous_response_id"] = json!(id);
        }
        let answer = create(&harness, "acc_a", &body).await;
        assert_eq!(answer.status(), 200, "{input}");
        let answer: Value = answer.json().await.unwrap();
        let id = answer["id"].as_str().unwrap().to_owned();
        stored(&harness, "acc_a", &id).await;
        previous = Some(id);
    }
    let seen = harness.stub.seen.lock().await;
    let text = seen.last().unwrap().body["messages"].to_string();
    for part in ["one", "two", "three"] {
        assert!(text.contains(part), "{part} is not in {text}");
    }
    assert!(
        !seen
            .last()
            .unwrap()
            .body
            .to_string()
            .contains("previous_response_id")
    );
}

// ---- a smaller create: the tools of the stored response, and a gzip body ----

fn tools() -> Value {
    json!([{"type": "function", "name": "read", "description": "reads", "parameters": {"type": "object"}}])
}

/// `"tools": "previous"` takes the tools of the response the create continues, on every kind of upstream, and again on the
/// create after it.
#[tokio::test]
async fn tools_previous_sends_the_tools_of_the_stored_response_for_the_whole_chain() {
    for (harness, _) in [
        chat_upstream().await,
        responses_upstream().await,
        gateway(Options {
            keeps_responses: false,
            ..Options::default()
        })
        .await,
    ] {
        let first: Value = create(
            &harness,
            "acc_a",
            &json!({"model": "m-json", "input": "hi", "tools": tools(), "metadata": {"stub_id": "resp_t1"}}),
        )
        .await
        .json()
        .await
        .unwrap();
        let mut id = first["id"].as_str().unwrap().to_owned();
        let sent = harness.stub.seen.lock().await.last().unwrap().body["tools"].clone();
        assert_eq!(sent.as_array().unwrap().len(), 1);
        for stub_id in ["resp_t2", "resp_t3"] {
            stored(&harness, "acc_a", &id).await;
            let next = create(
                &harness,
                "acc_a",
                &json!({"model": "m-json", "input": "next", "previous_response_id": id, "tools": "previous",
                    "metadata": {"stub_id": stub_id}}),
            )
            .await;
            assert_eq!(next.status(), 200);
            assert_eq!(
                harness.stub.seen.lock().await.last().unwrap().body["tools"],
                sent
            );
            id = next.json::<Value>().await.unwrap()["id"]
                .as_str()
                .unwrap()
                .to_owned();
        }
    }
}

/// Without tools to take, the create is refused before any provider, never sent on without its tools.
#[tokio::test]
async fn tools_previous_without_tools_to_take_is_refused_and_reaches_no_provider() {
    let (harness, _) = chat_upstream().await;
    let first: Value = create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "hi"}),
    )
    .await
    .json()
    .await
    .unwrap();
    let id = first["id"].as_str().unwrap().to_owned();
    stored(&harness, "acc_a", &id).await;
    let calls = harness.stub.seen.lock().await.len();
    let none = create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "x", "previous_response_id": id, "tools": "previous"}),
    )
    .await;
    assert_eq!(none.status(), 404);
    assert_eq!(
        error_of(&none.json().await.unwrap()),
        ("previous_tools_not_found", "invalid_request_error")
    );
    let no_id = create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "x", "tools": "previous"}),
    )
    .await;
    assert_eq!(no_id.status(), 400);
    assert_eq!(
        error_of(&no_id.json().await.unwrap()),
        ("invalid_request", "invalid_request_error")
    );
    assert_eq!(harness.stub.seen.lock().await.len(), calls);
}

/// A create that leaves `tools` out has none: OpenAI's rule, unchanged.
#[tokio::test]
async fn a_continued_create_without_tools_still_has_none() {
    let (harness, _) = chat_upstream().await;
    let first: Value = create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "hi", "tools": tools()}),
    )
    .await
    .json()
    .await
    .unwrap();
    let id = first["id"].as_str().unwrap().to_owned();
    stored(&harness, "acc_a", &id).await;
    let next = create(
        &harness,
        "acc_a",
        &json!({"model": "m-json", "input": "next", "previous_response_id": id}),
    )
    .await;
    assert_eq!(next.status(), 200);
    let seen = harness.stub.seen.lock().await;
    assert!(seen.last().unwrap().body.get("tools").is_none());
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    use std::io::Write as _;
    let mut out = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    out.write_all(bytes).unwrap();
    out.finish().unwrap()
}

async fn create_gzip(harness: &Harness, body: Vec<u8>) -> reqwest::Response {
    call(harness, reqwest::Method::POST, RESPONSES, "acc_a")
        .header("content-type", "application/json")
        .header("content-encoding", "gzip")
        .body(body)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn a_gzip_body_is_read_as_the_same_body_unpacked() {
    let (harness, _) = responses_upstream().await;
    let body = json!({"model": "m-json", "input": "hi"});
    assert_eq!(
        create(&harness, "acc_a", &body).await.status(),
        200,
        "the plain body"
    );
    let answer = create_gzip(&harness, gzip(body.to_string().as_bytes())).await;
    assert_eq!(answer.status(), 200);
    let seen = harness.stub.seen.lock().await;
    assert_eq!(seen[0].body, seen[1].body);
}

#[tokio::test]
async fn a_gzip_body_that_is_damaged_or_unpacks_too_far_is_refused_and_reaches_no_provider() {
    let (harness, _) = responses_upstream().await;
    let whole = gzip(
        json!({"model": "m-json", "input": "hi"})
            .to_string()
            .as_bytes(),
    );
    let cut = whole[..whole.len() - 9].to_vec();
    let mut trailing = whole.clone();
    trailing.extend_from_slice(b"more");
    for damaged in [b"{\"model\": \"m-json\"}".to_vec(), cut, trailing] {
        let refused = create_gzip(&harness, damaged).await;
        assert_eq!(refused.status(), 400);
        assert_eq!(
            error_of(&refused.json().await.unwrap()),
            ("invalid_request", "invalid_request_error")
        );
    }
    // Zeroes pack about a thousand to one, far from what any text does.
    let bomb = json!({"model": "m-json", "input": "0".repeat(4 << 20)}).to_string();
    // Past the limit of any body, whatever the ratio: noise in front, so the ratio alone does not refuse it.
    let mut noise = String::from("{\"model\": \"m-json\", \"input\": \"");
    let mut x = 1_u64;
    while noise.len() < adam_gateway::api::MAX_BODY {
        x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        noise.push_str(&format!("{:016x}", x));
    }
    noise.push_str("\"}");
    for large in [bomb, noise] {
        let packed = gzip(large.as_bytes());
        assert!(packed.len() < adam_gateway::api::MAX_BODY);
        let refused = create_gzip(&harness, packed).await;
        assert_eq!(refused.status(), 413);
        assert_eq!(
            error_of(&refused.json().await.unwrap()),
            ("request_too_large", "invalid_request_error")
        );
    }
    assert!(harness.stub.seen.lock().await.is_empty());
}

/// Every answer of the create says what a smaller create may use; without a store there are no tools to take.
#[tokio::test]
async fn an_answer_says_what_the_next_create_may_leave_out() {
    let (with_store, _) = responses_upstream().await;
    let without = start(Options {
        models: Some(models()),
        ..Options::default()
    })
    .await;
    for (harness, tools) in [(&with_store, Some("previous")), (&without, None)] {
        for body in [
            json!({"model": "m-json", "input": "hi"}),
            json!({"model": "no-such-model", "input": "hi"}),
        ] {
            let answer = create(harness, "acc_a", &body).await;
            let header = |name: &str| answer.headers().get(name).map(|v| v.to_str().unwrap());
            assert_eq!(header("accept-encoding"), Some("gzip"));
            assert_eq!(header("another-tools"), tools);
        }
    }
}
