# API keys that write to a person's chats

This page is the reference for a model call made because of an API key: how the gateway decides that the person pays for it, and what
it answers when it refuses. It is **off when the file has no `keyPledges` section**: such a call is then refused with
`403 key_refused`.

A script that holds a key has no device, so nobody signed the message it sends. In place of the message's signature the call carries
the **key's statement**: the person's own device signed that this key may spend up to a limit a month, until a date.

## A call

It is a call of the [signed-agent path](../crates/adam-gateway/README.md#signed-agents) with the statement in
`Prompt-User-Signature`. `Prompt-Binding` still names the agent, the chat and the message, on the word of the workload that signs the
call. The agent needs no change: it passes on what it was given.

```mermaid
sequenceDiagram
    participant A as Agent
    participant G as Gateway
    participant R as The edge's Redis
    participant L as adam-treasury
    participant P as Provider
    A->>G: request signed by the workload, the key's statement, Prompt-Binding
    G->>G: check the workload's signature (signed_agents.rs)
    G->>R: is the person, the key or the device denied? (key_pledge/revocations.rs)
    alt denied, or the statement has ended
        G-->>A: 403 key_refused
    else no answer
        G-->>A: 503 key_unavailable
    else not denied
        G->>L: getBudgetAllowed (key's budget, revision, digest) (key_pledge/gate.rs)
        opt budget_unset: the ledger does not know this statement
            G->>G: check its signature, its person and its device
            G->>L: setBudget (limit, revision, digest)
            G->>L: getBudgetAllowed
        end
        alt not the statement in force
            G-->>A: 403 key_refused
        else the limit or the balance is spent, on a metered call
            G-->>A: 402, the run waits
        else allowed
            G->>P: the call
            P-->>G: answer
            G-->>A: answer
            G->>L: recordRawUsage (the person pays, on the key's budget)
        end
    end
```

```mermaid
stateDiagram-v2
    [*] --> NoStatement
    NoStatement --> InForce: the person's device signs (setBudget)
    InForce --> InForce: a higher revision
    InForce --> LimitReached: 402 key_limit_reached
    LimitReached --> InForce: a new month, or a higher limit
    InForce --> Exhausted: 402 budget_exhausted
    Exhausted --> InForce: the person adds credit
    InForce --> Ended: the end date, the key revoked, the device removed, the person blocked
    Ended --> InForce: a new statement, if the key still stands
    NoStatement --> NoStatement: 403 key_refused
```

The checks run on every call, a free one too: the statement names the person, and nothing of theirs is served on the workload's word
alone.

## The statement

An untagged `COSE_Sign1` in the form of the prompt envelope, payload attached, for the same audience, with `use` **8**, so it never
passes for a prompt or a project's statement. At most 1024 base64url characters. The payload is deterministic CBOR:

`["key-pledge/v1", key id, person, device, revision, end, monthly limit, currency]`

| Field | Rule |
| --- | --- |
| Key id | `key_` and 1 to 60 lower-case letters and digits |
| Person, device | The subject and the device id of the signer's certificate. No `:`, `{` or `}` |
| `revision` | At least 1, higher than every one before it, and at most 60 seconds ahead of the statement's own time |
| `end` | Seconds since the epoch, after the statement's own time and at most 366 days after it |
| Monthly limit | Millionths of the currency, for a UTC month. 0 lets the key spend nothing |
| `currency` | Three capital letters |

It is signed by a key of kind `phone`, `phone-direct`, `desktop` or `web`; a `webhook` key is refused.

**When the signature is checked.** A device's certificate ends days after it was issued, and a statement can run for a year. So the
signature is checked when the ledger learns the statement, and the ledger keeps its digest. Later calls must carry that very
statement. The orchestrator therefore sends each statement to the internal API at once.

## What ends a statement early

The identity provider writes these in the edge's Redis, under the edge's prefix. They are read on each call.

| Key | Value |
| --- | --- |
| `deny:sub:{<person>}` | Present while the person is blocked |
| `deny:{<person>}:key:<key id>` | Present once the key is revoked |
| `deny:{<person>}:device:<device>` | The second the device was removed. What it signed until then no longer holds |

## Refusals

| Status | `error_code` | When |
| --- | --- | --- |
| 402 | `key_limit_reached` | The key's limit of the month is reached |
| 402 | `budget_exhausted` | The person's own balance or debt limit |
| 403 | `key_refused` | The statement ended, was ended, is not the one in force, or is not signed by the person and device it names. A project call, a socket, or keys are off |
| 503 | `key_unavailable` | Redis or the ledger did not answer |

**What can pass a limit.** A limit counts what the ledger has booked, so a key can pass it by the calls in flight
(`budget.maxInFlight`) and by what waits in the debit queue. A model with no price in the statement's currency counts for nothing.

**What a dishonest workload can do.** A workload that may call the gateway and has seen a statement can spend up to that key's limit.
It cannot raise the limit, name another payer or make a statement.

## What changes for such a call

- **The usage record** names the key in `api_key_id`. `project_id` is the key's budget and `member_id` the person. It keeps the thread
  and the message.
- **A person's own model keys** are not used: what a provider bills there counts towards no limit.
- **WebSockets** (the Responses mode and live dictation) are refused: a socket stays open after a key was revoked.

The key's budget in the ledger is a UUID made from the key id: the first 16 bytes of the SHA-256 of `key-pledge/v1:<key id>`, as a
version 8 UUID.

## The internal API

On its own port (`keyPledges.internal.port`, default 3013), for the orchestrator's workload signature alone. CBOR both ways; a failure
is `{class, message}`, as for the [own keys](own-keys.md#the-internal-api).

| Route | Body | Answers |
| --- | --- | --- |
| `PUT /internal/keys/{key}/pledge` | `{statement, ownerSubject}` | `204`, `400 bad_request`, `422 pledge_refused`, `409 stale_revision`, `503 ledger_unavailable` |
| `POST /internal/keys/{key}/pledge/check` | `{statement}` | `204`, `400 bad_request`, `422 pledge_refused`, `503 ledger_unavailable` |

The check says whether a call that carried the statement now would be refused for it. It sees a denial and a newer statement.
A used-up limit and a device certificate that ran out are still `204`. The end is in the statement: the caller reads it there.

## Settings

See `keyPledges` in `config.example.yaml`. It needs what [projects](projects.md#settings) need, without `projects` itself. Switch it on
in the same order: adam-treasury and its `auth.budget_subjects`, every replica of the gateway **and the reconcile job**, then the
section.

To go back to an older version: remove the section first, then wait until the outbox is empty.
