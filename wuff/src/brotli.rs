//! Built-in WOFF2 Brotli decompression, backed by `brotli-decompressor`.
//!
//! This module is only compiled when the `brotli` feature is enabled. It plugs the
//! `brotli-decompressor` crate into [`decompress_woff2_with_custom_brotli`](crate::decompress_woff2_with_custom_brotli)
//! and [`Woff2Decoder`](crate::Woff2Decoder) using an `alloc`-backed allocator, so it works on
//! `no_std` targets (with a global allocator).

use alloc::{boxed::Box, vec, vec::Vec};
use core::error::Error;

use brotli_decompressor::{BrotliDecompressStream, BrotliResult, BrotliState};

use crate::stream::{DecompressProgress, DecompressStatus, StreamDecompressor};
use crate::{Woff2Decoder, WuffErr, decompress_woff2_with_custom_brotli};

/// A `Box<[T]>` wrapper implementing the allocation traits that `brotli-decompressor`
/// requires, so the decoder can allocate through the global allocator (`alloc`) rather
/// than depending on `std`. This is the no_std equivalent of the crate's built-in
/// `StandardAlloc` (which is only available behind its `std` feature).
struct Rebox<T>(Box<[T]>);

impl<T> Default for Rebox<T> {
    fn default() -> Self {
        Rebox(Vec::new().into_boxed_slice())
    }
}

impl<T> brotli_decompressor::SliceWrapper<T> for Rebox<T> {
    fn slice(&self) -> &[T] {
        &self.0
    }
}

impl<T> brotli_decompressor::SliceWrapperMut<T> for Rebox<T> {
    fn slice_mut(&mut self) -> &mut [T] {
        &mut self.0
    }
}

/// Zero-sized allocator handing out `Rebox` cells backed by the global allocator.
struct HeapAlloc;

impl<T: Clone + Default> brotli_decompressor::Allocator<T> for HeapAlloc {
    type AllocatedMemory = Rebox<T>;
    fn alloc_cell(&mut self, len: usize) -> Rebox<T> {
        Rebox(vec![T::default(); len].into_boxed_slice())
    }
    fn free_cell(&mut self, _data: Rebox<T>) {}
}

/// The bundled streaming Brotli decompressor (backed by the `brotli-decompressor` crate), for use
/// with [`Woff2Decoder`].
///
/// Decompresses a single Brotli stream incrementally via the [`StreamDecompressor`] trait.
pub struct BrotliDecompressor {
    state: BrotliState<HeapAlloc, HeapAlloc, HeapAlloc>,
}

impl BrotliDecompressor {
    /// Create a decompressor ready to decode a new Brotli stream
    pub fn new() -> Self {
        Self {
            state: BrotliState::new(HeapAlloc, HeapAlloc, HeapAlloc),
        }
    }
}

impl Default for BrotliDecompressor {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamDecompressor for BrotliDecompressor {
    fn decompress(
        &mut self,
        input: &[u8],
        output: &mut [u8],
    ) -> Result<DecompressProgress, Box<dyn Error>> {
        let mut available_in = input.len();
        let mut input_offset = 0usize;
        let mut available_out = output.len();
        let mut output_offset = 0usize;
        let mut total_out = 0usize;

        // `BrotliDecompressStream` never writes past the end of `output`: a stream that would
        // expand further stops with `NeedsMoreOutput`, which the WOFF2 decoder treats as an error.
        let result = BrotliDecompressStream(
            &mut available_in,
            &mut input_offset,
            input,
            &mut available_out,
            &mut output_offset,
            output,
            &mut total_out,
            &mut self.state,
        );

        let status = match result {
            BrotliResult::ResultSuccess => DecompressStatus::Finished,
            BrotliResult::NeedsMoreInput => DecompressStatus::NeedsMoreInput,
            BrotliResult::NeedsMoreOutput => DecompressStatus::NeedsMoreOutput,
            BrotliResult::ResultFailure => return Err(Box::new(WuffErr::GenericError)),
        };

        Ok(DecompressProgress {
            consumed: input_offset,
            written: output_offset,
            status,
        })
    }
}

fn decompress_brotli(
    compressed_data: &[u8],
    expected_size: usize,
) -> Result<Vec<u8>, Box<dyn Error>> {
    // Allocate the output buffer once, up front, at exactly the (trusted) expected size and
    // decompress directly into it. `expected_size` is a HARD upper bound on the output: a stream
    // that would expand further stops with `NeedsMoreOutput` rather than driving an unbounded
    // allocation. This mirrors the reference C++ decoder, which decompresses into a fixed-size
    // buffer and rejects the result unless the decoded size matches exactly.
    let mut output = vec![0u8; expected_size];
    let progress = BrotliDecompressor::new().decompress(compressed_data, &mut output)?;

    // Require a clean end-of-stream producing exactly `expected_size` bytes. Any trailing WOFF2
    // padding bytes (up to 3, counted in `totalCompressedSize`) are harmless: the decoder reports
    // success at end-of-stream and simply leaves them unconsumed in the input.
    if progress.status != DecompressStatus::Finished || progress.written != expected_size {
        return Err(Box::new(WuffErr::GenericError));
    }

    Ok(output)
}

/// Decompress a WOFF2 file using the built-in brotli decompressor
pub fn decompress_woff2(raw_woff_data: &[u8]) -> Result<Vec<u8>, WuffErr> {
    decompress_woff2_with_custom_brotli(raw_woff_data, &mut decompress_brotli)
}

impl Woff2Decoder<BrotliDecompressor> {
    /// Create a streaming WOFF2 decoder using the built-in brotli decompressor
    pub fn new() -> Self {
        Self::with_custom_brotli(BrotliDecompressor::new())
    }
}

impl Default for Woff2Decoder<BrotliDecompressor> {
    fn default() -> Self {
        Self::new()
    }
}

/// Decompress a WOFF2 file read from `reader`, using the built-in brotli decompressor.
///
/// The file is decoded as it is read (see [`Woff2Decoder`]) rather than being read into memory
/// first. Decoding errors are reported as [`std::io::ErrorKind::InvalidData`]; read errors are
/// passed through.
///
/// ```no_run
/// # fn main() -> std::io::Result<()> {
/// let file = std::fs::File::open("font.woff2")?;
/// let otf_bytes = wuff::decompress_woff2_from_reader(file)?;
/// # Ok(()) }
/// ```
#[cfg(feature = "std")]
#[cfg_attr(docsrs, doc(cfg(feature = "std")))]
pub fn decompress_woff2_from_reader<R: std::io::Read>(reader: R) -> std::io::Result<Vec<u8>> {
    Woff2Decoder::new().read_from(reader)
}
