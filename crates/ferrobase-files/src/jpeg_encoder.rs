//! Port of Go's `image/jpeg` baseline encoder (Go 1.27).
//!
//! PocketBase encodes JPEG thumbnails through `imaging.Encode`, which wraps
//! `image/jpeg.Encode` at quality 95 with fixed 4:2:0 chroma subsampling. The
//! `image` crate's encoder emits 4:2:2, so this module ports Go's encoder
//! (writer.go + dct.go) to reproduce its DCT rounding, quantization, Huffman
//! tables and byte stream.

use crate::resample::Nrgba;

const BLOCK_SIZE: usize = 64;

/// Go's `image.RGBToYCbCr`.
fn rgb_to_ycbcr(r: u8, g: u8, b: u8) -> (u8, u8, u8) {
    let r = i32::from(r);
    let g = i32::from(g);
    let b = i32::from(b);

    let yy = (19595 * r + 38470 * g + 7471 * b + (1 << 15)) >> 16;

    let cb = -11056 * r - 21712 * g + 32768 * b + (257 << 15);
    let cb = if (cb as u32) & 0xff00_0000 == 0 {
        cb >> 16
    } else {
        !(cb >> 31)
    };

    let cr = 32768 * r - 27440 * g - 5328 * b + (257 << 15);
    let cr = if (cr as u32) & 0xff00_0000 == 0 {
        cr >> 16
    } else {
        !(cr >> 31)
    };

    (yy as u8, cb as u8, cr as u8)
}

/// Go's `bitCount` table: number of bits needed to hold `value`.
fn bit_count(value: u32) -> u32 {
    if value == 0 {
        0
    } else {
        32 - value.leading_zeros()
    }
}

/// Go's `div`: rounds to the nearest integer instead of truncating.
fn div(a: i32, b: i32) -> i32 {
    if a >= 0 {
        (a + (b >> 1)) / b
    } else {
        -((-a + (b >> 1)) / b)
    }
}

// ---------------------------------------------------------------------------
// DCT (port of Go's image/jpeg/dct.go)
// ---------------------------------------------------------------------------

const COS1: u64 = 1_130_768_441_178_740_757;
const SIN1: u64 = 224_923_827_593_068_887;
const COS3: u64 = 958_619_196_450_722_178;
const SIN3: u64 = 640_528_868_967_736_374;
const SQRT2: u64 = 1_630_477_228_166_597_777;
const SQRT2_COS6: u64 = 623_956_622_067_911_264;
const SQRT2_SIN6: u64 = 1_506_364_539_328_854_985;
fn c(x: u64, bits: u64) -> i32 {
    ((x + (1 << (59 - bits))) >> (60 - bits)) as i32
}

fn sqrt2(bits: u64) -> i32 {
    c(SQRT2, bits)
}

fn dct_box(x0: i32, x1: i32, kcos: i32, ksin: i32) -> (i32, i32) {
    let ksum = kcos * (x0 + x1);
    let y0 = ksum + (ksin - kcos) * x1;
    let y1 = ksum - (kcos + ksin) * x0;
    (y0, y1)
}

fn fdct_cols(b: &mut [i32; BLOCK_SIZE]) {
    for i in 0..8 {
        let mut x0 = b[i];
        let mut x1 = b[8 + i];
        let mut x2 = b[16 + i];
        let mut x3 = b[24 + i];
        let mut x4 = b[32 + i];
        let mut x5 = b[40 + i];
        let mut x6 = b[48 + i];
        let mut x7 = b[56 + i];

        let t = x0 + x7;
        let u = x0 - x7;
        x0 = t;
        x7 = u;
        let t = x1 + x6;
        let u = x1 - x6;
        x1 = t;
        x6 = u;
        let t = x2 + x5;
        let u = x2 - x5;
        x2 = t;
        x5 = u;
        let t = x3 + x4;
        let u = x3 - x4;
        x3 = t;
        x4 = u;

        let (a, b7) = dct_box(x4, x7, c(COS3, 18), c(SIN3, 18));
        x4 = a;
        x7 = b7;
        let (a, b6) = dct_box(x5, x6, c(COS1, 18), c(SIN1, 18));
        x5 = a;
        x6 = b6;

        let t = x0 + x3;
        let u = x0 - x3;
        x0 = t;
        x3 = u;
        let t = x1 + x2;
        let u = x1 - x2;
        x1 = t;
        x2 = u;

        let (a, b3) = dct_box(x2, x3, c(SQRT2_COS6, 18), c(SQRT2_SIN6, 18));
        x2 = a;
        x3 = b3;

        let t = x0 + x1;
        let u = x0 - x1;
        x0 = t;
        x1 = u;

        b[i] = (x0 - 128 * 8) << 18;
        b[32 + i] = x1 << 18;
        b[16 + i] = x2;
        b[48 + i] = x3;

        let t = x4 + x6;
        let u = x4 - x6;
        x4 = t;
        x6 = u;
        let t = x7 + x5;
        let u = x7 - x5;
        x7 = t;
        x5 = u;

        x5 = (x5 >> 12) * sqrt2(12);
        x6 = (x6 >> 12) * sqrt2(12);
        let t = x7 + x4;
        let u = x7 - x4;
        x7 = t;
        x4 = u;

        b[8 + i] = x7;
        b[24 + i] = x5;
        b[40 + i] = x6;
        b[56 + i] = x4;
    }
}

fn fdct_rows(b: &mut [i32; BLOCK_SIZE]) {
    for i in 0..8 {
        let base = 8 * i;
        let mut x0 = b[base];
        let mut x1 = b[base + 1];
        let mut x2 = b[base + 2];
        let mut x3 = b[base + 3];
        let mut x4 = b[base + 4];
        let mut x5 = b[base + 5];
        let mut x6 = b[base + 6];
        let mut x7 = b[base + 7];

        let t = x0 + x7;
        let u = x0 - x7;
        x0 = t;
        x7 = u;
        let t = x1 + x6;
        let u = x1 - x6;
        x1 = t;
        x6 = u;
        let t = x2 + x5;
        let u = x2 - x5;
        x2 = t;
        x5 = u;
        let t = x3 + x4;
        let u = x3 - x4;
        x3 = t;
        x4 = u;

        let (a, b7) = dct_box(x4 >> 14, x7 >> 14, c(COS3, 14), c(SIN3, 14));
        x4 = a;
        x7 = b7;
        let (a, b6) = dct_box(x5 >> 14, x6 >> 14, c(COS1, 14), c(SIN1, 14));
        x5 = a;
        x6 = b6;

        let t = x0 + x3;
        let u = x0 - x3;
        x0 = t;
        x3 = u;
        let t = x1 + x2;
        let u = x1 - x2;
        x1 = t;
        x2 = u;

        let (a, b3) = dct_box(x2 >> 14, x3 >> 14, c(SQRT2_COS6, 14), c(SQRT2_SIN6, 14));
        x2 = a;
        x3 = b3;

        let t = x0 + x1;
        let u = x0 - x1;
        x0 = t;
        x1 = u;
        let t = x4 + x6;
        let u = x4 - x6;
        x4 = t;
        x6 = u;
        let t = x7 + x5;
        let u = x7 - x5;
        x7 = t;
        x5 = u;

        x5 = (x5 >> 14) * sqrt2(14);
        x6 = (x6 >> 14) * sqrt2(14);
        let t = x7 + x4;
        let u = x7 - x4;
        x7 = t;
        x4 = u;

        x0 = (x0 + (1 << 17)) >> 18;
        x1 = (x1 + (1 << 17)) >> 18;
        x2 = (x2 + (1 << 17)) >> 18;
        x3 = (x3 + (1 << 17)) >> 18;
        x4 = (x4 + (1 << 17)) >> 18;
        x5 = (x5 + (1 << 17)) >> 18;
        x6 = (x6 + (1 << 17)) >> 18;
        x7 = (x7 + (1 << 17)) >> 18;

        b[base] = x0;
        b[base + 1] = x7;
        b[base + 2] = x2;
        b[base + 3] = x5;
        b[base + 4] = x1;
        b[base + 5] = x6;
        b[base + 6] = x3;
        b[base + 7] = x4;
    }
}

fn fdct(b: &mut [i32; BLOCK_SIZE]) {
    fdct_cols(b);
    fdct_rows(b);
}

/// Go's `unzig` table (zig-zag to natural order).
const UNZIG: [usize; BLOCK_SIZE] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

// ---------------------------------------------------------------------------
// Encoder (port of Go's image/jpeg/writer.go)
// ---------------------------------------------------------------------------

struct JpegEncoder {
    out: Vec<u8>,
    bits: u32,
    n_bits: u32,
    quant: [[u8; BLOCK_SIZE]; 2],
    huffman: [[u32; 256]; 4],
}

impl JpegEncoder {
    fn new(quality: u8) -> Self {
        let quality = quality.clamp(1, 100) as i32;
        let scale = if quality < 50 {
            5000 / quality
        } else {
            200 - quality * 2
        };
        let mut quant = [[0u8; BLOCK_SIZE]; 2];
        for (i, table) in UNSCALED_QUANT.iter().enumerate() {
            for (j, value) in table.iter().enumerate() {
                let mut x = i32::from(*value) * scale;
                x = (x + 50) / 100;
                x = x.clamp(1, 255);
                quant[i][j] = x as u8;
            }
        }

        let mut huffman = [[0u32; 256]; 4];
        for (i, spec) in HUFFMAN_SPECS.iter().enumerate() {
            let mut code = 0u32;
            let mut k = 0usize;
            for (length, count) in spec.counts.iter().enumerate() {
                let n_bits = ((length + 1) as u32) << 24;
                for _ in 0..*count {
                    huffman[i][spec.values[k] as usize] = n_bits | code;
                    code += 1;
                    k += 1;
                }
                code <<= 1;
            }
        }

        JpegEncoder {
            out: Vec::new(),
            bits: 0,
            n_bits: 0,
            quant,
            huffman,
        }
    }

    fn write_byte(&mut self, byte: u8) {
        self.out.push(byte);
    }

    fn write(&mut self, bytes: &[u8]) {
        self.out.extend_from_slice(bytes);
    }

    fn emit(&mut self, bits: u32, n_bits: u32) {
        let n_bits = n_bits + self.n_bits;
        if n_bits == 0 {
            return;
        }
        let mut bits = bits << (32 - n_bits);
        bits |= self.bits;
        let mut n_bits = n_bits;
        while n_bits >= 8 {
            let byte = (bits >> 24) as u8;
            self.write_byte(byte);
            if byte == 0xff {
                self.write_byte(0x00);
            }
            bits <<= 8;
            n_bits -= 8;
        }
        self.bits = bits;
        self.n_bits = n_bits;
    }

    fn emit_huff(&mut self, table: usize, value: i32) {
        let x = self.huffman[table][value as usize];
        self.emit(x & 0x00ff_ffff, x >> 24);
    }

    fn emit_huff_rle(&mut self, table: usize, run_length: i32, value: i32) {
        let (a, b) = if value < 0 {
            (-value, value - 1)
        } else {
            (value, value)
        };
        let n_bits = if a < 0x100 {
            bit_count(a as u32)
        } else {
            8 + bit_count((a >> 8) as u32)
        };
        self.emit_huff(table, (run_length << 4) | n_bits as i32);
        if n_bits > 0 {
            self.emit(b as u32 & ((1 << n_bits) - 1), n_bits);
        }
    }

    fn write_marker_header(&mut self, marker: u8, length: usize) {
        self.write_byte(0xff);
        self.write_byte(marker);
        self.write_byte((length >> 8) as u8);
        self.write_byte((length & 0xff) as u8);
    }

    fn write_dqt(&mut self) {
        self.write_marker_header(0xdb, 2 + 2 * (1 + BLOCK_SIZE));
        for index in 0..self.quant.len() {
            let table = self.quant[index];
            self.write_byte(index as u8);
            self.write(&table);
        }
    }

    fn write_sof0(&mut self, width: u32, height: u32) {
        self.write_marker_header(0xc0, 8 + 3 * 3);
        self.write(&[
            8,
            (height >> 8) as u8,
            (height & 0xff) as u8,
            (width >> 8) as u8,
            (width & 0xff) as u8,
            3,
            1,
            0x22,
            0x00,
            2,
            0x11,
            0x01,
            3,
            0x11,
            0x01,
        ]);
    }

    fn write_dht(&mut self) {
        let mut length = 2;
        for spec in HUFFMAN_SPECS.iter() {
            length += 1 + 16 + spec.values.len();
        }
        self.write_marker_header(0xc4, length);
        for (index, spec) in HUFFMAN_SPECS.iter().enumerate() {
            self.write_byte([0x00, 0x10, 0x01, 0x11][index]);
            self.write(&spec.counts);
            self.write(spec.values);
        }
    }

    fn write_block(&mut self, block: &mut [i32; BLOCK_SIZE], table: usize, prev_dc: i32) -> i32 {
        fdct(block);
        let dc = div(block[0], 8 * i32::from(self.quant[table][0]));
        self.emit_huff_rle(2 * table, 0, dc - prev_dc);

        let huffman = 2 * table + 1;
        let mut run_length = 0i32;
        for zig in 1..BLOCK_SIZE {
            let ac = div(block[UNZIG[zig]], 8 * i32::from(self.quant[table][zig]));
            if ac == 0 {
                run_length += 1;
            } else {
                while run_length > 15 {
                    self.emit_huff(huffman, 0xf0);
                    run_length -= 16;
                }
                self.emit_huff_rle(huffman, run_length, ac);
                run_length = 0;
            }
        }
        if run_length > 0 {
            self.emit_huff(huffman, 0x00);
        }
        dc
    }

    fn write_sos(&mut self, image: &Nrgba) {
        self.write(&[
            0xff, 0xda, 0x00, 0x0c, 0x03, 0x01, 0x00, 0x02, 0x11, 0x03, 0x11, 0x00, 0x3f, 0x00,
        ]);

        let width = image.width() as i64;
        let height = image.height() as i64;
        let pixels = image.as_raw();
        let premultiply = !image.is_opaque();

        let mut prev_dc_y = 0i32;
        let mut prev_dc_cb = 0i32;
        let mut prev_dc_cr = 0i32;
        let mut block = [0i32; BLOCK_SIZE];
        let mut cb = [[0i32; BLOCK_SIZE]; 4];
        let mut cr = [[0i32; BLOCK_SIZE]; 4];

        let mut y = 0i64;
        while y < height {
            let mut x = 0i64;
            while x < width {
                for i in 0..4usize {
                    let x_offset = ((i & 1) * 8) as i64;
                    let y_offset = ((i & 2) * 4) as i64;
                    let px = x + x_offset;
                    let py = y + y_offset;
                    for j in 0..8i64 {
                        let sy = (py + j).min(height - 1);
                        for k in 0..8i64 {
                            let sx = (px + k).min(width - 1);
                            let offset = ((sy * width + sx) * 4) as usize;
                            let pixel = &pixels[offset..offset + 4];
                            let (r, g, b) = if premultiply {
                                let alpha = u32::from(pixel[3]);
                                let channel = |value: u8| {
                                    let mut c = u32::from(value);
                                    c |= c << 8;
                                    c *= alpha;
                                    c /= 0xff;
                                    (c >> 8) as u8
                                };
                                (channel(pixel[0]), channel(pixel[1]), channel(pixel[2]))
                            } else {
                                (pixel[0], pixel[1], pixel[2])
                            };
                            let (yy, cbv, crv) = rgb_to_ycbcr(r, g, b);
                            let index = (j * 8 + k) as usize;
                            block[index] = i32::from(yy);
                            cb[i][index] = i32::from(cbv);
                            cr[i][index] = i32::from(crv);
                        }
                    }
                    prev_dc_y = self.write_block(&mut block, 0, prev_dc_y);
                }

                scale(&mut block, &cb);
                prev_dc_cb = self.write_block(&mut block, 1, prev_dc_cb);
                scale(&mut block, &cr);
                prev_dc_cr = self.write_block(&mut block, 1, prev_dc_cr);
                x += 16;
            }
            y += 16;
        }
        self.emit(0x7f, 7);
    }
}

/// Go's `scale`: averages the four 8x8 chroma blocks into one 8x8 block.
fn scale(dst: &mut [i32; BLOCK_SIZE], src: &[[i32; BLOCK_SIZE]; 4]) {
    for (i, block) in src.iter().enumerate() {
        let dst_offset = ((i & 2) << 4) | ((i & 1) << 2);
        for y in 0..4 {
            for x in 0..4 {
                let j = 16 * y + 2 * x;
                let sum = block[j] + block[j + 1] + block[j + 8] + block[j + 9];
                dst[8 * y + x + dst_offset] = (sum + 2) >> 2;
            }
        }
    }
}

/// Encodes an NRGBA image as a baseline 4:2:0 JPEG, byte-compatible with Go's
/// `image/jpeg.Encode`.
pub fn encode(image: &Nrgba, quality: u8) -> Vec<u8> {
    let mut encoder = JpegEncoder::new(quality);
    encoder.write(&[0xff, 0xd8]);
    encoder.write_dqt();
    encoder.write_sof0(image.width(), image.height());
    encoder.write_dht();
    encoder.write_sos(image);
    encoder.write(&[0xff, 0xd9]);
    encoder.out
}

pub(crate) const UNSCALED_QUANT: [[u8; 64]; 2] = [
    [
        16, 11, 12, 14, 12, 10, 16, 14, 13, 14, 18, 17, 16, 19, 24, 40, 26, 24, 22, 22, 24, 49, 35,
        37, 29, 40, 58, 51, 61, 60, 57, 51, 56, 55, 64, 72, 92, 78, 64, 68, 87, 69, 55, 56, 80,
        109, 81, 87, 95, 98, 103, 104, 103, 62, 77, 113, 121, 112, 100, 120, 92, 101, 103, 99,
    ],
    [
        17, 18, 18, 24, 21, 24, 47, 26, 26, 47, 99, 66, 56, 66, 99, 99, 99, 99, 99, 99, 99, 99, 99,
        99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
        99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    ],
];

pub(crate) struct HuffmanSpec {
    pub counts: [u8; 16],
    pub values: &'static [u8],
}

pub(crate) const HUFFMAN_SPECS: [HuffmanSpec; 4] = [
    HuffmanSpec {
        counts: [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0],
        values: &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
    },
    HuffmanSpec {
        counts: [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 125],
        values: &[
            0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51,
            0x61, 0x07, 0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xa1, 0x08, 0x23, 0x42, 0xb1, 0xc1,
            0x15, 0x52, 0xd1, 0xf0, 0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0a, 0x16, 0x17, 0x18,
            0x19, 0x1a, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39,
            0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57,
            0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75,
            0x76, 0x77, 0x78, 0x79, 0x7a, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92,
            0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7,
            0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3,
            0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8,
            0xd9, 0xda, 0xe1, 0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf1, 0xf2,
            0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa,
        ],
    },
    HuffmanSpec {
        counts: [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0],
        values: &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
    },
    HuffmanSpec {
        counts: [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 119],
        values: &[
            0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07,
            0x61, 0x71, 0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09,
            0x23, 0x33, 0x52, 0xf0, 0x15, 0x62, 0x72, 0xd1, 0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25,
            0xf1, 0x17, 0x18, 0x19, 0x1a, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x35, 0x36, 0x37, 0x38,
            0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56,
            0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74,
            0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
            0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5,
            0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba,
            0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6,
            0xd7, 0xd8, 0xd9, 0xda, 0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf2,
            0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa,
        ],
    },
];
