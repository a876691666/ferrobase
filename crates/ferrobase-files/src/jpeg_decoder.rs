//! Port of Go 1.27's `image/jpeg` decoder, producing the same RGB pixels Go
//! hands to `imaging` (and therefore the same thumbnail bytes).
//!
//! Two details decide whether a JPEG-sourced thumbnail matches the oracle:
//!
//! * **The IDCT.** Go 1.27 replaced the classic integer IDCT with a Loeffler
//!   1-D DCT run backwards in fixed point (see `dct.go`). The rounding differs
//!   from both libjpeg's and the `image` crate's IDCT, so the pixels differ by
//!   ±1-2 even before upsampling.
//! * **Chroma upsampling.** Go decodes a JPEG into an `image.YCbCr` with
//!   sub-sampled chroma planes, and `imaging`'s scanner converts each pixel
//!   with `Y(x,y), Cb(x/2, y/2), Cr(x/2, y/2)` - i.e. nearest-neighbour
//!   chroma, no interpolation. Most Rust decoders interpolate.
//!
//! This module decodes the JPEG, keeps the planes exactly as Go lays them out,
//! and converts to the straight-alpha RGBA buffer `imaging` would build, using
//! Go's exact fixed-point YCbCr-to-RGB formula.
//!
//! Supported: baseline/extended sequential and progressive JPEGs, 8-bit
//! precision, 1, 3 and 4 component images, standard and non-standard
//! subsampling (Go's "flex" mode), restart intervals.

/// Zig-zag to natural-order block index (Go's `unzig`).
const UNZIG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

const BLOCK_SIZE: usize = 64;
const MAX_COMPONENTS: usize = 4;
const MAX_TC: usize = 1;
const MAX_TH: usize = 3;
const MAX_TQ: usize = 3;
const MAX_CODE_LENGTH: usize = 16;
const MAX_N_CODES: usize = 256;
const LUT_SIZE: usize = 8;

const SOF0_MARKER: u8 = 0xc0;
const SOF1_MARKER: u8 = 0xc1;
const SOF2_MARKER: u8 = 0xc2;
const DHT_MARKER: u8 = 0xc4;
const RST0_MARKER: u8 = 0xd0;
const RST7_MARKER: u8 = 0xd7;
const SOI_MARKER: u8 = 0xd8;
const EOI_MARKER: u8 = 0xd9;
const SOS_MARKER: u8 = 0xda;
const DQT_MARKER: u8 = 0xdb;
const DRI_MARKER: u8 = 0xdd;
const COM_MARKER: u8 = 0xfe;
const APP0_MARKER: u8 = 0xe0;
const APP14_MARKER: u8 = 0xee;
const APP15_MARKER: u8 = 0xef;

const DC_TABLE: usize = 0;
const AC_TABLE: usize = 1;

const ADOBE_TRANSFORM_UNKNOWN: u8 = 0;

// DCT constants (Go's `dct.go`), as 60-bit fixed-point integers.
const COS1: u64 = 1130768441178740757;
const SIN1: u64 = 224923827593068887;
const COS3: u64 = 958619196450722178;
const SIN3: u64 = 640528868967736374;
const SQRT2INV: u64 = 815238614083298888;
const SQRT2INV_COS6: u64 = 311978311033955632;
const SQRT2INV_SIN6: u64 = 753182269664427492;

/// Go's `c(x, bits)`: rounds a 60-bit fixed-point constant to `bits`.
#[inline]
fn c(x: u64, bits: u32) -> i32 {
    ((x + (1u64 << (59 - bits))) >> (60 - bits)) as i32
}

/// Go's `dctBox`.
#[inline]
fn dct_box(x0: i32, x1: i32, kcos: i32, ksin: i32) -> (i32, i32) {
    let ksum = kcos.wrapping_mul(x0.wrapping_add(x1));
    let y0 = ksum.wrapping_add(ksin.wrapping_sub(kcos).wrapping_mul(x1));
    let y1 = ksum.wrapping_sub(kcos.wrapping_add(ksin).wrapping_mul(x0));
    (y0, y1)
}

/// Go's `idct`: rows then columns, in place.
fn idct(b: &mut [i32; BLOCK_SIZE]) {
    idct_rows(b);
    idct_cols(b);
}

fn idct_rows(b: &mut [i32; BLOCK_SIZE]) {
    for i in 0..8 {
        let base = 8 * i;
        let mut x0 = b[base];
        let mut x7 = b[base + 1];
        let mut x2 = b[base + 2];
        let mut x5 = b[base + 3];
        let mut x1 = b[base + 4];
        let mut x6 = b[base + 5];
        let mut x3 = b[base + 6];
        let mut x4 = b[base + 7];

        x0 <<= 17;
        x1 <<= 17;
        let t = x0;
        x0 = t.wrapping_add(x1);
        x1 = t.wrapping_sub(x1);

        let (a, bb) = dct_box(x2, x3, c(SQRT2INV_COS6, 18), -c(SQRT2INV_SIN6, 18));
        x2 = a;
        x3 = bb;
        let t = x1;
        x1 = t.wrapping_add(x2);
        x2 = t.wrapping_sub(x2);
        let t = x0;
        x0 = t.wrapping_add(x3);
        x3 = t.wrapping_sub(x3);

        x4 <<= 7;
        x7 <<= 7;
        let t = x7;
        x7 = t.wrapping_add(x4);
        x4 = t.wrapping_sub(x4);

        x6 = x6.wrapping_mul(c(SQRT2INV, 8));
        x5 = x5.wrapping_mul(c(SQRT2INV, 8));

        let t = x7;
        x7 = t.wrapping_add(x5);
        x5 = t.wrapping_sub(x5);
        let t = x4;
        x4 = t.wrapping_add(x6);
        x6 = t.wrapping_sub(x6);

        let (a, bb) = dct_box(x4 >> 2, x7 >> 2, c(COS3, 12), -c(SIN3, 12));
        x4 = a;
        x7 = bb;
        let (a, bb) = dct_box(x5 >> 2, x6 >> 2, c(COS1, 12), -c(SIN1, 12));
        x5 = a;
        x6 = bb;

        let t = x0;
        x0 = t.wrapping_add(x7);
        x7 = t.wrapping_sub(x7);
        let t = x1;
        x1 = t.wrapping_add(x6);
        x6 = t.wrapping_sub(x6);
        let t = x2;
        x2 = t.wrapping_add(x5);
        x5 = t.wrapping_sub(x5);
        let t = x3;
        x3 = t.wrapping_add(x4);
        x4 = t.wrapping_sub(x4);

        b[base] = x0;
        b[base + 1] = x1;
        b[base + 2] = x2;
        b[base + 3] = x3;
        b[base + 4] = x4;
        b[base + 5] = x5;
        b[base + 6] = x6;
        b[base + 7] = x7;
    }
}

fn idct_cols(b: &mut [i32; BLOCK_SIZE]) {
    for i in 0..8 {
        let mut x0 = b[i];
        let mut x7 = b[8 + i];
        let mut x2 = b[16 + i];
        let mut x5 = b[24 + i];
        let mut x1 = b[32 + i];
        let mut x6 = b[40 + i];
        let mut x3 = b[48 + i];
        let mut x4 = b[56 + i];

        x0 += 1 << 19;

        let t = x0;
        x0 = t.wrapping_add(x1) >> 2;
        x1 = t.wrapping_sub(x1) >> 2;

        let (a, bb) = dct_box(
            x2 >> 13,
            x3 >> 13,
            c(SQRT2INV_COS6, 12),
            -c(SQRT2INV_SIN6, 12),
        );
        x2 = a;
        x3 = bb;

        let t = x1;
        x1 = t.wrapping_add(x2);
        x2 = t.wrapping_sub(x2);
        let t = x0;
        x0 = t.wrapping_add(x3);
        x3 = t.wrapping_sub(x3);

        let t = x7;
        x7 = t.wrapping_add(x4);
        x4 = t.wrapping_sub(x4);

        x5 = (x5 >> 13).wrapping_mul(c(SQRT2INV, 14));
        x6 = (x6 >> 13).wrapping_mul(c(SQRT2INV, 14));

        let t = x7;
        x7 = t.wrapping_add(x5);
        x5 = t.wrapping_sub(x5);
        let t = x4;
        x4 = t.wrapping_add(x6);
        x6 = t.wrapping_sub(x6);

        let (a, bb) = dct_box(x4 >> 14, x7 >> 14, c(COS3, 12), -c(SIN3, 12));
        x4 = a;
        x7 = bb;
        let (a, bb) = dct_box(x5 >> 14, x6 >> 14, c(COS1, 12), -c(SIN1, 12));
        x5 = a;
        x6 = bb;

        let t = x0;
        x0 = t.wrapping_add(x7);
        x7 = t.wrapping_sub(x7);
        let t = x1;
        x1 = t.wrapping_add(x6);
        x6 = t.wrapping_sub(x6);
        let t = x2;
        x2 = t.wrapping_add(x5);
        x5 = t.wrapping_sub(x5);
        let t = x3;
        x3 = t.wrapping_add(x4);
        x4 = t.wrapping_sub(x4);

        b[i] = x0 >> 18;
        b[8 + i] = x1 >> 18;
        b[16 + i] = x2 >> 18;
        b[24 + i] = x3 >> 18;
        b[32 + i] = x4 >> 18;
        b[40 + i] = x5 >> 18;
        b[48 + i] = x6 >> 18;
        b[56 + i] = x7 >> 18;
    }
}

/// Decoding error (mirrors Go's `FormatError`/`UnsupportedError`).
#[derive(Debug, Clone)]
pub struct JpegError(pub String);

impl std::fmt::Display for JpegError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

type Result<T> = std::result::Result<T, JpegError>;

fn err<T>(message: &str) -> Result<T> {
    Err(JpegError(message.to_string()))
}

#[derive(Clone, Copy, Default)]
struct Bits {
    a: u32,
    m: u32,
    n: i32,
}

#[derive(Clone, Copy, Default)]
struct Component {
    h: i32,
    v: i32,
    c: u8,
    tq: u8,
    expand_h: i32,
    expand_v: i32,
}

#[derive(Clone)]
struct Huffman {
    n_codes: i32,
    lut: [u16; 1 << LUT_SIZE],
    vals: [u8; MAX_N_CODES],
    min_codes: [i32; MAX_CODE_LENGTH],
    max_codes: [i32; MAX_CODE_LENGTH],
    vals_indices: [i32; MAX_CODE_LENGTH],
}

impl Default for Huffman {
    fn default() -> Self {
        Huffman {
            n_codes: 0,
            lut: [0; 1 << LUT_SIZE],
            vals: [0; MAX_N_CODES],
            min_codes: [-1; MAX_CODE_LENGTH],
            max_codes: [-1; MAX_CODE_LENGTH],
            vals_indices: [-1; MAX_CODE_LENGTH],
        }
    }
}

/// Go's `image.YCbCrSubsampleRatio`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ratio {
    R444,
    R422,
    R420,
    R440,
    R411,
    R410,
}

#[derive(Clone, Default)]
struct Planes {
    y: Vec<u8>,
    cb: Vec<u8>,
    cr: Vec<u8>,
    y_stride: usize,
    c_stride: usize,
    ratio: Option<Ratio>,
}

#[derive(Default)]
struct Black {
    pix: Vec<u8>,
    stride: usize,
}

struct Decoder<'a> {
    data: &'a [u8],
    pos: usize,
    n_unreadable: usize,
    bits: Bits,
    width: usize,
    height: usize,
    img1: Vec<u8>,
    img1_stride: usize,
    img3: Planes,
    black: Black,
    flex: bool,
    max_h: i32,
    max_v: i32,
    ri: usize,
    n_comp: usize,
    baseline: bool,
    progressive: bool,
    jfif: bool,
    adobe_transform_valid: bool,
    adobe_transform: u8,
    eob_run: u16,
    comp: [Component; MAX_COMPONENTS],
    prog_coeffs: [Option<Vec<[i32; BLOCK_SIZE]>>; MAX_COMPONENTS],
    huff: [[Huffman; MAX_TH + 1]; MAX_TC + 1],
    quant: [[i32; BLOCK_SIZE]; MAX_TQ + 1],
    /// Go reuses `d.tmp` for marker payloads; the port reads from the input
    /// slice directly, so the field only exists to keep `Decoder` shaped like
    /// Go's struct.
    #[allow(dead_code)]
    tmp: [u8; 2 * BLOCK_SIZE],
    mxx: usize,
    myy: usize,
}

impl<'a> Decoder<'a> {
    fn new(data: &'a [u8]) -> Self {
        Decoder {
            data,
            pos: 0,
            n_unreadable: 0,
            bits: Bits::default(),
            width: 0,
            height: 0,
            img1: Vec::new(),
            img1_stride: 0,
            img3: Planes::default(),
            black: Black::default(),
            flex: false,
            max_h: 0,
            max_v: 0,
            ri: 0,
            n_comp: 0,
            baseline: false,
            progressive: false,
            jfif: false,
            adobe_transform_valid: false,
            adobe_transform: 0,
            eob_run: 0,
            comp: [Component::default(); MAX_COMPONENTS],
            prog_coeffs: std::array::from_fn(|_| None),
            huff: std::array::from_fn(|_| std::array::from_fn(|_| Huffman::default())),
            quant: [[0; BLOCK_SIZE]; MAX_TQ + 1],
            tmp: [0; 2 * BLOCK_SIZE],
            mxx: 0,
            myy: 0,
        }
    }

    // -- byte reader (Go's d.readByte / readByteStuffedByte / readFull) -------

    fn read_byte(&mut self) -> Result<u8> {
        if self.pos >= self.data.len() {
            return err("unexpected EOF");
        }
        let x = self.data[self.pos];
        self.pos += 1;
        self.n_unreadable = 0;
        Ok(x)
    }

    fn read_byte_stuffed(&mut self) -> Result<u8> {
        self.n_unreadable = 0;
        let mut x = self.read_byte()?;
        self.n_unreadable = 1;
        if x != 0xff {
            return Ok(x);
        }
        x = self.read_byte()?;
        self.n_unreadable = 2;
        if x != 0x00 {
            return err("missing 0xff00 sequence");
        }
        Ok(0xff)
    }

    fn unread_byte_stuffed(&mut self) {
        self.pos -= self.n_unreadable;
        self.n_unreadable = 0;
        if self.bits.n >= 8 {
            self.bits.a >>= 8;
            self.bits.n -= 8;
            self.bits.m >>= 8;
        }
    }

    fn read_full(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.n_unreadable != 0 {
            if self.bits.n >= 8 {
                self.unread_byte_stuffed();
            }
            self.n_unreadable = 0;
        }
        let data: &'a [u8] = self.data;
        if self.pos + n > data.len() {
            return err("unexpected EOF");
        }
        let out = &data[self.pos..self.pos + n];
        self.pos += n;
        Ok(out)
    }

    fn ignore(&mut self, n: usize) -> Result<()> {
        if self.n_unreadable != 0 {
            if self.bits.n >= 8 {
                self.unread_byte_stuffed();
            }
            self.n_unreadable = 0;
        }
        if self.pos + n > self.data.len() {
            return err("unexpected EOF");
        }
        self.pos += n;
        Ok(())
    }

    // -- Huffman -------------------------------------------------------------

    fn ensure_n_bits(&mut self, n: i32) -> Result<()> {
        loop {
            let c = match self.read_byte_stuffed() {
                Ok(c) => c,
                Err(e) => {
                    if e.0.contains("EOF") {
                        return err("short Huffman data");
                    }
                    return Err(e);
                }
            };
            self.bits.a = (self.bits.a << 8) | u32::from(c);
            self.bits.n += 8;
            if self.bits.m == 0 {
                self.bits.m = 1 << 7;
            } else {
                self.bits.m <<= 8;
            }
            if self.bits.n >= n {
                break;
            }
        }
        Ok(())
    }

    fn receive_extend(&mut self, t: u8) -> Result<i32> {
        if t == 0 {
            // Go's branchless form degenerates to 0 for a zero-length value.
            return Ok(0);
        }
        if self.bits.n < i32::from(t) {
            self.ensure_n_bits(i32::from(t))?;
        }
        self.bits.n -= i32::from(t);
        self.bits.m >>= t;
        let s = 1i32 << t;
        let raw = (self.bits.a >> (self.bits.n as u8)) & ((s - 1) as u32);
        let x = raw as i32;
        let sign = (x >> (t - 1)) - 1;
        Ok(x.wrapping_add(sign & (((-1i32) << t) + 1)))
    }

    fn decode_huffman(&mut self, h: &Huffman) -> Result<u8> {
        if h.n_codes == 0 {
            return err("uninitialized Huffman table");
        }
        if self.bits.n < 8 {
            match self.ensure_n_bits(8) {
                Ok(()) => {}
                Err(e) => {
                    if !e.0.contains("missing 0xff00") && !e.0.contains("short Huffman data") {
                        return Err(e);
                    }
                    if self.n_unreadable != 0 {
                        self.unread_byte_stuffed();
                    }
                    return self.decode_huffman_slow(h);
                }
            }
        }
        let v = h.lut[((self.bits.a >> (self.bits.n as u32 - LUT_SIZE as u32)) & 0xff) as usize];
        if v != 0 {
            let n = (v & 0xff) - 1;
            self.bits.n -= i32::from(n);
            self.bits.m >>= n;
            return Ok((v >> 8) as u8);
        }
        self.decode_huffman_slow(h)
    }

    fn decode_huffman_slow(&mut self, h: &Huffman) -> Result<u8> {
        let mut code: i32 = 0;
        for i in 0..MAX_CODE_LENGTH {
            if self.bits.n == 0 {
                self.ensure_n_bits(1)?;
            }
            if self.bits.a & self.bits.m != 0 {
                code |= 1;
            }
            self.bits.n -= 1;
            self.bits.m >>= 1;
            if code <= h.max_codes[i] {
                return Ok(h.vals[(h.vals_indices[i] + code - h.min_codes[i]) as usize]);
            }
            code <<= 1;
        }
        err("bad Huffman code")
    }

    fn decode_bit(&mut self) -> Result<bool> {
        if self.bits.n == 0 {
            self.ensure_n_bits(1)?;
        }
        let ret = self.bits.a & self.bits.m != 0;
        self.bits.n -= 1;
        self.bits.m >>= 1;
        Ok(ret)
    }

    fn decode_bits(&mut self, n: i32) -> Result<u32> {
        if self.bits.n < n {
            self.ensure_n_bits(n)?;
        }
        let mut ret = self.bits.a >> ((self.bits.n - n) as u32);
        ret &= (1u32 << (n as u32)) - 1;
        self.bits.n -= n;
        self.bits.m >>= n as u32;
        Ok(ret)
    }

    // -- marker segments -----------------------------------------------------

    fn process_sof(&mut self, n: usize) -> Result<()> {
        if self.n_comp != 0 {
            return err("multiple SOF markers");
        }
        self.n_comp = match n {
            9 => 1,
            15 => 3,
            18 => 4,
            _ => return err("unsupported number of components"),
        };
        let tmp = self.read_full(n)?.to_vec();
        if tmp[0] != 8 {
            return err("unsupported precision");
        }
        self.height = usize::from(tmp[1]) << 8 | usize::from(tmp[2]);
        self.width = usize::from(tmp[3]) << 8 | usize::from(tmp[4]);
        if usize::from(tmp[5]) != self.n_comp {
            return err("SOF has wrong length");
        }

        for i in 0..self.n_comp {
            self.comp[i].c = tmp[6 + 3 * i];
            for j in 0..i {
                if self.comp[i].c == self.comp[j].c {
                    return err("repeated component identifier");
                }
            }
            self.comp[i].tq = tmp[8 + 3 * i];
            if usize::from(self.comp[i].tq) > MAX_TQ {
                return err("bad Tq value");
            }
            let hv = tmp[7 + 3 * i];
            let mut h = i32::from(hv >> 4);
            let mut v = i32::from(hv & 0x0f);
            if !(1..=4).contains(&h) || !(1..=4).contains(&v) {
                return err("luma/chroma subsampling ratio");
            }
            if h == 3 || v == 3 {
                return err("unsupported luma/chroma subsampling ratio");
            }
            match self.n_comp {
                1 => {
                    h = 1;
                    v = 1;
                }
                4 => match i {
                    0 => {
                        if hv != 0x11 && hv != 0x22 {
                            return err("unsupported luma/chroma subsampling ratio");
                        }
                    }
                    1 | 2 => {
                        if hv != 0x11 {
                            return err("unsupported luma/chroma subsampling ratio");
                        }
                    }
                    _ => {
                        if self.comp[0].h != h || self.comp[0].v != v {
                            return err("unsupported luma/chroma subsampling ratio");
                        }
                    }
                },
                _ => {}
            }
            self.max_h = self.max_h.max(h);
            self.max_v = self.max_v.max(v);
            self.comp[i].h = h;
            self.comp[i].v = v;
        }

        if self.n_comp == 3 {
            for i in 0..3 {
                if self.max_h % self.comp[i].h != 0 || self.max_v % self.comp[i].v != 0 {
                    return err("unsupported luma/chroma subsampling ratio");
                }
            }
        }

        for i in 0..self.n_comp {
            self.comp[i].expand_h = self.max_h / self.comp[i].h;
            self.comp[i].expand_v = self.max_v / self.comp[i].v;
        }
        Ok(())
    }

    fn process_dqt(&mut self, mut n: usize) -> Result<()> {
        while n > 0 {
            n -= 1;
            let x = self.read_byte()?;
            let tq = usize::from(x & 0x0f);
            if tq > MAX_TQ {
                return err("bad Tq value");
            }
            match x >> 4 {
                0 => {
                    if n < BLOCK_SIZE {
                        break;
                    }
                    n -= BLOCK_SIZE;
                    let tmp = self.read_full(BLOCK_SIZE)?;
                    for i in 0..BLOCK_SIZE {
                        self.quant[tq][i] = i32::from(tmp[i]);
                    }
                }
                1 => {
                    if n < 2 * BLOCK_SIZE {
                        break;
                    }
                    n -= 2 * BLOCK_SIZE;
                    let tmp = self.read_full(2 * BLOCK_SIZE)?;
                    for i in 0..BLOCK_SIZE {
                        self.quant[tq][i] = i32::from(tmp[2 * i]) << 8 | i32::from(tmp[2 * i + 1]);
                    }
                }
                _ => return err("bad Pq value"),
            }
        }
        if n != 0 {
            return err("DQT has wrong length");
        }
        Ok(())
    }

    fn process_dri(&mut self, n: usize) -> Result<()> {
        if n != 2 {
            return err("DRI has wrong length");
        }
        let tmp = self.read_full(2)?;
        self.ri = usize::from(tmp[0]) << 8 | usize::from(tmp[1]);
        Ok(())
    }

    fn process_app0(&mut self, n: usize) -> Result<()> {
        if n < 5 {
            return self.ignore(n);
        }
        let tmp = self.read_full(5)?.to_vec();
        let n = n - 5;
        self.jfif =
            tmp[0] == b'J' && tmp[1] == b'F' && tmp[2] == b'I' && tmp[3] == b'F' && tmp[4] == 0;
        if n > 0 {
            return self.ignore(n);
        }
        Ok(())
    }

    fn process_app14(&mut self, n: usize) -> Result<()> {
        if n < 12 {
            return self.ignore(n);
        }
        let tmp = self.read_full(12)?.to_vec();
        let n = n - 12;
        if tmp[0] == b'A' && tmp[1] == b'd' && tmp[2] == b'o' && tmp[3] == b'b' && tmp[4] == b'e' {
            self.adobe_transform_valid = true;
            self.adobe_transform = tmp[11];
        }
        if n > 0 {
            return self.ignore(n);
        }
        Ok(())
    }

    fn process_dht(&mut self, mut n: usize) -> Result<()> {
        while n > 0 {
            if n < 17 {
                return err("DHT has wrong length");
            }
            let tmp = self.read_full(17)?.to_vec();
            let tc = usize::from(tmp[0] >> 4);
            if tc > MAX_TC {
                return err("bad Tc value");
            }
            let th = usize::from(tmp[0] & 0x0f);
            if th > MAX_TH || (self.baseline && th > 1) {
                return err("bad Th value");
            }
            let mut n_codes = [0i32; MAX_CODE_LENGTH];
            let mut total = 0i32;
            for i in 0..MAX_CODE_LENGTH {
                n_codes[i] = i32::from(tmp[i + 1]);
                total += n_codes[i];
            }
            if total == 0 {
                return err("Huffman table has zero length");
            }
            if total as usize > MAX_N_CODES {
                return err("Huffman table has excessive length");
            }
            n = match n.checked_sub(total as usize + 17) {
                Some(rest) => rest,
                None => return err("DHT has wrong length"),
            };
            let vals = self.read_full(total as usize)?.to_vec();

            let slot = &mut self.huff[tc][th];
            slot.n_codes = total;
            slot.lut = [0; 1 << LUT_SIZE];
            slot.vals[..total as usize].copy_from_slice(&vals);

            let mut x: u32 = 0;
            let mut code: u32 = 0;
            for i in 0..LUT_SIZE as u32 {
                code <<= 1;
                for _ in 0..n_codes[i as usize] {
                    let base = (code << (7 - i)) as u8;
                    let lut_value =
                        (u16::from(slot.vals[x as usize]) << 8) | u16::from(2 + i as u8);
                    for k in 0..(1u8 << (7 - i)) {
                        slot.lut[(base | k) as usize] = lut_value;
                    }
                    code += 1;
                    x += 1;
                }
            }

            let mut c: i32 = 0;
            let mut index: i32 = 0;
            for i in 0..MAX_CODE_LENGTH {
                let count = n_codes[i];
                if count == 0 {
                    slot.min_codes[i] = -1;
                    slot.max_codes[i] = -1;
                    slot.vals_indices[i] = -1;
                } else {
                    slot.min_codes[i] = c;
                    slot.max_codes[i] = c + count - 1;
                    slot.vals_indices[i] = index;
                    c += count;
                    index += count;
                }
                c <<= 1;
            }
        }
        Ok(())
    }

    // -- image allocation ----------------------------------------------------

    fn make_img(&mut self, mxx: usize, myy: usize) {
        if self.n_comp == 1 {
            self.img1_stride = 8 * mxx;
            self.img1 = vec![0; 8 * mxx * 8 * myy];
            return;
        }

        let mut ratio = Ratio::R444;
        if self.comp[1].h != self.comp[2].h
            || self.comp[1].v != self.comp[2].v
            || self.max_h != self.comp[0].h
            || self.max_v != self.comp[0].v
        {
            self.flex = true;
        } else {
            let h_ratio = self.max_h / self.comp[1].h;
            let v_ratio = self.max_v / self.comp[1].v;
            ratio = match (h_ratio << 4) | v_ratio {
                0x11 => Ratio::R444,
                0x12 => Ratio::R440,
                0x21 => Ratio::R422,
                0x22 => Ratio::R420,
                0x41 => Ratio::R411,
                0x42 => Ratio::R410,
                _ => {
                    self.flex = true;
                    Ratio::R444
                }
            };
        }

        let w = 8 * self.max_h as usize * mxx;
        let h = 8 * self.max_v as usize * myy;
        let (cw, ch) = chroma_size(w, h, ratio);
        self.img3 = Planes {
            y: vec![0; w * h],
            cb: vec![0; cw * ch],
            cr: vec![0; cw * ch],
            y_stride: w,
            c_stride: cw,
            ratio: Some(ratio),
        };
        if self.n_comp == 4 {
            let h3 = self.comp[3].h as usize;
            let v3 = self.comp[3].v as usize;
            self.black.stride = 8 * h3 * mxx;
            self.black.pix = vec![0; 8 * h3 * mxx * 8 * v3 * myy];
        }
    }

    // -- block reconstruction ------------------------------------------------

    fn reconstruct_block(
        &mut self,
        b: &mut [i32; BLOCK_SIZE],
        mut bx: usize,
        mut by: usize,
        comp_index: usize,
    ) {
        let qt = &self.quant[usize::from(self.comp[comp_index].tq)];
        for zig in 0..BLOCK_SIZE {
            b[UNZIG[zig]] = b[UNZIG[zig]].wrapping_mul(qt[zig]);
        }
        idct(b);

        let (mut h, mut v) = (1usize, 1usize);
        if self.flex {
            h = self.comp[comp_index].expand_h as usize;
            v = self.comp[comp_index].expand_v as usize;
            bx *= h;
            by *= v;
        }

        let (plane, stride): (&mut Vec<u8>, usize) = if self.n_comp == 1 {
            (&mut self.img1, self.img1_stride)
        } else {
            match comp_index {
                0 => (&mut self.img3.y, self.img3.y_stride),
                1 => (&mut self.img3.cb, self.img3.c_stride),
                2 => (&mut self.img3.cr, self.img3.c_stride),
                _ => (&mut self.black.pix, self.black.stride),
            }
        };
        let start = 8 * (by * stride + bx);

        if self.flex {
            for y in 0..8 {
                let y8 = y * 8;
                let yv = y * v;
                for x in 0..8 {
                    let val = (b[y8 + x] + 128).clamp(0, 255) as u8;
                    let xh = x * h;
                    for yy in 0..v {
                        for xx in 0..h {
                            plane[(yv + yy) * stride + xh + xx] = val;
                        }
                    }
                }
            }
            return;
        }

        for y in 0..8 {
            let y8 = y * 8;
            let dst = start + y * stride;
            for x in 0..8 {
                plane[dst + x] = (b[y8 + x] + 128).clamp(0, 255) as u8;
            }
        }
    }

    fn reconstruct_progressive_image(&mut self) {
        for i in 0..self.n_comp {
            if self.prog_coeffs[i].is_none() {
                continue;
            }
            let v = 8 * self.max_v as usize / self.comp[i].v as usize;
            let h = 8 * self.max_h as usize / self.comp[i].h as usize;
            let stride = self.mxx * self.comp[i].h as usize;
            let mut by = 0usize;
            while by * v < self.height {
                let mut bx = 0usize;
                while bx * h < self.width {
                    let mut block = self.prog_coeffs[i].as_ref().unwrap()[by * stride + bx];
                    self.reconstruct_block(&mut block, bx, by, i);
                    bx += 1;
                }
                by += 1;
            }
        }
    }

    // -- scans ---------------------------------------------------------------

    fn process_sos(&mut self, n: usize) -> Result<()> {
        if self.n_comp == 0 {
            return err("missing SOF marker");
        }
        if n < 6 || 4 + 2 * self.n_comp < n || n % 2 != 0 {
            return err("SOS has wrong length");
        }
        let tmp = self.read_full(n)?.to_vec();
        let n_comp = usize::from(tmp[0]);
        if n != 4 + 2 * n_comp {
            return err("SOS length inconsistent with number of components");
        }
        let mut scan = [(0usize, 0usize, 0usize); MAX_COMPONENTS];
        let mut total_hv = 0;
        for i in 0..n_comp {
            let cs = tmp[1 + 2 * i];
            let mut comp_index = None;
            for (j, comp) in self.comp[..self.n_comp].iter().enumerate() {
                if cs == comp.c {
                    comp_index = Some(j);
                }
            }
            let comp_index = match comp_index {
                Some(index) => index,
                None => return err("unknown component selector"),
            };
            scan[i].0 = comp_index;
            for j in 0..i {
                if scan[i].0 == scan[j].0 {
                    return err("repeated component selector");
                }
            }
            total_hv += self.comp[comp_index].h * self.comp[comp_index].v;
            scan[i].1 = usize::from(tmp[2 + 2 * i] >> 4);
            if scan[i].1 > MAX_TH || (self.baseline && scan[i].1 > 1) {
                return err("bad Td value");
            }
            scan[i].2 = usize::from(tmp[2 + 2 * i] & 0x0f);
            if scan[i].2 > MAX_TH || (self.baseline && scan[i].2 > 1) {
                return err("bad Ta value");
            }
        }
        if self.n_comp > 1 && total_hv > 10 {
            return err("total sampling factors too large");
        }

        let mut zig_start: i32 = 0;
        let mut zig_end: i32 = (BLOCK_SIZE - 1) as i32;
        let mut ah: u32 = 0;
        let mut al: u32 = 0;
        if self.progressive {
            zig_start = i32::from(tmp[1 + 2 * n_comp]);
            zig_end = i32::from(tmp[2 + 2 * n_comp]);
            ah = u32::from(tmp[3 + 2 * n_comp] >> 4);
            al = u32::from(tmp[3 + 2 * n_comp] & 0x0f);
            if (zig_start == 0 && zig_end != 0)
                || zig_start > zig_end
                || BLOCK_SIZE as i32 <= zig_end
            {
                return err("bad spectral selection bounds");
            }
            if zig_start != 0 && n_comp != 1 {
                return err("progressive AC coefficients for more than one component");
            }
            if ah != 0 && ah != al + 1 {
                return err("bad successive approximation values");
            }
        }

        let mxx = (self.width + 8 * self.max_h as usize - 1) / (8 * self.max_h as usize);
        let myy = (self.height + 8 * self.max_v as usize - 1) / (8 * self.max_v as usize);
        self.mxx = mxx;
        self.myy = myy;
        if self.img1.is_empty() && self.img3.y.is_empty() {
            self.make_img(mxx, myy);
        }
        if self.progressive {
            for i in 0..n_comp {
                let comp_index = scan[i].0;
                if self.prog_coeffs[comp_index].is_none() {
                    let count = mxx
                        * myy
                        * self.comp[comp_index].h as usize
                        * self.comp[comp_index].v as usize;
                    self.prog_coeffs[comp_index] = Some(vec![[0i32; BLOCK_SIZE]; count]);
                }
            }
        }

        // Local copy so the scan loop can call `&mut self` helpers while
        // reading the Huffman tables (Go reads through a pointer instead).
        let huff = self.huff.clone();
        self.bits = Bits::default();
        let mut mcu = 0usize;
        let mut expected_rst = RST0_MARKER;
        let mut dc = [0i32; MAX_COMPONENTS];
        let mut block_count = 0usize;

        for my in 0..myy {
            for mx in 0..mxx {
                for i in 0..n_comp {
                    let comp_index = scan[i].0;
                    let hi = self.comp[comp_index].h as usize;
                    let vi = self.comp[comp_index].v as usize;
                    for j in 0..hi * vi {
                        let (bx, by);
                        if n_comp != 1 {
                            bx = hi * mx + j % hi;
                            by = vi * my + j / hi;
                        } else {
                            let q = mxx * hi;
                            bx = block_count % q;
                            by = block_count / q;
                            block_count += 1;
                            if bx * 8 >= self.width || by * 8 >= self.height {
                                continue;
                            }
                        }

                        let mut b: [i32; BLOCK_SIZE] = if self.progressive {
                            self.prog_coeffs[comp_index].as_ref().unwrap()[by * mxx * hi + bx]
                        } else {
                            [0; BLOCK_SIZE]
                        };

                        if ah != 0 {
                            let table = &huff[AC_TABLE][scan[i].2];
                            self.refine(&mut b, table, zig_start, zig_end, 1 << al)?;
                        } else {
                            let mut zig = zig_start;
                            if zig == 0 {
                                zig += 1;
                                let table = &huff[DC_TABLE][scan[i].1];
                                let value = self.decode_huffman(table)?;
                                if value > 16 {
                                    return err("excessive DC component");
                                }
                                let dc_delta = self.receive_extend(value)?;
                                dc[comp_index] += dc_delta;
                                b[0] = dc[comp_index] << al;
                            }

                            if zig <= zig_end && self.eob_run > 0 {
                                self.eob_run -= 1;
                            } else {
                                let table = &huff[AC_TABLE][scan[i].2];
                                while zig <= zig_end {
                                    let value = self.decode_huffman(table)?;
                                    let val0 = i32::from(value >> 4);
                                    let val1 = value & 0x0f;
                                    if val1 != 0 {
                                        zig += val0;
                                        if zig > zig_end {
                                            break;
                                        }
                                        let ac = self.receive_extend(val1)?;
                                        b[UNZIG[zig as usize]] = ac << al;
                                    } else {
                                        if val0 != 0x0f {
                                            self.eob_run = 1u16 << val0;
                                            if val0 != 0 {
                                                let bits = self.decode_bits(val0)?;
                                                self.eob_run |= bits as u16;
                                            }
                                            self.eob_run -= 1;
                                            break;
                                        }
                                        zig += 0x0f;
                                    }
                                    zig += 1;
                                }
                            }
                        }

                        if self.progressive {
                            self.prog_coeffs[comp_index].as_mut().unwrap()[by * mxx * hi + bx] = b;
                            continue;
                        }
                        self.reconstruct_block(&mut b, bx, by, comp_index);
                    }
                }
                mcu += 1;
                if self.ri > 0 && mcu % self.ri == 0 && mcu < mxx * myy {
                    let tmp = self.read_full(2)?.to_vec();
                    if tmp[0] != 0xff || tmp[1] != expected_rst {
                        self.find_rst(expected_rst)?;
                    }
                    expected_rst += 1;
                    if expected_rst == RST7_MARKER + 1 {
                        expected_rst = RST0_MARKER;
                    }
                    self.bits = Bits::default();
                    dc = [0; MAX_COMPONENTS];
                    self.eob_run = 0;
                }
            }
        }
        Ok(())
    }

    fn refine(
        &mut self,
        b: &mut [i32; BLOCK_SIZE],
        h: &Huffman,
        zig_start: i32,
        zig_end: i32,
        delta: i32,
    ) -> Result<()> {
        if zig_start == 0 {
            if zig_end != 0 {
                return err("unreachable");
            }
            let bit = self.decode_bit()?;
            if bit {
                b[0] |= delta;
            }
            return Ok(());
        }

        let mut zig = zig_start;
        if self.eob_run == 0 {
            while zig <= zig_end {
                let mut z: i32 = 0;
                let value = self.decode_huffman(h)?;
                let val0 = i32::from(value >> 4);
                let val1 = value & 0x0f;
                match val1 {
                    0 => {
                        if val0 != 0x0f {
                            self.eob_run = 1u16 << val0;
                            if val0 != 0 {
                                let bits = self.decode_bits(val0)?;
                                self.eob_run |= bits as u16;
                            }
                            break;
                        }
                    }
                    1 => {
                        z = delta;
                        let bit = self.decode_bit()?;
                        if !bit {
                            z = -z;
                        }
                    }
                    _ => return err("unexpected Huffman code"),
                }

                zig = self.refine_non_zeroes(b, zig, zig_end, val0, delta)?;
                if zig > zig_end {
                    return err("too many coefficients");
                }
                if z != 0 {
                    b[UNZIG[zig as usize]] = z;
                }
                zig += 1;
            }
        }
        if self.eob_run > 0 {
            self.eob_run -= 1;
            self.refine_non_zeroes(b, zig, zig_end, -1, delta)?;
        }
        Ok(())
    }

    fn refine_non_zeroes(
        &mut self,
        b: &mut [i32; BLOCK_SIZE],
        mut zig: i32,
        zig_end: i32,
        mut nz: i32,
        delta: i32,
    ) -> Result<i32> {
        while zig <= zig_end {
            let u = UNZIG[zig as usize];
            if b[u] == 0 {
                if nz == 0 {
                    break;
                }
                nz -= 1;
            } else {
                let bit = self.decode_bit()?;
                if bit {
                    if b[u] >= 0 {
                        b[u] += delta;
                    } else {
                        b[u] -= delta;
                    }
                }
            }
            zig += 1;
        }
        Ok(zig)
    }

    fn find_rst(&mut self, expected: u8) -> Result<()> {
        // Go's findRST: scan forward for 0xff, then accept 0x00, the expected
        // restart marker or any restart marker.
        self.bits = Bits::default();
        loop {
            let x = self.read_byte()?;
            if x != 0xff {
                continue;
            }
            loop {
                let m = self.read_byte()?;
                if m == 0xff {
                    continue;
                }
                if m == 0 || m == expected || (RST0_MARKER..=RST7_MARKER).contains(&m) {
                    return Ok(());
                }
                break;
            }
        }
    }
}

/// Go's `yCbCrSize`.
fn chroma_size(w: usize, h: usize, ratio: Ratio) -> (usize, usize) {
    match ratio {
        Ratio::R444 => (w, h),
        Ratio::R422 => ((w + 1) / 2, h),
        Ratio::R420 => ((w + 1) / 2, (h + 1) / 2),
        Ratio::R440 => (w, (h + 1) / 2),
        Ratio::R411 => ((w + 3) / 4, h),
        Ratio::R410 => ((w + 3) / 4, (h + 1) / 2),
    }
}

/// Go's `yCbCrSubsampleRatio` chroma offset for pixel `(x, y)`.
fn chroma_offset(x: usize, y: usize, c_stride: usize, ratio: Ratio) -> usize {
    match ratio {
        Ratio::R444 => y * c_stride + x,
        Ratio::R422 => y * c_stride + x / 2,
        Ratio::R420 => (y / 2) * c_stride + x / 2,
        Ratio::R440 => (y / 2) * c_stride + x,
        Ratio::R411 => y * c_stride + x / 4,
        Ratio::R410 => (y / 2) * c_stride + x / 4,
    }
}

/// A decoded image in the layout `imaging` would produce.
pub struct DecodedImage {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Straight-alpha RGBA8 pixels.
    pub rgba: Vec<u8>,
}

/// Decodes `data` the way Go's `image/jpeg` + `imaging`'s scanner do.
pub fn decode(data: &[u8]) -> Result<DecodedImage> {
    let mut d = Decoder::new(data);
    d.parse(false)?;

    if d.progressive {
        d.reconstruct_progressive_image();
    }

    if d.n_comp == 0 {
        return err("missing SOF marker");
    }

    let width = d.width;
    let height = d.height;
    let mut rgba = vec![0u8; width * height * 4];

    if !d.img1.is_empty() {
        for y in 0..height {
            for x in 0..width {
                let v = d.img1[y * d.img1_stride + x];
                let o = (y * width + x) * 4;
                rgba[o] = v;
                rgba[o + 1] = v;
                rgba[o + 2] = v;
                rgba[o + 3] = 0xff;
            }
        }
        return Ok(DecodedImage {
            width: width as u32,
            height: height as u32,
            rgba,
        });
    }

    if d.img3.y.is_empty() {
        return err("missing SOS marker");
    }

    if d.n_comp == 4 {
        if !d.adobe_transform_valid {
            return err("unknown color model: 4-component JPEG doesn't have Adobe APP14 metadata");
        }
        let ratio = d.ratio();
        // Go's `applyBlack` has two shapes; both are then converted through
        // color.CMYK.RGBA by imaging's scanner.
        let ycbcrk = d.adobe_transform != ADOBE_TRANSFORM_UNKNOWN;
        for y in 0..height {
            for x in 0..width {
                let cmy_planes = [
                    d.img3.y[y * d.img3.y_stride + x],
                    d.img3.cb[chroma_offset(x, y, d.img3.c_stride, ratio)],
                    d.img3.cr[chroma_offset(x, y, d.img3.c_stride, ratio)],
                ];
                let k_raw = d.black.pix[y * d.black.stride + x];
                let (c, m, yy, k) = if ycbcrk {
                    // imageutil.DrawYCbCr fills RGB, then A is replaced by 255-K.
                    let (r, g, b) = ycbcr_to_rgb(cmy_planes[0], cmy_planes[1], cmy_planes[2]);
                    (r, g, b, 255 - k_raw)
                } else {
                    (
                        255 - cmy_planes[0],
                        255 - cmy_planes[1],
                        255 - cmy_planes[2],
                        255 - k_raw,
                    )
                };
                // color.CMYK.RGBA, then color.NRGBAModel's opaque fast path.
                let w = 0xffffu32 - u32::from(k) * 0x101;
                let r = (0xffffu32 - u32::from(c) * 0x101) * w / 0xffff;
                let g = (0xffffu32 - u32::from(m) * 0x101) * w / 0xffff;
                let b = (0xffffu32 - u32::from(yy) * 0x101) * w / 0xffff;
                let o = (y * width + x) * 4;
                rgba[o] = (r >> 8) as u8;
                rgba[o + 1] = (g >> 8) as u8;
                rgba[o + 2] = (b >> 8) as u8;
                rgba[o + 3] = 0xff;
            }
        }
        return Ok(DecodedImage {
            width: width as u32,
            height: height as u32,
            rgba,
        });
    }

    let rgb_instead_of_ycbcr = d.is_rgb();
    let ratio = d.ratio();
    for y in 0..height {
        for x in 0..width {
            let iy = y * d.img3.y_stride + x;
            let ic = chroma_offset(x, y, d.img3.c_stride, ratio);
            let o = (y * width + x) * 4;
            if rgb_instead_of_ycbcr {
                rgba[o] = d.img3.y[iy];
                rgba[o + 1] = d.img3.cb[ic];
                rgba[o + 2] = d.img3.cr[ic];
                rgba[o + 3] = 0xff;
                continue;
            }
            let (r, g, b) = ycbcr_to_rgb(d.img3.y[iy], d.img3.cb[ic], d.img3.cr[ic]);
            rgba[o] = r;
            rgba[o + 1] = g;
            rgba[o + 2] = b;
            rgba[o + 3] = 0xff;
        }
    }

    Ok(DecodedImage {
        width: width as u32,
        height: height as u32,
        rgba,
    })
}

impl Decoder<'_> {
    fn ratio(&self) -> Ratio {
        self.img3.ratio.unwrap_or(Ratio::R444)
    }

    fn is_rgb(&self) -> bool {
        if self.jfif {
            return false;
        }
        if self.adobe_transform_valid && self.adobe_transform == ADOBE_TRANSFORM_UNKNOWN {
            return true;
        }
        self.comp[0].c == b'R' && self.comp[1].c == b'G' && self.comp[2].c == b'B'
    }

    fn parse(&mut self, config_only: bool) -> Result<()> {
        let tmp = self.read_full(2)?.to_vec();
        if tmp[0] != 0xff || tmp[1] != SOI_MARKER {
            return err("missing SOI marker");
        }

        loop {
            let tmp = self.read_full(2)?.to_vec();
            let mut marker_buf = [tmp[0], tmp[1]];
            while marker_buf[0] != 0xff {
                marker_buf[0] = marker_buf[1];
                marker_buf[1] = self.read_byte()?;
            }
            let mut marker = marker_buf[1];
            if marker == 0 {
                continue;
            }
            while marker == 0xff {
                marker = self.read_byte()?;
            }
            if marker == EOI_MARKER {
                break;
            }
            if (RST0_MARKER..=RST7_MARKER).contains(&marker) {
                continue;
            }

            let tmp = self.read_full(2)?.to_vec();
            let length = i64::from(tmp[0]) << 8 | i64::from(tmp[1]);
            let n = length - 2;
            if n < 0 {
                return err("short segment length");
            }
            let n = n as usize;

            match marker {
                SOF0_MARKER | SOF1_MARKER | SOF2_MARKER => {
                    self.baseline = marker == SOF0_MARKER;
                    self.progressive = marker == SOF2_MARKER;
                    self.process_sof(n)?;
                    if config_only && self.jfif {
                        return Ok(());
                    }
                }
                DHT_MARKER => {
                    if config_only {
                        self.ignore(n)?;
                    } else {
                        self.process_dht(n)?;
                    }
                }
                DQT_MARKER => {
                    if config_only {
                        self.ignore(n)?;
                    } else {
                        self.process_dqt(n)?;
                    }
                }
                SOS_MARKER => {
                    if config_only {
                        return Ok(());
                    }
                    self.process_sos(n)?;
                }
                DRI_MARKER => {
                    if config_only {
                        self.ignore(n)?;
                    } else {
                        self.process_dri(n)?;
                    }
                }
                APP0_MARKER => self.process_app0(n)?,
                APP14_MARKER => self.process_app14(n)?,
                _ => {
                    if (APP0_MARKER..=APP15_MARKER).contains(&marker) || marker == COM_MARKER {
                        self.ignore(n)?;
                    } else if marker < 0xc0 {
                        return err("unknown marker");
                    } else {
                        return err("unsupported marker");
                    }
                }
            }
        }
        Ok(())
    }
}

/// Go's fixed-point YCbCr-to-RGB conversion (as inlined in `imaging`'s
/// scanner), returning 8-bit channels.
#[inline]
fn ycbcr_to_rgb(y: u8, cb: u8, cr: u8) -> (u8, u8, u8) {
    let yy1 = i32::from(y) * 0x10101;
    let cb1 = i32::from(cb) - 128;
    let cr1 = i32::from(cr) - 128;

    let mut r = yy1 + 91881 * cr1;
    r = if (r as u32) & 0xff00_0000 == 0 {
        r >> 16
    } else {
        !(r >> 31)
    };

    let mut g = yy1 - 22554 * cb1 - 46802 * cr1;
    g = if (g as u32) & 0xff00_0000 == 0 {
        g >> 16
    } else {
        !(g >> 31)
    };

    let mut b = yy1 + 116130 * cb1;
    b = if (b as u32) & 0xff00_0000 == 0 {
        b >> 16
    } else {
        !(b >> 31)
    };

    (r as u8, g as u8, b as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idct_of_dc_only_block() {
        // A block with only the DC coefficient set is a flat DC value.
        let mut b = [0i32; BLOCK_SIZE];
        b[0] = 0;
        idct(&mut b);
        assert!(b.iter().all(|&v| v == 0));
    }

    #[test]
    fn ycbcr_roundtrip_known_values() {
        // Neutral grey: Cb = Cr = 128 must reproduce Y exactly.
        for y in [0u8, 16, 128, 235, 255] {
            let (r, g, b) = ycbcr_to_rgb(y, 128, 128);
            assert_eq!((r, g, b), (y, y, y));
        }
    }
}
