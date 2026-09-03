//! Tests for the streaming decoders (`Woff2Decoder` / `Woff1Decoder`).
//!
//! The core property under test is that, however the input is chunked, the streaming decoders
//! produce exactly the same output (or rejection) as the one-shot decoders.
#![cfg(all(feature = "brotli", feature = "z"))]

use std::io::{Read, Write};
use std::path::PathBuf;

use wuff::{
    BrotliDecompressor, DecompressProgress, StreamDecompressor, Woff1Decoder, Woff2Decoder,
    WuffErr, ZlibDecompressor,
};

/// Chunk sizes to split inputs into. Small sizes exercise every unit boundary in the headers and
/// the decompressors' partial-input handling; larger ones exercise multi-unit chunks.
const CHUNK_SIZES: &[usize] = &[1, 2, 3, 5, 7, 13, 16, 61, 256, 1024, 4096];

fn wpt_fonts() -> Vec<(String, Vec<u8>)> {
    let mut dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    dir.push("../conformance/fonts/wpt");
    let mut fonts: Vec<(String, Vec<u8>)> = std::fs::read_dir(&dir)
        .expect("conformance/fonts/wpt should exist")
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "woff2"))
        .map(|path| {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            (name, std::fs::read(&path).unwrap())
        })
        .collect();
    fonts.sort();
    assert!(
        fonts.len() > 200,
        "expected the wpt WOFF2 suite to be present"
    );
    fonts
}

/// A valid single-font WOFF2 from the wpt suite, decoded to a TTF
fn valid_wpt_font(name: &str) -> (Vec<u8>, Vec<u8>) {
    let woff2 = wpt_fonts()
        .into_iter()
        .find(|(n, _)| n == name)
        .unwrap_or_else(|| panic!("{name} not found"))
        .1;
    let ttf = wuff::decompress_woff2(&woff2).expect("valid font");
    (woff2, ttf)
}

fn stream_woff2(data: &[u8], chunk_size: usize) -> Result<Vec<u8>, WuffErr> {
    let mut decoder = Woff2Decoder::new();
    for chunk in data.chunks(chunk_size) {
        decoder.push(chunk)?;
    }
    decoder.finish()
}

fn stream_woff1(data: &[u8], chunk_size: usize) -> Result<Vec<u8>, WuffErr> {
    let mut decoder = Woff1Decoder::new();
    for chunk in data.chunks(chunk_size) {
        decoder.push(chunk)?;
    }
    decoder.finish()
}

/// Assert that streaming `data` in every chunk size gives the same result as the one-shot
/// decoder gave (`expected`).
fn assert_streaming_matches<F>(
    name: &str,
    data: &[u8],
    expected: &Result<Vec<u8>, WuffErr>,
    stream: F,
) where
    F: Fn(&[u8], usize) -> Result<Vec<u8>, WuffErr>,
{
    let mut chunk_sizes = CHUNK_SIZES.to_vec();
    chunk_sizes.push(data.len().max(1));
    for chunk_size in chunk_sizes {
        let got = stream(data, chunk_size);
        match (expected, &got) {
            (Ok(expected), Ok(got)) => {
                assert!(
                    expected == got,
                    "{name}: streaming output (chunk size {chunk_size}) differs from one-shot output"
                );
            }
            (Err(_), Err(_)) => {}
            (Ok(_), Err(_)) => {
                panic!(
                    "{name}: one-shot decoder accepted but streaming (chunk size {chunk_size}) rejected"
                )
            }
            (Err(_), Ok(_)) => {
                panic!(
                    "{name}: one-shot decoder rejected but streaming (chunk size {chunk_size}) accepted"
                )
            }
        }
    }
}

/// A `Read` that hands out at most `max_read` bytes per call
struct TrickleReader<'a> {
    data: &'a [u8],
    max_read: usize,
}

impl Read for TrickleReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = buf.len().min(self.max_read).min(self.data.len());
        buf[..n].copy_from_slice(&self.data[..n]);
        self.data = &self.data[n..];
        Ok(n)
    }
}

/// A decompressor wrapper that only lets the inner decompressor see at most `max_in` input bytes
/// per call, to exercise the decoders' handling of partially-consumed input.
struct ThrottledInput<D> {
    inner: D,
    max_in: usize,
}

impl<D: StreamDecompressor> StreamDecompressor for ThrottledInput<D> {
    fn decompress(
        &mut self,
        input: &[u8],
        output: &mut [u8],
    ) -> Result<DecompressProgress, Box<dyn std::error::Error>> {
        let limit = input.len().min(self.max_in);
        self.inner.decompress(&input[..limit], output)
    }
}

// ---------------------------------------------------------------------------------------------
// Minimal encoders used to synthesise test inputs
// ---------------------------------------------------------------------------------------------

/// `(tag, data)` pairs for the tables of a font
type Tables = Vec<([u8; 4], Vec<u8>)>;

/// Parse an sfnt's table directory into its flavor and `(tag, data)` pairs
fn sfnt_tables(ttf: &[u8]) -> ([u8; 4], Tables) {
    let flavor: [u8; 4] = ttf[0..4].try_into().unwrap();
    let num_tables = u16::from_be_bytes(ttf[4..6].try_into().unwrap()) as usize;
    let tables = (0..num_tables)
        .map(|i| {
            let record = &ttf[12 + 16 * i..28 + 16 * i];
            let tag: [u8; 4] = record[0..4].try_into().unwrap();
            let offset = u32::from_be_bytes(record[8..12].try_into().unwrap()) as usize;
            let length = u32::from_be_bytes(record[12..16].try_into().unwrap()) as usize;
            (tag, ttf[offset..offset + length].to_vec())
        })
        .collect();
    (flavor, tables)
}

fn round4(n: usize) -> usize {
    (n + 3) & !3
}

/// Encode `data` as a Brotli stream made of uncompressed ("stored") meta-blocks. Not compressed
/// at all, but a valid Brotli stream, which lets tests build WOFF2 files without a Brotli encoder.
fn brotli_stored(data: &[u8]) -> Vec<u8> {
    struct BitWriter {
        out: Vec<u8>,
        acc: u64,
        nbits: u32,
    }
    impl BitWriter {
        fn write(&mut self, value: u64, nbits: u32) {
            self.acc |= value << self.nbits;
            self.nbits += nbits;
            while self.nbits >= 8 {
                self.out.push(self.acc as u8);
                self.acc >>= 8;
                self.nbits -= 8;
            }
        }
        fn align(&mut self) {
            if self.nbits > 0 {
                self.out.push(self.acc as u8);
                self.acc = 0;
                self.nbits = 0;
            }
        }
    }

    let mut w = BitWriter {
        out: Vec::new(),
        acc: 0,
        nbits: 0,
    };
    // Stream header: WBITS = 22 (a '1' bit followed by 3 bits holding 22 - 17)
    w.write(1, 1);
    w.write(5, 3);
    for block in data.chunks(65536) {
        w.write(0, 1); // ISLAST
        w.write(0, 2); // MNIBBLES = 4
        w.write((block.len() - 1) as u64, 16); // MLEN - 1
        w.write(1, 1); // ISUNCOMPRESSED
        w.align();
        w.out.extend_from_slice(block);
    }
    // Final, empty meta-block
    w.write(1, 1); // ISLAST
    w.write(1, 1); // ISLASTEMPTY
    w.align();
    w.out
}

fn base128(mut n: u32) -> Vec<u8> {
    let mut bytes = vec![(n & 0x7f) as u8];
    n >>= 7;
    while n > 0 {
        bytes.push((n & 0x7f) as u8 | 0x80);
        n >>= 7;
    }
    bytes.reverse();
    bytes
}

fn u255(n: u16) -> Vec<u8> {
    match n {
        0..=252 => vec![n as u8],
        253..=505 => vec![255, (n - 253) as u8],
        506..=761 => vec![254, (n - 506) as u8],
        _ => vec![253, (n >> 8) as u8, n as u8],
    }
}

/// Build a WOFF2 file (null transforms only) from one or more sfnt fonts. More than one font
/// gives a collection, with identical tables shared between fonts.
fn build_woff2(fonts: &[&[u8]], ttc_version: u32) -> Vec<u8> {
    const KNOWN_TAGS: [&[u8; 4]; 12] = [
        b"cmap", b"head", b"hhea", b"hmtx", b"maxp", b"name", b"OS/2", b"post", b"cvt ", b"fpgm",
        b"glyf", b"loca",
    ];

    let mut all_tables: Tables = Vec::new();
    let mut per_font: Vec<([u8; 4], Vec<u16>)> = Vec::new();
    for font in fonts {
        let (flavor, mut tables) = sfnt_tables(font);
        // The decoder requires loca to directly follow glyf in the directory (as the reference
        // encoder emits).
        if let Some(loca_pos) = tables.iter().position(|(tag, _)| tag == b"loca") {
            let loca = tables.remove(loca_pos);
            let glyf_pos = tables.iter().position(|(tag, _)| tag == b"glyf").unwrap();
            tables.insert(glyf_pos + 1, loca);
        }
        let indices = tables
            .into_iter()
            .map(|table| match all_tables.iter().position(|t| *t == table) {
                Some(idx) => idx as u16,
                None => {
                    all_tables.push(table);
                    (all_tables.len() - 1) as u16
                }
            })
            .collect();
        per_font.push((flavor, indices));
    }

    let mut directory = Vec::new();
    for (tag, data) in &all_tables {
        // glyf/loca use transform version 3 for the null transform; everything else uses 0
        let format: u8 = if tag == b"glyf" || tag == b"loca" {
            3
        } else {
            0
        };
        match KNOWN_TAGS.iter().position(|known| *known == tag) {
            Some(idx) => directory.push(idx as u8 | (format << 6)),
            None => {
                directory.push(63 | (format << 6));
                directory.extend_from_slice(tag);
            }
        }
        directory.extend(base128(data.len() as u32));
    }

    let is_collection = fonts.len() > 1;
    let mut collection = Vec::new();
    if is_collection {
        collection.extend_from_slice(&ttc_version.to_be_bytes());
        collection.extend(u255(fonts.len() as u16));
        for (flavor, indices) in &per_font {
            collection.extend(u255(indices.len() as u16));
            collection.extend_from_slice(flavor);
            for &idx in indices {
                collection.extend(u255(idx));
            }
        }
    }

    let raw: Vec<u8> = all_tables
        .iter()
        .flat_map(|(_, d)| d.iter().copied())
        .collect();
    let compressed = brotli_stored(&raw);

    let tables_size: usize = all_tables.iter().map(|(_, d)| round4(d.len())).sum();
    let total_sfnt_size = if is_collection {
        12 + 4 * fonts.len()
            + if ttc_version == 0x0002_0000 { 12 } else { 0 }
            + per_font
                .iter()
                .map(|(_, i)| 12 + 16 * i.len())
                .sum::<usize>()
            + tables_size
    } else {
        12 + 16 * all_tables.len() + tables_size
    };
    let length = round4(48 + directory.len() + collection.len() + compressed.len());

    let mut out = Vec::new();
    out.extend_from_slice(b"wOF2");
    out.extend_from_slice(if is_collection {
        b"ttcf"
    } else {
        &per_font[0].0
    });
    out.extend_from_slice(&(length as u32).to_be_bytes());
    out.extend_from_slice(&(all_tables.len() as u16).to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes()); // reserved
    out.extend_from_slice(&(total_sfnt_size as u32).to_be_bytes());
    out.extend_from_slice(&(compressed.len() as u32).to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes()); // majorVersion
    out.extend_from_slice(&0u16.to_be_bytes()); // minorVersion
    out.extend_from_slice(&[0u8; 20]); // meta{Offset,Length,OrigLength}, priv{Offset,Length}
    out.extend(directory);
    out.extend(collection);
    out.extend(compressed);
    out.resize(length, 0);
    out
}

/// Build a WOFF (version 1) file from an sfnt font's tables. Tables that zlib makes smaller are
/// stored compressed, the rest uncompressed (as the spec requires). `metadata` is appended as an
/// (uncompressed, which is fine for the decoder) metadata block if non-empty.
fn build_woff1(flavor: [u8; 4], tables: &[([u8; 4], Vec<u8>)], metadata: &[u8]) -> Vec<u8> {
    let mut tables = tables.to_vec();
    tables.sort_by_key(|(tag, _)| *tag);
    let num_tables = tables.len();

    let mut compressed: Vec<Vec<u8>> = Vec::new();
    for (_, data) in &tables {
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data).unwrap();
        let z = encoder.finish().unwrap();
        compressed.push(if z.len() < data.len() {
            z
        } else {
            data.clone()
        });
    }

    let mut directory = Vec::new();
    let mut body = Vec::new();
    let body_start = 44 + 20 * num_tables;
    for ((tag, data), comp) in tables.iter().zip(&compressed) {
        let offset = body_start + body.len();
        directory.extend_from_slice(tag);
        directory.extend_from_slice(&(offset as u32).to_be_bytes());
        directory.extend_from_slice(&(comp.len() as u32).to_be_bytes());
        directory.extend_from_slice(&(data.len() as u32).to_be_bytes());
        directory.extend_from_slice(&0u32.to_be_bytes()); // origChecksum (not validated)
        body.extend_from_slice(comp);
        body.resize(round4(body.len()), 0);
    }

    let meta_offset = if metadata.is_empty() {
        0
    } else {
        body_start + body.len()
    };
    let length = body_start + body.len() + metadata.len();
    let total_sfnt_size =
        12 + 16 * num_tables + tables.iter().map(|(_, d)| round4(d.len())).sum::<usize>();

    let mut out = Vec::new();
    out.extend_from_slice(b"wOFF");
    out.extend_from_slice(&flavor);
    out.extend_from_slice(&(length as u32).to_be_bytes());
    out.extend_from_slice(&(num_tables as u16).to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes()); // reserved
    out.extend_from_slice(&(total_sfnt_size as u32).to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes()); // majorVersion
    out.extend_from_slice(&0u16.to_be_bytes()); // minorVersion
    out.extend_from_slice(&(meta_offset as u32).to_be_bytes());
    out.extend_from_slice(&(metadata.len() as u32).to_be_bytes());
    out.extend_from_slice(&(metadata.len() as u32).to_be_bytes());
    out.extend_from_slice(&[0u8; 8]); // privOffset, privLength
    out.extend(directory);
    out.extend(body);
    out.extend_from_slice(metadata);
    assert_eq!(out.len(), length);
    out
}

// ---------------------------------------------------------------------------------------------
// WOFF2
// ---------------------------------------------------------------------------------------------

#[test]
fn woff2_streaming_matches_one_shot_for_wpt_suite() {
    let mut accepted = 0;
    for (name, data) in wpt_fonts() {
        let expected = wuff::decompress_woff2(&data);
        accepted += expected.is_ok() as usize;
        assert_streaming_matches(&name, &data, &expected, stream_woff2);
    }
    // The suite contains both valid and (deliberately) invalid fonts; make sure we saw plenty of
    // valid ones so the comparison is meaningful.
    assert!(accepted > 200, "only {accepted} wpt fonts decoded");
}

#[test]
fn woff2_streaming_matches_one_shot_for_synthesised_fonts() {
    let (_, ttf_a) = valid_wpt_font("valid-001.woff2");
    let (_, ttf_b) = valid_wpt_font("valid-005.woff2");

    // Single font with a stored (uncompressed) Brotli stream
    let single = build_woff2(&[&ttf_a], 0);
    let expected = wuff::decompress_woff2(&single);
    assert!(
        expected.is_ok(),
        "one-shot decoder rejected the synthesised font"
    );
    assert_streaming_matches("synth single", &single, &expected, stream_woff2);

    // Collections (with shared tables), exercising the collection directory parsing
    for ttc_version in [0x0001_0000, 0x0002_0000] {
        let ttc = build_woff2(&[&ttf_a, &ttf_b, &ttf_a], ttc_version);
        let expected = wuff::decompress_woff2(&ttc);
        assert!(
            expected.is_ok(),
            "one-shot decoder rejected the synthesised collection"
        );
        assert!(expected.as_ref().unwrap().starts_with(b"ttcf"));
        assert_streaming_matches("synth ttc", &ttc, &expected, stream_woff2);
    }
}

#[test]
fn woff2_io_write_and_read_from() {
    let (woff2, ttf) = valid_wpt_font("valid-001.woff2");

    let mut decoder = Woff2Decoder::new();
    decoder.write_all(&woff2).unwrap();
    decoder.flush().unwrap();
    assert_eq!(decoder.finish().unwrap(), ttf);

    for max_read in [1, 7, 100, usize::MAX] {
        let reader = TrickleReader {
            data: &woff2,
            max_read,
        };
        assert_eq!(wuff::decompress_woff2_from_reader(reader).unwrap(), ttf);
    }

    // Invalid data surfaces as an InvalidData io error
    let err = wuff::decompress_woff2_from_reader(&woff2[..woff2.len() - 1]).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
}

#[test]
fn woff2_custom_decompressor_with_partial_input_consumption() {
    let (woff2, ttf) = valid_wpt_font("valid-005.woff2");
    for max_in in [1, 2, 7, 64] {
        let mut decoder = Woff2Decoder::with_custom_brotli(ThrottledInput {
            inner: BrotliDecompressor::new(),
            max_in,
        });
        for chunk in woff2.chunks(37) {
            decoder.push(chunk).unwrap();
        }
        assert_eq!(decoder.finish().unwrap(), ttf);
    }
}

#[test]
fn woff2_rejects_truncated_input() {
    let (woff2, _) = valid_wpt_font("valid-001.woff2");
    for cut in [
        0,
        1,
        20,
        47,
        48,
        60,
        woff2.len() / 2,
        woff2.len() - 4,
        woff2.len() - 1,
    ] {
        let mut decoder = Woff2Decoder::new();
        // Pushing a prefix is fine (nothing is known to be wrong yet)...
        decoder.push(&woff2[..cut]).unwrap();
        // ...but finishing early is not.
        assert!(
            decoder.finish().is_err(),
            "accepted input truncated at {cut}"
        );
    }
}

#[test]
fn woff2_rejects_excess_input() {
    let (woff2, _) = valid_wpt_font("valid-001.woff2");
    let mut decoder = Woff2Decoder::new();
    decoder.push(&woff2).unwrap();
    // The header declares the length, so excess bytes are rejected as soon as they are pushed.
    assert!(decoder.push(&[0]).is_err());
}

#[test]
fn woff2_decoder_is_poisoned_after_an_error() {
    let (woff2, _) = valid_wpt_font("valid-001.woff2");
    let mut decoder = Woff2Decoder::new();
    assert!(
        decoder
            .push(b"not a woff2 file, definitely not a woff2 file, no.")
            .is_err()
    );
    assert!(decoder.push(&woff2).is_err());
    assert!(decoder.finish().is_err());
}

#[test]
fn woff2_decoder_rejects_woff1_input() {
    let (_, ttf) = valid_wpt_font("valid-001.woff2");
    let (flavor, tables) = sfnt_tables(&ttf);
    let woff1 = build_woff1(flavor, &tables, b"");
    assert!(stream_woff2(&woff1, 4096).is_err());
    assert!(stream_woff2(&woff1, 1).is_err());
}

// ---------------------------------------------------------------------------------------------
// WOFF1
// ---------------------------------------------------------------------------------------------

#[test]
fn woff1_streaming_matches_one_shot() {
    for name in [
        "valid-001.woff2",
        "valid-005.woff2",
        "tabledata-recontruct-loca-001.woff2",
    ] {
        let (_, ttf) = valid_wpt_font(name);
        let (flavor, tables) = sfnt_tables(&ttf);
        for metadata in [&b""[..], b"<?xml version=\"1.0\"?><metadata/>"] {
            let woff1 = build_woff1(flavor, &tables, metadata);
            let expected = wuff::decompress_woff1(&woff1);
            assert!(
                expected.is_ok(),
                "one-shot decoder rejected the synthesised WOFF1"
            );
            assert_streaming_matches(name, &woff1, &expected, stream_woff1);
        }
    }
}

#[test]
fn woff1_io_write_and_read_from() {
    let (_, ttf) = valid_wpt_font("valid-001.woff2");
    let (flavor, tables) = sfnt_tables(&ttf);
    let woff1 = build_woff1(flavor, &tables, b"");
    let expected = wuff::decompress_woff1(&woff1).unwrap();

    let mut decoder = Woff1Decoder::new();
    decoder.write_all(&woff1).unwrap();
    assert_eq!(decoder.finish().unwrap(), expected);

    for max_read in [1, 7, 100, usize::MAX] {
        let reader = TrickleReader {
            data: &woff1,
            max_read,
        };
        assert_eq!(
            wuff::decompress_woff1_from_reader(reader).unwrap(),
            expected
        );
    }

    let err = wuff::decompress_woff1_from_reader(&woff1[..woff1.len() - 1]).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
}

#[test]
fn woff1_custom_decompressor_with_partial_input_consumption() {
    let (_, ttf) = valid_wpt_font("valid-005.woff2");
    let (flavor, tables) = sfnt_tables(&ttf);
    let woff1 = build_woff1(flavor, &tables, b"");
    let expected = wuff::decompress_woff1(&woff1).unwrap();
    for max_in in [1, 2, 7, 64] {
        let mut decoder = Woff1Decoder::with_custom_z(move || ThrottledInput {
            inner: ZlibDecompressor::new(),
            max_in,
        });
        for chunk in woff1.chunks(37) {
            decoder.push(chunk).unwrap();
        }
        assert_eq!(decoder.finish().unwrap(), expected);
    }
}

#[test]
fn woff1_rejects_truncated_and_excess_input() {
    let (_, ttf) = valid_wpt_font("valid-001.woff2");
    let (flavor, tables) = sfnt_tables(&ttf);
    let woff1 = build_woff1(flavor, &tables, b"");
    for cut in [
        0,
        1,
        43,
        44,
        64,
        woff1.len() / 2,
        woff1.len() - 4,
        woff1.len() - 1,
    ] {
        let mut decoder = Woff1Decoder::new();
        decoder.push(&woff1[..cut]).unwrap();
        assert!(
            decoder.finish().is_err(),
            "accepted input truncated at {cut}"
        );
    }

    let mut decoder = Woff1Decoder::new();
    decoder.push(&woff1).unwrap();
    assert!(decoder.push(&[0]).is_err());
}

#[test]
fn woff1_rejects_overlapping_tables() {
    let (_, ttf) = valid_wpt_font("valid-001.woff2");
    let (flavor, tables) = sfnt_tables(&ttf);
    let mut woff1 = build_woff1(flavor, &tables, b"");

    // Move the second table's offset back so that it overlaps the first table
    let second_entry = 44 + 20;
    let offset = u32::from_be_bytes(
        woff1[second_entry + 4..second_entry + 8]
            .try_into()
            .unwrap(),
    );
    woff1[second_entry + 4..second_entry + 8].copy_from_slice(&(offset - 4).to_be_bytes());
    assert!(stream_woff1(&woff1, 4096).is_err());

    // Or so that it overlaps the table directory
    woff1[second_entry + 4..second_entry + 8].copy_from_slice(&40u32.to_be_bytes());
    assert!(stream_woff1(&woff1, 4096).is_err());
}

#[test]
fn woff1_rejects_table_with_wrong_decompressed_size() {
    // The wpt fonts are too small for zlib to shrink any of their tables, so give this one a
    // (highly compressible) 4 KiB `name` table. The WOFF1 decoder doesn't parse table contents.
    let (_, ttf) = valid_wpt_font("valid-001.woff2");
    let (flavor, mut tables) = sfnt_tables(&ttf);
    let name = tables.iter_mut().find(|(tag, _)| tag == b"name").unwrap();
    name.1 = (0..4096u32).map(|i| (i / 64) as u8).collect();
    let mut woff1 = build_woff1(flavor, &tables, b"");
    assert_eq!(
        wuff::decompress_woff1(&woff1).unwrap(),
        stream_woff1(&woff1, 4096).unwrap()
    );

    // Find a compressed table and claim it is one byte longer than it really is
    let num_tables = u16::from_be_bytes(woff1[12..14].try_into().unwrap()) as usize;
    let entry = (0..num_tables)
        .map(|i| 44 + 20 * i)
        .find(|&entry| {
            let comp = u32::from_be_bytes(woff1[entry + 8..entry + 12].try_into().unwrap());
            let orig = u32::from_be_bytes(woff1[entry + 12..entry + 16].try_into().unwrap());
            comp < orig
        })
        .expect("at least one compressed table");
    let orig = u32::from_be_bytes(woff1[entry + 12..entry + 16].try_into().unwrap());
    woff1[entry + 12..entry + 16].copy_from_slice(&(orig + 1).to_be_bytes());
    assert!(stream_woff1(&woff1, 4096).is_err());
    assert!(stream_woff1(&woff1, 1).is_err());

    // ...or one byte shorter
    woff1[entry + 12..entry + 16].copy_from_slice(&(orig - 1).to_be_bytes());
    assert!(stream_woff1(&woff1, 4096).is_err());
    assert!(stream_woff1(&woff1, 1).is_err());
}
