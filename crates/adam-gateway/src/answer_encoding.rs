//! Answers, compressed (ADR-AG-0016, ADR-AG-0018): an SSE or a JSON answer leaves as zstd or gzip when the caller's
//! `Accept-Encoding` names it.
//!
//! The Responses events repeat themselves: `response.created` and `response.completed` echo the instructions and the whole
//! list of tools, and each word travels in an event of its own. A proxy that compresses JSON by itself may take
//! `Accept-Encoding` out of the request, and then no SSE answer is compressed: so the gateway does both.
//!
//! - **Nothing is held back.** Each piece the answer writes leaves compressed at once: the compressor is flushed after it.
//! - **Only SSE and JSON.** The compact stream (`application/cbor-seq`) says nothing twice and stays as it is (ADR-AG-0011,
//!   decision 14); so do audio, a short JSON answer and an answer that has an encoding already.
//! - **A cut stays a cut.** An answer that fails half way ends without the compressor's last bytes, so the caller sees an
//!   incomplete stream, as it does without compression.

use std::io::{self, Write as _};

use axum::body::{Body, Bytes, HttpBody as _};
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, header};
use axum::middleware::Next;
use axum::response::Response;
use futures_util::StreamExt as _;
use zstd::zstd_safe::CParameter;

/// How hard zstd works. Its own default; a piece is a few hundred bytes, so more effort finds little more.
const ZSTD_LEVEL: i32 = 3;

/// zstd looks back this far, as a power of two: 256 KiB. The echoes of one answer fit, and a stream holds a fraction of the
/// memory that the default of 2 MiB takes.
const ZSTD_WINDOW_LOG: u32 = 18;

/// The size of zstd's two search tables, as a power of two. The defaults for this window take several times the memory, and
/// made the recorded answers of two coding tools no smaller.
const ZSTD_TABLE_LOG: u32 = 14;

/// A JSON answer below this many bytes stays plain: an error or a count is not worth a compressor.
const MIN_JSON_BYTES: u64 = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Encoding {
    Zstd,
    Gzip,
}

impl Encoding {
    const fn token(self) -> &'static str {
        match self {
            Self::Zstd => "zstd",
            Self::Gzip => "gzip",
        }
    }

    /// The smallest one the caller names. `*` names none: a caller that can read zstd says so.
    fn accepted(headers: &HeaderMap) -> Option<Self> {
        [Self::Zstd, Self::Gzip]
            .into_iter()
            .find(|encoding| names(headers, encoding.token()))
    }
}

/// Whether `Accept-Encoding` names `token`, and not with `q=0`, which refuses it (RFC 9110, 12.4.2).
fn names(headers: &HeaderMap, token: &str) -> bool {
    headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|coding| {
            let mut parts = coding.split(';').map(str::trim);
            parts
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case(token))
                && !parts.any(refuses)
        })
}

/// `q=0`, `q=0.0` and so on. A weight that is no number refuses too: the plain answer is always right.
fn refuses(parameter: &str) -> bool {
    parameter
        .split_once('=')
        .filter(|(name, _)| name.trim().eq_ignore_ascii_case("q"))
        .is_some_and(|(_, weight)| !weight.trim().parse::<f32>().is_ok_and(|q| q > 0.0))
}

/// The layer over the customer routes.
pub(crate) async fn compress_answers(request: Request, next: Next) -> Response {
    let accepted = Encoding::accepted(request.headers());
    let mut response = next.run(request).await;
    if !gains(&response) {
        return response;
    }
    // Said on the plain answer too: a cache must not give it to a caller of the other kind, or the reverse.
    response.headers_mut().append(
        header::VARY,
        HeaderValue::from_name(header::ACCEPT_ENCODING),
    );
    let Some(encoding) = accepted else {
        return response;
    };
    let compressor = match Compressor::new(encoding) {
        Ok(compressor) => compressor,
        Err(error) => {
            // The plain answer is as good, so the call goes on.
            tracing::warn!(%error, "an answer leaves uncompressed: the compressor did not start");
            return response;
        }
    };
    let (mut parts, body) = response.into_parts();
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.insert(
        header::CONTENT_ENCODING,
        HeaderValue::from_static(encoding.token()),
    );
    Response::from_parts(parts, compressed(body, compressor))
}

/// Whether this answer is one the gateway compresses.
fn gains(response: &Response) -> bool {
    let headers = response.headers();
    if headers.contains_key(header::CONTENT_ENCODING) || response.body().is_end_stream() {
        return false;
    }
    let kind = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim);
    match kind {
        Some(kind) if kind.eq_ignore_ascii_case("text/event-stream") => true,
        // A length that nobody knows yet is one that may be long.
        Some(kind) if kind.eq_ignore_ascii_case("application/json") => {
            let length = response.body().size_hint().upper();
            length.is_none_or(|bytes| bytes >= MIN_JSON_BYTES)
        }
        _ => false,
    }
}

fn compressed(body: Body, compressor: Compressor) -> Body {
    let pieces = body.into_data_stream();
    Body::from_stream(futures_util::stream::unfold(
        Some((pieces, compressor)),
        |state| async move {
            let (mut pieces, mut compressor) = state?;
            loop {
                let out = match pieces.next().await {
                    // An empty piece has nothing to flush, and over HTTP/2 it would leave as an empty DATA frame.
                    Some(Ok(piece)) if piece.is_empty() => continue,
                    Some(Ok(piece)) => compressor.piece(&piece),
                    // After an error the stream ends here, without the compressor's last bytes.
                    Some(Err(error)) => return Some((Err(io::Error::other(error)), None)),
                    None => return Some((compressor.finish(), None)),
                };
                let next = out.is_ok().then_some((pieces, compressor));
                return Some((out, next));
            }
        },
    ))
}

enum Compressor {
    Zstd(zstd::stream::write::Encoder<'static, Vec<u8>>),
    Gzip(flate2::write::GzEncoder<Vec<u8>>),
}

impl Compressor {
    fn new(encoding: Encoding) -> io::Result<Self> {
        Ok(match encoding {
            Encoding::Zstd => {
                let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), ZSTD_LEVEL)?;
                encoder.set_parameter(CParameter::WindowLog(ZSTD_WINDOW_LOG))?;
                encoder.set_parameter(CParameter::HashLog(ZSTD_TABLE_LOG))?;
                encoder.set_parameter(CParameter::ChainLog(ZSTD_TABLE_LOG))?;
                Self::Zstd(encoder)
            }
            Encoding::Gzip => Self::Gzip(flate2::write::GzEncoder::new(
                Vec::new(),
                flate2::Compression::default(),
            )),
        })
    }

    /// `piece`, whole: the caller can read all of it from what has left so far.
    fn piece(&mut self, piece: &[u8]) -> io::Result<Bytes> {
        let out = match self {
            Self::Zstd(encoder) => {
                encoder.write_all(piece)?;
                encoder.flush()?;
                encoder.get_mut()
            }
            Self::Gzip(encoder) => {
                encoder.write_all(piece)?;
                encoder.flush()?;
                encoder.get_mut()
            }
        };
        Ok(std::mem::take(out).into())
    }

    /// The bytes that end the stream.
    fn finish(self) -> io::Result<Bytes> {
        match self {
            Self::Zstd(encoder) => encoder.finish(),
            Self::Gzip(encoder) => encoder.finish(),
        }
        .map(Bytes::from)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::io::Read as _;

    use super::*;

    fn accepted(value: &str) -> Option<Encoding> {
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT_ENCODING, value.parse().unwrap());
        Encoding::accepted(&headers)
    }

    #[test]
    fn the_smallest_encoding_the_caller_names_is_taken() {
        assert_eq!(accepted("gzip, deflate, br, zstd"), Some(Encoding::Zstd));
        assert_eq!(accepted("zstd,gzip"), Some(Encoding::Zstd));
        assert_eq!(accepted("GZIP;q=0.5"), Some(Encoding::Gzip));
        assert_eq!(accepted("zstd;q=0, gzip"), Some(Encoding::Gzip));
        for none in [
            "",
            "identity",
            "br",
            "*",
            "gzip;q=0",
            "gzip; q=0.000",
            "gzip;q=x",
        ] {
            assert_eq!(accepted(none), None, "{none}");
        }
        assert_eq!(Encoding::accepted(&HeaderMap::new()), None);
    }

    /// What a caller can read after each piece, from the bytes that have left by then.
    fn read_so_far(encoding: Encoding, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        // The stream has not ended, so the reader ends in an error once it has given what is there.
        let _ = match encoding {
            Encoding::Zstd => zstd::stream::read::Decoder::new(bytes)
                .unwrap()
                .read_to_end(&mut out),
            Encoding::Gzip => flate2::read::GzDecoder::new(bytes).read_to_end(&mut out),
        };
        out
    }

    #[test]
    fn every_piece_can_be_read_as_soon_as_it_has_left() {
        for encoding in [Encoding::Zstd, Encoding::Gzip] {
            let mut compressor = Compressor::new(encoding).unwrap();
            let (mut said, mut sent) = (Vec::new(), Vec::new());
            for piece in ["data: one\n\n", "data: two\n\n", "data: one\n\n"] {
                said.extend_from_slice(piece.as_bytes());
                sent.extend_from_slice(&compressor.piece(piece.as_bytes()).unwrap());
                assert_eq!(read_so_far(encoding, &sent), said, "{encoding:?}");
            }
        }
    }

    #[tokio::test]
    async fn an_answer_that_fails_ends_in_the_error_and_not_as_a_whole_stream() {
        let pieces = futures_util::stream::iter([
            Ok(Bytes::from_static(b"data: one\n\n")),
            Ok(Bytes::new()),
            Err(io::Error::other("cut")),
        ]);
        let compressor = Compressor::new(Encoding::Gzip).unwrap();
        let out: Vec<_> = compressed(Body::from_stream(pieces), compressor)
            .into_data_stream()
            .collect()
            .await;
        assert_eq!(out.len(), 2);
        assert!(out[0].is_ok() && out[1].is_err());
    }
}
