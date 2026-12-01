//! Byte-exact port of Go 1.27's `image/png` encoder for NRGBA images.
//!
//! PocketBase encodes PNG thumbnails with `imaging.Encode`, which calls
//! `png.Encoder{CompressionLevel: png.DefaultCompression}.Encode`. Matching the
//! Go oracle byte for byte needs three things beyond a valid PNG:
//!
//! * the same colour-type choice (Go drops alpha for fully opaque images:
//!   colour type 2 instead of 6),
//! * the same adaptive row filters (Go tries up, Paeth, none, sub and average
//!   and keeps the one with the smallest sum of absolute differences, with
//!   `abs8` interpreted as a signed byte and 8-bit wrapping subtraction), and
//! * the same zlib stream, which [`crate::deflate`] provides, split into IDAT
//!   chunks at exactly the buffer boundaries Go's `bufio.Writer` produces
//!   (32 KiB flushes, or one chunk per larger write).

use crate::deflate::Deflater;
use crate::resample::Nrgba;

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

const CT_TRUECOLOR: u8 = 2;
const CT_TRUECOLOR_ALPHA: u8 = 6;

/// `nFilter`, Go's number of PNG row filters.
const N_FILTER: usize = 5;

/// Go's `bufferFlushSize` counterpart for the PNG IDAT buffering.
const IDAT_BUFFER_SIZE: usize = 1 << 15;

/// CRC-32 (IEEE) as used by PNG chunks.
fn crc32(data: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut table = [0u32; 256];
        for (i, entry) in table.iter_mut().enumerate() {
            let mut crc = i as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    0xedb8_8320 ^ (crc >> 1)
                } else {
                    crc >> 1
                };
            }
            *entry = crc;
        }
        table
    });
    let mut crc = 0xffff_ffffu32;
    for &byte in data {
        crc = table[((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8);
    }
    crc ^ 0xffff_ffff
}

/// Go's `abs8`: the absolute value of a byte interpreted as a signed int8.
#[inline]
fn abs8(d: u8) -> i32 {
    if d < 128 {
        i32::from(d)
    } else {
        256 - i32::from(d)
    }
}

/// Go's `paeth` predictor.
#[inline]
fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let pc = i32::from(c);
    let mut pa = i32::from(b) - pc;
    let mut pb = i32::from(a) - pc;
    let mut pc = pa + pb;
    pa = pa.abs();
    pb = pb.abs();
    pc = pc.abs();
    if pa <= pb && pa <= pc {
        return a;
    }
    if pb <= pc {
        return b;
    }
    c
}

/// Go's `filter`: picks the row filter with the smallest sum of absolute
/// differences. `cr` holds the unfiltered row in `cr[0]` and one scratch buffer
/// per filter; `pr` is the previous (unfiltered) row.
fn filter(cr: &mut [Vec<u8>; N_FILTER], pr: &[Vec<u8>], bpp: usize) -> usize {
    let n = cr[0].len() - 1;

    // The up filter.
    let mut sum = 0i32;
    for i in 0..n {
        let v = cr[0][i + 1].wrapping_sub(pr[0][i + 1]);
        cr[2][i + 1] = v;
        sum += abs8(v);
    }
    let mut best = sum;
    let mut chosen = 2; // ftUp

    // The Paeth filter.
    sum = 0;
    for i in 0..bpp {
        let v = cr[0][i + 1].wrapping_sub(pr[0][i + 1]);
        cr[4][i + 1] = v;
        sum += abs8(v);
    }
    for i in bpp..n {
        let v =
            cr[0][i + 1].wrapping_sub(paeth(cr[0][i + 1 - bpp], pr[0][i + 1], pr[0][i + 1 - bpp]));
        cr[4][i + 1] = v;
        sum += abs8(v);
        if sum >= best {
            break;
        }
    }
    if sum < best {
        best = sum;
        chosen = 4; // ftPaeth
    }

    // The none filter.
    sum = 0;
    for i in 0..n {
        sum += abs8(cr[0][i + 1]);
        if sum >= best {
            break;
        }
    }
    if sum < best {
        best = sum;
        chosen = 0; // ftNone
    }

    // The sub filter.
    sum = 0;
    for i in 0..bpp {
        cr[1][i + 1] = cr[0][i + 1];
        sum += abs8(cr[1][i + 1]);
    }
    for i in bpp..n {
        let v = cr[0][i + 1].wrapping_sub(cr[0][i + 1 - bpp]);
        cr[1][i + 1] = v;
        sum += abs8(v);
        if sum >= best {
            break;
        }
    }
    if sum < best {
        best = sum;
        chosen = 1; // ftSub
    }

    // The average filter.
    sum = 0;
    for i in 0..bpp {
        let v = cr[0][i + 1].wrapping_sub(pr[0][i + 1] / 2);
        cr[3][i + 1] = v;
        sum += abs8(v);
    }
    for i in bpp..n {
        let avg = (i32::from(cr[0][i + 1 - bpp]) + i32::from(pr[0][i + 1])) / 2;
        let v = cr[0][i + 1].wrapping_sub(avg as u8);
        cr[3][i + 1] = v;
        sum += abs8(v);
        if sum >= best {
            break;
        }
    }
    if sum < best {
        chosen = 3; // ftAverage
    }

    chosen
}

/// Appends one PNG chunk (length, type, payload, CRC).
fn write_chunk(out: &mut Vec<u8>, name: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(name);
    out.extend_from_slice(data);
    let mut crc_input = Vec::with_capacity(4 + data.len());
    crc_input.extend_from_slice(name);
    crc_input.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
}

/// Simulates `bufio.NewWriterSize(chunkWriter, 1<<15)` so IDAT chunk
/// boundaries match Go exactly.
struct IdatChunks {
    pending: Vec<u8>,
    chunks: Vec<Vec<u8>>,
}

impl IdatChunks {
    fn new() -> Self {
        IdatChunks {
            pending: Vec::with_capacity(IDAT_BUFFER_SIZE),
            chunks: Vec::new(),
        }
    }

    fn write(&mut self, mut p: &[u8]) {
        // Go's bufio.Writer.Write.
        while p.len() > IDAT_BUFFER_SIZE - self.pending.len() {
            if self.pending.is_empty() {
                // Large write with an empty buffer: write directly.
                self.chunks.push(p.to_vec());
                return;
            }
            let space = IDAT_BUFFER_SIZE - self.pending.len();
            self.pending.extend_from_slice(&p[..space]);
            p = &p[space..];
            let flushed = std::mem::take(&mut self.pending);
            self.chunks.push(flushed);
            self.pending = Vec::with_capacity(IDAT_BUFFER_SIZE);
        }
        self.pending.extend_from_slice(p);
    }

    fn flush(&mut self) {
        if !self.pending.is_empty() {
            let flushed = std::mem::take(&mut self.pending);
            self.chunks.push(flushed);
            self.pending = Vec::with_capacity(IDAT_BUFFER_SIZE);
        }
    }
}

/// Encodes a straight-alpha RGBA image as a PNG byte-for-byte identical to
/// Go's `image/png` defaults for the same pixels.
pub fn encode(image: &Nrgba) -> Vec<u8> {
    let width = image.width() as usize;
    let height = image.height() as usize;
    let opaque = image.is_opaque();
    let bpp = if opaque { 3usize } else { 4usize };

    let mut out = Vec::with_capacity(64 + width * height * bpp / 2);
    out.extend_from_slice(&PNG_SIGNATURE);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&(width as u32).to_be_bytes());
    ihdr[4..8].copy_from_slice(&(height as u32).to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = if opaque {
        CT_TRUECOLOR
    } else {
        CT_TRUECOLOR_ALPHA
    };
    ihdr[10] = 0; // compression method
    ihdr[11] = 0; // filter method
    ihdr[12] = 0; // non-interlaced
    write_chunk(&mut out, b"IHDR", &ihdr);

    // Build the filtered scanlines.
    let row_bytes = width * bpp;
    let raw = image.as_raw();
    let mut cr: [Vec<u8>; N_FILTER] = std::array::from_fn(|_| vec![0u8; row_bytes + 1]);
    for (index, row) in cr.iter_mut().enumerate() {
        row[0] = index as u8;
    }
    let mut pr = vec![0u8; row_bytes + 1];

    let mut filtered = Vec::with_capacity(height * (row_bytes + 1));
    for y in 0..height {
        // Load the unfiltered row (cr[0]) from the pixels.
        let mut i = 1usize;
        for x in 0..width {
            let offset = (y * width + x) * 4;
            cr[0][i] = raw[offset];
            cr[0][i + 1] = raw[offset + 1];
            cr[0][i + 2] = raw[offset + 2];
            if opaque {
                i += 3;
            } else {
                cr[0][i + 3] = raw[offset + 3];
                i += 4;
            }
        }

        let chosen = filter(&mut cr, std::slice::from_ref(&pr), bpp);
        filtered.extend_from_slice(&cr[chosen]);

        // The current row becomes the previous row for the next iteration.
        std::mem::swap(&mut pr, &mut cr[0]);
    }

    // Compress the filtered scanlines the way image/png does: through
    // compress/zlib at the default level, buffered into 32 KiB IDAT chunks.
    let stream = Deflater::compress_zlib_segments(&filtered);
    let mut idat = IdatChunks::new();
    for (start, len) in &stream.segments {
        idat.write(&stream.data[*start..*start + *len]);
    }
    idat.flush();
    for chunk in idat.chunks {
        write_chunk(&mut out, b"IDAT", &chunk);
    }

    write_chunk(&mut out, b"IEND", &[]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_reference() {
        assert_eq!(crc32(b"IEND"), 0xAE42_6082);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn abs8_is_signed() {
        assert_eq!(abs8(0), 0);
        assert_eq!(abs8(127), 127);
        assert_eq!(abs8(128), 128);
        assert_eq!(abs8(255), 1);
    }
}
