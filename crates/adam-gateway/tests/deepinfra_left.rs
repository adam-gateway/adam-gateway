//! Who pays for a DeepInfra answer that does not reach its end (ADR-0058, decision 6). DeepInfra counts on every chunk when it
//! is asked to (`stream_options.continuous_usage_stats`), so an answer the caller leaves is metered for what was generated,
//! and an answer DeepInfra cuts is not metered at all.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use adam_gateway::provider::ModelProvider;
use adam_gateway::provider_chat::ChatUpstream;
use adam_gateway::provider_deepinfra::DeepInfra;
use adam_gateway::wire::Wire;
use axum::body::{Body, Bytes};
use axum::response::{IntoResponse, Response};
use common::{Options, entry, start};
use futures_util::StreamExt as _;
use serde_json::{Value, json};
use tokio::net::TcpListener;

fn chunk(delta: &Value, completion: u32) -> Result<Bytes, std::io::Error> {
    let chunk = json!({"id": "c1", "object": "chat.completion.chunk", "model": "deepseek",
        "choices": [{"index": 0, "delta": delta, "finish_reason": null}],
        "usage": {"prompt_tokens": 1000, "completion_tokens": completion, "total_tokens": 1000 + completion,
            "prompt_tokens_details": {"cached_tokens": 400}}});
    Ok(Bytes::from(format!("data: {chunk}\n\n")))
}

/// DeepInfra, which counts on each chunk only when it is asked to. A message `cut` ends the answer early; any other leaves it open.
async fn fake_deepinfra(body: Bytes) -> Response {
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        body["stream_options"],
        json!({"include_usage": true, "continuous_usage_stats": true})
    );
    let sent = futures_util::stream::iter([
        chunk(&json!({"role": "assistant", "content": "Hel"}), 1),
        // The arguments of a tool call are held back: this chunk has a count and nothing for the caller.
        chunk(
            &json!({"tool_calls": [{"index": 0, "id": "t", "function": {"name": "f", "arguments": "{\"a\""}}]}),
            2,
        ),
        chunk(&json!({"content": "lo"}), 3),
    ]);
    let stream = if body["messages"][0]["content"] == "cut" {
        sent.boxed()
    } else {
        sent.chain(futures_util::stream::pending()).boxed()
    };
    (
        [("content-type", "text/event-stream")],
        Body::from_stream(stream),
    )
        .into_response()
}

async fn gateway() -> common::Harness {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().fallback(fake_deepinfra);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let provider: Arc<dyn ModelProvider> = Arc::new(
        ChatUpstream::with_adapter(
            "stub".to_owned(),
            &base,
            vec![Wire::Responses],
            Some("k".to_owned()),
            "openai".to_owned(),
            Duration::from_secs(10),
            DeepInfra,
        )
        .unwrap(),
    );
    start(Options {
        provider: Some(provider),
        models: Some(vec![entry("m-deepseek", "deepseek", &["text"])]),
        ..Options::default()
    })
    .await
}

async fn ask(harness: &common::Harness, path: &str, body: &Value) -> reqwest::Response {
    let response = harness
        .client
        .post(format!("{}{path}", harness.base))
        .header("x-edge-verified", "1")
        .header("x-account-id", "acc_a")
        .header("x-edge-kind", "phone")
        .json(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response
}

/// Every front door meters the last count the caller's answer had, and shows the caller no count before the end.
#[tokio::test]
async fn a_caller_who_leaves_pays_for_what_deepinfra_had_generated() {
    let harness = gateway().await;
    let user = json!([{"role": "user", "content": "hi"}]);
    let doors = [
        (
            "/openai/v1/responses",
            json!({"model": "m-deepseek", "input": "hi", "stream": true}),
        ),
        (
            "/openai/v1/chat/completions",
            json!({"model": "m-deepseek", "messages": user, "stream": true}),
        ),
    ];
    for (n, (path, body)) in doors.iter().enumerate() {
        let mut response = ask(&harness, path, body).await;
        let mut seen = String::new();
        while !seen.contains("lo\"") {
            let bytes = response.chunk().await.unwrap().expect("the stream is open");
            seen.push_str(std::str::from_utf8(&bytes).unwrap());
        }
        assert!(!seen.contains("prompt_tokens"), "{path}: {seen}");
        drop(response);
        let usage = harness.usage.wait_for(n + 1).await;
        assert_eq!(
            (
                usage[n].prompt_tokens,
                usage[n].cached_tokens,
                usage[n].completion_tokens
            ),
            (1000, 400, 3),
            "{path}"
        );
    }
}

#[tokio::test]
async fn an_answer_that_deepinfra_cuts_costs_nothing_although_it_was_counted() {
    let harness = gateway().await;
    let mut response = ask(
        &harness,
        "/openai/v1/responses",
        &json!({"model": "m-deepseek", "input": "cut", "stream": true}),
    )
    .await;
    while let Ok(Some(_)) = response.chunk().await {}
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(harness.usage.events().await.is_empty());
}
