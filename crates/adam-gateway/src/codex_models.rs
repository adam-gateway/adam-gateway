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
    /// More rows for the same model.
    pub also: Vec<SecondName>,
}

/// One more row for a model (`models[].codex.also[]`). Codex refuses a list in which two rows have one id, so the row has its
/// own. The catalogue takes a call to that id as a call to the model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecondName {
    /// The id Codex calls.
    pub id: String,
    /// The name in Codex's menu.
    pub name: String,
    /// The line under the name: the model's description when the file names none.
    pub description: Option<String>,
    /// The place in the menu, lowest first.
    pub priority: u32,
    /// The effort Codex starts with: the model's own when the file names none.
    pub default_effort: Option<String>,
}

/// What one row of the menu says about itself.
struct Row<'a> {
    id: &'a str,
    name: &'a str,
    description: Option<&'a String>,
    priority: u32,
    default_effort: Option<&'a String>,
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
        "none" => "No thinking, the fastest",
        "minimal" => "The least thinking",
        "low" => "Faster answers",
        "medium" => "A balance of speed and thinking",
        "high" => "More thinking for hard work",
        "xhigh" => "Even more thinking",
        "max" => "The most thinking",
        _ => "",
    }
}

/// The rows of one model, its own first; none for a model that Codex is not offered.
fn rows(model: &ModelEntry) -> Vec<Row<'_>> {
    let Some(listing) = &model.extras.codex else {
        return Vec::new();
    };
    if model.extras.kind != ModelKind::Text {
        return Vec::new();
    }
    let own = Row {
        id: &model.id,
        name: &listing.name,
        description: listing.description.as_ref(),
        priority: listing.priority,
        default_effort: None,
    };
    let also = listing.also.iter().map(|second| Row {
        id: &second.id,
        name: &second.name,
        description: second.description.as_ref(),
        priority: second.priority,
        default_effort: second.default_effort.as_ref(),
    });
    std::iter::once(own).chain(also).collect()
}

/// One row as Codex reads it.
fn entry(model: &ModelEntry, row: &Row<'_>) -> Value {
    let reasoning = model.extras.reasoning.as_ref();
    let levels: Vec<Value> = reasoning
        .map(|r| r.supported_efforts.as_slice())
        .unwrap_or_default()
        .iter()
        .map(|effort| json!({"effort": effort, "description": about(effort)}))
        .collect();
    // Codex sends text and pictures.
    let inputs: Vec<&String> = model
        .input_modalities
        .iter()
        .filter(|m| matches!(m.as_str(), "text" | "image"))
        .collect();
    json!({
        "slug": row.id,
        "display_name": row.name,
        "description": row.description.unwrap_or(&model.extras.description),
        "base_instructions": INSTRUCTIONS,
        "default_reasoning_level": row.default_effort.or_else(|| reasoning.and_then(|r| r.default_effort.as_ref())),
        "supported_reasoning_levels": levels,
        "shell_type": "shell_command",
        "visibility": "list",
        "supported_in_api": true,
        "priority": row.priority,
        "support_verbosity": false,
        "supports_reasoning_summaries": reasoning.is_some(),
        "supports_parallel_tool_calls": true,
        "truncation_policy": {"mode": "tokens", "limit": TOOL_OUTPUT_TOKENS},
        "experimental_supported_tools": [],
        "context_window": model.context_length,
        "input_modalities": inputs,
    })
}

/// The whole list, by `priority` and then in the catalogue's order.
#[must_use]
pub fn list<'a>(models: impl IntoIterator<Item = &'a ModelEntry>) -> Value {
    let mut rows: Vec<(&ModelEntry, Row<'_>)> = models
        .into_iter()
        .flat_map(|model| rows(model).into_iter().map(move |row| (model, row)))
        .collect();
    rows.sort_by_key(|(_, row)| row.priority);
    let models: Vec<Value> = rows.iter().map(|(model, row)| entry(model, row)).collect();
    json!({ "models": models })
}
