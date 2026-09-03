//! Streaming (incremental) WOFF2 decoder.
//!
//! See [`Woff2Decoder`].

use alloc::{vec, vec::Vec};
use core::mem;

use crate::{
    Tag,
    decompress_woff2::{reconstruct_woff2, validate_block_layout, validate_sizes},
    error::{WuffErr, bail_if},
    stream::{StreamDecompressor, drive_decompressor, parse_unit, take_up_to},
    woff::headers::{
        CollectionDirectory, CollectionDirectoryEntry, TableDirectory, TableDirectoryEntry,
        WoffHeader, WoffVersion,
    },
};

/// Where in the WOFF2 file the decoder is up to
enum State {
    /// Waiting for the 48-byte WOFF2 header
    Header,
    /// Parsing table directory entries (`remaining` still to parse)
    TableDirectory { remaining: usize },
    /// Parsing the collection directory header (`version` and `numFonts`). Collections only.
    CollectionHeader,
    /// Parsing the collection directory's font entries. Collections only.
    CollectionFonts {
        remaining_fonts: usize,
        current: Option<PartialFontEntry>,
    },
    /// All directories have been parsed: validate them and set up for decompression
    DirectoriesComplete,
    /// Feeding the compressed data block to the decompressor
    CompressedData,
    /// The (ignored) metadata and private data blocks, which follow the compressed data block
    Trailer,
}

/// A collection directory font entry whose table indices are still being parsed
struct PartialFontEntry {
    flavor: Tag,
    num_tables: usize,
    table_indices: Vec<u16>,
}

/// A streaming WOFF2 decoder: decodes a WOFF2 font from a stream of bytes, without requiring the
/// whole file to be in memory first.
///
/// Feed the file to the decoder in whatever chunks it arrives in with [`push`](Self::push), then
/// call [`finish`](Self::finish) once the input has ended to get the decoded OpenType font.
/// Chunk boundaries can fall anywhere. The output is byte-identical to that of
/// [`decompress_woff2`](crate::decompress_woff2).
///
/// The WOFF2 header and directories are parsed as soon as they arrive, and the compressed data
/// block is fed to the Brotli decompressor incrementally as it arrives, so the compressed input is
/// never buffered (beyond what the decompressor holds internally). The decompressed table data
/// must be held in full, however, because the reconstructed font's table directory (checksums,
/// offsets and lengths) can only be finalised once every table has been reconstructed. Peak memory
/// use is therefore the decompressed data plus the reconstructed font, versus the compressed data
/// plus the decompressed data plus the reconstructed font for the one-shot API.
///
/// With the `std` feature enabled, the decoder also implements [`std::io::Write`], and
/// [`read_from`](Self::read_from) drives it from a [`std::io::Read`].
///
/// ```no_run
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use wuff::Woff2Decoder;
///
/// let mut decoder = Woff2Decoder::new();
/// for chunk in incoming_chunks() {
///     decoder.push(&chunk)?;
/// }
/// let otf_bytes = decoder.finish()?;
/// # Ok(()) }
/// # fn incoming_chunks() -> Vec<Vec<u8>> { unimplemented!() }
/// ```
///
/// Once `push` or `finish` has returned an error the decoder is poisoned and every further call
/// returns an error; create a new decoder to decode another font.
pub struct Woff2Decoder<D: StreamDecompressor> {
    decompressor: D,
    state: State,
    /// Set once an error has been returned: the decoder's state is no longer meaningful
    failed: bool,
    /// Bytes carried over between pushes while parsing the header and directories. Never holds
    /// more than a few dozen bytes.
    pending: Vec<u8>,
    /// Total number of bytes pushed so far
    bytes_received: u64,
    header: Option<WoffHeader>,
    table_directory: TableDirectory,
    /// Collection directory `version` field (collections only)
    collection_version: u32,
    /// Collection directory font entries parsed so far (collections only)
    fonts: Vec<CollectionDirectoryEntry>,
    /// The final collection directory (with tables sorted into output order). Set when the
    /// directories are complete.
    collection_directory: Option<CollectionDirectory>,
    /// Decompressed data block, sized up-front to `table_directory.uncompressed_size`
    decompressed: Vec<u8>,
    /// Number of bytes of `decompressed` that have been written
    decompressed_len: usize,
    /// Whether the decompressor has reported the end of the Brotli stream
    decompressor_finished: bool,
    /// Bytes of the compressed data block that have not yet been received
    compressed_remaining: usize,
}

impl<D: StreamDecompressor> Woff2Decoder<D> {
    /// Create a decoder which decompresses the WOFF2 compressed data block with a custom Brotli
    /// decompressor.
    ///
    /// Use this to bring your own Brotli implementation (for example to share one you already
    /// depend on, or when the `brotli` feature is disabled).
    pub fn with_custom_brotli(decompressor: D) -> Self {
        Self {
            decompressor,
            state: State::Header,
            failed: false,
            pending: Vec::new(),
            bytes_received: 0,
            header: None,
            table_directory: TableDirectory::with_capacity(0),
            collection_version: 0,
            fonts: Vec::new(),
            collection_directory: None,
            decompressed: Vec::new(),
            decompressed_len: 0,
            decompressor_finished: false,
            compressed_remaining: 0,
        }
    }

    /// Feed the next chunk of the WOFF2 file to the decoder.
    ///
    /// Returns an error as soon as the data received so far is known to be invalid.
    pub fn push(&mut self, chunk: &[u8]) -> Result<(), WuffErr> {
        bail_if!(self.failed);
        let result = self.push_inner(chunk);
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    /// Signal the end of the input and reconstruct the OpenType font.
    pub fn finish(self) -> Result<Vec<u8>, WuffErr> {
        bail_if!(self.failed);

        let header = self.header.as_ref().ok_or(WuffErr::GenericError)?;

        // The input must be exactly as long as the header claims. Because block offsets were
        // validated against the header's length, this also confirms those validations.
        bail_if!(self.bytes_received != header.length as u64);

        // The compressed data block must have been received in full (and the Brotli stream ended
        // within it, which is checked when the block completes).
        bail_if!(!matches!(self.state, State::Trailer));

        let collection_directory = self
            .collection_directory
            .as_ref()
            .expect("set before entering the compressed data block");

        reconstruct_woff2(
            header,
            &self.table_directory,
            collection_directory,
            &self.decompressed,
        )
    }

    fn push_inner(&mut self, mut chunk: &[u8]) -> Result<(), WuffErr> {
        self.bytes_received = self.bytes_received.saturating_add(chunk.len() as u64);
        if let Some(header) = &self.header {
            // The header declares the file length; reject anything beyond it straight away.
            bail_if!(self.bytes_received > header.length as u64);
        }

        // Each iteration either consumes input, or advances the state without needing any (state
        // transitions are eager so that they never wait for a subsequent push).
        loop {
            match &mut self.state {
                State::Header => {
                    let Some(header) = parse_unit(
                        &mut self.pending,
                        &mut chunk,
                        WoffHeader::size_for(WoffVersion::Woff2),
                        |input| WoffHeader::parse(input),
                    )?
                    else {
                        return Ok(());
                    };
                    bail_if!(header.woff_version != WoffVersion::Woff2);
                    bail_if!(self.bytes_received > header.length as u64);

                    self.table_directory =
                        TableDirectory::with_capacity(header.num_tables as usize);
                    self.state = State::TableDirectory {
                        remaining: header.num_tables as usize,
                    };
                    self.header = Some(header);
                }

                State::TableDirectory { remaining } => {
                    if *remaining == 0 {
                        let header = self.header.as_ref().expect("parsed");
                        self.state = if header.is_collection() {
                            State::CollectionHeader
                        } else {
                            State::DirectoriesComplete
                        };
                        continue;
                    }

                    let Some((entry, entry_size)) = parse_unit(
                        &mut self.pending,
                        &mut chunk,
                        TableDirectory::WOFF2_ENTRY_MAX_SIZE,
                        |input| {
                            let before = input.len();
                            let entry = TableDirectoryEntry::parse_woff2(input)?;
                            Ok((entry, before - input.len()))
                        },
                    )?
                    else {
                        return Ok(());
                    };
                    self.table_directory.push_woff2_entry(entry, entry_size)?;
                    *remaining -= 1;
                }

                State::CollectionHeader => {
                    let Some((version, num_fonts)) = parse_unit(
                        &mut self.pending,
                        &mut chunk,
                        CollectionDirectory::HEADER_MAX_SIZE,
                        |input| CollectionDirectory::parse_header(input),
                    )?
                    else {
                        return Ok(());
                    };
                    self.collection_version = version;
                    self.fonts = Vec::with_capacity(num_fonts as usize);
                    self.state = State::CollectionFonts {
                        remaining_fonts: num_fonts as usize,
                        current: None,
                    };
                }

                State::CollectionFonts {
                    remaining_fonts,
                    current,
                } => {
                    if *remaining_fonts == 0 {
                        self.state = State::DirectoriesComplete;
                        continue;
                    }

                    let Some(font) = current else {
                        // Start of a font entry: numTables and flavor
                        let Some((num_tables, flavor)) = parse_unit(
                            &mut self.pending,
                            &mut chunk,
                            CollectionDirectoryEntry::FIXED_PART_MAX_SIZE,
                            |input| CollectionDirectoryEntry::parse_fixed_part(input),
                        )?
                        else {
                            return Ok(());
                        };
                        *current = Some(PartialFontEntry {
                            flavor,
                            num_tables: num_tables as usize,
                            table_indices: Vec::with_capacity(num_tables as usize),
                        });
                        continue;
                    };

                    // One table index at a time
                    let tables = &self.table_directory;
                    let Some(table_index) = parse_unit(
                        &mut self.pending,
                        &mut chunk,
                        CollectionDirectoryEntry::INDEX_MAX_SIZE,
                        |input| CollectionDirectoryEntry::parse_table_index(input, tables),
                    )?
                    else {
                        return Ok(());
                    };
                    font.table_indices.push(table_index);

                    if font.table_indices.len() == font.num_tables {
                        let font = current.take().expect("checked above");
                        let entry = CollectionDirectoryEntry::from_table_indices(
                            font.flavor,
                            font.table_indices,
                            tables,
                        )?;
                        self.fonts.push(entry);
                        *remaining_fonts -= 1;
                    }
                }

                State::DirectoriesComplete => {
                    // The compressed data block starts right after the directories, i.e. at the
                    // number of bytes parsed so far.
                    let compressed_offset =
                        self.bytes_received - chunk.len() as u64 - self.pending.len() as u64;
                    self.start_compressed_data(compressed_offset as usize)?;
                }

                State::CompressedData => {
                    if chunk.is_empty() {
                        return Ok(());
                    }
                    let data = take_up_to(&mut chunk, self.compressed_remaining);
                    self.feed_compressed_data(data)?;
                }

                State::Trailer => {
                    // The metadata and private data blocks are not needed to reconstruct the font.
                    // Their layout was validated from the header, and their bytes are accounted for
                    // by the length check in `finish`.
                    return Ok(());
                }
            }
        }
    }

    /// Validate the parsed directories, then transition to decompressing the compressed data block.
    fn start_compressed_data(&mut self, compressed_offset: usize) -> Result<(), WuffErr> {
        let header = self.header.as_ref().expect("parsed");

        // Validate header (blocks do not overlap, and have at most 3 bytes padding between them)
        validate_block_layout(header, compressed_offset)?;

        let mut collection_directory = if header.is_collection() {
            CollectionDirectory {
                version: self.collection_version,
                fonts: mem::take(&mut self.fonts),
            }
        } else {
            CollectionDirectory::generate_for_single_font(header.flavor, &self.table_directory)
        };

        // Re-order tables in output (OTSpec) order
        collection_directory.sort_tables_within_each_font(&self.table_directory);
        self.collection_directory = Some(collection_directory);

        // Validate compression ratio and output size BEFORE allocating the decompression buffer
        // so an implausible size never drives allocation/decompression.
        validate_sizes(header, &self.table_directory)?;

        // The trusted `uncompressed_size` is a hard upper bound on the size of the decompressed
        // data, so the decompressor is only ever given this much room to write into.
        self.decompressed = vec![0u8; self.table_directory.uncompressed_size];
        self.compressed_remaining = header.total_compressed_size as usize;
        self.state = State::CompressedData;

        // Any bytes left over from parsing the directories belong to the compressed data block
        // (or, if that block is tiny, to the blocks after it).
        let pending = mem::take(&mut self.pending);
        let mut pending_slice = pending.as_slice();
        let data = take_up_to(&mut pending_slice, self.compressed_remaining);
        self.feed_compressed_data(data)
    }

    /// Feed `data`, which lies entirely within the compressed data block, to the decompressor.
    fn feed_compressed_data(&mut self, data: &[u8]) -> Result<(), WuffErr> {
        self.compressed_remaining -= data.len();

        // Any bytes within the block after the end of the Brotli stream are ignored. Well-formed
        // fonts have at most 3 bytes of padding there. This matches the one-shot decoder (and the
        // reference decoder), which leave such bytes unconsumed.
        if !self.decompressor_finished {
            let finished = drive_decompressor(
                &mut self.decompressor,
                data,
                &mut self.decompressed,
                &mut self.decompressed_len,
            )?;
            if finished {
                self.decompressor_finished = true;
                // The decompressed data block must be exactly the size of the tables it contains.
                // <https://www.w3.org/TR/WOFF2/#conform-mustRejectExtraData>
                bail_if!(self.decompressed_len != self.decompressed.len());
            }
        }

        if self.compressed_remaining == 0 {
            // The Brotli stream must end within the compressed data block.
            bail_if!(!self.decompressor_finished);
            self.state = State::Trailer;
        }

        Ok(())
    }
}

#[cfg(feature = "std")]
#[cfg_attr(docsrs, doc(cfg(feature = "std")))]
impl<D: StreamDecompressor> Woff2Decoder<D> {
    /// Read a WOFF2 file from `reader` until end-of-file, decoding it as it is read, and return the
    /// decoded OpenType font.
    ///
    /// Decoding errors are reported as [`std::io::ErrorKind::InvalidData`]; read errors are
    /// passed through.
    pub fn read_from<R: std::io::Read>(mut self, mut reader: R) -> std::io::Result<Vec<u8>> {
        let mut buf = [0u8; crate::stream::READ_BUF_SIZE];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => self.push(&buf[..n]).map_err(crate::stream::invalid_data)?,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
        self.finish().map_err(crate::stream::invalid_data)
    }
}

/// Decoding errors are reported as [`std::io::ErrorKind::InvalidData`].
#[cfg(feature = "std")]
#[cfg_attr(docsrs, doc(cfg(feature = "std")))]
impl<D: StreamDecompressor> std::io::Write for Woff2Decoder<D> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.push(buf).map_err(crate::stream::invalid_data)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
