# Accounts: a member calls, the account pays

This page is the reference for a call made for an account of several members: how the gateway decides that the account pays, and what
it answers when it refuses. It follows ADR-AG-0014. It is **off when the file has no `accounts` section**: a prompt signed for an
account is then refused with `403 account_refused`.

One rule holds on every path: **a call for an account is never charged to its person.** What cannot be checked is refused.

## A call

The person's device signs the account's id as the sixth item of the prompt's binding:

`[agent, content_sha256, msg, props_sha256, thread, account]`

The id is 1 to 64 characters of `A-Za-z0-9_-`. A prompt for the person's own account keeps the five items it always had.

```mermaid
sequenceDiagram
    participant A as Agent
    participant G as Gateway
    participant I as Identity provider
    participant L as adam-treasury
    participant P as Provider
    A->>G: request, the person's signed prompt that names the account
    G->>G: check both signatures of the call (signed_agents.rs)
    G->>I: POST accounts.members.url {personId, accountId}
    alt not a member
        G-->>A: 403 account_refused
    else no answer
        G-->>A: 503 account_unavailable
    else a member
        G->>L: getAllowed (owner: account, member: person)
        alt refused
            G-->>A: 402, the run waits
        else allowed
            G->>P: the call
            P-->>G: answer
            G-->>A: answer
            G->>L: recordRawUsage (owner: account, member: person)
        end
    end
```

The gateway asks on every call and keeps no answer, so a person who was removed is refused from their next call.

On the edge's path the edge checks the membership and stamps the account beside the person. The gateway reads both when
`identity.personHeader` names the person's header; without it the stamped account is the person, as before.

## Refusals

| Status | `error_code` | When |
| --- | --- | --- |
| 402 | `account_member_limit_reached` | The member's cap of the month is reached |
| 402 | `account_exhausted` | The account's own balance or debt limit |
| 403 | `account_refused` | The person is not a member, the call names a project or carries an API key's statement, a socket, or accounts are off |
| 503 | `account_unavailable` | The identity provider did not answer |

**What can pass a limit.** A call is debited when it ends. So a member can pass their cap, and the members together the account's
balance, by the calls they have in flight: `budget.maxInFlight` for each of them.

## What changes for such a call

- **The usage record** names the account as `account_id` and the person as `member_id`. It has no thread and no message id.
- **What the gateway keeps** (stored responses, background runs, the routing key) belongs to the person *in that account*. No other
  member finds it. `GET …/responses/{id}/context?account={account}` reads the caller's own.
- **What it counts** (the rate limit, the calls in flight) and the files it reads stay the person's.
- **A person's own model keys** are not listed or used.
- **WebSockets** are refused: membership is checked per request, and a socket stays open.
- **The reconciler** sends a lost debit again with the same account and member.

## Settings

See `accounts` in `config.example.yaml`. It needs `identity.signedAgents` and `budget.mode: enforce` with `budget.treasury` and its
`debit`. The identity provider must let `accounts.members.service` ask. The question and the answer are CBOR:
`{"args": {"personId": …, "accountId": …}}` and `{"member": true}`.

Switch it on in this order. An older reconcile job skips the record of such a call, so a lost debit would stay lost.

1. Update every replica of the gateway **and the reconcile job**.
2. Add the `accounts` section.
