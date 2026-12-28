//! A create's body, unpacked: `Content-Encoding: gzip` on `POST {openai}/responses` (ADR-AG-0015).
//!
//! Only an unsigned call gets here with an encoding: the signed path refuses every encoding but `identity` (ADR-AG-0011).
//! A small body can unpack to a very large one, so two limits apply while it is unpacked, never after.

use std::borrow::Cow;
use std::io::Read as _;

use axum::http::{HeaderMap, header};

use crate::api::MAX_BODY;
use crate::error::GatewayError;

/// The one encoding that is read, and what an answer's `Accept-Encoding` tells the caller (RFC 7694).
pub(crate) const ENCODING: &str = "gzip";

/// How many times its packed size a body may unpack to. Text packs about ten to one; what packs a thousand to one is made
/// to exhaust memory.
const MAX_RATIO: usize = 100;

/// A body up to this size is taken whatever its ratio: a short prompt that repeats itself harms nobody.
const RATIO_FREE: usize = 1 << 20;

/// The most bytes a packed body of `packed` bytes may unpack to.
fn limit(packed: usize) -> usize {
    packed.saturating_mul(MAX_RATIO).clamp(RATIO_FREE, MAX_BODY)
}

/// The body as the caller wrote it. Without `Content-Encoding: gzip` it is the bytes as they came: any other encoding is
/// left to the JSON parser, which refuses it.
///
/// # Errors
/// [`GatewayError::RequestTooLarge`] past the limits; [`GatewayError::InvalidRequest`] for bytes that are not whole gzip.
pub(crate) fn unpacked<'a>(
    headers: &HeaderMap,
    body: &'a [u8],
) -> Result<Cow<'a, [u8]>, GatewayError> {
    let packed = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case(ENCODING));
    if !packed {
        return Ok(Cow::Borrowed(body));
    }
    let limit = limit(body.len());
    let mut out = Vec::new();
    // One byte past the limit is enough to know, and no more than that is ever unpacked.
    flate2::read::MultiGzDecoder::new(body)
        .take(limit as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|_| GatewayError::InvalidRequest("the body is not gzip"))?;
    if out.len() > limit {
        return Err(GatewayError::RequestTooLarge);
    }
    Ok(Cow::Owned(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_small_body_may_repeat_itself_and_a_large_one_may_not() {
        assert_eq!(limit(1), RATIO_FREE);
        assert_eq!(limit(100_000), 10_000_000);
        assert_eq!(limit(MAX_BODY), MAX_BODY);
        assert_eq!(limit(usize::MAX), MAX_BODY);
    }
}
