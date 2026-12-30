//! Answers, compressed for the caller that asks (ADR-AG-0016, ADR-AG-0018), over a real socket. The rules of the header and the
//! flush after each piece are tested beside the code (`answer_encoding.rs`).
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::io::Read as _;

use common::{Harness, Options, start};
use futures_util::StreamExt as _;
use serde_json::{Value, json};

/// The three streamed doors, with a body each takes.
fn doors() -> [(&'static str, Value); 3] {
    let said = json!([{"role": "user", "content": "hi"}]);
    [
        (
            "/openai/v1/responses",
            json!({"model": "m-stream", "input": "hi", "stream": true}),
        ),
        (
            "/openai/v1/chat/completions",
            json!({"model": "m-stream", "messages": said, "stream": true}),
        ),
        (
            "/anthropic/v1/messages",
            json!({"model": "m-stream", "max_tokens": 100, "messages": said, "stream": true}),
        ),
    ]
}

async fn ask(
    harness: &Harness,
    path: &str,
    body: &Value,
    accept: Option<&str>,
) -> reqwest::Response {
    harness.stub.gate.notify_one();
    let mut request = harness.post(path, body);
    if let Some(accept) = accept {
        request = request.header("accept-encoding", accept);
    }
    let response = request.send().await.unwrap();
    assert_eq!(response.status(), 200, "{path}");
    response
}

fn encoding(response: &reqwest::Response) -> Option<&str> {
    response
        .headers()
        .get("content-encoding")
        .map(|value| value.to_str().unwrap())
}

fn varies(response: &reqwest::Response) -> bool {
    response.headers().get_all("vary").iter().any(|value| {
        value
            .to_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("accept-encoding")
    })
}

fn unpacked(encoding: &str, bytes: &[u8]) -> String {
    let mut out = String::new();
    match encoding {
        "zstd" => zstd::stream::read::Decoder::new(bytes)
            .unwrap()
            .read_to_string(&mut out),
        "gzip" => flate2::read::GzDecoder::new(bytes).read_to_string(&mut out),
        other => panic!("{other}"),
    }
    .unwrap();
    out
}

/// The kinds of the events, in order: the ids and the times differ from call to call.
fn kinds(sse: &str) -> Vec<&str> {
    sse.lines()
        .filter_map(|line| line.strip_prefix("event: ").or(line.strip_prefix("data: ")))
        .map(|line| line.split(['{', ',']).next().unwrap())
        .collect()
}

#[tokio::test]
async fn every_streamed_door_compresses_for_the_caller_that_asks_and_says_the_same() {
    let harness = start(Options::default()).await;
    for (path, body) in doors() {
        let plain = ask(&harness, path, &body, None).await;
        assert_eq!(encoding(&plain), None, "{path}");
        assert!(varies(&plain), "{path}");
        let plain = plain.text().await.unwrap();
        for (accept, expected) in [("gzip, deflate, br, zstd", "zstd"), ("gzip", "gzip")] {
            let answer = ask(&harness, path, &body, Some(accept)).await;
            assert_eq!(encoding(&answer), Some(expected), "{path}");
            assert!(varies(&answer), "{path}");
            assert!(answer.headers().get("content-length").is_none());
            let kind = answer.headers()["content-type"].to_str().unwrap();
            assert!(kind.starts_with("text/event-stream"), "{path}");
            let packed = answer.bytes().await.unwrap();
            assert_eq!(kinds(&unpacked(expected, &packed)), kinds(&plain), "{path}");
        }
    }
}

#[tokio::test]
async fn the_first_words_leave_before_the_answer_ends() {
    let harness = start(Options::default()).await;
    let (path, body) = &doors()[0];
    // The stand-in holds the end of its answer back until the gate opens.
    let response = harness
        .post(path, body)
        .header("accept-encoding", "zstd")
        .send()
        .await
        .unwrap();
    let mut pieces = response.bytes_stream();
    let first = pieces.next().await.unwrap().unwrap();
    let mut read = Vec::new();
    let _ = zstd::stream::read::Decoder::new(&first[..])
        .unwrap()
        .read_to_end(&mut read);
    assert!(!read.is_empty(), "the first piece can be read by itself");
    harness.stub.gate.notify_one();
    while let Some(piece) = pieces.next().await {
        piece.unwrap();
    }
}

#[tokio::test]
async fn a_whole_json_answer_is_compressed_too_and_says_the_same() {
    let harness = start(Options::default()).await;
    let list = |accept: &'static str| {
        let request = harness
            .client
            .get(format!("{}/openai/v1/models", harness.base))
            .header("accept-encoding", accept);
        async move { request.send().await.unwrap() }
    };
    let plain = list("identity").await;
    assert_eq!(encoding(&plain), None);
    assert!(varies(&plain));
    let plain = plain.text().await.unwrap();
    assert!(plain.len() >= 512, "{}", plain.len());
    for expected in ["zstd", "gzip"] {
        let answer = list(expected).await;
        assert_eq!(encoding(&answer), Some(expected));
        assert!(varies(&answer));
        let length = answer.headers().get("content-length").cloned();
        let packed = answer.bytes().await.unwrap();
        assert!(packed.len() < plain.len());
        if let Some(length) = length {
            assert_eq!(length.to_str().unwrap(), packed.len().to_string());
        }
        assert_eq!(unpacked(expected, &packed), plain);
    }
}

#[tokio::test]
async fn a_short_answer_and_a_compact_stream_stay_as_they_are() {
    let harness = start(Options::default()).await;
    let accept = "gzip, zstd";
    let missing = harness
        .client
        .get(format!("{}/openai/v1/models/none", harness.base))
        .header("accept-encoding", accept)
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
    assert_eq!(encoding(&missing), None);
    assert!(missing.bytes().await.unwrap().len() < 512);
    harness.stub.gate.notify_one();
    let compact = harness
        .post("/openai/v1/responses", &doors()[0].1)
        .header("accept", "application/cbor-seq")
        .header("accept-encoding", accept)
        .send()
        .await
        .unwrap();
    assert_eq!(compact.headers()["content-type"], "application/cbor-seq");
    assert_eq!(encoding(&compact), None);
}
