//! The stateful side of the Responses API (ADR-AG-0001): writing the answer a create gave, the three reads (`GET`, `DELETE`
//! and `GET …/input_items` of `{openai}/responses/{id}`), and `previous_response_id`.
//!
//! A read is not a model call: it writes no usage event, and the limits and the balance do not apply to it. It needs the
//! caller exactly as a create does (`401` without one), and it finds only the caller's own responses.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Extension, Path, RawQuery, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use serde_json::{Map, Value, json};

use crate::api::{Gateway, caller_of};
use crate::error::GatewayError;
use crate::identity::Caller;
use crate::signed_agents::SignedCall;
use crate::sse::SseReader;
use crate::store::{ResponseStore, StoreError, StoredResponse, normalise_input, valid_response_id};
use crate::telemetry::Telemetry;

/// What a create keeps of its answer: the account, the input items and the facts of the call. It holds the store's handle
/// and nothing of the request's headers or of any provider key.
pub(crate) struct Keep {
    pub(crate) store: Arc<dyn ResponseStore>,
    pub(crate) telemetry: Telemetry,
    pub(crate) account: String,
    pub(crate) input_items: Vec<Value>,
    pub(crate) instructions: Option<String>,
    pub(crate) model: String,
    pub(crate) provider: String,
    /// The provider's name for the model: the upstream that served the call, with `provider` (ADR-AG-0006).
    pub(crate) provider_model: String,
    /// The create's `previous_response_id`, as the caller sent it.
    pub(crate) previous: Option<String>,
    /// The create's `tools`, as they go upstream.
    pub(crate) tools: Vec<Value>,
}

impl Keep {
    /// The create's tools, when `response` does not repeat them as they are: what [`StoredResponse::tools`] then holds.
    pub(crate) fn tools_beside(&self, response: &Value) -> Option<Vec<Value>> {
        let repeated = response
            .get("tools")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        (repeated != self.tools).then(|| self.tools.clone())
    }

    /// Write the final `Response` from a task of its own, so the caller is never delayed. A response with no usable id, or
    /// no store that answers, is a warning and a metric, never a failed call.
    pub(crate) fn persist(self, response: Value) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.telemetry.response_store_failure("put");
            return;
        };
        runtime.spawn(async move { self.write(response).await });
    }

    /// The same, for a whole JSON body (parsed in the task).
    pub(crate) fn persist_body(self, body: Bytes) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.telemetry.response_store_failure("put");
            return;
        };
        runtime.spawn(async move {
            // A body that is not JSON is not a response: a provider's error text, say. Nothing to keep.
            if let Ok(response) = serde_json::from_slice::<Value>(&body) {
                self.write(response).await;
            }
        });
    }

    async fn write(self, response: Value) {
        let Some(id) = response
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| valid_response_id(id))
            .map(str::to_owned)
        else {
            // Not an object of the Responses API (a provider's error body), or an id a key cannot carry.
            return;
        };
        if response.get("object").is_some_and(|o| o != "response") {
            return;
        }
        let tools = self.tools_beside(&response);
        let record = StoredResponse {
            response,
            instructions: self.instructions,
            model: self.model,
            provider: self.provider,
            provider_model: Some(self.provider_model),
            background: false,
            previous: self.previous,
            tools,
        };
        // The caller's next turn may name this answer, so a store that misses the write is asked again.
        let mut waits = crate::background::WRITE_AGAIN.into_iter();
        while self
            .store
            .put(&self.account, &id, &record, &self.input_items)
            .await
            .is_err()
        {
            self.telemetry.response_store_failure("put");
            let Some(wait) = waits.next() else {
                tracing::warn!(
                    "a response was not stored: the response store did not answer (the caller's answer was not affected)"
                );
                return;
            };
            tokio::time::sleep(wait).await;
        }
    }
}

/// Reads the terminal event of a streamed answer from the bytes the gateway already forwards: the `response` of
/// `response.completed`, `response.failed` or `response.incomplete`.
pub(crate) struct Capture {
    keep: Option<Keep>,
    reader: SseReader,
    terminal: Option<Value>,
}

impl Capture {
    pub(crate) fn new(keep: Keep) -> Self {
        Self {
            keep: Some(keep),
            reader: SseReader::new(),
            terminal: None,
        }
    }

    /// Show the capture the bytes of a chunk.
    pub(crate) fn feed(&mut self, raw: &[u8]) {
        if self.terminal.is_some() || raw.is_empty() {
            return;
        }
        for data in self.reader.feed(raw) {
            self.look(&data);
        }
    }

    fn look(&mut self, data: &[u8]) {
        const NAMES: [&[u8]; 3] = [
            b"response.completed",
            b"response.failed",
            b"response.incomplete",
        ];
        // A delta is most events: only an event that names a terminal type is parsed.
        if !NAMES
            .iter()
            .any(|name| data.windows(name.len()).any(|w| w == *name))
        {
            return;
        }
        let Ok(mut event) = serde_json::from_slice::<Value>(data) else {
            return;
        };
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        if matches!(
            kind,
            "response.completed" | "response.failed" | "response.incomplete"
        ) && let Some(response @ Value::Object(_)) = event.get_mut("response").map(Value::take)
        {
            self.terminal = Some(response);
        }
    }

    /// The stream ended or was dropped: write what the terminal event said, if it came.
    pub(crate) fn finish(&mut self) {
        for data in self.reader.finish() {
            self.look(&data);
        }
        if let (Some(keep), Some(response)) = (self.keep.take(), self.terminal.take()) {
            keep.persist(response);
        }
    }
}

// ---- previous_response_id ----

/// The most responses an emulated `previous_response_id` walks back through. A longer chain answers `response_not_found`,
/// so the caller sends the whole conversation again and starts a new chain.
const MAX_CHAIN: usize = 4096;

/// The `tools` of a create that takes those of the response it continues, instead of the list (ADR-AG-0015).
pub(crate) const PREVIOUS_TOOLS: &str = "previous";

/// Whether the create says `"tools": "previous"`.
pub(crate) fn asks_for_previous_tools(request: &Map<String, Value>) -> bool {
    request.get("tools").and_then(Value::as_str) == Some(PREVIOUS_TOOLS)
}

/// What `previous_response_id` makes of a create, when the store holds the response.
pub(crate) enum Continuation {
    /// The upstream keeps the response: the id goes through as it is.
    PassThrough,
    /// The gateway puts the history in `input` and drops the id.
    Emulated,
}

/// The stored response `previous_id` of the caller's account, which a create continues.
///
/// # Errors
/// [`GatewayError::ResponseNotFound`] when the account has no such response; [`GatewayError::ResponseStoreUnavailable`] when
/// the store did not answer.
pub(crate) async fn previous_of(
    store: &dyn ResponseStore,
    telemetry: &Telemetry,
    caller: &Caller,
    previous_id: &str,
) -> Result<StoredResponse, GatewayError> {
    if !valid_response_id(previous_id) {
        return Err(GatewayError::ResponseNotFound(previous_id.to_owned()));
    }
    store
        .get(&caller.scope(), previous_id)
        .await
        .map_err(|_: StoreError| {
            telemetry.response_store_failure("get");
            GatewayError::ResponseStoreUnavailable
        })?
        .ok_or_else(|| GatewayError::ResponseNotFound(previous_id.to_owned()))
}

/// Apply `previous_response_id` to `request` (ADR-AG-0001, table row 1): the same provider that keeps Responses state gets
/// the id as it is; any other upstream gets the stored input items, the stored output items and the new input in `input`,
/// with the id removed. The previous `instructions` are not carried (OpenAI's rule). `previous` is the stored response
/// `previous_id`, as [`previous_of`] read it.
///
/// # Errors
/// [`GatewayError::ResponseNotFound`] when a response of the chain is gone; [`GatewayError::ResponseStoreUnavailable`] when
/// the store did not answer.
pub(crate) async fn continue_from(
    store: &dyn ResponseStore,
    telemetry: &Telemetry,
    caller: &Caller,
    request: &mut Map<String, Value>,
    previous_id: &str,
    previous: StoredResponse,
    same_responses_provider: impl FnOnce(&StoredResponse) -> bool,
) -> Result<Continuation, GatewayError> {
    if same_responses_provider(&previous) {
        return Ok(Continuation::PassThrough);
    }
    let ancestors = chain(store, telemetry, &caller.scope(), previous_id, previous).await?;
    let mut history: Vec<Value> = Vec::new();
    for (record, items) in ancestors.into_iter().rev() {
        history.extend(items);
        if let Some(output) = record.response.get("output").and_then(Value::as_array) {
            history.extend(output.iter().cloned());
        }
    }
    // An id is the gateway's or another provider's: meaningless upstream. The reasoning items stay: [`drop_reasoning`] takes them
    // out for a provider that cannot take them back.
    for item in &mut history {
        if let Value::Object(object) = item {
            object.shift_remove("id");
        }
    }
    match request.remove("input") {
        Some(Value::String(text)) => history.push(json!({
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": text}],
        })),
        Some(Value::Array(items)) => history.extend(items),
        _ => {}
    }
    request.insert("input".to_owned(), Value::Array(history));
    request.remove("previous_response_id");
    Ok(Continuation::Emulated)
}

/// Take the `reasoning` items out of the request's `input`: they are tied to the provider that wrote them, and only a wire that
/// takes the reasoning back as text ([`crate::provider_deepinfra`]) can use them.
pub(crate) fn drop_reasoning(request: &mut Map<String, Value>) {
    if let Some(Value::Array(items)) = request.get_mut("input") {
        items.retain(|item| item.get("type").and_then(Value::as_str) != Some("reasoning"));
    }
}

/// Put the `system` and `developer` messages of the request's `input` in its `instructions`, in order. A message with a part
/// that is not text stays where it is: nothing the caller sent is lost.
pub(crate) fn one_system_text(request: &mut Map<String, Value>) {
    let mut texts: Vec<String> = Vec::new();
    if let Some(Value::Array(items)) = request.get_mut("input") {
        items.retain(|item| match system_text(item) {
            Some(text) => {
                texts.extend(text);
                false
            }
            None => true,
        });
    }
    if texts.is_empty() {
        return;
    }
    if let Some(first) = request.get("instructions").and_then(Value::as_str)
        && !first.is_empty()
    {
        texts.insert(0, first.to_owned());
    }
    request.insert("instructions".to_owned(), json!(texts.join("\n\n")));
}

/// Put the text of each `reasoning` item of the request's `input` in its `content`, the only place llama.cpp reads it (it refuses
/// an item without one). An item that has it there stays as it is; one with no readable text (encrypted, say) is taken out.
pub(crate) fn reasoning_in_content(request: &mut Map<String, Value>) {
    let Some(Value::Array(items)) = request.get_mut("input") else {
        return;
    };
    items.retain_mut(|item| {
        if item.get("type").and_then(Value::as_str) != Some("reasoning")
            || item
                .pointer("/content/0/text")
                .is_some_and(Value::is_string)
        {
            return true;
        }
        let text = crate::chat::reasoning_item_text(item);
        if text.is_empty() {
            return false;
        }
        item["content"] = json!([{"type": "reasoning_text", "text": text}]);
        true
    });
}

/// The texts of a `system` or `developer` message; `None` for any other item, and for one that holds more than text.
fn system_text(item: &Value) -> Option<Vec<String>> {
    if !matches!(
        item.get("role").and_then(Value::as_str),
        Some("system" | "developer")
    ) {
        return None;
    }
    match item.get("content")? {
        Value::String(text) => Some(vec![text.clone()]),
        Value::Array(parts) => parts
            .iter()
            .map(|part| part.get("text").and_then(Value::as_str).map(str::to_owned))
            .collect(),
        _ => None,
    }
}

/// A stored response and its own input items: one link of a chain.
pub(crate) type Link = (StoredResponse, Vec<Value>);

/// The chain that ends with `latest` (the response `id` of `account`), newest first: each response with its input items,
/// back through the id each one continued. A chain with a missing link (expired, deleted), or longer than [`MAX_CHAIN`],
/// is not a history: the caller hears `response_not_found` for `id`, as for an unknown id.
///
/// # Errors
/// [`GatewayError::ResponseNotFound`] for a broken or too long chain; [`GatewayError::ResponseStoreUnavailable`] when the
/// store did not answer.
pub(crate) async fn chain(
    store: &dyn ResponseStore,
    telemetry: &Telemetry,
    account: &str,
    id: &str,
    latest: StoredResponse,
) -> Result<Vec<Link>, GatewayError> {
    let unavailable = |_: StoreError| {
        telemetry.response_store_failure("get");
        GatewayError::ResponseStoreUnavailable
    };
    let not_found = || GatewayError::ResponseNotFound(id.to_owned());
    // Each response keeps only its own input items, so the history is every ancestor's input and output.
    let mut links = Vec::new();
    let mut cursor = Some((id.to_owned(), latest));
    while let Some((at, record)) = cursor {
        let items = store
            .input_items(account, &at)
            .await
            .map_err(unavailable)?
            .ok_or_else(not_found)?;
        let next = record.previous.clone();
        links.push((record, items));
        cursor = match next {
            None => None,
            Some(_) if links.len() >= MAX_CHAIN => return Err(not_found()),
            Some(next) if !valid_response_id(&next) => return Err(not_found()),
            Some(next) => {
                let record = store
                    .get(account, &next)
                    .await
                    .map_err(unavailable)?
                    .ok_or_else(not_found)?;
                Some((next, record))
            }
        };
    }
    Ok(links)
}

// ---- the reads ----

/// The query's pairs, decoded.
pub(crate) fn query_pairs(raw: Option<&str>) -> Vec<(String, String)> {
    let Some(raw) = raw.filter(|q| !q.is_empty()) else {
        return Vec::new();
    };
    reqwest::Url::parse(&format!("http://gateway.invalid/?{raw}"))
        .map(|url| {
            url.query_pairs()
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn param<'a>(pairs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    pairs
        .iter()
        .rev()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

/// The caller and the store of a read: `401` without a caller, then `501` without a store.
pub(crate) async fn reader(
    gateway: &Arc<Gateway>,
    headers: &HeaderMap,
    signed: Option<Extension<SignedCall>>,
) -> Result<(Caller, Arc<dyn ResponseStore>), GatewayError> {
    let caller = caller_of(gateway, headers, signed.map(|Extension(call)| call)).await?;
    let store = gateway
        .responses
        .clone()
        .ok_or(GatewayError::ResponseStoreDisabled)?;
    Ok((caller, store))
}

fn unavailable(gateway: &Gateway, operation: &'static str) -> GatewayError {
    gateway.telemetry.response_store_failure(operation);
    GatewayError::ResponseStoreUnavailable
}

/// `GET {openai}/responses/{response_id}`: the stored object. `include[]` and `include_obfuscation` are accepted and
/// ignored. `stream=true` replays and follows the event log of a background response, from `starting_after` (ADR-AG-0001,
/// decision 7); any other response answers 400 `stream_not_supported`.
pub(crate) async fn retrieve(
    State(gateway): State<Arc<Gateway>>,
    signed: Option<Extension<SignedCall>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
) -> Response {
    match retrieve_inner(&gateway, &headers, signed, &id, query.as_deref()).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn retrieve_inner(
    gateway: &Arc<Gateway>,
    headers: &HeaderMap,
    signed: Option<Extension<SignedCall>>,
    id: &str,
    query: Option<&str>,
) -> Result<Response, GatewayError> {
    let (caller, store) = reader(gateway, headers, signed).await?;
    let pairs = query_pairs(query);
    let stream = match param(&pairs, "stream") {
        None | Some("false") => false,
        Some("true") => true,
        Some(_) => {
            return Err(GatewayError::InvalidQuery {
                param: "stream",
                expected: "`true` or `false`",
            });
        }
    };
    let from = match param(&pairs, "starting_after") {
        None => 0,
        Some(text) => text
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_add(1))
            .ok_or(GatewayError::InvalidQuery {
                param: "starting_after",
                expected: "a whole number, the sequence number of the last event already seen",
            })?,
    };
    if !valid_response_id(id) {
        return Err(GatewayError::ResponseNotFound(id.to_owned()));
    }
    let stored = store
        .get(&caller.scope(), id)
        .await
        .map_err(|_| unavailable(gateway, "get"))?
        .ok_or_else(|| GatewayError::ResponseNotFound(id.to_owned()))?;
    let settings = gateway.background.settings();
    let stored =
        crate::background::current(store.as_ref(), settings, &caller.scope(), id, stored).await;
    if !stream {
        return Ok(Json(stored.response).into_response());
    }
    if !stored.background {
        return Err(GatewayError::StreamNotSupported);
    }
    Ok(crate::background::follow(
        store,
        gateway.telemetry.clone(),
        settings,
        caller.scope(),
        id.to_owned(),
        from,
    ))
}

/// `DELETE {openai}/responses/{response_id}`: the stored response and its input items go, then (best effort, from a task of
/// its own) the provider that holds the response is asked to delete it too.
pub(crate) async fn delete(
    State(gateway): State<Arc<Gateway>>,
    signed: Option<Extension<SignedCall>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    match delete_inner(&gateway, &headers, signed, &id).await {
        Ok(body) => Json(body).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn delete_inner(
    gateway: &Arc<Gateway>,
    headers: &HeaderMap,
    signed: Option<Extension<SignedCall>>,
    id: &str,
) -> Result<Value, GatewayError> {
    let (caller, store) = reader(gateway, headers, signed).await?;
    if !valid_response_id(id) {
        return Err(GatewayError::ResponseNotFound(id.to_owned()));
    }
    let stored = store
        .get(&caller.scope(), id)
        .await
        .map_err(|_| unavailable(gateway, "get"))?
        .ok_or_else(|| GatewayError::ResponseNotFound(id.to_owned()))?;
    let existed = store
        .delete(&caller.scope(), id)
        .await
        .map_err(|_| unavailable(gateway, "delete"))?;
    if !existed {
        return Err(GatewayError::ResponseNotFound(id.to_owned()));
    }
    if let Some(provider) = gateway
        .providers
        .get(&stored.provider)
        .filter(|provider| provider.keeps_responses())
        .cloned()
        && let Ok(runtime) = tokio::runtime::Handle::try_current()
    {
        let telemetry = gateway.telemetry.clone();
        let id = id.to_owned();
        runtime.spawn(async move {
            if provider.delete_response(&id).await.is_err() {
                telemetry.response_upstream_delete_failure();
                tracing::warn!(
                    provider = provider.id(),
                    "the provider did not delete a response the gateway deleted"
                );
            }
        });
    }
    Ok(json!({"id": id, "object": "response", "deleted": true}))
}

/// The most items a page holds, and its default.
const MAX_LIMIT: usize = 100;
const DEFAULT_LIMIT: usize = 20;

/// `GET {openai}/responses/{response_id}/input_items`: OpenAI's list object, `after`, `limit` (1 to 100, default 20), `order`
/// (`asc` or `desc`, default `desc`). `include[]` is accepted and ignored.
pub(crate) async fn input_items(
    State(gateway): State<Arc<Gateway>>,
    signed: Option<Extension<SignedCall>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
) -> Response {
    match input_items_inner(&gateway, &headers, signed, &id, query.as_deref()).await {
        Ok(body) => Json(body).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn input_items_inner(
    gateway: &Arc<Gateway>,
    headers: &HeaderMap,
    signed: Option<Extension<SignedCall>>,
    id: &str,
    query: Option<&str>,
) -> Result<Value, GatewayError> {
    let (caller, store) = reader(gateway, headers, signed).await?;
    let pairs = query_pairs(query);
    let limit = match param(&pairs, "limit") {
        None => DEFAULT_LIMIT,
        Some(text) => text
            .parse::<usize>()
            .ok()
            .filter(|n| (1..=MAX_LIMIT).contains(n))
            .ok_or(GatewayError::InvalidQuery {
                param: "limit",
                expected: "a whole number from 1 to 100",
            })?,
    };
    let descending = match param(&pairs, "order") {
        None | Some("desc") => true,
        Some("asc") => false,
        Some(_) => {
            return Err(GatewayError::InvalidQuery {
                param: "order",
                expected: "`asc` or `desc`",
            });
        }
    };
    if !valid_response_id(id) {
        return Err(GatewayError::ResponseNotFound(id.to_owned()));
    }
    let mut items = store
        .input_items(&caller.scope(), id)
        .await
        .map_err(|_| unavailable(gateway, "get"))?
        .ok_or_else(|| GatewayError::ResponseNotFound(id.to_owned()))?;
    if descending {
        items.reverse();
    }
    let start = match param(&pairs, "after") {
        None => 0,
        Some(after) => {
            items
                .iter()
                .position(|item| item.get("id").and_then(Value::as_str) == Some(after))
                .ok_or(GatewayError::InvalidQuery {
                    param: "after",
                    expected: "the id of an input item of this response",
                })?
                + 1
        }
    };
    let rest = items.split_off(start.min(items.len()));
    let has_more = rest.len() > limit;
    let page: Vec<Value> = rest.into_iter().take(limit).collect();
    let id_of = |item: Option<&Value>| {
        item.and_then(|i| i.get("id"))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let (first_id, last_id) = (id_of(page.first()), id_of(page.last()));
    Ok(json!({
        "object": "list",
        "data": page,
        "first_id": first_id,
        "last_id": last_id,
        "has_more": has_more,
    }))
}

/// The input of a create as items, for the store: see [`normalise_input`].
pub(crate) fn input_items_of(request: &Map<String, Value>) -> Vec<Value> {
    normalise_input(request.get("input"))
}
