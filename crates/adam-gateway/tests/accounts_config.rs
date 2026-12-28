//! The `accounts` section: off by default, and refused unless everything that makes a charge whole is there.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use adam_gateway::config::{Config, FileConfig};
use adam_service::config::file::{FileError, ProcessResolver, load_str};

const EXAMPLE: &str = include_str!("../config.example.yaml");
const ACCOUNTS: &str = "accounts:
  members: { url: \"http://identity.example.invalid:8080/rpc/procedure.isOrganisationMember\" }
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
    let text = format!("{text}\n{}", section);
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
    assert!(load(&file(dir.path(), "")).unwrap().accounts.is_none());
    let on = load(&file(dir.path(), ACCOUNTS)).unwrap().accounts.unwrap();
    assert_eq!(on.service, "svc:gateway");
    assert_eq!(on.timeout.as_millis(), 1000);
    assert_eq!(
        on.members_url,
        "http://identity.example.invalid:8080/rpc/procedure.isOrganisationMember"
    );
}

#[test]
fn it_needs_the_signature_and_the_ledger() {
    let bare = "accounts:\n  members: { url: \"http://identity.example.invalid/\" }\n";
    let dir = tempfile::tempdir().unwrap();
    let whole = file(dir.path(), ACCOUNTS);
    // The section on a file with neither.
    let start = whole.rfind("\naccounts:").unwrap();
    let head = &whole[..=start];
    let signed = head.find("  signedAgents:").unwrap();
    let after = signed + head[signed..].find("    prompt:").unwrap();
    let end = after + head[after..].find('\n').unwrap() + 1;
    let unsigned = format!("{}{}{bare}", &head[..signed], &head[end..]);
    assert!(
        errors_of(&unsigned).contains("turn on identity.signedAgents"),
        "{}",
        errors_of(&unsigned)
    );
}

#[test]
fn an_address_a_name_or_a_time_that_does_not_read_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    for (members, key) in [
        ("{ url: identity }", "accounts.members.url"),
        (
            "{ url: \"http://i.example.invalid\", service: gateway }",
            "accounts.members.service",
        ),
        (
            "{ url: \"http://i.example.invalid\", service: \"svc:Gate way\" }",
            "accounts.members.service",
        ),
        (
            "{ url: \"http://i.example.invalid\", timeoutMs: 0 }",
            "accounts.members.timeoutMs",
        ),
        (
            "{ url: \"http://i.example.invalid\", timeoutMs: 10001 }",
            "accounts.members.timeoutMs",
        ),
    ] {
        let errors = errors_of(&file(
            dir.path(),
            &format!("accounts:\n  members: {members}\n"),
        ));
        assert!(errors.contains(key), "{members}: {errors}");
    }
}
