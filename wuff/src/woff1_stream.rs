//! Streaming (incremental) WOFF (version 1) decoder.
//!
//! See [`Woff1Decoder`].

use alloc::{boxed::Box, vec::Vec};

use bytes::BufMut as _;

use crate::{
    Round4,
    decompress_woff2::MAX_OUTPUT_SIZE,
    error::{WuffErr, bail_if},
    stream::{StreamDecompressor, drive_decompressor, parse_unit, take_up_to},
    woff::headers::{TableDirectory, TableDirectoryEntry, WoffHeader, WoffVersion},
    write_table_directory_header,
};

/// Where in the WOFF file the decoder is up to
#[derive(Copy, Clone)]
enum State {
    /// Waiting for the 44-byte WOFF header
    Header,
    /// Parsing table directory entries (`remaining` still to parse)
    Directory { remaining: usize },
    /// Receiving table data. `next` indexes `tables_by_offset`; `cursor` is the offset within the
    /// WOFF file of the next byte to be received.
    Tables { next: usize, cursor: usize },
    /// The (ignored) metadata and private data blocks, which follow the tables
    Trailer,
}

/// The table whose data is currently being received
struct TableInProgress<D> {
    /// Index of the table in `tables`
    table_idx: usize,
    /// Bytes of the table's (WOFF) data received so far
    received: usize,
    /// Offset of the table in the output
    table_start: usize,
    /// For compressed tables: the zlib decompressor for the table, the number of decompressed bytes
    /// written so far and whether the zlib stream has ended.
    decompressor: Option<D>,
    written: usize,
    finished: bool,
}

/// A streaming WOFF (version 1) decoder: decodes a WOFF font from a stream of bytes, without
/// requiring the whole file to be in memory first.
///
/// Feed the file to the decoder in whatever chunks it arrives in with [`push`](Self::push), then
/// call [`finish`](Self::finish) once the input has ended to get the decoded OpenType font.
/// Chunk boundaries can fall anywhere.
///
/// Each table is written to (or decompressed straight into) the output as its bytes arrive, so
/// peak memory use is just the reconstructed font.
///
/// The output is byte-identical to that of [`decompress_woff1`](crate::decompress_woff1) for
/// well-formed fonts. Because tables are decoded as they stream past, this decoder is stricter
/// than the one-shot decoder about two things that the WOFF specification forbids anyway: tables
/// must not overlap one another (or the header and table directory), and each compressed table
/// must be a complete zlib stream that decompresses to exactly `origLength` bytes.
///
/// With the `std` feature enabled, the decoder also implements [`std::io::Write`], and
/// [`read_from`](Self::read_from) drives it from a [`std::io::Read`].
///
/// ```no_run
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use wuff::Woff1Decoder;
///
/// let mut decoder = Woff1Decoder::new();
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
pub struct Woff1Decoder<D: StreamDecompressor> {
    /// Creates a fresh zlib decompressor for each compressed table
    make_decompressor: Box<dyn FnMut() -> D>,
    state: State,
    /// Set once an error has been returned: the decoder's state is no longer meaningful
    failed: bool,
    /// Bytes carried over between pushes while parsing the header and directory. Never holds more
    /// than a few dozen bytes.
    pending: Vec<u8>,
    /// Total number of bytes pushed so far
    bytes_received: u64,
    header: Option<WoffHeader>,
    /// Table directory, sorted by tag once complete (the order of entries in the output table
    /// directory).
    tables: TableDirectory,
    /// Indices into `tables` in the order the tables appear in the WOFF file (ascending offset),
    /// which is also the order they are written to the output.
    tables_by_offset: Vec<usize>,
    /// Offset within `out` of the output table directory
    table_directory_start: usize,
    /// The table currently being received
    current: Option<TableInProgress<D>>,
    /// The reconstructed font
    out: Vec<u8>,
}

impl<D: StreamDecompressor> Woff1Decoder<D> {
    /// Create a decoder which decompresses tables with a custom zlib decompressor.
    ///
    /// Every compressed table is a separate zlib stream, so `make_decompressor` is called to
    /// create a fresh decompressor for each one. Use this to bring your own zlib implementation
    /// (for example to share one you already depend on, or when the `z` feature is disabled).
    pub fn with_custom_z(make_decompressor: impl FnMut() -> D + 'static) -> Self {
        Self {
            make_decompressor: Box::new(make_decompressor),
            state: State::Header,
            failed: false,
            pending: Vec::new(),
            bytes_received: 0,
            header: None,
            tables: TableDirectory::with_capacity(0),
            tables_by_offset: Vec::new(),
            table_directory_start: 0,
            current: None,
            out: Vec::new(),
        }
    }

    /// Feed the next chunk of the WOFF file to the decoder.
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

    /// Signal the end of the input and return the reconstructed OpenType font.
    pub fn finish(self) -> Result<Vec<u8>, WuffErr> {
        bail_if!(self.failed);

        let header = self.header.as_ref().ok_or(WuffErr::GenericError)?;

        // The input must be exactly as long as the header claims. Because table and block offsets
        // were validated against the header's length, this also confirms those validations.
        bail_if!(self.bytes_received != header.length as u64);

        // Every table must have been received in full.
        bail_if!(!matches!(self.state, State::Trailer));

        // TODO: Checksum adjustment (see `decompress_woff1`)

        Ok(self.out)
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
            match self.state {
                State::Header => {
                    let Some(header) = parse_unit(
                        &mut self.pending,
                        &mut chunk,
                        WoffHeader::size_for(WoffVersion::Woff1),
                        |input| WoffHeader::parse(input),
                    )?
                    else {
                        return Ok(());
                    };
                    bail_if!(header.woff_version != WoffVersion::Woff1);
                    bail_if!(self.bytes_received > header.length as u64);

                    self.tables = TableDirectory::with_capacity(header.num_tables as usize);
                    self.state = State::Directory {
                        remaining: header.num_tables as usize,
                    };
                    self.header = Some(header);
                }

                State::Directory { remaining } => {
                    if remaining == 0 {
                        self.start_tables()?;
                        continue;
                    }

                    let Some(entry) = parse_unit(
                        &mut self.pending,
                        &mut chunk,
                        TableDirectory::WOFF1_ENTRY_SIZE,
                        |input| TableDirectoryEntry::parse_woff1(input),
                    )?
                    else {
                        return Ok(());
                    };
                    self.tables.push_woff1_entry(entry)?;
                    self.state = State::Directory {
                        remaining: remaining - 1,
                    };
                }

                State::Tables { next, cursor } => {
                    // The header and directory entries are fixed-size units, so parsing them never
                    // leaves bytes pending: everything from here on comes straight from `chunk`.
                    debug_assert!(self.pending.is_empty());

                    // `cursor` is advanced as bytes are consumed below and written back to
                    // `self.state` before each `return`/`continue`.
                    let mut cursor = cursor;

                    if let Some(table) = &mut self.current {
                        let entry = &self.tables[table.table_idx];
                        let wanted = entry.woff_length as usize - table.received;
                        if wanted > 0 {
                            if chunk.is_empty() {
                                return Ok(());
                            }
                            let data = take_up_to(&mut chunk, wanted);
                            table.received += data.len();
                            cursor += data.len();
                            self.state = State::Tables { next, cursor };

                            match &mut table.decompressor {
                                // Compressed table: decompress straight into the output, which has
                                // already been resized to hold exactly `origLength` bytes.
                                Some(decompressor) => {
                                    // Any bytes after the end of the zlib stream (within the table's
                                    // compLength) are ignored, as in the one-shot decoder.
                                    if !table.finished {
                                        let end = table.table_start + entry.orig_length as usize;
                                        let output = &mut self.out[table.table_start..end];
                                        table.finished = drive_decompressor(
                                            decompressor,
                                            data,
                                            output,
                                            &mut table.written,
                                        )?;
                                        if table.finished {
                                            bail_if!(table.written != entry.orig_length as usize);
                                        }
                                    }
                                }
                                // Uncompressed table: copy straight into the output
                                None => self.out.extend_from_slice(data),
                            }
                        }

                        if table.received == entry.woff_length as usize {
                            // The zlib stream must have ended within the table's data
                            bail_if!(table.decompressor.is_some() && !table.finished);

                            // Pad output to 4 bytes
                            self.out.resize(Round4!(self.out.len()), 0);

                            self.current = None;
                            self.state = State::Tables {
                                next: next + 1,
                                cursor,
                            };
                        }
                    } else if next == self.tables_by_offset.len() {
                        self.state = State::Trailer;
                    } else {
                        let table_idx = self.tables_by_offset[next];
                        let table_offset = self.tables[table_idx].woff_offset as usize;
                        if cursor < table_offset {
                            // Skip the (padding) bytes between the previous table and this one
                            if chunk.is_empty() {
                                return Ok(());
                            }
                            let skipped = take_up_to(&mut chunk, table_offset - cursor);
                            self.state = State::Tables {
                                next,
                                cursor: cursor + skipped.len(),
                            };
                        } else {
                            self.start_table(table_idx)?;
                        }
                    }
                }

                State::Trailer => {
                    // The metadata and private data blocks are not needed to reconstruct the font.
                    // Their bytes are accounted for by the length check in `finish`.
                    return Ok(());
                }
            }
        }
    }

    /// The table directory is complete: validate it, write the output header, and set up to
    /// receive the tables.
    fn start_tables(&mut self) -> Result<(), WuffErr> {
        let header = self.header.as_ref().expect("parsed");
        let num_tables = header.num_tables as usize;

        // Table directory entries are written in tag order
        self.tables.sort_tables();

        // Write table directory header
        write_table_directory_header(&mut self.out, header.flavor, num_tables as u16);

        // Reserve space for the rest of the table directory
        self.table_directory_start = self.out.len();
        self.out.resize(self.out.len() + num_tables * 16, 0);

        // Tables themselves are stored (and written to the output) in woff_offset order
        let mut tables_by_offset: Vec<usize> = (0..num_tables).collect();
        tables_by_offset.sort_by_key(|&idx| self.tables[idx].woff_offset);

        // Tables must lie after the table directory, must not overlap, and must lie within the file.
        // <https://www.w3.org/TR/WOFF/#conform-overlap-reject>
        let directory_end = WoffHeader::size_for(WoffVersion::Woff1) + self.tables.size();
        let mut previous_end = directory_end as u64;
        for &idx in &tables_by_offset {
            let table = &self.tables[idx];
            let start = table.woff_offset as u64;
            let end = start + table.woff_length as u64;
            bail_if!(start < previous_end);
            bail_if!(end > header.length as u64);
            previous_end = end;
        }

        self.tables_by_offset = tables_by_offset;
        self.state = State::Tables {
            next: 0,
            cursor: directory_end,
        };
        Ok(())
    }

    /// Begin receiving the table at `table_idx`: write its table directory entry, and prepare the
    /// output buffer and decompressor for its data.
    fn start_table(&mut self, table_idx: usize) -> Result<(), WuffErr> {
        let table = &self.tables[table_idx];
        let table_offset = self.out.len();

        // Write table directory entry for table. `tables` is sorted by tag, so `table_idx` is
        // also the index of the table's entry in the output table directory.
        let dir_entry_start = self.table_directory_start + (table_idx * 16);
        let dir_entry_end = dir_entry_start + 16;
        let mut dir_entry_writer = &mut self.out[dir_entry_start..dir_entry_end];
        dir_entry_writer.put_u32(u32::from_be_bytes(table.tag.to_be_bytes()));
        dir_entry_writer.put_u32(table.orig_checksum);
        dir_entry_writer.put_u32(table_offset as u32);
        dir_entry_writer.put_u32(table.orig_length);

        let is_compressed = table.woff_length < table.orig_length;
        let table_output_size = if is_compressed {
            table.orig_length
        } else {
            table.woff_length
        } as usize;

        // `origLength` is attacker-controlled, so bound the size of the output before allocating
        bail_if!(table_offset + table_output_size > MAX_OUTPUT_SIZE);

        let decompressor = if is_compressed {
            // Decompress straight into the output. `origLength` is the hard upper bound on the
            // size of the decompressed table, so that is all the room the decompressor is given.
            self.out.resize(table_offset + table_output_size, 0);
            Some((self.make_decompressor)())
        } else {
            self.out.reserve(table_output_size);
            None
        };

        self.current = Some(TableInProgress {
            table_idx,
            received: 0,
            table_start: table_offset,
            decompressor,
            written: 0,
            finished: false,
        });
        Ok(())
    }
}

#[cfg(feature = "std")]
#[cfg_attr(docsrs, doc(cfg(feature = "std")))]
impl<D: StreamDecompressor> Woff1Decoder<D> {
    /// Read a WOFF file from `reader` until end-of-file, decoding it as it is read, and return the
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
impl<D: StreamDecompressor> std::io::Write for Woff1Decoder<D> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.push(buf).map_err(crate::stream::invalid_data)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
