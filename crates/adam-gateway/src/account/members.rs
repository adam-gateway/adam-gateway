//! Whether a person is a member of an account, asked of the identity provider on every call that is signed for one. The gateway
//! keeps no copy of an answer.

use std::time::Duration;

use adam_service::auth::edge::service_headers;
use async_trait::async_trait;
use ciborium::Value;

/// The most an answer may weigh. One is a few bytes.
const MAX_ANSWER: usize = 4096;

/// The identity provider gave no usable answer. Carries nothing it said.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the account's members could not be read")]
pub struct MembersUnavailable;

/// The port. No answer is never read as a membership, nor as none.
#[async_trait]
pub trait AccountMembers: Send + Sync {
    /// Whether `person` is a member of `account`, whatever their role. A person's own account and one nobody knows have none.
    ///
    /// # Errors
    /// [`MembersUnavailable`].
    async fn is_member(&self, person: &str, account: &str) -> Result<bool, MembersUnavailable>;
}

/// The adapter of a deployment: one `POST` to the identity provider, CBOR both ways, in the service's own name.
///
/// The question is `{"args": {"personId": .., "accountId": ..}}` and the answer `{"member": bool}`.
pub struct HttpAccountMembers {
    client: reqwest::Client,
    url: String,
    service: String,
}

impl HttpAccountMembers {
    /// Ask at `url`, the whole address of the question, as `service` (`svc:<name>`), giving up after `timeout`.
    ///
    /// # Errors
    /// When the HTTP client cannot be built.
    pub fn new(url: &str, service: &str, timeout: Duration) -> Result<Self, reqwest::Error> {
        Ok(Self {
            client: reqwest::Client::builder()
                .timeout(timeout)
                // An answer from anywhere but the address the file names is no answer.
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .build()?,
            url: url.to_owned(),
            service: service.to_owned(),
        })
    }
}

fn question(person: &str, account: &str) -> Option<Vec<u8>> {
    let text = |value: &str| Value::Text(value.to_owned());
    let args = Value::Map(vec![
        (text("personId"), text(person)),
        (text("accountId"), text(account)),
    ]);
    let mut out = Vec::new();
    ciborium::into_writer(&Value::Map(vec![(text("args"), args)]), &mut out).ok()?;
    Some(out)
}

fn answer(body: &[u8]) -> Option<bool> {
    let Value::Map(entries) = ciborium::from_reader(body).ok()? else {
        return None;
    };
    entries.iter().find_map(|entry| match entry {
        (Value::Text(key), Value::Bool(member)) if key == "member" => Some(*member),
        _ => None,
    })
}

#[async_trait]
impl AccountMembers for HttpAccountMembers {
    async fn is_member(&self, person: &str, account: &str) -> Result<bool, MembersUnavailable> {
        // The words name the failure and never an id, the address or the body.
        let failed = |reason: &'static str| {
            tracing::warn!(
                reason,
                "the identity provider did not say who is a member of an account"
            );
            MembersUnavailable
        };
        let body = question(person, account).ok_or_else(|| failed("no question"))?;
        let mut request = self
            .client
            .post(&self.url)
            .header("content-type", "application/cbor")
            .header("accept", "application/cbor");
        for (name, value) in service_headers(&self.service) {
            request = request.header(name, value);
        }
        let mut response = request
            .body(body)
            .send()
            .await
            .map_err(|_| failed("no answer"))?;
        match response.status().as_u16() {
            200 => {}
            401 | 403 => return Err(failed("the gateway may not ask")),
            _ => return Err(failed("an unexpected status")),
        }
        let mut read = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| failed("a cut answer"))? {
            if read.len() + chunk.len() > MAX_ANSWER {
                return Err(failed("an answer over the limit"));
            }
            read.extend_from_slice(&chunk);
        }
        answer(&read).ok_or_else(|| failed("an answer that does not read"))
    }
}
