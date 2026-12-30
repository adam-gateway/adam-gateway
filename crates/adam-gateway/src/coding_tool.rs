//! Which coding tool a call says it comes from, for the usage record's `app` ([`crate::usage::UsageEvent::app`]).
//!
//! The name is read from `User-Agent`, which is the caller's own claim: it is written on the record so that a person can see
//! which of their tools used what, and nothing else may depend on it (no price, no limit, no refusal). Only a name of the
//! closed list below leaves this module. The header itself does not: it also tells the caller's system and versions.

use axum::http::HeaderMap;
use axum::http::header::USER_AGENT;

/// The product a `User-Agent` starts with, in small letters, and the name the record has for it.
const EXACT: [(&str, &str); 7] = [
    ("claude-cli", "claude-code"),
    ("opencode", "opencode"),
    ("pi", "pi"),
    ("zed", "zed"),
    ("kilo", "kilo-code"),
    ("kilo-code", "kilo-code"),
    ("postmanruntime", "postman"),
];

/// The tool that `headers` name, when it is a known one.
#[must_use]
pub fn named(headers: &HeaderMap) -> Option<&'static str> {
    let agent = headers.get(USER_AGENT)?.to_str().ok()?;
    let product = agent
        .split(['/', ' ', '('])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    // Codex has a name for each of its programs: `codex_cli_rs`, `codex_exec`, `Codex Desktop`, `codex-browser-use`.
    if product
        .strip_prefix("codex")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['_', '-']))
    {
        return Some("codex");
    }
    EXACT
        .iter()
        .find(|(name, _)| *name == product)
        .map(|(_, app)| *app)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(agent: &str) -> Option<&'static str> {
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, agent.parse().expect("header value"));
        named(&headers)
    }

    #[test]
    fn a_known_tool_has_one_name_whatever_its_version_and_system() {
        for (agent, app) in [
            ("codex_exec/0.180.0 (Ubuntu 24.4.0; x86_64)", "codex"),
            ("codex_cli_rs/0.180.0", "codex"),
            ("Codex Desktop/0.180.0-alpha.5.1 (Ubuntu 24.4.0)", "codex"),
            ("codex-browser-use/1.0", "codex"),
            ("claude-cli/2.1.358 (external, cli)", "claude-code"),
            ("opencode/2.7.0 ai-sdk/provider-utils/4.0", "opencode"),
            ("pi/0.60.0 (linux; node)", "pi"),
            ("Zed/0.220.0 (linux; x86_64)", "zed"),
            ("Kilo-Code/5.1.0", "kilo-code"),
            ("kilo/7.0", "kilo-code"),
            ("PostmanRuntime/7.50.0", "postman"),
        ] {
            assert_eq!(of(agent), Some(app), "{agent}");
        }
    }

    #[test]
    fn anything_else_has_no_name() {
        for agent in [
            "",
            "curl/8.5.0",
            "node",
            "python-requests/2.32",
            "codexample/1.0",
            "piano/1.0",
            "Mozilla/5.0 (X11; Linux x86_64) opencode/2.7.0",
        ] {
            assert_eq!(of(agent), None, "{agent}");
        }
        assert_eq!(named(&HeaderMap::new()), None);
    }
}
