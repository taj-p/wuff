use alloc::{boxed::Box, vec::Vec};

use crate::{
    Round4, compute_checksum,
    error::{WuffErr, bail_if},
    woff::headers::{TableDirectory, TableDirectoryEntry, WoffHeader, WoffVersion},
    write_table_directory_header,
};
use bytes::BufMut as _;
use core::error::Error;

#[cfg(feature = "z")]
use crate::{
    Woff1Decoder,
    stream::{DecompressProgress, DecompressStatus, StreamDecompressor},
};

#[cfg(feature = "z")]
fn decompress_z(compressed_data: &[u8], size_hint: usize) -> Result<Vec<u8>, Box<dyn Error>> {
    use flate2::{Decompress, FlushDecompress};
    let mut output: Vec<u8> = Vec::with_capacity(size_hint);
    let mut decompressor = Decompress::new(true);
    decompressor.decompress_vec(compressed_data, &mut output, FlushDecompress::Finish)?;
    Ok(output)
}

#[cfg(feature = "z")]
/// Decompress a WOFF1 file using the built-in gzip decompressor
pub fn decompress_woff1(raw_woff_data: &[u8]) -> Result<Vec<u8>, WuffErr> {
    decompress_woff1_with_custom_z(raw_woff_data, &mut decompress_z)
}

/// The bundled streaming zlib decompressor (backed by the `flate2` crate), for use with
/// [`Woff1Decoder`].
///
/// Decompresses a single zlib stream incrementally via the [`StreamDecompressor`] trait.
#[cfg(feature = "z")]
#[cfg_attr(docsrs, doc(cfg(feature = "z")))]
pub struct ZlibDecompressor {
    inner: flate2::Decompress,
}

#[cfg(feature = "z")]
impl ZlibDecompressor {
    /// Create a decompressor ready to decode a new zlib stream
    pub fn new() -> Self {
        Self {
            inner: flate2::Decompress::new(true),
        }
    }
}

#[cfg(feature = "z")]
impl Default for ZlibDecompressor {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "z")]
impl StreamDecompressor for ZlibDecompressor {
    fn decompress(
        &mut self,
        input: &[u8],
        output: &mut [u8],
    ) -> Result<DecompressProgress, Box<dyn Error>> {
        use flate2::{FlushDecompress, Status};

        let before_in = self.inner.total_in();
        let before_out = self.inner.total_out();
        let status = self
            .inner
            .decompress(input, output, FlushDecompress::None)?;
        let consumed = (self.inner.total_in() - before_in) as usize;
        let written = (self.inner.total_out() - before_out) as usize;

        let status = match status {
            Status::StreamEnd => DecompressStatus::Finished,
            // zlib stops as soon as it runs out of either input or output, even if the remaining
            // input needs no output space (e.g. the end-of-stream marker and checksum trailer).
            // So having made progress only tells us to call again with whatever input remains;
            // it is only when zlib can make no progress at all that the output is genuinely full.
            Status::Ok | Status::BufError if consumed > 0 || written > 0 => {
                DecompressStatus::NeedsMoreInput
            }
            Status::Ok | Status::BufError => {
                if output.is_empty() {
                    DecompressStatus::NeedsMoreOutput
                } else if input.is_empty() {
                    DecompressStatus::NeedsMoreInput
                } else {
                    // Input and output space available, yet no progress: the stream is stuck.
                    return Err(Box::new(WuffErr::GenericError));
                }
            }
        };

        Ok(DecompressProgress {
            consumed,
            written,
            status,
        })
    }
}

#[cfg(feature = "z")]
impl Woff1Decoder<ZlibDecompressor> {
    /// Create a streaming WOFF1 decoder using the built-in zlib decompressor
    pub fn new() -> Self {
        Self::with_custom_z(ZlibDecompressor::new)
    }
}

#[cfg(feature = "z")]
impl Default for Woff1Decoder<ZlibDecompressor> {
    fn default() -> Self {
        Self::new()
    }
}

/// Decompress a WOFF1 file read from `reader`, using the built-in zlib decompressor.
///
/// The file is decoded as it is read (see [`Woff1Decoder`]) rather than being read into memory
/// first. Decoding errors are reported as [`std::io::ErrorKind::InvalidData`]; read errors are
/// passed through.
///
/// ```no_run
/// # fn main() -> std::io::Result<()> {
/// let file = std::fs::File::open("font.woff")?;
/// let otf_bytes = wuff::decompress_woff1_from_reader(file)?;
/// # Ok(()) }
/// ```
#[cfg(all(feature = "z", feature = "std"))]
#[cfg_attr(docsrs, doc(cfg(feature = "z")))]
pub fn decompress_woff1_from_reader<R: std::io::Read>(reader: R) -> std::io::Result<Vec<u8>> {
    Woff1Decoder::new().read_from(reader)
}

#[allow(clippy::type_complexity)]
/// Decompress a WOFF1 file using a custom gzip decompressor passed as a closure
pub fn decompress_woff1_with_custom_z(
    raw_woff_data: &[u8],
    decompress_z: &mut dyn FnMut(&[u8], usize) -> Result<Vec<u8>, Box<dyn Error>>,
) -> Result<Vec<u8>, WuffErr> {
    // Here we create a new view over the `raw_woff_data`. Because we pass `&mut input` to parsing functons,
    // they will actually mutate the slice (not the data it points to) such that it only includes unparsed data.
    //
    // However `raw_woff_data` will still contain the full data for the WOFF.
    let mut input = raw_woff_data;

    // Parse header and table directory
    let header = WoffHeader::parse(&mut input)?;
    bail_if!(header.woff_version != WoffVersion::Woff1);
    bail_if!(header.length as usize != raw_woff_data.len());
    let mut table_directory = TableDirectory::parse_woff1(&mut input, header.num_tables as usize)?;

    table_directory.tables.sort_by_key(|t| t.tag);

    // Create output buffer
    let mut out: Vec<u8> = Vec::with_capacity(0 /* TODO */);
    let mut checksum: u32 = 0;

    // Write table directory header
    write_table_directory_header(&mut out, header.flavor, table_directory.len() as u16);
    checksum = checksum.wrapping_add(compute_checksum(&out));

    // Reserve space for the rest of the table directory
    let table_directory_size = table_directory.len() * 16;
    let table_directory_start = out.len();
    out.resize(out.len() + table_directory_size, 0);

    // Sort tables by offset, while keeping track of their order by tag
    // Table directory entries are stored in tag order
    // Tables themselves are stored in woff_offset order
    struct TableWithTagIdx<'a> {
        table: &'a TableDirectoryEntry,
        tag_index: usize,
    }
    let mut tables_by_offset: Vec<TableWithTagIdx> = table_directory
        .iter()
        .enumerate()
        .map(|(tag_index, table)| TableWithTagIdx { table, tag_index })
        .collect();
    tables_by_offset.sort_by_key(|t| t.table.woff_offset);

    // let mut head_table_offset = None;
    for TableWithTagIdx { table, tag_index } in tables_by_offset.into_iter() {
        let table_offset = out.len();
        let table_end = table_offset + (table.orig_length as usize);

        // Store HEAD offset for later in order to write checksum
        // if table.tag == HEAD {
        //     head_table_offset = Some(table_offset);
        // }

        // Write table directory entry for table
        let dir_entry_start = table_directory_start + (tag_index * 16);
        let dir_entry_end = dir_entry_start + 16;
        let mut dir_entry_writer = &mut out[dir_entry_start..dir_entry_end];
        dir_entry_writer.put_u32(u32::from_be_bytes(table.tag.to_be_bytes()));
        dir_entry_writer.put_u32(table.orig_checksum);
        dir_entry_writer.put_u32(table_offset as u32);
        dir_entry_writer.put_u32(table.orig_length);

        // Write table data
        let is_compressed = table.woff_length < table.orig_length;
        if is_compressed {
            let compressed_data = table.data_as_slice(raw_woff_data)?;
            let decompressed_data = decompress_z(compressed_data, table.orig_length as usize)
                .map_err(|_| WuffErr::GenericError)?;
            bail_if!(decompressed_data.len() != table.orig_length as usize);
            out.extend_from_slice(&decompressed_data);
        } else {
            out.extend_from_slice(table.data_as_slice(raw_woff_data)?);
        };

        // Pad output to 4 bytes
        out.resize(Round4!(out.len()), 0);

        // Update checksum
        checksum = checksum.wrapping_add(compute_checksum(&out[dir_entry_start..dir_entry_end]));
        checksum = checksum.wrapping_add(compute_checksum(&out[table_offset..table_end]));
    }

    // TODO: Checksum adjustment

    Ok(out)
}
