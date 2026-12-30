# The model list for Codex

`GET /openai/v1/models/codex.json` lists models in the shape that Codex reads. Codex knows only its own maker's models. For
any other model it needs this list, or it sends tools that the gateway refuses.

## Offer a model to Codex

Add `codex` to a text model in the configuration file:

```yaml
models:
  - id: example-model
    # ...
    codex:
      name: Example Model
      description: Fast, for everyday work.
      priority: 0
```

| Key | Meaning | Default |
|---|---|---|
| `name` | The name in Codex's menu | Required |
| `description` | The line under the name | The model's `description` |
| `priority` | The place in the menu, lowest first | `0`; equal ones keep the order of the file |
| `also` | More rows for the same model | None |

A model without `codex` isn't in the list. A person's own model isn't either. The model list at `GET /openai/v1/models`
doesn't change.

## Offer one model under two names

Codex refuses a list in which two rows have the same id (seen with Codex 0.180.0). So each row in `also` has its own:

```yaml
    codex:
      name: Example Model
      also:
        - id: example-model-quick
          name: Example Model, quick
          defaultEffort: low
```

`name`, `description` and `priority` work as above. `defaultEffort` is the level Codex starts with, and must be one the
model lists. A call to `example-model-quick` is a call to `example-model`: the price, the limits and the usage records are
the model's. `GET /openai/v1/models` doesn't list the second id.

## Use it in Codex

Set the address in `~/.codex/config.toml`:

```toml
[model_providers.example]
base_url = "https://gateway.example/openai/v1"
model_catalog_url = "https://gateway.example/openai/v1/models/codex.json"
wire_api = "responses"
```

Codex sends the provider's key with this request when the list is on the same host as `base_url` (OpenAI's configuration
reference, read 2026-12-30). The route needs no key and ignores one.

## Where the values come from

- The context window, the modalities and the efforts come from the model's own entry. A model that lists `none`
  can answer without thinking, and Codex shows that as a level too.
- The default effort is the model's `reasoning.defaultEffort`.
- The rest is the same for every model: the instructions, the shell tool and the limit on a tool's output
  (`crates/adam-gateway/src/codex_models.rs`).

`codex.json` can't be a model's id. A list for another tool gets its own file name beside this one.
