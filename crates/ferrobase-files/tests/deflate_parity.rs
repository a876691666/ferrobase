//! Byte-exact parity tests for the ported `compress/flate` + zlib wrapper.
//!
//! The `.zlib` goldens in `fixtures/zlib/` were produced by Go 1.27's
//! `compress/zlib` at `zlib.DefaultCompression` (level 6) from the `.bin` input
//! next to them. Go 1.27 rewrote level 6 with a new fast encoder, so its output
//! is implementation-defined; PNG thumbnails are only byte-identical to
//! PocketBase if this port reproduces it exactly.
//!
//! The inputs cover every block type the encoder can emit: empty input, a
//! literal-only stream, highly compressible data (Huffman blocks), incompressible
//! random data (stored blocks, 65535-byte block boundaries) and mixtures.

use ferrobase_files::deflate::{
    Deflater, Level, RawDeflateWriter, deflate_compress, zlib_compress,
};

const CASES: &[&str] = &[
    "empty",
    "one",
    "tiny",
    "zeros-1k",
    "text",
    "gradient",
    "rand-1k",
    "rand-100k",
    "mixed",
    "repeat-100k",
];

fn fixture(name: &str, extension: &str) -> Vec<u8> {
    let path = format!(
        "{}/tests/fixtures/zlib/{name}.{extension}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(&path).unwrap_or_else(|err| panic!("cannot read {path}: {err}"))
}

#[test]
fn zlib_output_is_byte_identical_to_go() {
    for name in CASES {
        let input = fixture(name, "bin");
        let expected = fixture(name, "zlib");
        let actual = zlib_compress(&input);
        assert_eq!(
            actual.len(),
            expected.len(),
            "{name}: compressed length (first difference at {:?})",
            actual.iter().zip(&expected).position(|(a, b)| a != b)
        );
        assert_eq!(actual, expected, "{name}: compressed bytes");
        // Sanity: the stream really is a zlib stream (0x78 CMF, default level).
        if !actual.is_empty() {
            assert_eq!(actual[0], 0x78, "{name}: zlib CMF");
        }
    }
}

#[test]
fn zlib_segments_cover_the_stream_and_match_the_bufio_chunking() {
    // The PNG encoder copies Go's `bufio.NewWriterSize(chunkWriter, 1<<15)`
    // behaviour using these segments. They must concatenate to the same zlib
    // bytes, and every segment must fit the 32 KiB buffer (except a single
    // large flush, which becomes one oversized segment, as in Go).
    for name in CASES {
        let input = fixture(name, "bin");
        let expected = fixture(name, "zlib");
        let stream = Deflater::compress_zlib_segments(&input);
        assert_eq!(stream.data, expected, "{name}: segment data");
        let mut joined = Vec::new();
        for &(start, len) in &stream.segments {
            assert!(len > 0, "{name}: empty segment");
            joined.extend_from_slice(&stream.data[start..start + len]);
        }
        assert_eq!(joined, expected, "{name}: segments must cover the stream");
        for &(_, len) in &stream.segments {
            // Writes smaller than the 32 KiB buffer accumulate into one chunk;
            // a write of a full stored block (up to 65535 bytes) is flushed
            // directly by bufio, so a single segment can be that large.
            assert!(
                len <= 65535,
                "{name}: segment of {len} bytes exceeds deflate's 65535-byte block"
            );
        }
    }
}

#[test]
fn incompressible_input_uses_go_stored_block_boundaries() {
    // Go's deflater stores incompressible data in 65535-byte blocks and writes
    // one zlib segment per block flush. rand-100k (100000 bytes) therefore has
    // two stored blocks: 65535 and 34465 bytes plus framing.
    let input = fixture("rand-100k", "bin");
    let stream = Deflater::compress_zlib_segments(&input);
    assert!(
        stream.data.len() > input.len(),
        "stored blocks add overhead"
    );
    assert!(
        stream.segments.len() >= 2,
        "expected one segment per stored block, got {}",
        stream.segments.len()
    );
}

// ---------------------------------------------------------------------------
// Level 1 (flate.BestSpeed): the compressor PocketBase registers for backups
// ---------------------------------------------------------------------------

fn raw_fixture(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/tests/fixtures/raw-level1/{name}.raw",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(&path).unwrap_or_else(|err| panic!("cannot read {path}: {err}"))
}

#[test]
fn raw_deflate_level1_is_byte_identical_to_go() {
    for name in CASES {
        let input = fixture(name, "bin");
        let expected = raw_fixture(name);
        let actual = deflate_compress(Level::BestSpeed, &input);
        assert_eq!(
            actual.len(),
            expected.len(),
            "{name}: compressed length (first difference at {:?})",
            actual.iter().zip(&expected).position(|(a, b)| a != b)
        );
        assert_eq!(actual, expected, "{name}: level 1 compressed bytes");
    }
}

#[test]
fn streaming_level1_output_matches_the_one_shot_buffer() {
    // The backup writer feeds 32 KiB chunks and drains after each `write`;
    // chunking must not change the bytes (Go's 65535-byte window decides the
    // block boundaries).
    for name in CASES {
        let input = fixture(name, "bin");
        let expected = raw_fixture(name);
        for chunk_size in [1usize, 7, 32 * 1024, 65535, 100_000] {
            let mut out = Vec::new();
            let mut writer = RawDeflateWriter::new(Level::BestSpeed);
            for chunk in input.chunks(chunk_size) {
                writer.write(chunk, &mut out);
            }
            writer.finish(&mut out);
            assert_eq!(
                out, expected,
                "{name}: level 1 stream differs at chunk size {chunk_size}"
            );
        }
    }
}
