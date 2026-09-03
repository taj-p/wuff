//! Shared plumbing for the streaming decoders ([`Woff2Decoder`](crate::Woff2Decoder) and
//! [`Woff1Decoder`](crate::Woff1Decoder)): the [`StreamDecompressor`] trait that pluggable
//! compression backends implement, and helpers for parsing a byte stream incrementally.

use alloc::{boxed::Box, vec::Vec};
use core::error::Error;

use crate::error::{WuffErr, bail, bail_if};

/// The outcome of a call to [`StreamDecompressor::decompress`], other than the byte counts.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DecompressStatus {
    /// The end of the compressed stream has not been reached and no further progress can be made
    /// without more input. Any input that was not consumed will be passed again on the next call.
    NeedsMoreInput,
    /// The output buffer is full but the compressed stream has more data to write.
    ///
    /// The streaming decoders always provide an output buffer sized exactly to the declared
    /// uncompressed size, so they treat this as an error (the stream is larger than declared).
    NeedsMoreOutput,
    /// The end of the compressed stream was reached. `decompress` will not be called again.
    Finished,
}

/// Progress made by a single call to [`StreamDecompressor::decompress`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct DecompressProgress {
    /// Number of bytes consumed from the start of `input`
    pub consumed: usize,
    /// Number of bytes written to the start of `output`
    pub written: usize,
    /// Why the call returned
    pub status: DecompressStatus,
}

/// An incremental decompressor for a single compressed stream (a Brotli stream for WOFF2, or a
/// zlib stream for a WOFF1 table).
///
/// Implement this trait to plug a custom compression backend into the streaming decoders
/// ([`Woff2Decoder::with_custom_brotli`](crate::Woff2Decoder::with_custom_brotli) and
/// [`Woff1Decoder::with_custom_z`](crate::Woff1Decoder::with_custom_z)). Implementations for the
/// bundled backends are provided behind the `brotli` and `z` features
/// ([`BrotliDecompressor`](crate::BrotliDecompressor) and [`ZlibDecompressor`](crate::ZlibDecompressor)).
pub trait StreamDecompressor {
    /// Decompress as much of `input` as possible into `output`.
    ///
    /// Implementations must consume input from the front of `input` and write decompressed data
    /// to the front of `output`, reporting how much of each they used along with a status. They
    /// may consume less than all of `input` (the remainder is passed again on the next call), and
    /// may buffer consumed input internally. Once `Finished` is returned no further calls are made.
    ///
    /// Implementations must make progress (consume or write at least one byte) whenever `input`
    /// is non-empty and the stream has not ended, unless they report `NeedsMoreOutput`.
    fn decompress(
        &mut self,
        input: &[u8],
        output: &mut [u8],
    ) -> Result<DecompressProgress, Box<dyn Error>>;
}

/// Feed `input` (which lies entirely within the compressed stream) through `decompressor`,
/// writing the decompressed data into `output` starting at `*written` (which is advanced).
///
/// `output` is the complete, fixed-size buffer for the stream, so the decompressor asking for
/// more output space means the stream is larger than it should be, which is an error.
///
/// Returns `true` once the decompressor reports that the stream has ended. Any input that has not
/// been consumed at that point is ignored by the caller.
pub(crate) fn drive_decompressor<D: StreamDecompressor>(
    decompressor: &mut D,
    mut input: &[u8],
    output: &mut [u8],
    written: &mut usize,
) -> Result<bool, WuffErr> {
    while !input.is_empty() {
        let progress = decompressor
            .decompress(input, &mut output[*written..])
            .map_err(|_| WuffErr::GenericError)?;

        // Guard against a misbehaving decompressor reporting more progress than is possible.
        bail_if!(progress.consumed > input.len());
        bail_if!(progress.written > output.len() - *written);

        input = &input[progress.consumed..];
        *written += progress.written;

        match progress.status {
            DecompressStatus::Finished => return Ok(true),
            // The stream contains more data than the declared uncompressed size.
            DecompressStatus::NeedsMoreOutput => bail!(),
            DecompressStatus::NeedsMoreInput => {
                // There is unconsumed input, so a decompressor that made no progress at all is
                // stuck; bail rather than looping forever.
                bail_if!(progress.consumed == 0 && progress.written == 0);
            }
        }
    }

    Ok(false)
}

/// Incrementally parse one bounded-size unit (a header, a directory entry, a table index, ...)
/// from a stream of bytes that arrives in arbitrary chunks.
///
/// `pending` holds bytes carried over from earlier chunks that have not been parsed yet (it is
/// shared between consecutive units). `chunk` is the current chunk; it is advanced past any bytes
/// that were consumed (either parsed, or moved into `pending`).
///
/// `parse` must succeed whenever it is given at least `max_size` bytes of *valid* input, and must
/// consume at most `max_size` bytes. This means a failure with `max_size` or more bytes available
/// is a genuine error, whereas a failure with fewer bytes might just mean the unit is truncated
/// and more input is needed.
///
/// Returns `Ok(Some(value))` once the unit is parsed, or `Ok(None)` if more input is needed (in
/// which case all of `chunk` has been buffered in `pending`).
///
/// Bounding each unit by `max_size` bounds the work done per byte received: a unit is
/// re-parsed at most `max_size` times.
pub(crate) fn parse_unit<T>(
    pending: &mut Vec<u8>,
    chunk: &mut &[u8],
    max_size: usize,
    parse: impl FnOnce(&mut &[u8]) -> Result<T, WuffErr>,
) -> Result<Option<T>, WuffErr> {
    if pending.is_empty() {
        // Fast path: parse directly out of the chunk, avoiding a copy.
        let mut input = *chunk;
        match parse(&mut input) {
            Ok(value) => {
                *chunk = input;
                Ok(Some(value))
            }
            Err(err) if chunk.len() >= max_size => Err(err),
            Err(_) => {
                pending.extend_from_slice(chunk);
                *chunk = &[];
                Ok(None)
            }
        }
    } else {
        // Top the pending buffer up to (at most) `max_size` bytes and parse out of it. Because the
        // previous unit may have left more than `max_size` bytes pending, guard the subtraction.
        let take = max_size.saturating_sub(pending.len()).min(chunk.len());
        pending.extend_from_slice(&chunk[..take]);
        *chunk = &chunk[take..];

        let mut input = pending.as_slice();
        match parse(&mut input) {
            Ok(value) => {
                let consumed = pending.len() - input.len();
                pending.drain(..consumed);
                Ok(Some(value))
            }
            Err(err) if pending.len() >= max_size => Err(err),
            Err(_) => {
                // We took as much of the chunk as we could without exceeding `max_size`, and we
                // still have fewer than `max_size` bytes, so the chunk must have been exhausted.
                debug_assert!(chunk.is_empty());
                Ok(None)
            }
        }
    }
}

/// Size of the buffer used by the `read_from` helpers to read from a `std::io::Read`
#[cfg(feature = "std")]
pub(crate) const READ_BUF_SIZE: usize = 8 * 1024;

/// Convert a decoding error into an `std::io::Error` for the `std::io` integrations
#[cfg(feature = "std")]
pub(crate) fn invalid_data(err: WuffErr) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, err)
}

/// Split `chunk` at `n` (or at its end if shorter), returning the head and advancing `chunk`
/// past it.
pub(crate) fn take_up_to<'a>(chunk: &mut &'a [u8], n: usize) -> &'a [u8] {
    let n = n.min(chunk.len());
    let (head, tail) = chunk.split_at(n);
    *chunk = tail;
    head
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Buf;

    fn parse_u32(input: &mut &[u8]) -> Result<u32, WuffErr> {
        Ok(input.try_get_u32()?)
    }

    #[test]
    fn parse_unit_direct_from_chunk() {
        let mut pending = Vec::new();
        let mut chunk: &[u8] = &[0, 0, 0, 1, 0, 0, 0, 2, 9];
        assert_eq!(
            parse_unit(&mut pending, &mut chunk, 4, parse_u32).unwrap(),
            Some(1)
        );
        assert_eq!(
            parse_unit(&mut pending, &mut chunk, 4, parse_u32).unwrap(),
            Some(2)
        );
        assert_eq!(chunk, &[9]);
        assert!(pending.is_empty());
    }

    #[test]
    fn parse_unit_across_chunks() {
        let mut pending = Vec::new();
        let mut chunk: &[u8] = &[0, 0];
        assert_eq!(
            parse_unit(&mut pending, &mut chunk, 4, parse_u32).unwrap(),
            None
        );
        assert!(chunk.is_empty());
        assert_eq!(pending, &[0, 0]);

        let mut chunk: &[u8] = &[0];
        assert_eq!(
            parse_unit(&mut pending, &mut chunk, 4, parse_u32).unwrap(),
            None
        );

        // The chunk completes the unit and carries the start of the next one, which is left in
        // the chunk (only the byte needed to complete the unit is taken).
        let mut chunk: &[u8] = &[7, 0, 0];
        assert_eq!(
            parse_unit(&mut pending, &mut chunk, 4, parse_u32).unwrap(),
            Some(7)
        );
        assert_eq!(chunk, &[0, 0]);
        assert!(pending.is_empty());
    }

    #[test]
    fn parse_unit_leftover_pending_larger_than_next_unit() {
        // A previous unit left 6 bytes pending, but the next unit is only 4 bytes.
        let mut pending = alloc::vec![0, 0, 0, 5, 0, 0];
        let mut chunk: &[u8] = &[0, 6, 1];
        assert_eq!(
            parse_unit(&mut pending, &mut chunk, 4, parse_u32).unwrap(),
            Some(5)
        );
        assert_eq!(pending, &[0, 0]);
        assert_eq!(chunk, &[0, 6, 1]);
        assert_eq!(
            parse_unit(&mut pending, &mut chunk, 4, parse_u32).unwrap(),
            Some(6)
        );
        assert!(pending.is_empty());
        assert_eq!(chunk, &[1]);
    }

    #[test]
    fn parse_unit_reports_genuine_errors_once_enough_data_is_available() {
        fn parse_nonzero(input: &mut &[u8]) -> Result<u8, WuffErr> {
            let value = input.try_get_u8()?;
            bail_if!(value == 0);
            Ok(value)
        }
        let mut pending = Vec::new();
        let mut chunk: &[u8] = &[0, 1];
        assert!(parse_unit(&mut pending, &mut chunk, 1, parse_nonzero).is_err());

        // With fewer than `max_size` bytes the failure is deferred until more data arrives.
        let mut pending = Vec::new();
        let mut chunk: &[u8] = &[0];
        assert_eq!(
            parse_unit(&mut pending, &mut chunk, 2, parse_nonzero).unwrap(),
            None
        );
        let mut chunk: &[u8] = &[1];
        assert!(parse_unit(&mut pending, &mut chunk, 2, parse_nonzero).is_err());
    }
}
