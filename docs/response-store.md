# Stored responses

`responses.store` (off when absent) keeps each response the gateway answered, so a caller can read it again and continue from it
(ADR-AG-0001). Without it, `GET`, `DELETE` and `GET …/input_items` of `{openai}/responses/{id}` answer `501`
`response_store_disabled`, and a create keeps nothing.

- **Where.** `redis: { url: { file }, mode, caFile, keyPrefix, timeoutMs }`, shaped like `limits.redis`, default prefix `gw:responses:`.
  Or `memory: {}` for tests and one local process: nothing survives a restart and replicas do not share it.
- **Whose.** Every key carries the account: `{prefix}{account_id}:{response_id}`, and the input items sit in `{…}#input`. The account is
  the edge's `x-account-id`, or the payer on the signed-agent path. Another account's id is `404` `response_not_found`, never `403`.
- **How long.** `responses.retention` (`30d` by default) is the TTL of every key. It is personal data: use Redis with TLS and ACLs.
- **What is kept.** On `POST /responses`, when `store` is not `false`: the final `Response` object as the caller got it (from a JSON
  answer, or the terminal event of the stream, SSE or compact), the input items (a string `input` is one user message; an item with no
  `id` gets `msg_…`), `instructions`, the model id, the provider id and the provider's model name. The write runs after the answer ends, from its own task. A
  store that does not take it is asked three more times within two seconds; each miss counts in the metric, the last one is a warning, and
  the call never fails. No provider key and no request header is stored.
- **Ids.** A Responses upstream's answer keeps its own id. A translated answer (Chat Completions, Anthropic, Gemini) gets
  `resp_` and a simple UUID from the gateway, never the provider's id. The header of a compact stream carries the same id. It also repeats the create's settings (`instructions`,
  `tools`, `tool_choice`, `temperature`, `metadata` and the rest) with OpenAI's defaults for those the create left out, and `null`
  where only the provider knows the value.
- **Reads.** `GET {openai}/responses/{id}` (`include[]` is accepted and ignored; `stream=true` follows a [background response](background.md); on any other it is `400` `stream_not_supported`).
  `DELETE` answers `{"id", "object": "response", "deleted": true}`, then asks a provider that keeps Responses state (not one with
  `keepsResponses: false`) to delete it too
  (best effort, `llm_response_upstream_delete_failures_total`). `GET …/input_items` takes `after`, `limit` (1 to 100, default 20),
  `order` (`asc` or `desc`, default `desc`) and `include[]`. A read is not metered, needs the identity a create needs (`401`), and
  the limits and the balance do not apply to it. A store that does not answer is `503` `response_store_unavailable`.
- **The billing id.** A response of a metered and debited call keeps `usage.billing_id`, the id its debit goes under ([DEBIT.md](../crates/adam-gateway/DEBIT.md)), so a read gives the value the create gave. The compact stream gives it in its trailer, key `5`. A call that was not debited has none.
- **Context.** `GET {openai}/responses/{id}/context` reads the chain that ends with `{id}` and answers how much of the model's
  context window it uses, by category. The same rules apply as for the other reads. With `?project={id}` it reads the
  caller's own response in that shared project, and with `?account={id}` the one an [account](accounts.md) paid for. Details: [context breakdown](context.md).
- **`previous_response_id`.** With a store, an id the account does not have is `404`. On a model that several providers serve, the
  create goes to the upstream that served the stored response, while the model still lists it (ADR-AG-0006). An older record, written
  before the gateway kept the provider model, does not name one: that create is routed by its other keys. A Responses provider that answered the stored
  response gets the id as it is, unless the file says it keeps none (`providers[].keepsResponses: false`, for a server such as
  llama.cpp that speaks the Responses wire but stores nothing and refuses the id). Any other upstream, and such a provider, gets the input items and the output items of the whole chain, oldest first
  (each stored response records the id it continued), then the new input, in `input`, with the id removed. A chain with a missing
  link (expired or deleted), or longer than 4096 responses, is `404` `response_not_found` like an unknown id: the caller sends the
  whole conversation again. The earlier `instructions` are not carried over, and reasoning items are dropped. `conversation` is still refused on a translated upstream. Without a store, nothing changes.
- **One system text.** A Responses provider with `keepsResponses: false` gets every `system` and `developer` message in
  `instructions`, in order, on every create and on the summarising call of `compact`: a chat template can refuse a system message that is not the first. What the store keeps
  is what the caller sent. A provider that keeps its responses gets every message in its place.
- **Reasoning.** The same provider gets the text of each `reasoning` item in `content`, taken from its `summary` when `content` has none:
  llama.cpp refuses the item otherwise. An item with no readable text is left out.
- **`"tools": "previous"`.** A create that continues a stored response may send this word instead of the list (ADR-AG-0015): the
  gateway puts the tools of that response in its place, on every upstream. A stored response without tools is `404`
  `previous_tools_not_found`, and the word without `previous_response_id` is `400`. A create that leaves `tools` out has none, as
  before. Every answer of a create carries `Another-Tools: previous` while the store is on. Send the word only after such an answer:
  a gateway before this rule can lose the tools without an error.
- **A gzip body.** `POST {openai}/responses` reads `Content-Encoding: gzip`, and says so with `Accept-Encoding: gzip` on every
  answer. Unpacked, a body may be 32 MiB, and past 1 MiB at most 100 times its packed size; more is `413` `request_too_large`.
  A damaged body is `400`. A signed call takes no encoding (ADR-AG-0011).
- **Purge an account.** `adam-gateway --config FILE purge-account ACCOUNT_ID` deletes every key under the account's prefix (`SCAN`,
  every primary on a cluster) and prints how many went. What the person wrote in a shared project, or for an account that pays, goes with
  it. It needs a Redis store.
  A service that deletes accounts asks for the same with `DELETE /internal/accounts/{account}`, which `accountErase` turns on: a
  listener of its own (`internal: { host, port }`, default port 3014) that the edge must never reach, and `token: { file }`, the
  bearer token of the caller, at least 32 characters. Only `202` means erased. `401` is a missing or wrong token, `400` an id no
  account can have, `503` a store that did not answer: ask again, the call can repeat. Tests: `tests/account_erase.rs`.
