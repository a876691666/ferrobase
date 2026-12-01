//! Go-compatible GIF encoding for thumbnails.
//!
//! PocketBase encodes GIF thumbnails through `imaging.Encode`, which delegates
//! to Go's `image/gif.Encode` with the defaults: the fixed `palette.Plan9`
//! color table and Floyd-Steinberg error diffusion (`draw.FloydSteinberg`) in
//! 16-bit premultiplied RGBA space. The `image` crate instead quantizes with
//! its own algorithm, so this module reproduces Go's palette and dithering and
//! writes the indexed frame with the `gif` crate.

use crate::resample::Nrgba;

/// Go's `palette.Plan9` (256 opaque colors).
const PLAN9_RGBA: [[u8; 4]; 256] = [
    [0, 0, 0, 255],
    [0, 0, 68, 255],
    [0, 0, 136, 255],
    [0, 0, 204, 255],
    [0, 68, 0, 255],
    [0, 68, 68, 255],
    [0, 68, 136, 255],
    [0, 68, 204, 255],
    [0, 136, 0, 255],
    [0, 136, 68, 255],
    [0, 136, 136, 255],
    [0, 136, 204, 255],
    [0, 204, 0, 255],
    [0, 204, 68, 255],
    [0, 204, 136, 255],
    [0, 204, 204, 255],
    [0, 221, 221, 255],
    [17, 17, 17, 255],
    [0, 0, 85, 255],
    [0, 0, 153, 255],
    [0, 0, 221, 255],
    [0, 85, 0, 255],
    [0, 85, 85, 255],
    [0, 76, 153, 255],
    [0, 73, 221, 255],
    [0, 153, 0, 255],
    [0, 153, 76, 255],
    [0, 153, 153, 255],
    [0, 147, 221, 255],
    [0, 221, 0, 255],
    [0, 221, 73, 255],
    [0, 221, 147, 255],
    [0, 238, 158, 255],
    [0, 238, 238, 255],
    [34, 34, 34, 255],
    [0, 0, 102, 255],
    [0, 0, 170, 255],
    [0, 0, 238, 255],
    [0, 102, 0, 255],
    [0, 102, 102, 255],
    [0, 85, 170, 255],
    [0, 79, 238, 255],
    [0, 170, 0, 255],
    [0, 170, 85, 255],
    [0, 170, 170, 255],
    [0, 158, 238, 255],
    [0, 238, 0, 255],
    [0, 238, 79, 255],
    [0, 255, 85, 255],
    [0, 255, 170, 255],
    [0, 255, 255, 255],
    [51, 51, 51, 255],
    [0, 0, 119, 255],
    [0, 0, 187, 255],
    [0, 0, 255, 255],
    [0, 119, 0, 255],
    [0, 119, 119, 255],
    [0, 93, 187, 255],
    [0, 85, 255, 255],
    [0, 187, 0, 255],
    [0, 187, 93, 255],
    [0, 187, 187, 255],
    [0, 170, 255, 255],
    [0, 255, 0, 255],
    [68, 0, 68, 255],
    [68, 0, 136, 255],
    [68, 0, 204, 255],
    [68, 68, 0, 255],
    [68, 68, 68, 255],
    [68, 68, 136, 255],
    [68, 68, 204, 255],
    [68, 136, 0, 255],
    [68, 136, 68, 255],
    [68, 136, 136, 255],
    [68, 136, 204, 255],
    [68, 204, 0, 255],
    [68, 204, 68, 255],
    [68, 204, 136, 255],
    [68, 204, 204, 255],
    [68, 0, 0, 255],
    [85, 0, 0, 255],
    [85, 0, 85, 255],
    [76, 0, 153, 255],
    [73, 0, 221, 255],
    [85, 85, 0, 255],
    [85, 85, 85, 255],
    [76, 76, 153, 255],
    [73, 73, 221, 255],
    [76, 153, 0, 255],
    [76, 153, 76, 255],
    [76, 153, 153, 255],
    [73, 147, 221, 255],
    [73, 221, 0, 255],
    [73, 221, 73, 255],
    [73, 221, 147, 255],
    [73, 221, 221, 255],
    [79, 238, 238, 255],
    [102, 0, 0, 255],
    [102, 0, 102, 255],
    [85, 0, 170, 255],
    [79, 0, 238, 255],
    [102, 102, 0, 255],
    [102, 102, 102, 255],
    [85, 85, 170, 255],
    [79, 79, 238, 255],
    [85, 170, 0, 255],
    [85, 170, 85, 255],
    [85, 170, 170, 255],
    [79, 158, 238, 255],
    [79, 238, 0, 255],
    [79, 238, 79, 255],
    [79, 238, 158, 255],
    [85, 255, 170, 255],
    [85, 255, 255, 255],
    [119, 0, 0, 255],
    [119, 0, 119, 255],
    [93, 0, 187, 255],
    [85, 0, 255, 255],
    [119, 119, 0, 255],
    [119, 119, 119, 255],
    [93, 93, 187, 255],
    [85, 85, 255, 255],
    [93, 187, 0, 255],
    [93, 187, 93, 255],
    [93, 187, 187, 255],
    [85, 170, 255, 255],
    [85, 255, 0, 255],
    [85, 255, 85, 255],
    [136, 0, 136, 255],
    [136, 0, 204, 255],
    [136, 68, 0, 255],
    [136, 68, 68, 255],
    [136, 68, 136, 255],
    [136, 68, 204, 255],
    [136, 136, 0, 255],
    [136, 136, 68, 255],
    [136, 136, 136, 255],
    [136, 136, 204, 255],
    [136, 204, 0, 255],
    [136, 204, 68, 255],
    [136, 204, 136, 255],
    [136, 204, 204, 255],
    [136, 0, 0, 255],
    [136, 0, 68, 255],
    [153, 0, 76, 255],
    [153, 0, 153, 255],
    [147, 0, 221, 255],
    [153, 76, 0, 255],
    [153, 76, 76, 255],
    [153, 76, 153, 255],
    [147, 73, 221, 255],
    [153, 153, 0, 255],
    [153, 153, 76, 255],
    [153, 153, 153, 255],
    [147, 147, 221, 255],
    [147, 221, 0, 255],
    [147, 221, 73, 255],
    [147, 221, 147, 255],
    [147, 221, 221, 255],
    [153, 0, 0, 255],
    [170, 0, 0, 255],
    [170, 0, 85, 255],
    [170, 0, 170, 255],
    [158, 0, 238, 255],
    [170, 85, 0, 255],
    [170, 85, 85, 255],
    [170, 85, 170, 255],
    [158, 79, 238, 255],
    [170, 170, 0, 255],
    [170, 170, 85, 255],
    [170, 170, 170, 255],
    [158, 158, 238, 255],
    [158, 238, 0, 255],
    [158, 238, 79, 255],
    [158, 238, 158, 255],
    [158, 238, 238, 255],
    [170, 255, 255, 255],
    [187, 0, 0, 255],
    [187, 0, 93, 255],
    [187, 0, 187, 255],
    [170, 0, 255, 255],
    [187, 93, 0, 255],
    [187, 93, 93, 255],
    [187, 93, 187, 255],
    [170, 85, 255, 255],
    [187, 187, 0, 255],
    [187, 187, 93, 255],
    [187, 187, 187, 255],
    [170, 170, 255, 255],
    [170, 255, 0, 255],
    [170, 255, 85, 255],
    [170, 255, 170, 255],
    [204, 0, 204, 255],
    [204, 68, 0, 255],
    [204, 68, 68, 255],
    [204, 68, 136, 255],
    [204, 68, 204, 255],
    [204, 136, 0, 255],
    [204, 136, 68, 255],
    [204, 136, 136, 255],
    [204, 136, 204, 255],
    [204, 204, 0, 255],
    [204, 204, 68, 255],
    [204, 204, 136, 255],
    [204, 204, 204, 255],
    [204, 0, 0, 255],
    [204, 0, 68, 255],
    [204, 0, 136, 255],
    [221, 0, 147, 255],
    [221, 0, 221, 255],
    [221, 73, 0, 255],
    [221, 73, 73, 255],
    [221, 73, 147, 255],
    [221, 73, 221, 255],
    [221, 147, 0, 255],
    [221, 147, 73, 255],
    [221, 147, 147, 255],
    [221, 147, 221, 255],
    [221, 221, 0, 255],
    [221, 221, 73, 255],
    [221, 221, 147, 255],
    [221, 221, 221, 255],
    [221, 0, 0, 255],
    [221, 0, 73, 255],
    [238, 0, 79, 255],
    [238, 0, 158, 255],
    [238, 0, 238, 255],
    [238, 79, 0, 255],
    [238, 79, 79, 255],
    [238, 79, 158, 255],
    [238, 79, 238, 255],
    [238, 158, 0, 255],
    [238, 158, 79, 255],
    [238, 158, 158, 255],
    [238, 158, 238, 255],
    [238, 238, 0, 255],
    [238, 238, 79, 255],
    [238, 238, 158, 255],
    [238, 238, 238, 255],
    [238, 0, 0, 255],
    [255, 0, 0, 255],
    [255, 0, 85, 255],
    [255, 0, 170, 255],
    [255, 0, 255, 255],
    [255, 85, 0, 255],
    [255, 85, 85, 255],
    [255, 85, 170, 255],
    [255, 85, 255, 255],
    [255, 170, 0, 255],
    [255, 170, 85, 255],
    [255, 170, 170, 255],
    [255, 170, 255, 255],
    [255, 255, 0, 255],
    [255, 255, 85, 255],
    [255, 255, 170, 255],
    [255, 255, 255, 255],
];

fn clamp16(value: i32) -> i32 {
    value.clamp(0, 0xffff)
}

fn sq_diff(x: i32, y: i32) -> u32 {
    let d = x.wrapping_sub(y) as u32;
    d.wrapping_mul(d) >> 2
}

/// Go's `color.NRGBA.RGBA`: alpha-premultiplied 16-bit channels.
fn premultiplied(pixel: &[u8]) -> (u32, u32, u32, u32) {
    let alpha = u32::from(pixel[3]);
    let channel = |value: u8| {
        let mut c = u32::from(value);
        c |= c << 8;
        c *= alpha;
        c /= 0xff;
        c
    };
    let a = alpha | (alpha << 8);
    (channel(pixel[0]), channel(pixel[1]), channel(pixel[2]), a)
}

/// Dithers the image to Go's Plan9 palette using Floyd-Steinberg diffusion.
fn quantize(image: &Nrgba) -> Vec<u8> {
    let width = image.width() as usize;
    let height = image.height() as usize;
    let palette: Vec<[i32; 4]> = PLAN9_RGBA
        .iter()
        .map(|color| {
            [
                i32::from(color[0]) * 0x101,
                i32::from(color[1]) * 0x101,
                i32::from(color[2]) * 0x101,
                0xffff,
            ]
        })
        .collect();

    let mut indices = vec![0u8; width * height];
    let mut error_curr = vec![[0i32; 4]; width + 2];
    let mut error_next = vec![[0i32; 4]; width + 2];
    let raw = image.as_raw();

    for y in 0..height {
        for x in 0..width {
            let pixel = &raw[(y * width + x) * 4..(y * width + x) * 4 + 4];
            let (sr, sg, sb, sa) = premultiplied(pixel);
            let mut er = clamp16(sr as i32 + error_curr[x + 1][0] / 16);
            let mut eg = clamp16(sg as i32 + error_curr[x + 1][1] / 16);
            let mut eb = clamp16(sb as i32 + error_curr[x + 1][2] / 16);
            let mut ea = clamp16(sa as i32 + error_curr[x + 1][3] / 16);

            let mut best_index = 0usize;
            let mut best_sum = u32::MAX;
            for (index, color) in palette.iter().enumerate() {
                let sum = sq_diff(er, color[0])
                    + sq_diff(eg, color[1])
                    + sq_diff(eb, color[2])
                    + sq_diff(ea, color[3]);
                if sum < best_sum {
                    best_index = index;
                    best_sum = sum;
                    if sum == 0 {
                        break;
                    }
                }
            }
            indices[y * width + x] = best_index as u8;

            er -= palette[best_index][0];
            eg -= palette[best_index][1];
            eb -= palette[best_index][2];
            ea -= palette[best_index][3];

            error_next[x][0] += er * 3;
            error_next[x][1] += eg * 3;
            error_next[x][2] += eb * 3;
            error_next[x][3] += ea * 3;
            error_next[x + 1][0] += er * 5;
            error_next[x + 1][1] += eg * 5;
            error_next[x + 1][2] += eb * 5;
            error_next[x + 1][3] += ea * 5;
            error_next[x + 2][0] += er;
            error_next[x + 2][1] += eg;
            error_next[x + 2][2] += eb;
            error_next[x + 2][3] += ea;
            error_curr[x + 2][0] += er * 7;
            error_curr[x + 2][1] += eg * 7;
            error_curr[x + 2][2] += eb * 7;
            error_curr[x + 2][3] += ea * 7;
        }
        std::mem::swap(&mut error_curr, &mut error_next);
        for error in error_next.iter_mut() {
            *error = [0; 4];
        }
    }

    indices
}

/// Go's `compress/lzw` writer state (LSB order, `litWidth` 8), emitting bytes
/// through the GIF block writer.
///
/// This is a direct port of Go 1.27's `compress/lzw/writer.go`. Go's encoder is
/// not a textbook LZW implementation: it keeps a 4x-open-addressed hash table of
/// `code<<8|literal` keys, emits the initial clear code on the first `Write`
/// (not at construction), and resets the table when the code space is
/// exhausted. Reproducing those details is what makes the byte stream match.
struct LzwWriter {
    /// Bytes that go through the GIF sub-block framing.
    blocks: BlockWriter,
    /// Number of bits per literal code.
    lit_width: u32,
    /// Number of bits in the next emitted code.
    width: u32,
    /// Bit accumulator for LSB-first packing.
    bits: u32,
    n_bits: u32,
    /// The code implied by the next code emission.
    hi: u32,
    /// The code at which `hi` overflows the code width.
    overflow: u32,
    /// The accumulated code at the end of the most recent `write` call.
    saved_code: u32,
    table: [u32; TABLE_SIZE],
}

const MAX_CODE: u32 = (1 << 12) - 1;
const INVALID_CODE: u32 = u32::MAX;
const TABLE_SIZE: usize = 4 * (1 << 12);
const TABLE_MASK: u32 = (TABLE_SIZE as u32) - 1;
const INVALID_ENTRY: u32 = 0;

/// Go's `gif.blockWriter`: splits the LZW byte stream into 255-byte
/// sub-blocks, each prefixed with its length.
struct BlockWriter {
    out: Vec<u8>,
    /// Current sub-block contents (at most 255 bytes).
    pending: Vec<u8>,
}

impl BlockWriter {
    fn new() -> Self {
        BlockWriter {
            out: Vec::new(),
            pending: Vec::new(),
        }
    }

    fn write_byte(&mut self, byte: u8) {
        self.pending.push(byte);
        if self.pending.len() == 255 {
            self.flush_block();
        }
    }

    fn flush_block(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        self.out.push(self.pending.len() as u8);
        self.out.extend_from_slice(&self.pending);
        self.pending.clear();
    }

    fn finish(mut self) -> Vec<u8> {
        self.flush_block();
        self.out.push(0);
        self.out
    }
}

impl LzwWriter {
    fn new(lit_width: u32) -> Self {
        let mut table = [INVALID_ENTRY; TABLE_SIZE];
        // Go zeroes the table on `init` through `w := new(Writer)`; the zero
        // value is the invalid entry.
        table[0] = INVALID_ENTRY;
        LzwWriter {
            blocks: BlockWriter::new(),
            lit_width,
            width: 1 + lit_width,
            bits: 0,
            n_bits: 0,
            hi: (1 << lit_width) + 1,
            overflow: 1 << (lit_width + 1),
            saved_code: INVALID_CODE,
            table,
        }
    }

    fn write_code(&mut self, code: u32) {
        self.bits |= code << self.n_bits;
        self.n_bits += self.width;
        while self.n_bits >= 8 {
            self.blocks.write_byte(self.bits as u8);
            self.bits >>= 8;
            self.n_bits -= 8;
        }
    }

    /// Go's `incHi`. Returns `true` when the code space was exhausted (the
    /// caller must not insert the pending key).
    fn inc_hi(&mut self) -> bool {
        self.hi += 1;
        if self.hi == self.overflow {
            self.width += 1;
            self.overflow <<= 1;
        }
        if self.hi == MAX_CODE {
            let clear = 1u32 << self.lit_width;
            self.write_code(clear);
            self.width = self.lit_width + 1;
            self.hi = clear + 1;
            self.overflow = clear << 1;
            self.table = [INVALID_ENTRY; TABLE_SIZE];
            return true;
        }
        false
    }

    /// Go's `(*lzw.Writer).Write` for the single-shot GIF call.
    fn write(&mut self, p: &[u8]) {
        if p.is_empty() {
            return;
        }
        let mut code = self.saved_code;
        let mut rest = p;
        if code == INVALID_CODE {
            let clear = 1u32 << self.lit_width;
            self.write_code(clear);
            code = u32::from(rest[0]);
            rest = &rest[1..];
        }
        for &x in rest {
            let literal = u32::from(x);
            let key = (code << 8) | literal;
            let mut hash = ((key >> 12) ^ key) & TABLE_MASK;
            let mut found = false;
            let mut entry = self.table[hash as usize];
            while entry != INVALID_ENTRY {
                if key == entry >> 12 {
                    code = entry & MAX_CODE;
                    found = true;
                    break;
                }
                hash = (hash + 1) & TABLE_MASK;
                entry = self.table[hash as usize];
            }
            if found {
                continue;
            }
            self.write_code(code);
            code = literal;
            if self.inc_hi() {
                continue;
            }
            loop {
                if self.table[hash as usize] == INVALID_ENTRY {
                    self.table[hash as usize] = (key << 12) | self.hi;
                    break;
                }
                hash = (hash + 1) & TABLE_MASK;
            }
        }
        self.saved_code = code;
    }

    /// Go's `Close`: emit the saved code, the EOF code and the trailing bits.
    fn finish(mut self) -> Vec<u8> {
        if self.saved_code != INVALID_CODE {
            self.write_code(self.saved_code);
            self.inc_hi();
        } else {
            let clear = 1u32 << self.lit_width;
            self.write_code(clear);
        }
        let eof = (1u32 << self.lit_width) + 1;
        self.write_code(eof);
        if self.n_bits > 0 {
            self.blocks.write_byte(self.bits as u8);
        }
        self.blocks.finish()
    }
}

/// Encodes an NRGBA image as a single-frame GIF using Go's Plan9 palette,
/// Floyd-Steinberg dithering and `compress/lzw` bit stream.
///
/// Byte-for-byte port of `image/gif.Encode` (Go 1.27) for the single-frame,
/// fully opaque case PocketBase produces: no graphic control extension (delay
/// and disposal are zero and the palette has no transparent entry), the image
/// descriptor uses the global color table, and the LZW stream is identical.
pub fn encode(image: &Nrgba) -> Vec<u8> {
    let width = image.width() as u16;
    let height = image.height() as u16;
    let indices = quantize(image);

    // Go's `gif.encoder.writeHeader`.
    let mut output = Vec::with_capacity(16 + 256 * 3 + indices.len());
    output.extend_from_slice(b"GIF89a");
    output.extend_from_slice(&width.to_le_bytes());
    output.extend_from_slice(&height.to_le_bytes());
    // fColorTable(0x80) | padded size (log2(256) == 7): 0x87. Go does not set
    // the color-resolution bits, unlike the `image`/`gif` crates.
    output.push(0x80 | 0x07);
    output.push(0x00); // background color index
    output.push(0x00); // pixel aspect ratio
    for color in PLAN9_RGBA.iter() {
        output.extend_from_slice(&color[..3]);
    }

    // Image descriptor: full frame, no local color table.
    output.push(0x2c);
    output.extend_from_slice(&0u16.to_le_bytes()); // left
    output.extend_from_slice(&0u16.to_le_bytes()); // top
    output.extend_from_slice(&width.to_le_bytes());
    output.extend_from_slice(&height.to_le_bytes());
    output.push(0x00); // use the global color table

    // LZW minimum code size: paddedSize + 1 (at least 2).
    let mut lit_width = 7 + 1;
    if lit_width < 2 {
        lit_width = 2;
    }
    output.push(lit_width as u8);

    let mut lzw = LzwWriter::new(lit_width as u32);
    lzw.write(&indices);
    output.extend_from_slice(&lzw.finish());

    output.push(0x3b); // trailer
    output
}
