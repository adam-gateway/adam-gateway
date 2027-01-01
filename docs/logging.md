# Logging

How to set the gateway's log level, and what a provider's refusal logs at each level. This is a reference page.

## Where the level comes from

The log filter is the first of these that is set and valid:

1. The `RUST_LOG` environment variable, when it is set and not empty.
2. `telemetry.logFilter` in the configuration file.
3. The default, `info,tower_http=info`.

A value that is not a valid directive is reported on stderr and skipped, and the next source is used.

Other libraries (HTTP, TLS, Redis clients) stay at INFO and above, and their spans stay dropped, whatever the filter says.
Only this workspace's own crates can be turned up. A filter cannot widen that rule.

## A provider's refusal

When a provider answers with HTTP 4xx or 5xx, the gateway logs it under one target, `adam_gateway::upstream`.

| Level | On | Fields |
|---|---|---|
| WARN | always | `provider`, `upstream_status`, `reason`, `body_bytes`, `provider_message`, `error_type`, `error_code`, `error_param` |
| DEBUG | when asked | `provider`, `upstream_status`, `provider_reason` |
| TRACE | when asked | `provider`, `upstream_status`, `provider_body` |

- `provider_message` is the provider's `error.message`, cut to 200 characters, with every word that holds a digit, an `@`, a `:`
  or a `/` cut, so one refusal can be told from another.
- `error_type`, `error_code` and `error_param` come from the `error` object of the provider's body. Each is kept only when it
  is a string of at most 64 ASCII letters, digits, `_`, `-`, `.`, `[` or `]`; a numeric `code` is kept as its digits.
  Anything else, such as a sentence, is logged as empty. These values are names, so they cannot quote a prompt.
- `provider_reason` is the provider's `error.message`: control characters become spaces, words of 24 characters or more are cut
  out, and it is cut to 300 characters. A caller of a large body already receives this text.
- `provider_body` is the body as received: invalid UTF-8 is replaced, control characters become spaces, and it is cut to 4096
  bytes.

`provider_reason` and `provider_body` can quote the prompt or what the model wrote. Turn them on for a diagnosis and off
after. The DEBUG and TRACE events are not built while their level is off.

## A request the provider's wire cannot carry

When an adapter has no place for a part of the request, the gateway answers `400` `unsupported_for_model` and calls no provider.
It logs that at WARN with `reason`, a fixed sentence that names the part and never its value.

## A call that gave no answer

A text call that passed the gateway's own checks and then failed leaves one log record with the event name
`another.llm_gateway.call_failed`. It goes where the usage records go. It is not usage: it has no token count, and no debit is made
from it. One call has a usage record or this one, never both.

| Attribute | Meaning |
|---|---|
| `account_id`, `member_id`, `project_id`, `azp`, `app`, `model`, `event_id`, `occurred_at`, `operation`, `duration_ms` | as in the usage record |
| `status` | the HTTP status the caller got; 200 for a stream that broke after it began |
| `error_code` | `provider_rejected_request`, `provider_limited`, `provider_unavailable`, `provider_failed`, `interrupted`, or the `error.code` of the gateway's own refusal |

The provider's words are never in it. A call the caller left, a call refused before the gateway chose to ask a provider (no
balance, a rate limit, an unknown model) and a speech or transcription call leave no such record.

## Examples

```sh
RUST_LOG=info                                          # the default detail
RUST_LOG=info,adam_gateway::upstream=debug             # also the provider's reason
RUST_LOG=info,adam_gateway::upstream=trace             # also the provider's body
```

Every field name a log line may carry is on a reviewed list (`ALLOWED_FIELDS` in `adam_service::telemetry`), and a test refuses
any other.
