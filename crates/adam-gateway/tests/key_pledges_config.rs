//! The `keyPledges` section: off by default, and refused unless everything that makes a charge whole is there.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use adam_gateway::config::{Config, FileConfig};
use adam_service::config::file::{FileError, ProcessResolver, load_str};

const EXAMPLE: &str = include_str!("../config.example.yaml");
/// The example has `limits` commented out.
const LIMITS: &str = "limits:
  redis: { url: { file: DIR/limits-redis/url } }
";
const KEYS: &str = "keyPledges: {}
";

/// The example with its secrets in `dir`, signed agents on, and `section` at the top level.
fn file(dir: &std::path::Path, section: &str) -> String {
    let at = dir.display().to_string();
    let signed = format!(
        "  clientHeader: x-edge-kind\n  signedAgents:\n    audience: gateway\n    seal: {{ publicKeysHex: [\"c22b2b6f3c0e2c4a44a3b6c9d3f2a1e0c22b2b6f3c0e2c4a44a3b6c9d3f2a1e0\"] }}\n    redis: {{ url: {{ file: {at}/edge-redis-url }} }}\n    prompt: {{ audience: \"https://api.example.invalid\" }}\n"
    );
    let text = EXAMPLE
        .replace("/secrets/", &format!("{at}/"))
        .replace("  clientHeader: x-edge-kind\n", &signed);
    let text = format!(
        "{text}\n{}",
        format!("{LIMITS}{section}").replace("DIR", &at)
    );
    // Every secret the file names, whatever it is: a Redis address reads as any of them.
    for path in text.split(|c: char| c.is_whitespace() || "{},\"".contains(c)) {
        if path.starts_with(&at) {
            std::fs::create_dir_all(std::path::Path::new(path).parent().unwrap()).unwrap();
            std::fs::write(path, "redis://127.0.0.1:6379/\n").unwrap();
        }
    }
    text
}

fn load(text: &str) -> Result<Config, Vec<FileError>> {
    load_str::<FileConfig>("test.yaml", text, &ProcessResolver)
        .and_then(|loaded| Config::from_file(&loaded))
}

fn errors_of(text: &str) -> String {
    load(text)
        .expect_err("refused")
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn it_is_off_when_absent_and_has_its_defaults_when_there() {
    let dir = tempfile::tempdir().unwrap();
    assert!(load(&file(dir.path(), "")).unwrap().key_pledges.is_none());
    let on = load(&file(dir.path(), KEYS)).unwrap().key_pledges.unwrap();
    assert_eq!(on.internal.port(), 3013);
    assert_eq!(on.ledger_subject, "adam-gateway");
}

#[test]
fn it_needs_the_signature_the_ledger_the_debit_and_the_counter() {
    let dir = tempfile::tempdir().unwrap();
    let whole = file(dir.path(), KEYS);
    // Drop one block of the file: the line `key:` at its indentation, and what is under it.
    let without = |key: &str| {
        let mut dropping = None;
        let kept: Vec<&str> = whole
            .lines()
            .filter(|line| {
                let depth = line.len() - line.trim_start().len();
                if dropping.is_some_and(|at| depth <= at) && !line.trim().is_empty() {
                    dropping = None;
                }
                if line.trim_start().starts_with(key)
                    && line.trim_end() == line.trim_end().trim_start_matches('#')
                {
                    dropping = Some(depth);
                }
                dropping.is_none()
            })
            .collect();
        assert!(
            kept.len() < whole.lines().count(),
            "{key} is not in the file"
        );
        kept.join("\n")
    };
    for (key, says) in [
        ("signedAgents:", "identity.signedAgents"),
        ("debit:", "without budget.treasury.debit"),
        ("treasury:", "budget.treasury"),
        ("limits:", "the Redis of `limits`"),
    ] {
        let errors = errors_of(&without(key));
        assert!(errors.contains(says), "{key}: {errors}");
    }
}

#[test]
fn it_refuses_a_wrong_value_and_a_shared_port() {
    let dir = tempfile::tempdir().unwrap();
    let public = load(&file(dir.path(), "")).unwrap().listen.port();
    let shared = format!("internal: {{ port: {public} }}");
    for (section, at) in [
        ("internal: { port: 0 }", "keyPledges.internal.port"),
        (shared.as_str(), "keyPledges.internal.port"),
        ("internal: { host: gateway }", "keyPledges.internal.host"),
        ("ledgerSubject: \"a b\"", "keyPledges.ledgerSubject"),
        ("owner: someone", "keyPledges"),
    ] {
        let errors = errors_of(&file(dir.path(), &format!("keyPledges:\n  {section}\n")));
        assert!(errors.contains(at), "{section}: {errors}");
    }
}
