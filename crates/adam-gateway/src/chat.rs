//! The Chat Completions wire, toward a provider (ADR-0058, amended 2026-12-02): the three translations at the
//! edge of the gateway. A Responses request becomes a Chat Completions request; the provider's chunk stream
//! becomes the gateway's [`Event`]s; the events become the Responses SSE stream (or the whole Responses
//! object) the front door answers with. Nothing translates one provider wire to another directly.
//!
//! This module is the shared library below the adapters (ADR-AG-0005, decision 2): the request every provider takes
//! ([`base_chat_request`]), the chunk decoder ([`ChatDecoder`]) and the Responses rendering ([`ResponsesRenderer`]). What
//! one provider does differently is its [`ChatAdapter`]: `provider_deepinfra`, `provider_openrouter`, `provider_fireworks`,
//! `provider_together` and `provider_mistral`. [`SelfHosted`] is the `chat_completions` wire, for a self-hosted server,
//! whose differences stay in its `chat` block ([`ChatFlavour`]).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

use crate::event::{Chunk, Ending, Event, WireDecoder};
use crate::provider::UpstreamWire;
use crate::tokens::{ResponseMeta, Usage};

/// How a provider takes the reasoning effort.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningParam {
    /// `reasoning_effort: "high"` (OpenAI, DeepInfra, Fireworks, llama.cpp, Mistral).
    #[default]
    ReasoningEffort,
    /// `reasoning: {"effort": "high"}` (OpenRouter).
    ReasoningObject,
    /// The provider takes none: the effort is dropped.
    None,
}

/// How a provider names the output limit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MaxTokensParam {
    /// `max_tokens`, which every provider read accepts.
    #[default]
    MaxTokens,
    /// `max_completion_tokens` (OpenAI's own reasoning models need it).
    MaxCompletionTokens,
}

/// What differs between providers that speak Chat Completions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChatFlavour {
    /// How the effort goes.
    pub reasoning: ReasoningParam,
    /// The limit's name.
    pub max_tokens: MaxTokensParam,
    /// Whether to send `stream_options.include_usage` (OpenAI and llama.cpp need it; whether the others
    /// accept it is *unverified*, so it is configurable).
    pub include_usage: bool,
}

impl Default for ChatFlavour {
    fn default() -> Self {
        Self {
            reasoning: ReasoningParam::default(),
            max_tokens: MaxTokensParam::default(),
            include_usage: true,
        }
    }
}

/// A Responses request the provider's wire cannot carry. Names no value.
pub type Unsupported = &'static str;

fn content_text(parts: &[Value]) -> Result<Value, Unsupported> {
    let mut texts = Vec::new();
    let mut out = Vec::new();
    for part in parts {
        match part.get("type").and_then(Value::as_str) {
            Some("input_text" | "output_text" | "text") => {
                let text = part.get("text").and_then(Value::as_str).unwrap_or("");
                texts.push(text.to_owned());
                out.push(json!({"type": "text", "text": text}));
            }
            Some("input_image") => {
                let url = part
                    .get("image_url")
                    .and_then(Value::as_str)
                    .ok_or("an input_image without an image_url")?;
                out.push(json!({"type": "image_url", "image_url": {"url": url}}));
            }
            _ => return Err("an input content part this provider's wire cannot carry"),
        }
    }
    // Text only is a plain string: the widest-accepted form.
    if out.len() == texts.len() {
        Ok(Value::String(texts.join("")))
    } else {
        Ok(Value::Array(out))
    }
}

/// A Responses request as a self-hosted server's Chat Completions request (always streamed: the gateway collects the
/// stream for a caller that did not ask for one): [`base_chat_request`] and the [`ChatFlavour`]'s names for the effort,
/// the output limit and the usage option.
///
/// # Errors
/// [`Unsupported`] for what Chat Completions has no place for: server-held state, hosted tools, odd parts.
pub fn to_chat_request(
    body: &Map<String, Value>,
    flavour: ChatFlavour,
) -> Result<Value, Unsupported> {
    let mut out = base_chat_request(body)?;
    if flavour.include_usage {
        out.insert("stream_options".into(), json!({"include_usage": true}));
    }
    if let Some(limit) = max_output_tokens(body) {
        let name = match flavour.max_tokens {
            MaxTokensParam::MaxTokens => "max_tokens",
            MaxTokensParam::MaxCompletionTokens => "max_completion_tokens",
        };
        out.insert(name.into(), limit);
    }
    if let Some(effort) = reasoning_effort(body) {
        match flavour.reasoning {
            ReasoningParam::ReasoningEffort => {
                out.insert("reasoning_effort".into(), json!(effort));
            }
            ReasoningParam::ReasoningObject => {
                out.insert("reasoning".into(), json!({"effort": effort}));
            }
            ReasoningParam::None => {}
        }
    }
    Ok(Value::Object(out))
}

/// The create's `max_output_tokens`, when it sets one.
#[must_use]
pub fn max_output_tokens(body: &Map<String, Value>) -> Option<Value> {
    body.get("max_output_tokens")
        .filter(|v| !v.is_null())
        .cloned()
}

/// The create's `reasoning.effort`, when it sets one.
#[must_use]
pub fn reasoning_effort(body: &Map<String, Value>) -> Option<&str> {
    body.get("reasoning")
        .and_then(|r| r.get("effort"))
        .and_then(Value::as_str)
}

/// What every Chat Completions request has, whoever serves it (ADR-AG-0005, decision 2): the model, the messages, the
/// stream switch, `temperature`, `top_p`, `parallel_tool_calls`, the function tools, `tool_choice` and
/// `response_format`. The output limit, the reasoning effort and the stream's usage option are named differently by
/// each provider, so its adapter adds them.
///
/// # Errors
/// [`Unsupported`] for what Chat Completions has no place for: server-held state, hosted tools, odd parts.
pub fn base_chat_request(body: &Map<String, Value>) -> Result<Map<String, Value>, Unsupported> {
    chat_request(body, None)
}

/// A tool's result as Chat Completions carries it: the text of the `tool` message, and the images, which that message has no
/// place for (a `tool` message holds text only).
struct ToolResult {
    text: String,
    images: Vec<Value>,
}

/// Whether a `function_call_output`'s list is a list of content parts, and not a tool's own JSON.
pub(crate) fn is_content(parts: &[Value]) -> bool {
    !parts.is_empty()
        && parts.iter().all(|part| {
            matches!(
                part.get("type").and_then(Value::as_str),
                Some("input_text" | "output_text" | "text" | "input_image" | "input_file")
            )
        })
}

/// A `function_call_output`'s `output`: a string, a list of content parts, or a tool's own JSON, which goes as it is written.
/// The bytes of an image never go as text: the model would read base64, and the person would pay for each of its tokens.
fn tool_result(output: Option<&Value>) -> Result<ToolResult, Unsupported> {
    let parts = match output {
        Some(Value::Array(parts)) if is_content(parts) => parts,
        other => {
            let text = match other {
                Some(Value::String(text)) => text.clone(),
                Some(other) => other.to_string(),
                None => String::new(),
            };
            return Ok(ToolResult {
                text,
                images: Vec::new(),
            });
        }
    };
    let mut lines = Vec::new();
    let mut images = Vec::new();
    for part in parts {
        match content_text(std::slice::from_ref(part))? {
            Value::String(text) => lines.push(text),
            Value::Array(image) => images.extend(image),
            _ => {}
        }
    }
    match images.len() {
        0 => {}
        1 => lines.push("[1 image, in the next user message]".to_owned()),
        n => lines.push(format!("[{n} images, in the next user message]")),
    }
    Ok(ToolResult {
        text: lines.join("\n"),
        images,
    })
}

/// The images of a batch of tool results, as one `user` message after the batch.
fn flush_tool_images(images: &mut Vec<Value>, messages: &mut Vec<Value>) {
    if !images.is_empty() {
        messages.push(json!({"role": "user", "content": std::mem::take(images)}));
    }
}

/// The text of a Responses `reasoning` item: its summary parts, else its content parts, joined.
pub(crate) fn reasoning_item_text(item: &Value) -> String {
    ["summary", "content"]
        .iter()
        .find_map(|key| {
            let text: String = item
                .get(*key)
                .and_then(Value::as_array)?
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect();
            (!text.is_empty()).then_some(text)
        })
        .unwrap_or_default()
}

/// [`base_chat_request`] for a provider that wants the model's earlier reasoning sent back: each `reasoning` item of the
/// history goes on the assistant message that follows it, under `reasoning_key` (DeepSeek models refuse a request that
/// carries `tools` when an earlier assistant turn has no `reasoning_content`).
///
/// # Errors
/// [`Unsupported`] for what Chat Completions has no place for: server-held state, hosted tools, odd parts.
pub fn base_chat_request_replaying_reasoning(
    body: &Map<String, Value>,
    reasoning_key: &'static str,
) -> Result<Map<String, Value>, Unsupported> {
    chat_request(body, Some(reasoning_key))
}

/// A create whose `tool_choice` is `allowed_tools`, as the same create with only those tools and the choice's own `mode`
/// (`auto` or `required`); any other create as it is. The other providers' wires have no such choice, and a tool that is
/// not sent cannot be called, so the restriction holds. With no tool left, `auto` sends neither tools nor a choice.
///
/// # Errors
/// [`Unsupported`] for a mode or an entry the gateway does not know, and for `required` with no tool left.
pub fn narrow_to_allowed_tools(
    body: &Map<String, Value>,
) -> Result<Cow<'_, Map<String, Value>>, Unsupported> {
    let Some(choice) = body
        .get("tool_choice")
        .filter(|choice| choice.get("type").and_then(Value::as_str) == Some("allowed_tools"))
    else {
        return Ok(Cow::Borrowed(body));
    };
    let mode = choice
        .get("mode")
        .and_then(Value::as_str)
        .filter(|mode| matches!(*mode, "auto" | "required"))
        .ok_or("an allowed_tools choice whose mode is not `auto` or `required`")?;
    let names = choice
        .get("tools")
        .and_then(Value::as_array)
        .ok_or("an allowed_tools choice with no list of tools")?
        .iter()
        .map(|entry| {
            (entry.get("type").and_then(Value::as_str) == Some("function"))
                .then(|| entry.get("name").and_then(Value::as_str))
                .flatten()
                .ok_or("an allowed_tools entry that is not a named function")
        })
        .collect::<Result<BTreeSet<&str>, Unsupported>>()?;
    let tools: Vec<Value> = body
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|tool| {
            // A hosted tool stays, so the wire refuses it by name like in any other create.
            tool.get("type").and_then(Value::as_str) != Some("function")
                || tool
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| names.contains(name))
        })
        .cloned()
        .collect();
    let mut narrowed = body.clone();
    if tools.is_empty() {
        if mode == "required" {
            return Err(
                "an allowed_tools choice that requires a call and allows no tool of the request",
            );
        }
        narrowed.remove("tools");
        narrowed.remove("tool_choice");
    } else {
        narrowed.insert("tools".into(), Value::Array(tools));
        narrowed.insert("tool_choice".into(), json!(mode));
    }
    Ok(Cow::Owned(narrowed))
}

/// The most characters a Chat Completions function name has (OpenAI's reference; what the other providers take is
/// *unverified*).
const MAX_FUNCTION_NAME: usize = 64;

/// The Responses namespace whose tools are plain functions (Codex's `DEFAULT_FUNCTION_NAMESPACE`, read in its source at
/// 0.180.0).
const PLAIN_NAMESPACE: &str = "functions";

/// The Chat Completions name of a function in a Responses `namespace`, which that wire has no place for:
/// `{namespace}__{name}`, cut and closed with a hash of the whole when it is too long. The same pair always has the same name.
fn function_name(namespace: Option<&str>, name: &str) -> String {
    let Some(namespace) = namespace.filter(|n| !n.is_empty() && *n != PLAIN_NAMESPACE) else {
        return name.to_owned();
    };
    let whole = format!("{namespace}__{name}");
    if whole.len() <= MAX_FUNCTION_NAME {
        return whole;
    }
    let hash = hex::encode(&Sha256::digest(whole.as_bytes())[..4]);
    let kept: String = whole
        .chars()
        .filter(char::is_ascii)
        .take(MAX_FUNCTION_NAME - hash.len() - 1)
        .collect();
    format!("{kept}_{hash}")
}

/// The name a Responses object (a `function_call` item, a `tool_choice`) gives its function, as Chat Completions has it.
fn function_name_of(item: &Value) -> Value {
    let field = |key: &str| item.get(key).and_then(Value::as_str);
    field("name").map_or(Value::Null, |name| {
        json!(function_name(field("namespace"), name))
    })
}

/// The function tools of a create, in order, each with the namespace it is in.
///
/// # Errors
/// [`Unsupported`] for a tool that is not a function, alone or in a namespace.
fn function_tools(tools: &[Value]) -> Result<Vec<(Option<&str>, &Value)>, Unsupported> {
    const HOSTED: Unsupported = "a hosted tool (only function tools cross to Chat Completions)";
    let kind = |tool: &Value| tool.get("type").and_then(Value::as_str).map(str::to_owned);
    let mut functions = Vec::new();
    for tool in tools {
        match kind(tool).as_deref() {
            Some("function") => functions.push((None, tool)),
            Some("namespace") => {
                let name = tool
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or("a tool namespace without a name")?;
                for member in tool
                    .get("tools")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if kind(member).as_deref() != Some("function") {
                        return Err(HOSTED);
                    }
                    functions.push((Some(name), member));
                }
            }
            _ => return Err(HOSTED),
        }
    }
    Ok(functions)
}

fn chat_request(
    body: &Map<String, Value>,
    reasoning_key: Option<&'static str>,
) -> Result<Map<String, Value>, Unsupported> {
    let body = &*narrow_to_allowed_tools(body)?;
    // Reasoning waiting for the assistant message it belongs to.
    let mut pending = String::new();
    let give_reasoning = |message: &mut Value, pending: &mut String| {
        if let Some(key) = reasoning_key
            && !pending.is_empty()
        {
            let text = std::mem::take(pending);
            let joined = match message.get(key).and_then(Value::as_str) {
                Some(earlier) => format!("{earlier}{text}"),
                None => text,
            };
            message[key] = Value::String(joined);
        }
    };
    for key in ["previous_response_id", "conversation", "background"] {
        if body
            .get(key)
            .is_some_and(|v| !v.is_null() && *v != json!(false))
        {
            return Err(
                "server-held state (`previous_response_id`, `conversation`, `background`) needs a Responses upstream",
            );
        }
    }
    let mut messages: Vec<Value> = Vec::new();
    // The images of the tool results read so far. The results of one batch of calls must follow each other, so the images wait
    // for the item after the last of them.
    let mut tool_images: Vec<Value> = Vec::new();
    if let Some(text) = body.get("instructions").and_then(Value::as_str) {
        messages.push(json!({"role": "system", "content": text}));
    }
    match body.get("input") {
        Some(Value::String(text)) => messages.push(json!({"role": "user", "content": text})),
        Some(Value::Array(items)) => {
            for item in items {
                let kind = item
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("message");
                if kind != "function_call_output" {
                    flush_tool_images(&mut tool_images, &mut messages);
                }
                match kind {
                    "message" => {
                        let role = match item.get("role").and_then(Value::as_str) {
                            Some("developer") => "system",
                            Some(role @ ("user" | "assistant" | "system")) => role,
                            _ => return Err("a message with no usable role"),
                        };
                        let content = match item.get("content") {
                            Some(Value::String(text)) => Value::String(text.clone()),
                            Some(Value::Array(parts)) => content_text(parts)?,
                            _ => return Err("a message with no content"),
                        };
                        let mut message = json!({"role": role, "content": content});
                        if role == "assistant" {
                            give_reasoning(&mut message, &mut pending);
                        } else {
                            pending.clear();
                        }
                        messages.push(message);
                    }
                    "function_call" => {
                        let call = json!({
                            "id": item.get("call_id").cloned().unwrap_or(Value::Null),
                            "type": "function",
                            "function": {
                                "name": function_name_of(item),
                                "arguments": item.get("arguments").cloned().unwrap_or_else(|| json!("{}")),
                            }
                        });
                        // A turn's text and its calls are one assistant message, as the model wrote them. A call the model
                        // reasoned about after the text is a step of its own, with that reasoning on it.
                        if let Some(last) = messages.last_mut()
                            && last["role"] == "assistant"
                            && (last.get("tool_calls").is_some() || pending.is_empty())
                        {
                            match last.get_mut("tool_calls").and_then(Value::as_array_mut) {
                                Some(calls) => calls.push(call),
                                None => last["tool_calls"] = json!([call]),
                            }
                            give_reasoning(last, &mut pending);
                        } else {
                            let mut message =
                                json!({"role": "assistant", "content": null, "tool_calls": [call]});
                            give_reasoning(&mut message, &mut pending);
                            messages.push(message);
                        }
                    }
                    "function_call_output" => {
                        let result = tool_result(item.get("output"))?;
                        if !result.images.is_empty() {
                            let call = item.get("call_id").and_then(Value::as_str).unwrap_or("");
                            tool_images.push(json!({"type": "text", "text": format!("[returned by tool call {call}]")}));
                            tool_images.extend(result.images);
                        }
                        messages.push(json!({
                            "role": "tool",
                            "tool_call_id": item.get("call_id").cloned().unwrap_or(Value::Null),
                            "content": result.text,
                        }));
                    }
                    // Kept only for a provider that takes it back ([`base_chat_request_replaying_reasoning`]).
                    "reasoning" => {
                        if reasoning_key.is_some() {
                            pending.push_str(&reasoning_item_text(item));
                        }
                    }
                    _ => return Err("an input item this provider's wire cannot carry"),
                }
            }
            flush_tool_images(&mut tool_images, &mut messages);
        }
        _ => return Err("`input` is missing"),
    }

    let mut out = Map::new();
    out.insert(
        "model".into(),
        body.get("model").cloned().unwrap_or(Value::Null),
    );
    out.insert("messages".into(), Value::Array(messages));
    out.insert("stream".into(), Value::Bool(true));
    for key in ["temperature", "top_p", "parallel_tool_calls"] {
        if let Some(value) = body.get(key).filter(|v| !v.is_null()) {
            out.insert(key.into(), value.clone());
        }
    }
    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        let mut converted = Vec::new();
        let mut names = BTreeSet::new();
        for (namespace, tool) in function_tools(tools)? {
            let mut function = Map::new();
            if let Some(name) = tool.get("name").and_then(Value::as_str) {
                let name = function_name(namespace, name);
                if namespace.is_some() && names.contains(&name) {
                    return Err("two tools whose names are one name on this provider's wire");
                }
                function.insert("name".into(), json!(name));
                names.insert(name);
            }
            for key in ["description", "parameters", "strict"] {
                if let Some(value) = tool.get(key) {
                    function.insert(key.into(), value.clone());
                }
            }
            converted.push(json!({"type": "function", "function": function}));
        }
        if !converted.is_empty() {
            out.insert("tools".into(), Value::Array(converted));
        }
    }
    match body.get("tool_choice") {
        Some(Value::String(choice)) => {
            out.insert("tool_choice".into(), json!(choice));
        }
        Some(Value::Object(choice))
            if choice.get("type").and_then(Value::as_str) == Some("function") =>
        {
            out.insert(
                "tool_choice".into(),
                json!({"type": "function", "function": {"name": function_name_of(&Value::Object(choice.clone()))}}),
            );
        }
        Some(Value::Null) | None => {}
        Some(_) => return Err("a tool_choice this provider's wire cannot carry"),
    }
    if let Some(format) = body.get("text").and_then(|t| t.get("format")) {
        match format.get("type").and_then(Value::as_str) {
            Some("json_object") => {
                out.insert("response_format".into(), json!({"type": "json_object"}));
            }
            Some("json_schema") => {
                let mut schema = Map::new();
                for key in ["name", "schema", "strict", "description"] {
                    if let Some(value) = format.get(key) {
                        schema.insert(key.into(), value.clone());
                    }
                }
                out.insert(
                    "response_format".into(),
                    json!({"type": "json_schema", "json_schema": schema}),
                );
            }
            _ => {}
        }
    }
    Ok(out)
}

#[derive(Default)]
struct PendingCall {
    id: String,
    name: String,
    arguments: String,
    /// The arguments came as one JSON object (Mistral): nothing is appended to them or replaces them.
    whole: bool,
}

/// How an answer ended, as a provider's finish reason says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Finish {
    /// It ended, this way.
    Ended(Ending),
    /// The provider failed it.
    Failed,
}

/// One upstream wire's Chat Completions dialect (ADR-AG-0005): how a Responses create becomes its request, how its chunks
/// read, how its usage, finish reasons and error bodies read. The common code ([`base_chat_request`], [`ChatDecoder`],
/// [`ResponsesRenderer`]) stays below the adapters; what differs lives in the adapter, never in configuration.
///
/// The default methods are OpenAI's Chat Completions as its reference documents it.
pub trait ChatAdapter: Clone + Send + Sync + 'static {
    /// The wire, `providers[].upstreamWire`.
    fn wire(&self) -> UpstreamWire;

    /// A Responses create as this provider's request.
    ///
    /// # Errors
    /// [`Unsupported`] for what the provider's wire cannot carry.
    fn request(&self, body: &Map<String, Value>) -> Result<Value, Unsupported>;

    /// The answer text and the reasoning text of one chunk's `delta`, as events, in order.
    fn delta_text(&self, delta: &Value, events: &mut Vec<Event>);

    /// The finish reason a chunk carries, when it carries one.
    fn finish_reason(&self, chunk: &Value) -> Option<String> {
        first_choice(chunk)
            .and_then(|c| c.get("finish_reason"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    /// What a finish reason means, and the name the telemetry records for it (`gen_ai.response.finish_reasons`).
    fn finish(&self, reason: &str) -> (Finish, &'static str) {
        match reason {
            "stop" => (Finish::Ended(Ending::Completed), "stop"),
            "tool_calls" => (Finish::Ended(Ending::Completed), "tool_calls"),
            "length" => (Finish::Ended(Ending::Length), "length"),
            "content_filter" => (Finish::Ended(Ending::Incomplete), "content_filter"),
            _ => (Finish::Ended(Ending::Incomplete), "incomplete"),
        }
    }

    /// The `usage` object of a chunk.
    fn usage(&self, usage: &Value) -> Option<Usage> {
        Usage::from_chat(usage)
    }

    /// Whether the provider counts while it generates, each count for the whole answer so far. Such a count is told as
    /// [`Event::Progress`], so an answer the caller leaves is metered (ADR-0058, decision 6).
    fn counts_as_it_goes(&self) -> bool {
        false
    }

    /// Whether a chunk reports that the answer failed after the `200` (a top-level `error` object).
    fn failed(&self, chunk: &Value) -> bool {
        chunk.get("error").is_some_and(Value::is_object)
    }

    /// Whether a tool call's `arguments` may come as a JSON object, and two calls may both say `index: 0` (Mistral's
    /// schema). Otherwise `index` alone tells the calls apart and `arguments` is a string, as in OpenAI's.
    fn loose_tool_calls(&self) -> bool {
        false
    }

    /// The provider's error answer (a status other than 2xx) as OpenAI's error body, `{"error": {"message", "type",
    /// "param", "code"}}`, the shape the Responses front door speaks. `None` passes the body on as it came.
    fn error_body(&self, _status: u16, _body: &[u8]) -> Option<Value> {
        None
    }
}

/// The first choice of a chunk.
#[must_use]
pub fn first_choice(chunk: &Value) -> Option<&Value> {
    chunk.get("choices").and_then(|c| c.get(0))
}

/// `delta.content` when it is a string.
pub fn push_text(delta: &Value, events: &mut Vec<Event>) {
    if let Some(Value::String(text)) = delta.get("content")
        && !text.is_empty()
    {
        events.push(Event::Text(text.clone()));
    }
}

/// `delta.content` as Mistral's array of typed chunks: `text` (answer text) and `thinking` (reasoning, a string or a list
/// of `text` chunks).
pub fn push_typed_content(parts: &[Value], events: &mut Vec<Event>) {
    for part in parts {
        match part.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = part
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|t| !t.is_empty())
                {
                    events.push(Event::Text(text.to_owned()));
                }
            }
            Some("thinking") => match part.get("thinking") {
                Some(Value::String(text)) if !text.is_empty() => {
                    events.push(Event::Reasoning(text.clone()));
                }
                Some(Value::Array(pieces)) => {
                    for piece in pieces {
                        if let Some(text) = piece
                            .get("text")
                            .and_then(Value::as_str)
                            .filter(|t| !t.is_empty())
                        {
                            events.push(Event::Reasoning(text.to_owned()));
                        }
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
}

/// The first of `keys` in `delta` that holds reasoning text. `true` when one did.
pub fn push_reasoning(delta: &Value, keys: &[&str], events: &mut Vec<Event>) -> bool {
    let text = keys.iter().find_map(|k| {
        delta
            .get(*k)
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
    });
    if let Some(text) = text {
        events.push(Event::Reasoning(text.to_owned()));
    }
    text.is_some()
}

/// OpenRouter's `delta.reasoning_details`: the `text` of a `reasoning.text` item and the `summary` of a `reasoning.summary`
/// one. A `reasoning.encrypted` item has neither and adds nothing.
pub fn push_reasoning_details(delta: &Value, events: &mut Vec<Event>) {
    if let Some(details) = delta.get("reasoning_details").and_then(Value::as_array) {
        for item in details {
            let text = item
                .get("text")
                .or_else(|| item.get("summary"))
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty());
            if let Some(text) = text {
                events.push(Event::Reasoning(text.to_owned()));
            }
        }
    }
}

/// The adapter of the `chat_completions` wire: a self-hosted OpenAI-compatible server (llama.cpp, vLLM), with the
/// differences set in its `chat` block ([`ChatFlavour`]). It reads every field the named providers use, so a server
/// that answers like one of them is still read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SelfHosted {
    /// The `chat` block.
    pub flavour: ChatFlavour,
}

impl ChatAdapter for SelfHosted {
    fn wire(&self) -> UpstreamWire {
        UpstreamWire::ChatCompletions
    }

    fn request(&self, body: &Map<String, Value>) -> Result<Value, Unsupported> {
        to_chat_request(body, self.flavour)
    }

    fn delta_text(&self, delta: &Value, events: &mut Vec<Event>) {
        match delta.get("content") {
            Some(Value::Array(parts)) => push_typed_content(parts, events),
            _ => push_text(delta, events),
        }
        // Reasoning text: `reasoning_content` (llama.cpp, vLLM) or `reasoning`; `reasoning_details` beside a `reasoning`
        // string is read only when no string came (never twice).
        if !push_reasoning(delta, &["reasoning_content", "reasoning"], events) {
            push_reasoning_details(delta, events);
        }
    }

    fn finish(&self, reason: &str) -> (Finish, &'static str) {
        match reason {
            "error" => (Finish::Failed, "error"),
            "model_length" | "length" => (Finish::Ended(Ending::Length), "length"),
            "stop" => (Finish::Ended(Ending::Completed), "stop"),
            "tool_calls" => (Finish::Ended(Ending::Completed), "tool_calls"),
            "function_call" => (Finish::Ended(Ending::Completed), "incomplete"),
            "content_filter" => (Finish::Ended(Ending::Incomplete), "content_filter"),
            _ => (Finish::Ended(Ending::Incomplete), "incomplete"),
        }
    }

    fn loose_tool_calls(&self) -> bool {
        true
    }
}

/// Reads a Chat Completions chunk stream into [`Event`]s, the way adapter `A` says. Holds one answer's state: the tool
/// calls still being assembled, the finish reason, the usage.
pub struct ChatDecoder<A: ChatAdapter = SelfHosted> {
    adapter: A,
    started: bool,
    id: Option<String>,
    model: Option<String>,
    tier: Option<String>,
    calls: BTreeMap<u64, PendingCall>,
    finish: Option<String>,
    usage: Option<Usage>,
    done: bool,
}

fn short(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|v| v.len() <= 256)
        .map(str::to_owned)
}

impl ChatDecoder<SelfHosted> {
    /// A decoder of the `chat_completions` wire that has seen nothing.
    #[must_use]
    pub fn new() -> Self {
        Self::with(SelfHosted::default())
    }
}

impl Default for ChatDecoder<SelfHosted> {
    fn default() -> Self {
        Self::new()
    }
}

impl<A: ChatAdapter> ChatDecoder<A> {
    /// A decoder for `adapter`'s wire that has seen nothing.
    #[must_use]
    pub fn with(adapter: A) -> Self {
        Self {
            adapter,
            started: false,
            id: None,
            model: None,
            tier: None,
            calls: BTreeMap::new(),
            finish: None,
            usage: None,
            done: false,
        }
    }

    /// Whether the answer has ended (`Done` or `Failed` was produced).
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// One SSE `data:` payload.
    pub fn feed(&mut self, data: &[u8]) -> Vec<Event> {
        let mut events = Vec::new();
        if self.done {
            return events;
        }
        if data.trim_ascii() == b"[DONE]" {
            self.end(true, &mut events);
            return events;
        }
        let Ok(chunk) = serde_json::from_slice::<Value>(data) else {
            return events;
        };
        if self.adapter.failed(&chunk) {
            self.done = true;
            events.push(Event::Failed {
                meta: ResponseMeta::default(),
            });
            return events;
        }
        self.id = short(chunk.get("id")).or_else(|| self.id.take());
        self.model = short(chunk.get("model")).or_else(|| self.model.take());
        self.tier = short(chunk.get("service_tier")).or_else(|| self.tier.take());
        if !self.started {
            self.started = true;
            events.push(Event::Created {
                id: self.id.clone(),
                created: chunk.get("created").and_then(Value::as_u64),
                meta: ResponseMeta {
                    id: self.id.clone(),
                    model: self.model.clone(),
                    ..ResponseMeta::default()
                },
            });
        }
        if let Some(usage) = chunk
            .get("usage")
            .filter(|u| u.is_object())
            .and_then(|u| self.adapter.usage(u))
        {
            self.usage = Some(usage);
            if self.adapter.counts_as_it_goes() {
                events.push(Event::Progress { usage });
            }
        }
        if let Some(delta) = first_choice(&chunk).and_then(|c| c.get("delta")) {
            self.adapter.delta_text(delta, &mut events);
            self.tool_calls(delta, &mut events);
        }
        if let Some(reason) = self.adapter.finish_reason(&chunk) {
            self.finish = Some(reason);
        }
        events
    }

    fn tool_calls(&mut self, delta: &Value, events: &mut Vec<Event>) {
        let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) else {
            return;
        };
        let loose = self.adapter.loose_tool_calls();
        for (position, call) in calls.iter().enumerate() {
            let mut index = call
                .get("index")
                .and_then(Value::as_u64)
                .unwrap_or(position as u64);
            // Mistral's `index` defaults to 0 and `id` is optional: two calls that both say index 0 are told apart by
            // their ids, never merged into one call with two names.
            if loose
                && let Some(id) = call.get("id").and_then(Value::as_str)
                && self
                    .calls
                    .get(&index)
                    .is_some_and(|held| !held.id.is_empty() && held.id != id)
            {
                index = self.calls.keys().next_back().map_or(0, |last| last + 1);
            }
            let pending = self.calls.entry(index).or_default();
            // `id` and `name` come on the first piece only, `arguments` in pieces.
            if let Some(id) = call.get("id").and_then(Value::as_str) {
                pending.id = id.to_owned();
            }
            if let Some(function) = call.get("function") {
                if let Some(name) = function.get("name").and_then(Value::as_str) {
                    pending.name.push_str(name);
                }
                match function.get("arguments") {
                    Some(Value::String(arguments)) if !pending.whole => {
                        pending.arguments.push_str(arguments);
                        events.push(Event::Held {
                            bytes: arguments.len() as u64,
                        });
                    }
                    // Mistral's schema allows the arguments as a JSON object, not a string. It is taken only as the
                    // first piece of a call, so it never replaces string pieces already held, and string pieces after
                    // it are not appended onto serialized JSON.
                    Some(arguments @ Value::Object(_)) if loose && pending.arguments.is_empty() => {
                        pending.arguments = arguments.to_string();
                        pending.whole = true;
                    }
                    _ => {}
                }
            }
        }
    }

    /// The stream's bytes ended. An answer that had a finish reason ends here even without `[DONE]`;
    /// one that had none was cut, and produces nothing.
    pub fn finish(&mut self) -> Vec<Event> {
        let mut events = Vec::new();
        if !self.done && self.finish.is_some() {
            self.end(false, &mut events);
        }
        events
    }

    fn end(&mut self, explicit: bool, events: &mut Vec<Event>) {
        self.done = true;
        if !self.started {
            // `[DONE]` with nothing before it is not an answer.
            return;
        }
        let reason = self
            .finish
            .clone()
            .or_else(|| explicit.then(|| "stop".to_owned()))
            .unwrap_or_default();
        for call in std::mem::take(&mut self.calls).into_values() {
            events.push(if call.name.is_empty() {
                Event::Malformed
            } else {
                Event::ToolCall {
                    call_id: call.id,
                    name: call.name,
                    arguments: call.arguments,
                }
            });
        }
        let (finish, recorded) = self.adapter.finish(&reason);
        let meta = ResponseMeta {
            usage: self.usage,
            id: self.id.clone(),
            model: self.model.clone(),
            service_tier: self.tier.clone(),
            finish_reasons: vec![recorded.to_owned()],
            billing_id: None,
        };
        events.push(match finish {
            Finish::Failed => Event::Failed { meta },
            Finish::Ended(ending) => Event::Done { ending, meta },
        });
    }
}

impl<A: ChatAdapter> WireDecoder for ChatDecoder<A> {
    fn feed(&mut self, data: &[u8]) -> Vec<Event> {
        Self::feed(self, data)
    }
    fn finish(&mut self) -> Vec<Event> {
        Self::finish(self)
    }
    fn is_done(&self) -> bool {
        Self::is_done(self)
    }
}

/// OpenAI's error body: `{"error": {"message", "type", "param", "code"}}`. The message is cut to 1024 characters.
#[must_use]
pub fn openai_error(message: &str, kind: &str, param: Value, code: Value) -> Value {
    let message: String = message.chars().take(1024).collect();
    json!({"error": {"message": message, "type": kind, "param": param, "code": code}})
}

/// The error `type` for a status when the provider names none.
#[must_use]
pub fn status_error_type(status: u16) -> &'static str {
    match status {
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        429 => "rate_limit_error",
        500..=599 => "api_error",
        _ => "invalid_request_error",
    }
}

/// The message of a body that says nothing the gateway can read.
pub const NO_MESSAGE: &str = "The provider failed the call.";

/// An OpenAI-shaped body, `{"error": {"message", "type", "param", "code"}}`, with `type` filled from the status when it
/// is missing; or `{"error": "text"}`. `None` when the body has no `error`.
#[must_use]
pub fn nested_error(status: u16, body: &Value) -> Option<Value> {
    match body.get("error")? {
        Value::Object(error) => Some(openai_error(
            error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or(NO_MESSAGE),
            error
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_else(|| status_error_type(status)),
            error.get("param").cloned().unwrap_or(Value::Null),
            error
                .get("code")
                .filter(|c| c.is_string() || c.is_null())
                .cloned()
                .unwrap_or(Value::Null),
        )),
        Value::String(message) => Some(openai_error(
            message,
            status_error_type(status),
            Value::Null,
            Value::Null,
        )),
        _ => None,
    }
}

/// A FastAPI-style body: `{"detail": "text"}` or a validation error, `{"detail": [{"loc": [...], "msg", "type"}]}`, whose
/// first item's `msg` becomes the message and the last part of its `loc` the `param`. `None` when the body has no `detail`.
#[must_use]
pub fn detail_error(status: u16, body: &Value) -> Option<Value> {
    match body.get("detail")? {
        Value::String(message) => Some(openai_error(
            message,
            status_error_type(status),
            Value::Null,
            Value::Null,
        )),
        Value::Array(items) => {
            let first = items.first();
            let message = first
                .and_then(|i| i.get("msg"))
                .and_then(Value::as_str)
                .unwrap_or(NO_MESSAGE);
            let param = first
                .and_then(|i| i.get("loc"))
                .and_then(Value::as_array)
                .and_then(|loc| loc.last())
                .and_then(Value::as_str)
                .map_or(Value::Null, |p| json!(p));
            Some(openai_error(
                message,
                "invalid_request_error",
                param,
                Value::Null,
            ))
        }
        _ => None,
    }
}

/// The body when nothing in it can be read (not JSON, an HTML page from a proxy): OpenAI's shape with a fixed message.
#[must_use]
pub fn unreadable_error(status: u16) -> Value {
    openai_error(
        NO_MESSAGE,
        status_error_type(status),
        Value::Null,
        Value::Null,
    )
}

/// The settings of a create that a Responses object repeats, each with the value OpenAI shows when the create left it out.
/// `null` stands where only the provider knows the value (its default `temperature`, say).
pub const ECHOED: [(&str, &str); 16] = [
    ("background", "false"),
    ("instructions", "null"),
    ("max_output_tokens", "null"),
    ("max_tool_calls", "null"),
    ("metadata", "{}"),
    ("parallel_tool_calls", "true"),
    ("previous_response_id", "null"),
    ("reasoning", r#"{"effort": null, "summary": null}"#),
    ("service_tier", "null"),
    ("store", "true"),
    ("temperature", "null"),
    ("text", r#"{"format": {"type": "text"}}"#),
    ("tool_choice", r#""auto""#),
    ("tools", "[]"),
    ("top_p", "null"),
    ("truncation", r#""disabled""#),
];

/// The [`ECHOED`] fields of a create: its own value, or the default.
fn echoed(request: &Map<String, Value>) -> Map<String, Value> {
    ECHOED
        .iter()
        .map(|(name, default)| {
            let value = request
                .get(*name)
                .cloned()
                .unwrap_or_else(|| serde_json::from_str(default).unwrap_or(Value::Null));
            ((*name).to_owned(), value)
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Open {
    Reasoning,
    Message,
}

/// Renders [`Event`]s as the Responses API's streaming events and, at the end, as its whole response object.
#[derive(Default)]
pub struct ResponsesRenderer {
    seq: u64,
    started: bool,
    id: String,
    model: String,
    created_at: u64,
    open: Option<Open>,
    text: String,
    reasoning: String,
    output: Vec<Value>,
    counter: u64,
    item_id: String,
    final_response: Option<Value>,
    echo: Map<String, Value>,
    /// The namespace and the name of each namespaced tool of the create, by its Chat Completions name.
    namespaced: BTreeMap<String, (String, String)>,
}

type Rendered = Vec<(String, Value)>;

impl ResponsesRenderer {
    /// A renderer for the model name the caller used. The answer's id is the gateway's own, `resp_` and a simple UUID
    /// (ADR-AG-0001, decision 5): an upstream's id (`chatcmpl-…`, `msg_…`, Gemini's) never names a Responses object.
    #[must_use]
    pub fn new(model: &str) -> Self {
        Self {
            model: model.to_owned(),
            id: crate::store::new_response_id(),
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            ..Self::default()
        }
    }

    /// The same, repeating the create's settings in the answer, as a Responses upstream does: `instructions`, `tools`,
    /// `temperature` and the rest ([`ECHOED`]).
    #[must_use]
    pub fn echoing(mut self, request: &Map<String, Value>) -> Self {
        self.echo = echoed(request);
        let tools = request.get("tools").and_then(Value::as_array);
        for (namespace, tool) in tools
            .and_then(|tools| function_tools(tools).ok())
            .unwrap_or_default()
        {
            if let Some(namespace) = namespace.filter(|n| *n != PLAIN_NAMESPACE)
                && let Some(name) = tool.get("name").and_then(Value::as_str)
            {
                self.namespaced.insert(
                    function_name(Some(namespace), name),
                    (namespace.to_owned(), name.to_owned()),
                );
            }
        }
        self
    }

    /// The whole `response` object, once the answer ended.
    #[must_use]
    pub fn response(&self) -> Option<&Value> {
        self.final_response.as_ref()
    }

    fn emit(&mut self, out: &mut Rendered, kind: &str, mut body: Value) {
        body["type"] = json!(kind);
        body["sequence_number"] = json!(self.seq);
        self.seq += 1;
        out.push((kind.to_owned(), body));
    }

    fn envelope(&self, status: &str) -> Value {
        let mut response = json!({"id": self.id, "object": "response", "created_at": self.created_at,
            "model": self.model, "status": status, "error": null, "incomplete_details": null,
            "output": self.output, "usage": null});
        if let Some(object) = response.as_object_mut() {
            for (name, value) in &self.echo {
                object.insert(name.clone(), value.clone());
            }
        }
        response
    }

    fn start(&mut self, out: &mut Rendered) {
        if self.started {
            return;
        }
        self.started = true;
        let response = self.envelope("in_progress");
        self.emit(
            out,
            "response.created",
            json!({"response": response.clone()}),
        );
        self.emit(out, "response.in_progress", json!({"response": response}));
    }

    fn next_item(&mut self, prefix: &str) -> String {
        self.counter += 1;
        format!(
            "{prefix}_{}_{}",
            self.id.trim_start_matches("resp_"),
            self.counter
        )
    }

    fn close(&mut self, out: &mut Rendered) {
        let index = self.output.len();
        let id = self.item_id.clone();
        match self.open.take() {
            Some(Open::Message) => {
                let text = std::mem::take(&mut self.text);
                let part = json!({"type": "output_text", "text": text, "annotations": []});
                self.emit(
                    out,
                    "response.output_text.done",
                    json!({"item_id": id, "output_index": index, "content_index": 0, "text": text}),
                );
                self.emit(
                    out,
                    "response.content_part.done",
                    json!({"item_id": id, "output_index": index, "content_index": 0, "part": part}),
                );
                let item = json!({"id": id, "type": "message", "status": "completed", "role": "assistant", "content": [part]});
                self.emit(
                    out,
                    "response.output_item.done",
                    json!({"output_index": index, "item": item.clone()}),
                );
                self.output.push(item);
            }
            Some(Open::Reasoning) => {
                let text = std::mem::take(&mut self.reasoning);
                let part = json!({"type": "summary_text", "text": text});
                self.emit(
                    out,
                    "response.reasoning_summary_text.done",
                    json!({"item_id": id, "output_index": index, "summary_index": 0, "text": text}),
                );
                self.emit(
                    out,
                    "response.reasoning_summary_part.done",
                    json!({"item_id": id, "output_index": index, "summary_index": 0, "part": part}),
                );
                let item = json!({"id": id, "type": "reasoning", "summary": [part]});
                self.emit(
                    out,
                    "response.output_item.done",
                    json!({"output_index": index, "item": item.clone()}),
                );
                self.output.push(item);
            }
            None => {}
        }
    }

    /// Render one event.
    pub fn push(&mut self, event: &Event) -> Rendered {
        let mut out = Vec::new();
        match event {
            Event::Created { created, .. } => {
                if let Some(created) = created {
                    self.created_at = *created;
                }
                self.start(&mut out);
            }
            Event::Text(delta) => {
                self.start(&mut out);
                if self.open != Some(Open::Message) {
                    self.close(&mut out);
                    self.item_id = self.next_item("msg");
                    self.open = Some(Open::Message);
                    let index = self.output.len();
                    let id = self.item_id.clone();
                    self.emit(&mut out, "response.output_item.added", json!({"output_index": index,
                        "item": {"id": id, "type": "message", "status": "in_progress", "role": "assistant", "content": []}}));
                    self.emit(
                        &mut out,
                        "response.content_part.added",
                        json!({"item_id": id, "output_index": index, "content_index": 0,
                        "part": {"type": "output_text", "text": "", "annotations": []}}),
                    );
                }
                self.text.push_str(delta);
                let (index, id) = (self.output.len(), self.item_id.clone());
                self.emit(&mut out, "response.output_text.delta", json!({"item_id": id, "output_index": index, "content_index": 0, "delta": delta}));
            }
            Event::Reasoning(delta) => {
                self.start(&mut out);
                if self.open != Some(Open::Reasoning) {
                    self.close(&mut out);
                    self.item_id = self.next_item("rs");
                    self.open = Some(Open::Reasoning);
                    let index = self.output.len();
                    let id = self.item_id.clone();
                    self.emit(
                        &mut out,
                        "response.output_item.added",
                        json!({"output_index": index,
                        "item": {"id": id, "type": "reasoning", "summary": []}}),
                    );
                    self.emit(
                        &mut out,
                        "response.reasoning_summary_part.added",
                        json!({"item_id": id, "output_index": index, "summary_index": 0,
                        "part": {"type": "summary_text", "text": ""}}),
                    );
                }
                self.reasoning.push_str(delta);
                let (index, id) = (self.output.len(), self.item_id.clone());
                self.emit(&mut out, "response.reasoning_summary_text.delta", json!({"item_id": id, "output_index": index, "summary_index": 0, "delta": delta}));
            }
            Event::ToolCall {
                call_id,
                name,
                arguments,
            } => {
                self.start(&mut out);
                self.close(&mut out);
                let id = self.next_item("fc");
                let index = self.output.len();
                let own = self.namespaced.get(name);
                let name = own.map_or(name, |(_, name)| name);
                let mut item = json!({"id": id, "type": "function_call", "status": "in_progress", "call_id": call_id, "name": name, "arguments": ""});
                if let Some((namespace, _)) = own {
                    item["namespace"] = json!(namespace);
                }
                let mut whole = item.clone();
                whole["status"] = json!("completed");
                whole["arguments"] = json!(arguments);
                let finished = json!({"item_id": id, "output_index": index, "name": name, "arguments": arguments});
                self.emit(
                    &mut out,
                    "response.output_item.added",
                    json!({"output_index": index, "item": item}),
                );
                self.emit(
                    &mut out,
                    "response.function_call_arguments.delta",
                    json!({"item_id": id, "output_index": index, "delta": arguments}),
                );
                self.emit(&mut out, "response.function_call_arguments.done", finished);
                let item = whole;
                self.emit(
                    &mut out,
                    "response.output_item.done",
                    json!({"output_index": index, "item": item.clone()}),
                );
                self.output.push(item);
            }
            Event::Done { ending, meta } => {
                self.start(&mut out);
                self.close(&mut out);
                let (kind, status) = match ending {
                    Ending::Completed => ("response.completed", "completed"),
                    Ending::Length | Ending::Incomplete => ("response.incomplete", "incomplete"),
                };
                let mut response = self.envelope(status);
                if let Some(model) = &meta.model {
                    response["model"] = json!(model);
                }
                if let Some(usage) = &meta.usage {
                    response["usage"] = usage.to_responses_json();
                }
                if let Some(tier) = &meta.service_tier {
                    response["service_tier"] = json!(tier);
                }
                if *ending != Ending::Completed {
                    let reason = if *ending == Ending::Length {
                        "max_output_tokens"
                    } else {
                        "content_filter"
                    };
                    response["incomplete_details"] = json!({"reason": reason});
                }
                self.final_response = Some(response.clone());
                self.emit(&mut out, kind, json!({"response": response}));
            }
            Event::Failed { .. } => {
                self.start(&mut out);
                self.close(&mut out);
                let mut response = self.envelope("failed");
                response["error"] =
                    json!({"code": "server_error", "message": "The provider failed the call."});
                self.final_response = Some(response.clone());
                self.emit(&mut out, "response.failed", json!({"response": response}));
            }
            Event::Malformed | Event::Other | Event::Progress { .. } | Event::Held { .. } => {}
        }
        out
    }

    /// The events as one chunk: their Responses SSE rendering and the events themselves. Both name the answer by the
    /// gateway's id, the one the response store keeps it under (ADR-AG-0001, decision 5). The provider's stays in `meta`.
    pub fn chunk(&mut self, mut events: Vec<Event>) -> Chunk {
        for event in &mut events {
            if let Event::Created { id, .. } = event {
                *id = Some(self.id.clone());
            }
        }
        let mut raw = String::new();
        for event in &events {
            for (name, body) in self.push(event) {
                raw.push_str("event: ");
                raw.push_str(&name);
                raw.push_str("\ndata: ");
                raw.push_str(&body.to_string());
                raw.push_str("\n\n");
            }
        }
        Chunk {
            raw: raw.into(),
            events,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(stream: &str) -> Vec<Event> {
        let mut decoder = ChatDecoder::new();
        let mut events = Vec::new();
        for block in stream.split("\n\n").filter(|b| !b.is_empty()) {
            if let Some(data) = block.lines().find_map(|l| l.strip_prefix("data: ")) {
                events.extend(decoder.feed(data.as_bytes()));
            }
        }
        events.extend(decoder.finish());
        events
    }

    /// An agent says a word and calls a tool: one answer of the model, so one assistant message with its reasoning. As two
    /// messages, the second has no reasoning, and a DeepSeek model refuses a request with `tools` for that.
    #[test]
    fn text_and_the_calls_after_it_are_one_assistant_message() {
        let body = json!({"model": "m", "input": [
            {"role": "user", "content": "weather?"},
            {"type": "reasoning", "summary": [{"type": "summary_text", "text": "look it up"}]},
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Let me look."}]},
            {"type": "function_call", "call_id": "c1", "name": "a", "arguments": "{}"},
            {"type": "function_call", "call_id": "c2", "name": "b", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c1", "output": "1"},
            {"type": "function_call_output", "call_id": "c2", "output": "2"},
            {"type": "function_call", "call_id": "c3", "name": "a", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c3", "output": "3"},
        ]});
        let call = |id: &str, name: &str| json!({"id": id, "type": "function", "function": {"name": name, "arguments": "{}"}});
        let expected = |spoken: Value| {
            json!([
                {"role": "user", "content": "weather?"},
                spoken,
                {"role": "tool", "tool_call_id": "c1", "content": "1"},
                {"role": "tool", "tool_call_id": "c2", "content": "2"},
                {"role": "assistant", "content": null, "tool_calls": [call("c3", "a")]},
                {"role": "tool", "tool_call_id": "c3", "content": "3"},
            ])
        };
        let plain = json!({"role": "assistant", "content": "Let me look.", "tool_calls": [call("c1", "a"), call("c2", "b")]});
        let mut reasoned = plain.clone();
        reasoned["reasoning_content"] = json!("look it up");
        let body = body.as_object().unwrap();
        assert_eq!(
            base_chat_request(body).unwrap()["messages"],
            expected(plain)
        );
        assert_eq!(
            base_chat_request_replaying_reasoning(body, "reasoning_content").unwrap()["messages"],
            expected(reasoned)
        );
    }

    #[test]
    fn an_openai_stream_with_a_usage_chunk_and_no_choice() {
        let events = decode(concat!(
            "data: {\"id\":\"c1\",\"model\":\"m\",\"created\":5,\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"he\"}}]}\n\n",
            "data: {\"id\":\"c1\",\"choices\":[{\"delta\":{\"content\":\"llo\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"id\":\"c1\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":4,\"total_tokens\":14,\"prompt_tokens_details\":{\"cached_tokens\":6},\"completion_tokens_details\":{\"reasoning_tokens\":1}}}\n\n",
            "data: [DONE]\n\n",
        ));
        assert!(
            matches!(&events[0], Event::Created { id: Some(id), created: Some(5), .. } if id == "c1")
        );
        assert_eq!(events[1], Event::Text("he".into()));
        assert_eq!(events[2], Event::Text("llo".into()));
        let Event::Done { ending, meta } = &events[3] else {
            panic!("{events:?}")
        };
        assert_eq!(*ending, Ending::Completed);
        let usage = meta.usage.expect("usage");
        assert_eq!(
            (
                usage.input_tokens,
                usage.cached_tokens,
                usage.reasoning_tokens
            ),
            (10, 6, Some(1))
        );
        assert_eq!(meta.finish_reasons, ["stop"]);
    }

    #[test]
    fn openrouter_sends_the_usage_on_a_choice_with_an_empty_delta_a_keep_alive_and_reasoning_details_twice()
     {
        let events = decode(concat!(
            "data: {\"id\":\"o1\",\"choices\":[{\"delta\":{\"reasoning\":\"hm\",\"reasoning_details\":[{\"type\":\"reasoning.text\",\"text\":\"hm\"}]}}]}\n\n",
            "data: {\"id\":\"o1\",\"choices\":[{\"delta\":{\"reasoning_details\":[{\"type\":\"reasoning.summary\",\"summary\":\"only details\"}]}}]}\n\n",
            "data: {\"id\":\"o1\",\"choices\":[{\"delta\":{\"content\":\"x\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"id\":\"o1\",\"choices\":[{\"delta\":{}}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"cost\":0.1}}\n\n",
            "data: [DONE]\n\n",
        ));
        let reasoning: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::Reasoning(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            reasoning,
            ["hm", "only details"],
            "details are read only when no string came"
        );
        assert!(matches!(events.last(), Some(Event::Done { meta, .. }) if meta.usage.is_some()));
    }

    #[test]
    fn a_tool_call_in_pieces_is_one_event_and_a_mid_stream_error_fails() {
        let events = decode(concat!(
            "data: {\"id\":\"t\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"get\",\"arguments\":\"\"}}]}}]}\n\n",
            "data: {\"id\":\"t\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"a\\\":\"}}]}}]}\n\n",
            "data: {\"id\":\"t\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"1}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
        ));
        assert!(events.contains(&Event::ToolCall {
            call_id: "call_1".into(),
            name: "get".into(),
            arguments: "{\"a\":1}".into()
        }));
        assert!(
            matches!(
                events.last(),
                Some(Event::Done {
                    ending: Ending::Completed,
                    ..
                })
            ),
            "ends without [DONE] after a finish reason"
        );
        let failed = decode(
            "data: {\"id\":\"t\",\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\ndata: {\"error\":{\"message\":\"x\"}}\n\n",
        );
        assert!(matches!(failed.last(), Some(Event::Failed { .. })));
        assert!(
            decode("data: {\"id\":\"t\",\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\n")
                .iter()
                .all(|e| !e.is_terminal()),
            "a cut stream is not an answer"
        );
    }

    #[test]
    fn a_mistral_content_array_has_thinking_then_text() {
        let events = decode(concat!(
            "data: {\"id\":\"m\",\"choices\":[{\"delta\":{\"content\":[{\"type\":\"thinking\",\"thinking\":[{\"type\":\"text\",\"text\":\"hmm\"}]}]}}]}\n\n",
            "data: {\"id\":\"m\",\"choices\":[{\"delta\":{\"content\":[{\"type\":\"thinking\",\"thinking\":[],\"closed\":true},{\"type\":\"text\",\"text\":\"hi\"}]}}]}\n\n",
            "data: {\"id\":\"m\",\"choices\":[{\"delta\":{\"content\":\" there\"},\"finish_reason\":\"model_length\"}]}\n\n",
        ));
        assert_eq!(events[1], Event::Reasoning("hmm".into()));
        assert_eq!(events[2], Event::Text("hi".into()));
        assert_eq!(events[3], Event::Text(" there".into()));
        assert!(matches!(
            events.last(),
            Some(Event::Done {
                ending: Ending::Length,
                ..
            })
        ));
    }

    #[test]
    fn a_mistral_tool_call_may_carry_its_arguments_as_an_object() {
        let events = decode(concat!(
            "data: {\"id\":\"m\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"abc123xyz\",\"index\":0,\"function\":{\"name\":\"get\",\"arguments\":{\"a\":1}}}]},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2,\"total_tokens\":7,\"prompt_tokens_details\":{\"cached_tokens\":3}}}\n\n",
            "data: [DONE]\n\n",
        ));
        assert!(events.contains(&Event::ToolCall {
            call_id: "abc123xyz".into(),
            name: "get".into(),
            arguments: "{\"a\":1}".into()
        }));
        // Usage on the finish chunk itself, with a choice, is read too.
        assert!(
            matches!(events.last(), Some(Event::Done { meta, .. }) if meta.usage.map(|u| u.cached_tokens) == Some(3))
        );
    }

    #[test]
    fn two_calls_that_both_say_index_zero_stay_two_calls() {
        let events = decode(concat!(
            "data: {\"id\":\"m\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"c1\",\"index\":0,\"function\":{\"name\":\"get\",\"arguments\":{\"a\":1}}},{\"id\":\"c2\",\"index\":0,\"function\":{\"name\":\"put\",\"arguments\":{\"b\":2}}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ));
        let calls: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::ToolCall {
                    call_id,
                    name,
                    arguments,
                } => Some((call_id.as_str(), name.as_str(), arguments.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            calls,
            [("c1", "get", "{\"a\":1}"), ("c2", "put", "{\"b\":2}")]
        );
    }

    /// A model fills a tool's fields, and those of a structured answer, in the order the schema names them. A caller
    /// who asks for `reasoning` before `answer`, or for the `old` text before the `new`, relies on it.
    #[test]
    fn a_schema_s_fields_reach_the_model_in_the_caller_s_order() {
        let body: Value = serde_json::from_str(
            r#"{"model": "m", "input": "go",
                "tools": [{"type": "function", "name": "edit", "parameters": {"type": "object", "properties": {
                    "path": {"type": "string"}, "old": {"type": "string"}, "new": {"type": "string"}}}}],
                "text": {"format": {"type": "json_schema", "name": "verdict", "schema": {"type": "object", "properties": {
                    "reasoning": {"type": "string"}, "answer": {"type": "string"}}}}}}"#,
        )
        .unwrap();
        let sent = Value::Object(base_chat_request(body.as_object().unwrap()).unwrap()).to_string();
        let at = |field: &str| sent.find(&format!("\"{field}\":{{")).unwrap();
        assert!(at("path") < at("old") && at("old") < at("new"), "{sent}");
        assert!(at("reasoning") < at("answer"), "{sent}");
    }

    #[test]
    fn a_namespace_s_tools_go_as_functions_and_a_call_comes_back_with_its_namespace() {
        let long = "x".repeat(80);
        let body = json!({"model": "m", "tools": [
                {"type": "function", "name": "exec_command", "parameters": {"type": "object"}},
                {"type": "namespace", "name": "functions", "description": "d", "tools": [
                    {"type": "function", "name": "view_image", "parameters": {"type": "object"}}]},
                {"type": "namespace", "name": "goals", "description": "d", "tools": [
                    {"type": "function", "name": "create", "description": "c", "parameters": {"type": "object"}, "strict": false},
                    {"type": "function", "name": long, "parameters": {"type": "object"}}]}],
            "tool_choice": {"type": "function", "namespace": "goals", "name": "create"},
            "input": [
                {"role": "user", "content": "go"},
                {"type": "function_call", "call_id": "c1", "namespace": "goals", "name": "create", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "c1", "output": "ok"}]});
        let body = body.as_object().unwrap();
        let request = Value::Object(base_chat_request(body).unwrap());
        let names: Vec<&str> = request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(names[..3], ["exec_command", "view_image", "goals__create"]);
        assert!(names[3].len() <= 64 && names[3].starts_with("goals__xxx"));
        assert_eq!(request["tool_choice"]["function"]["name"], "goals__create");
        assert_eq!(
            request["messages"][1]["tool_calls"][0]["function"]["name"],
            "goals__create"
        );

        let mut renderer = ResponsesRenderer::new("m").echoing(body);
        for (name, wanted) in [
            (names[3], json!(["goals", long])),
            ("goals__create", json!(["goals", "create"])),
            ("view_image", json!([null, "view_image"])),
            ("unknown__tool", json!([null, "unknown__tool"])),
        ] {
            let out = renderer.push(&Event::ToolCall {
                call_id: "c".into(),
                name: name.to_owned(),
                arguments: "{}".into(),
            });
            let item = &out.last().unwrap().1["item"];
            assert_eq!(json!([item["namespace"], item["name"]]), wanted);
        }
    }

    #[test]
    fn two_tools_with_one_name_and_a_hosted_tool_in_a_namespace_are_refused() {
        for tools in [
            json!([{"type": "function", "name": "a__b"},
                {"type": "namespace", "name": "a", "tools": [{"type": "function", "name": "b"}]}]),
            json!([{"type": "namespace", "name": "a", "tools": [{"type": "custom", "name": "b"}]}]),
        ] {
            let body = json!({"model": "m", "input": "hi", "tools": tools});
            assert!(base_chat_request(body.as_object().unwrap()).is_err());
        }
    }

    #[test]
    fn an_image_a_tool_returns_goes_in_a_user_message_after_the_batch_of_results() {
        let body = json!({"model": "m", "input": [
            {"role": "user", "content": "look"},
            {"type": "function_call", "call_id": "c1", "name": "read", "arguments": "{}"},
            {"type": "function_call", "call_id": "c2", "name": "read", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c1", "output": [
                {"type": "input_text", "text": "Image read"},
                {"type": "input_image", "image_url": "data:image/png;base64,AAAA", "detail": "auto"}]},
            {"type": "function_call_output", "call_id": "c2", "output": [
                {"type": "input_text", "text": "one"}, {"type": "input_text", "text": "two"}]},
            {"type": "function_call", "call_id": "c3", "name": "read", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c3", "output": [
                {"type": "input_image", "image_url": "data:image/png;base64,BBBB"}]}]});
        let request = Value::Object(base_chat_request(body.as_object().unwrap()).unwrap());
        let messages = request["messages"].as_array().unwrap();
        let roles: Vec<&str> = messages
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        // No message stands between the results of one batch of calls.
        assert_eq!(
            roles,
            [
                "user",
                "assistant",
                "tool",
                "tool",
                "user",
                "assistant",
                "tool",
                "user"
            ]
        );
        assert_eq!(
            messages[2]["content"],
            "Image read\n[1 image, in the next user message]"
        );
        assert_eq!(messages[3]["content"], "one\ntwo");
        assert_eq!(
            messages[4]["content"],
            json!([
                {"type": "text", "text": "[returned by tool call c1]"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}])
        );
        assert_eq!(
            messages[6]["content"],
            "[1 image, in the next user message]"
        );
        assert_eq!(
            messages[7]["content"][1]["image_url"]["url"],
            "data:image/png;base64,BBBB"
        );
        assert_eq!(request.to_string().matches("AAAA").count(), 1);
    }

    #[test]
    fn a_tool_result_that_is_not_a_list_of_parts_stays_its_json() {
        for output in [
            json!({"temp": 3}),
            json!([1, 2]),
            json!([{"type": "row"}]),
            json!([]),
        ] {
            let body = json!({"model": "m", "input": [
                {"type": "function_call", "call_id": "c1", "name": "f", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "c1", "output": output}]});
            let request = base_chat_request(body.as_object().unwrap()).unwrap();
            assert_eq!(request["messages"][1]["content"], output.to_string());
        }
    }

    #[test]
    fn a_file_a_tool_returns_is_refused_when_nothing_made_it_text() {
        let body = json!({"model": "m", "input": [
            {"type": "function_call", "call_id": "c1", "name": "read", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c1", "output": [
                {"type": "input_file", "filename": "a.pdf", "file_data": "data:application/pdf;base64,AAAA"}]}]});
        assert!(base_chat_request(body.as_object().unwrap()).is_err());
    }

    #[test]
    fn arguments_as_an_object_never_mix_with_string_pieces() {
        let object_first = decode(concat!(
            "data: {\"id\":\"m\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"c1\",\"index\":0,\"function\":{\"name\":\"get\",\"arguments\":{\"a\":1}}}]}}]}\n\n",
            "data: {\"id\":\"m\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"junk\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ));
        assert!(object_first.contains(&Event::ToolCall {
            call_id: "c1".into(),
            name: "get".into(),
            arguments: "{\"a\":1}".into()
        }));
        let string_first = decode(concat!(
            "data: {\"id\":\"m\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"c1\",\"index\":0,\"function\":{\"name\":\"get\",\"arguments\":\"{\\\"a\\\":\"}}]}}]}\n\n",
            "data: {\"id\":\"m\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":{\"b\":2}}}]}}]}\n\n",
            "data: {\"id\":\"m\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"1}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ));
        assert!(string_first.contains(&Event::ToolCall {
            call_id: "c1".into(),
            name: "get".into(),
            arguments: "{\"a\":1}".into()
        }));
    }

    #[test]
    fn a_responses_request_becomes_a_chat_request() {
        let body = json!({"model": "m", "instructions": "be brief", "max_output_tokens": 50, "temperature": 0.2,
            "reasoning": {"effort": "high"},
            "input": [
                {"role": "user", "content": [{"type": "input_text", "text": "hi"}]},
                {"type": "function_call", "call_id": "c1", "name": "f", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "c1", "output": "42"}],
            "tools": [{"type": "function", "name": "f", "description": "d", "parameters": {"type": "object"}}],
            "tool_choice": {"type": "function", "name": "f"}});
        let chat = to_chat_request(body.as_object().unwrap(), ChatFlavour::default()).unwrap();
        assert_eq!(
            chat["messages"][0],
            json!({"role": "system", "content": "be brief"})
        );
        assert_eq!(
            chat["messages"][1],
            json!({"role": "user", "content": "hi"})
        );
        assert_eq!(
            chat["messages"][2]["tool_calls"][0]["function"]["name"],
            "f"
        );
        assert_eq!(
            chat["messages"][3],
            json!({"role": "tool", "tool_call_id": "c1", "content": "42"})
        );
        assert_eq!(chat["tools"][0]["function"]["name"], "f");
        assert_eq!(chat["tool_choice"]["function"]["name"], "f");
        assert_eq!(
            (chat["max_tokens"].clone(), chat["reasoning_effort"].clone()),
            (json!(50), json!("high"))
        );
        assert_eq!(chat["stream_options"], json!({"include_usage": true}));
        let openrouter = ChatFlavour {
            reasoning: ReasoningParam::ReasoningObject,
            max_tokens: MaxTokensParam::MaxCompletionTokens,
            include_usage: false,
        };
        let chat = to_chat_request(body.as_object().unwrap(), openrouter).unwrap();
        assert_eq!(chat["reasoning"], json!({"effort": "high"}));
        assert_eq!(chat["max_completion_tokens"], 50);
        assert!(chat.get("stream_options").is_none() && chat.get("max_tokens").is_none());
    }

    fn with_choice(choice: Value) -> Value {
        json!({"model": "m", "input": "x", "tool_choice": choice, "tools": [
            {"type": "function", "name": "read", "parameters": {"type": "object"}},
            {"type": "function", "name": "delete", "parameters": {"type": "object"}},
        ]})
    }

    fn chat_of(body: &Value) -> Result<Value, Unsupported> {
        to_chat_request(body.as_object().unwrap(), ChatFlavour::default())
    }

    #[test]
    fn allowed_tools_sends_only_those_tools_under_the_choices_mode() {
        for mode in ["auto", "required"] {
            let chat = chat_of(&with_choice(json!({"type": "allowed_tools", "mode": mode,
                "tools": [{"type": "function", "name": "read"}]})))
            .unwrap();
            assert_eq!(chat["tool_choice"], mode);
            let tools = chat["tools"].as_array().unwrap();
            assert_eq!(tools.len(), 1);
            assert_eq!(tools[0]["function"]["name"], "read");
        }
    }

    #[test]
    fn allowed_tools_that_leaves_no_tool_sends_none_unless_a_call_is_required() {
        let nothing =
            |mode: &str| with_choice(json!({"type": "allowed_tools", "mode": mode, "tools": []}));
        let chat = chat_of(&nothing("auto")).unwrap();
        assert!(chat.get("tools").is_none() && chat.get("tool_choice").is_none());
        assert!(chat_of(&nothing("required")).is_err());
    }

    #[test]
    fn an_allowed_tools_choice_the_gateway_cannot_read_is_refused() {
        let read = json!([{"type": "function", "name": "read"}]);
        for choice in [
            json!({"type": "allowed_tools", "tools": read}),
            json!({"type": "allowed_tools", "mode": "none", "tools": read}),
            json!({"type": "allowed_tools", "mode": "auto"}),
            json!({"type": "allowed_tools", "mode": "auto", "tools": [{"type": "web_search"}]}),
        ] {
            assert!(chat_of(&with_choice(choice.clone())).is_err(), "{choice}");
        }
    }

    #[test]
    fn what_chat_completions_cannot_carry_is_refused_by_name() {
        for body in [
            json!({"model": "m", "input": "x", "previous_response_id": "resp_1"}),
            json!({"model": "m", "input": "x", "tools": [{"type": "web_search"}]}),
            json!({"model": "m", "input": [{"type": "computer_call"}]}),
        ] {
            assert!(
                to_chat_request(body.as_object().unwrap(), ChatFlavour::default()).is_err(),
                "{body}"
            );
        }
    }

    #[test]
    fn the_renderer_writes_the_responses_events_and_the_whole_object() {
        let events = decode(concat!(
            "data: {\"id\":\"c9\",\"model\":\"pm\",\"choices\":[{\"delta\":{\"reasoning_content\":\"think\"}}]}\n\n",
            "data: {\"id\":\"c9\",\"choices\":[{\"delta\":{\"content\":\"the answer\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"id\":\"c9\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":4}}\n\n",
            "data: [DONE]\n\n",
        ));
        let mut renderer = ResponsesRenderer::new("catalogue-id");
        let names: Vec<String> = events
            .iter()
            .flat_map(|e| renderer.push(e))
            .map(|(n, _)| n)
            .collect();
        assert_eq!(names.first().map(String::as_str), Some("response.created"));
        assert_eq!(names.last().map(String::as_str), Some("response.completed"));
        assert!(names.contains(&"response.output_text.delta".to_owned()));
        assert!(names.contains(&"response.reasoning_summary_text.delta".to_owned()));
        let response = renderer.response().expect("final");
        // The gateway's own id, not the provider's `c9`; the item ids follow it.
        let id = response["id"].as_str().unwrap();
        assert!(id.starts_with("resp_") && id.len() == 37, "{id}");
        assert!(
            response["output"][0]["id"]
                .as_str()
                .unwrap()
                .starts_with(&format!("rs_{}", &id[5..]))
        );
        assert_ne!(
            ResponsesRenderer::new("m").id,
            ResponsesRenderer::new("m").id
        );
        assert_eq!(response["output"][0]["type"], "reasoning");
        assert_eq!(response["output"][1]["content"][0]["text"], "the answer");
        assert_eq!(response["usage"]["input_tokens"], 10);
        assert!(
            response["usage"].get("output_tokens_details").is_none(),
            "unknown reasoning is absent, not zero"
        );
    }

    #[test]
    fn the_answer_repeats_the_creates_settings_and_the_defaults_and_keeps_the_providers_time() {
        let request = json!({"model": "m", "input": "x", "tools": [{"type": "function", "name": "f"}],
            "tool_choice": "required", "max_output_tokens": 64});
        let mut renderer = ResponsesRenderer::new("m").echoing(request.as_object().unwrap());
        let created = renderer.push(&Event::Created {
            id: Some("chatcmpl-1".into()),
            created: Some(5),
            meta: ResponseMeta::default(),
        });
        let response = &created[0].1["response"];
        assert_eq!(response["created_at"], 5);
        assert_eq!(response["tool_choice"], "required");
        assert_eq!(response["max_output_tokens"], 64);
        assert_eq!(response["tools"][0]["name"], "f");
        assert_eq!(response["text"], json!({"format": {"type": "text"}}));
        assert_eq!(response["truncation"], "disabled");
        assert_eq!(response["temperature"], Value::Null);
        assert!(response["id"].as_str().unwrap().starts_with("resp_"));
        for (name, _) in ECHOED {
            assert!(response.get(name).is_some(), "{name} is missing");
        }
        // No `created` from the provider (Anthropic sends none): the gateway's clock.
        let mut renderer = ResponsesRenderer::new("m");
        let created = renderer.push(&Event::Created {
            id: None,
            created: None,
            meta: ResponseMeta::default(),
        });
        assert!(created[0].1["response"]["created_at"].as_u64().unwrap() > 1_700_000_000);
    }
}
