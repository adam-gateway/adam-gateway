# Compressed answers

The gateway compresses a streamed answer (`text/event-stream`) and a JSON answer when the caller's `Accept-Encoding` header names an encoding it writes (ADR-AG-0016, ADR-AG-0018). A caller that names none gets the plain answer.

| The caller sends | The answer has |
|---|---|
| `Accept-Encoding: zstd`, alone or among others | `Content-Encoding: zstd` |
| `Accept-Encoding: gzip`, without `zstd` | `Content-Encoding: gzip` |
| Neither, `*`, or the encoding with `q=0` | No `Content-Encoding` |

- **Which answers:** every SSE answer of `/openai/v1/responses`, `/openai/v1/chat/completions` and `/anthropic/v1/messages`, and every JSON answer of 512 bytes or more. Each one says `Vary: Accept-Encoding`.
- **Which are not:** the compact stream (`application/cbor-seq`), audio and shorter JSON answers.
- **When words arrive:** at the same moment as in the plain stream. The gateway flushes the compressor after each piece.
- **When an answer breaks:** the compressed stream has no end mark, so the decoder reports it as cut.

A proxy in front must pass `Accept-Encoding` on. One that compresses by itself may remove it: Envoy Gateway 1.8 does so on each route with a `compressor`. Don't switch that on for the routes of the gateway.

The code is `crates/adam-gateway/src/answer_encoding.rs`.
