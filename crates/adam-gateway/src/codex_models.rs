//! The model list in the shape Codex reads (its setting `model_catalog_url`): `GET {openai}/models/codex.json`.
//!
//! Codex knows the models of its own maker only. For any other model it needs a list that says how to talk to it. What the
//! gateway already knows (the window, the modalities, the efforts) comes from the catalogue, so the two never disagree; the file
//! adds only the name a person sees in Codex (`models[].codex`). A model without that section is not in this list, and neither
//! is a person's own model.
//!
//! The list for another tool gets its own file name beside this one, and its own module.

use serde_json::{Value, json};

use crate::catalogue::{ModelEntry, ModelKind};

/// The last path segment of the list. No model may have it as its id: the route would hide `GET {openai}/models/{id}`.
pub const FILE_NAME: &str = "codex.json";

/// How Codex shows a model (`models[].codex`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexListing {
    /// The name in Codex's menu.
    pub name: String,
    /// The line under the name: the model's description when the file names none.
    pub description: Option<String>,
    /// The place in the menu, lowest first.
    pub priority: u32,
}

/// The instructions Codex sends with every call. Codex has none of its own for a model it does not know.
const INSTRUCTIONS: &str = "You are a coding agent. You work in the user's project through the tools you are given. Read the \
code before you change it, keep each change small, follow the project's own conventions and instructions, and run its checks \
when there are some. Say plainly what you did, what you checked and what you could not check.";

/// How much of a tool's output Codex keeps, in tokens.
const TOOL_OUTPUT_TOKENS: u32 = 10_000;

/// What Codex shows beside an effort.
fn about(effort: &str) -> &'static str {
    match effort {
        "minimal" => "The least thinking",
        "low" => "Faster answers",
        "medium" => "A balance of speed and thinking",
        "high" => "More thinking for hard work",
        "xhigh" => "Even more thinking",
        "max" => "The most thinking",
        _ => "",
    }
}

/// One model as Codex reads it; `None` for a model that Codex is not offered.
fn entry(model: &ModelEntry) -> Option<Value> {
    let listing = model.extras.codex.as_ref()?;
    if model.extras.kind != ModelKind::Text {
        return None;
    }
    let reasoning = model.extras.reasoning.as_ref();
    // `none` turns thinking off: it is no level of a menu of levels.
    let efforts: Vec<&String> = reasoning
        .map(|r| {
            r.supported_efforts
                .iter()
                .filter(|e| *e != "none")
                .collect()
        })
        .unwrap_or_default();
    let default = reasoning
        .and_then(|r| r.default_effort.as_ref())
        .filter(|effort| efforts.contains(effort));
    let levels: Vec<Value> = efforts
        .iter()
        .map(|effort| json!({"effort": effort, "description": about(effort)}))
        .collect();
    // Codex sends text and pictures.
    let inputs: Vec<&String> = model
        .input_modalities
        .iter()
        .filter(|m| matches!(m.as_str(), "text" | "image"))
        .collect();
    Some(json!({
        "slug": model.id,
        "display_name": listing.name,
        "description": listing.description.as_ref().unwrap_or(&model.extras.description),
        "base_instructions": INSTRUCTIONS,
        "default_reasoning_level": default,
        "supported_reasoning_levels": levels,
        "shell_type": "shell_command",
        "visibility": "list",
        "supported_in_api": true,
        "priority": listing.priority,
        "support_verbosity": false,
        "supports_reasoning_summaries": reasoning.is_some(),
        "supports_parallel_tool_calls": true,
        "truncation_policy": {"mode": "tokens", "limit": TOOL_OUTPUT_TOKENS},
        "experimental_supported_tools": [],
        "context_window": model.context_length,
        "input_modalities": inputs,
    }))
}

/// The whole list, by `priority` and then in the catalogue's order.
#[must_use]
pub fn list<'a>(models: impl IntoIterator<Item = &'a ModelEntry>) -> Value {
    let mut models: Vec<&ModelEntry> = models.into_iter().collect();
    models.sort_by_key(|m| m.extras.codex.as_ref().map_or(u32::MAX, |c| c.priority));
    let models: Vec<Value> = models.into_iter().filter_map(entry).collect();
    json!({ "models": models })
}
