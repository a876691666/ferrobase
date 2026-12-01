//! Byte-exact port of Go 1.27's `compress/flate` encoders (levels 1 and 6).
//!
//! Two Go code paths need matching:
//!
//! * PocketBase encodes PNG thumbnails through Go's `image/png`, which
//!   compresses the filtered scanlines with `compress/zlib` at
//!   `zlib.DefaultCompression` (= flate level 6).
//! * PocketBase creates backups with `archive/zip` and registers
//!   `flate.NewWriter(out, flate.BestSpeed)` as the deflate compressor
//!   (`core/backup_create.go`), i.e. flate level 1 (`fastEncL1`: a single
//!   5-byte hash table with sparse indexing).
//!
//! Deflate output is implementation-defined, so matching the Go oracle byte for
//! byte means reproducing Go's encoders, not merely producing a valid stream:
//!
//! * the level 1-6 "fast" match finders (`fastEncL1` and `fastEncL6`: two hash
//!   tables, 4- and 7-byte hashes, repeat-offset check, backwards extension and
//!   the end-of-match "skip beginning" retry),
//! * the token/histogram bookkeeping,
//! * the block writer's choice between stored, fixed and dynamic Huffman
//!   blocks (including the table-reuse heuristic),
//! * Go's Huffman code construction (`bitCounts` + `assignEncodingAndSize`,
//!   which is *not* the same tree a canonical builder such as libdeflate
//!   produces), and
//! * the 48-bit buffered bit writer and its 246-byte flush granularity.
//!
//! Every function below names the Go function it mirrors. The port is
//! deliberately literal: subtle changes (a `<` instead of `<=`, a different
//! scan order, a different tie-break) change the compressed bytes.

#[allow(dead_code)] // mirrors Go's constants for reference
const LOG_WINDOW_SIZE: u32 = 15;
#[allow(dead_code)]
const WINDOW_SIZE: usize = 1 << LOG_WINDOW_SIZE;
#[allow(dead_code)]
const MIN_MATCH_LENGTH: i32 = 4;
const MAX_MATCH_LENGTH: i32 = 258;
#[allow(dead_code)]
const MAX_FLATE_BLOCK_TOKENS: usize = 1 << 15;
const MAX_STORE_BLOCK_SIZE: usize = 65535;
#[allow(dead_code)]
const MIN_OFFSET_SIZE: u32 = 1;

const TABLE_BITS: u32 = 15;
const TABLE_SIZE: usize = 1 << TABLE_BITS;
const HASH_LONG_BYTES: u32 = 7;

const BASE_MATCH_OFFSET: i32 = 1;
const BASE_MATCH_LENGTH: i32 = 3;
const MAX_MATCH_OFFSET: i32 = 1 << 15;
const ALLOC_HISTORY: usize = MAX_STORE_BLOCK_SIZE * 5;
const BUFFER_RESET: i64 = (1i64 << 31) - ALLOC_HISTORY as i64 - MAX_STORE_BLOCK_SIZE as i64 - 1;

// ---------------------------------------------------------------------------
// Token stream
// ---------------------------------------------------------------------------

const LENGTH_SHIFT: u32 = 22;
const OFFSET_MASK: u32 = (1 << LENGTH_SHIFT) - 1;
#[allow(dead_code)]
const TYPE_MASK: u32 = 3 << 30;
const MATCH_TYPE: u32 = 1 << 30;
const MATCH_OFFSET_ONLY_MASK: u32 = 0xffff;
const LENGTH_CODES_START: usize = 257;
const LITERAL_COUNT: usize = 286;

/// Go's `lengthCodes`: length code for `length - MIN_MATCH_LENGTH`.
const LENGTH_CODES: [u8; 256] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 12, 12, 13, 13, 13, 13, 14, 14, 14,
    14, 15, 15, 15, 15, 16, 16, 16, 16, 16, 16, 16, 16, 17, 17, 17, 17, 17, 17, 17, 17, 18, 18, 18,
    18, 18, 18, 18, 18, 19, 19, 19, 19, 19, 19, 19, 19, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20,
    20, 20, 20, 20, 20, 21, 21, 21, 21, 21, 21, 21, 21, 21, 21, 21, 21, 21, 21, 21, 21, 22, 22, 22,
    22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 23, 23, 23, 23, 23, 23, 23, 23, 23, 23, 23,
    23, 23, 23, 23, 23, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24,
    24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25,
    25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 26, 26, 26,
    26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26,
    26, 26, 26, 26, 26, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27,
    27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 28,
];

/// Go's `lengthCodes1`: the same table shifted by one (used by `AddMatch`).
const LENGTH_CODES1: [u8; 256] = [
    1, 2, 3, 4, 5, 6, 7, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13, 13, 13, 14, 14, 14, 14, 15, 15,
    15, 15, 16, 16, 16, 16, 17, 17, 17, 17, 17, 17, 17, 17, 18, 18, 18, 18, 18, 18, 18, 18, 19, 19,
    19, 19, 19, 19, 19, 19, 20, 20, 20, 20, 20, 20, 20, 20, 21, 21, 21, 21, 21, 21, 21, 21, 21, 21,
    21, 21, 21, 21, 21, 21, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 23, 23,
    23, 23, 23, 23, 23, 23, 23, 23, 23, 23, 23, 23, 23, 23, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24,
    24, 24, 24, 24, 24, 24, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25,
    25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26,
    26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 27, 27,
    27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27,
    27, 27, 27, 27, 27, 27, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28,
    28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 29,
];

/// Go's `offsetCodes`.
const OFFSET_CODES: [u32; 256] = [
    0, 1, 2, 3, 4, 4, 5, 5, 6, 6, 6, 6, 7, 7, 7, 7, 8, 8, 8, 8, 8, 8, 8, 8, 9, 9, 9, 9, 9, 9, 9, 9,
    10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 11, 11, 11, 11, 11, 11, 11, 11,
    11, 11, 11, 11, 11, 11, 11, 11, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12,
    12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 13, 13, 13, 13, 13, 13, 13, 13,
    13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13,
    14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14,
    14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14,
    14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 15, 15, 15, 15, 15, 15, 15, 15,
    15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15,
    15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15,
    15, 15, 15, 15, 15, 15, 15, 15,
];

/// Go's `offsetCodes14`: `offsetCodes` with 14 added.
const OFFSET_CODES14: [u32; 256] = [
    14, 15, 16, 17, 18, 18, 19, 19, 20, 20, 20, 20, 21, 21, 21, 21, 22, 22, 22, 22, 22, 22, 22, 22,
    23, 23, 23, 23, 23, 23, 23, 23, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24,
    25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 26, 26, 26, 26, 26, 26, 26, 26,
    26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26,
    27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27,
    27, 27, 27, 27, 27, 27, 27, 27, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28,
    28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28,
    28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28,
    29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29,
    29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29,
    29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29,
];

/// Go's `offsetCode`.
fn offset_code(off: u32) -> u32 {
    if (off as usize) < OFFSET_CODES.len() {
        OFFSET_CODES[off as u8 as usize]
    } else {
        OFFSET_CODES14[(off >> 7) as u8 as usize]
    }
}

/// Go's `lengthExtraBits`.
const LENGTH_EXTRA_BITS: [u8; 32] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0, 0, 0, 0,
];

/// Go's `lengthBase`.
const LENGTH_BASE: [u8; 32] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 14, 16, 20, 24, 28, 32, 40, 48, 56, 64, 80, 96, 112, 128,
    160, 192, 224, 255, 0, 0, 0,
];

/// Go's `offsetExtraBits`.
const OFFSET_EXTRA_BITS: [i8; 32] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13, 14, 14,
];

/// Go's `offsetCombined`.
const OFFSET_COMBINED: [u32; 32] = [
    0x0, 0x0, 0x0, 0x0, 0x401, 0x601, 0x802, 0xc02, 0x1003, 0x1803, 0x2004, 0x3004, 0x4005, 0x6005,
    0x8006, 0xc006, 0x10007, 0x18007, 0x20008, 0x30008, 0x40009, 0x60009, 0x8000a, 0xc000a,
    0x10000b, 0x18000b, 0x20000c, 0x30000c, 0x40000d, 0x60000d, 0x0, 0x0,
];

/// The token stream plus its histograms (Go's `tokens`).
struct Tokens {
    extra_hist: [u16; 32],
    off_hist: [u16; 32],
    lit_hist: [u16; 256],
    #[allow(dead_code)]
    n_filled: usize,
    n: usize,
    tokens: Vec<u32>,
}

impl Tokens {
    fn new() -> Self {
        Tokens {
            extra_hist: [0; 32],
            off_hist: [0; 32],
            lit_hist: [0; 256],
            n_filled: 0,
            n: 0,
            tokens: vec![0; MAX_STORE_BLOCK_SIZE + 1],
        }
    }

    fn reset(&mut self) {
        if self.n == 0 {
            return;
        }
        self.n = 0;
        self.n_filled = 0;
        self.lit_hist = [0; 256];
        self.extra_hist = [0; 32];
        self.off_hist = [0; 32];
    }

    #[allow(dead_code)]
    fn add_literal(&mut self, lit: u8) {
        self.tokens[self.n] = u32::from(lit);
        self.lit_hist[usize::from(lit)] += 1;
        self.n += 1;
    }

    #[allow(dead_code)]
    fn add_match(&mut self, xlength: u32, xoffset: u32) {
        let o_code = offset_code(xoffset);
        let xoffset = xoffset | (o_code << 16);
        self.extra_hist[LENGTH_CODES1[(xlength & 0xff) as usize] as usize] += 1;
        self.off_hist[(o_code & 31) as usize] += 1;
        self.tokens[self.n] = MATCH_TYPE | (xlength << LENGTH_SHIFT) | xoffset;
        self.n += 1;
    }

    fn add_match_long(&mut self, mut xlength: i32, xoffset: u32) {
        let oc = offset_code(xoffset);
        let xoffset = xoffset | (oc << 16);
        while xlength > 0 {
            let mut xl = xlength;
            if xl > 258 {
                if xl > 258 + BASE_MATCH_LENGTH {
                    xl = 258;
                } else {
                    xl = 258 - BASE_MATCH_LENGTH;
                }
            }
            xlength -= xl;
            xl -= BASE_MATCH_LENGTH;
            self.extra_hist[LENGTH_CODES1[(xl & 0xff) as usize] as usize] += 1;
            self.off_hist[(oc & 31) as usize] += 1;
            self.tokens[self.n] = MATCH_TYPE | ((xl as u32) << LENGTH_SHIFT) | xoffset;
            self.n += 1;
        }
    }

    fn add_eob(&mut self) {
        // Go's `endBlockMarker` is the literal code 256; `token(256)` has bit 8
        // set, which `writeTokens` recognises as "not a literal".
        self.tokens[self.n] = 256;
        self.extra_hist[0] += 1;
        self.n += 1;
    }

    fn estimated_bits(&self) -> i64 {
        let mut shannon = 0.0f32;
        let mut bits: i64 = 0;
        let mut n_matches: i64 = 0;
        let total = self.n + self.n_filled;
        if total > 0 {
            let inv_total = 1.0 / total as f32;
            for &v in self.lit_hist.iter() {
                if v > 0 {
                    let n = f32::from(v);
                    shannon += fast_log2(n * inv_total).clamp(-15.0, -1.0).abs() * n;
                }
            }
            shannon += 15.0;
            for i in 1..(LITERAL_COUNT - 256) {
                let v = self.extra_hist[i];
                if v > 0 {
                    let n = f32::from(v);
                    shannon += fast_log2(n * inv_total).clamp(-15.0, -1.0).abs() * n;
                    bits += i64::from(LENGTH_EXTRA_BITS[(i & 31) as usize]) * i64::from(v);
                    n_matches += i64::from(v);
                }
            }
        }
        if n_matches > 0 {
            let inv_total = 1.0 / n_matches as f32;
            for i in 0..30 {
                let v = self.off_hist[i];
                if v > 0 {
                    let n = f32::from(v);
                    shannon += fast_log2(n * inv_total).clamp(-15.0, -1.0).abs() * n;
                    bits += i64::from(OFFSET_EXTRA_BITS[(i & 31) as usize] as i64) * i64::from(v);
                }
            }
        }
        shannon as i64 + bits
    }
}

/// Go's `mFastLog2`: a fast approximation of log2 (returns a negative value for
/// inputs in (0, 1), like Go's helper).
fn fast_log2(val: f32) -> f32 {
    let mut ux = val.to_bits() as i32;
    let mut log2 = ((ux >> 23) & 255) as f32 - 128.0;
    ux &= -0x7f800001i32;
    ux += 127 << 23;
    let uval = f32::from_bits(ux as u32);
    log2 += ((-0.34484843) * uval + 2.02466578) * uval - 0.67487759;
    log2
}

// ---------------------------------------------------------------------------
// Load/store helpers
// ---------------------------------------------------------------------------

#[inline(always)]
fn load_le32(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

#[inline(always)]
fn load_le64(b: &[u8], i: usize) -> u64 {
    let mut v = 0u64;
    for k in 0..8 {
        v |= u64::from(b[i + k]) << (8 * k);
    }
    v
}

#[inline(always)]
fn hash_len(u: u64, b: u32, n: u32) -> u32 {
    const PRIME3: u64 = 506832829;
    const PRIME4: u64 = 2654435761;
    const PRIME5: u64 = 889523592379;
    const PRIME6: u64 = 227718039650203;
    const PRIME7: u64 = 58295818150454627;
    const PRIME8: u64 = 0xcf1bbcdcb7a56463;

    match n {
        3 => ((u32::from((u << 8) as u32)).wrapping_mul(PRIME3 as u32)) >> (32 - b),
        5 => (((u << (64 - 40)).wrapping_mul(PRIME5)) >> (64 - b)) as u32,
        6 => (((u << (64 - 48)).wrapping_mul(PRIME6)) >> (64 - b)) as u32,
        7 => (((u << (64 - 56)).wrapping_mul(PRIME7)) >> (64 - b)) as u32,
        8 => ((u.wrapping_mul(PRIME8)) >> (64 - b)) as u32,
        _ => ((u as u32).wrapping_mul(PRIME4 as u32)) >> (32 - b),
    }
}

/// Go's `fastGen.matchLenLimited`.
fn match_len_limited(src: &[u8], s: usize, t: usize) -> i32 {
    let end = (s + (MAX_MATCH_LENGTH - 4) as usize).min(src.len());
    match_len(src, s, t, end - s)
}

/// Go's `fastGen.matchLenLong`.
fn match_len_long(src: &[u8], s: usize, t: usize) -> i32 {
    match_len(src, s, t, src.len() - s)
}

/// Go's `matchLen`: longest common prefix of `a` and `b`, where `a` is the
/// shorter buffer. `b` must be at least as long as `a`.
fn match_len(src: &[u8], a_start: usize, b_start: usize, a_len: usize) -> i32 {
    let mut n = 0usize;
    let mut left = a_len;
    while left >= 8 {
        let diff = load_le64(src, a_start + n) ^ load_le64(src, b_start + n);
        if diff != 0 {
            return (n + (diff.trailing_zeros() as usize >> 3)) as i32;
        }
        n += 8;
        left -= 8;
    }
    for i in 0..left {
        if src[a_start + n + i] != src[b_start + n + i] {
            return (n + i) as i32;
        }
    }
    (n + left) as i32
}

// ---------------------------------------------------------------------------
// Level 6 fast encoder
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Default)]
struct TableEntry {
    offset: i32,
}

#[derive(Clone, Copy, Default)]
struct TableEntryPrev {
    cur: TableEntry,
    prev: TableEntry,
}

/// Go's `fastGen`.
struct FastGen {
    hist: Vec<u8>,
    cur: i32,
}

impl FastGen {
    fn new() -> Self {
        FastGen {
            hist: Vec::with_capacity(ALLOC_HISTORY),
            cur: MAX_STORE_BLOCK_SIZE as i32,
        }
    }

    fn reset(&mut self) {
        if self.hist.capacity() < ALLOC_HISTORY {
            self.hist = Vec::with_capacity(ALLOC_HISTORY);
        }
        if i64::from(self.cur) <= BUFFER_RESET {
            self.cur += MAX_MATCH_OFFSET + self.hist.len() as i32;
        }
        self.hist.clear();
    }

    fn add_block(&mut self, src: &[u8]) -> i32 {
        if self.hist.len() + src.len() > ALLOC_HISTORY {
            let offset = self.hist.len() as i32 - MAX_MATCH_OFFSET;
            let start = offset as usize;
            let end = start + MAX_MATCH_OFFSET as usize;
            self.hist.copy_within(start..end, 0);
            self.cur += offset;
            self.hist.truncate(MAX_MATCH_OFFSET as usize);
        }
        let s = self.hist.len() as i32;
        self.hist.extend_from_slice(src);
        s
    }
}

/// Go's `fastEncL6`.
struct FastEncL6 {
    fast_gen: FastGen,
    table: Vec<TableEntry>,
    b_table: Vec<TableEntryPrev>,
}

impl FastEncL6 {
    fn new() -> Self {
        FastEncL6 {
            fast_gen: FastGen::new(),
            table: vec![TableEntry::default(); TABLE_SIZE],
            b_table: vec![TableEntryPrev::default(); TABLE_SIZE],
        }
    }

    fn reset(&mut self) {
        self.fast_gen.reset();
    }

    /// Go's `fastEncL6.encode`.
    fn encode(&mut self, dst: &mut Tokens, block: &[u8]) {
        const INPUT_MARGIN: usize = 12 - 1;
        const MIN_NON_LITERAL_BLOCK_SIZE: usize = 1 + 1 + INPUT_MARGIN;
        const HASH_SHORT_BYTES: u32 = 4;

        // Protect against e.cur wraparound.
        while i64::from(self.fast_gen.cur) >= BUFFER_RESET {
            if self.fast_gen.hist.is_empty() {
                self.table = vec![TableEntry::default(); TABLE_SIZE];
                self.b_table = vec![TableEntryPrev::default(); TABLE_SIZE];
                self.fast_gen.cur = MAX_MATCH_OFFSET;
                break;
            }
            let min_off = self.fast_gen.cur + self.fast_gen.hist.len() as i32 - MAX_MATCH_OFFSET;
            for entry in self.table.iter_mut() {
                let v = entry.offset;
                entry.offset = if v <= min_off {
                    0
                } else {
                    v - self.fast_gen.cur + MAX_MATCH_OFFSET
                };
            }
            for entry in self.b_table.iter_mut() {
                if entry.cur.offset <= min_off {
                    entry.cur.offset = 0;
                    entry.prev.offset = 0;
                } else {
                    entry.cur.offset = entry.cur.offset - self.fast_gen.cur + MAX_MATCH_OFFSET;
                    if entry.prev.offset <= min_off {
                        entry.prev.offset = 0;
                    } else {
                        entry.prev.offset =
                            entry.prev.offset - self.fast_gen.cur + MAX_MATCH_OFFSET;
                    }
                }
            }
            self.fast_gen.cur = MAX_MATCH_OFFSET;
        }

        let s0 = self.fast_gen.add_block(block);
        if block.len() < MIN_NON_LITERAL_BLOCK_SIZE {
            // We do not fill the token table; the caller picks up the literals.
            dst.n = block.len();
            return;
        }

        let cur = self.fast_gen.cur;
        let mut s = s0;
        let mut next_emit = s0;
        let src: &[u8] = &self.fast_gen.hist;
        let s_limit = src.len() as i32 - INPUT_MARGIN as i32;
        let mut cv = load_le64(src, s as usize);
        // Repeat MUST be > 1 and within range.
        let mut repeat: i32 = 1;

        loop {
            const SKIP_LOG: u32 = 7;
            const DO_EVERY: i32 = 1;

            let mut next_s = s;
            let mut l: i32 = 0;
            let mut t: i32;

            loop {
                let next_hash_s = hash_len(cv, TABLE_BITS, HASH_SHORT_BYTES);
                let next_hash_l = hash_len(cv, TABLE_BITS, HASH_LONG_BYTES);
                s = next_s;
                next_s = s + DO_EVERY + ((s - next_emit) >> SKIP_LOG);
                if next_s > s_limit {
                    // goto emitRemainder
                    return self.emit_remainder(dst, src, next_emit);
                }
                // Fetch a short+long candidate.
                let s_candidate = self.table[next_hash_s as usize];
                let l_candidate = self.b_table[next_hash_l as usize];
                let next = load_le64(src, next_s as usize);
                let entry = TableEntry { offset: s + cur };
                self.table[next_hash_s as usize] = entry;
                let old = self.b_table[next_hash_l as usize].cur;
                self.b_table[next_hash_l as usize].cur = entry;
                self.b_table[next_hash_l as usize].prev = old;

                // Calculate hashes of 'next'.
                let next_hash_s2 = hash_len(next, TABLE_BITS, HASH_SHORT_BYTES);
                let next_hash_l2 = hash_len(next, TABLE_BITS, HASH_LONG_BYTES);

                t = l_candidate.cur.offset - cur;
                let mut broke = false;
                if s - t < MAX_MATCH_OFFSET {
                    if u32::from(load_le32(src, t as usize)) == cv as u32 {
                        // Long candidate matches at least 4 bytes.
                        self.table[next_hash_s2 as usize] = TableEntry {
                            offset: next_s + cur,
                        };
                        let idx = next_hash_l2 as usize;
                        let old = self.b_table[idx].cur;
                        self.b_table[idx].cur = TableEntry {
                            offset: next_s + cur,
                        };
                        self.b_table[idx].prev = old;

                        // Check the previous long candidate as well.
                        let t2 = l_candidate.prev.offset - cur;
                        if s - t2 < MAX_MATCH_OFFSET
                            && u32::from(load_le32(src, t2 as usize)) == cv as u32
                        {
                            l = match_len_limited(src, s as usize + 4, t as usize + 4) + 4;
                            let ml1 = match_len_limited(src, s as usize + 4, t2 as usize + 4) + 4;
                            if ml1 > l {
                                t = t2;
                                l = ml1;
                                broke = true;
                            }
                        }
                        if !broke {
                            broke = true;
                        }
                    } else {
                        // Current value did not match, but check the previous long value.
                        t = l_candidate.prev.offset - cur;
                        if s - t < MAX_MATCH_OFFSET
                            && u32::from(load_le32(src, t as usize)) == cv as u32
                        {
                            self.table[next_hash_s2 as usize] = TableEntry {
                                offset: next_s + cur,
                            };
                            let idx = next_hash_l2 as usize;
                            let old = self.b_table[idx].cur;
                            self.b_table[idx].cur = TableEntry {
                                offset: next_s + cur,
                            };
                            self.b_table[idx].prev = old;
                            broke = true;
                        }
                    }
                }
                if !broke {
                    t = s_candidate.offset - cur;
                    if s - t < MAX_MATCH_OFFSET
                        && u32::from(load_le32(src, t as usize)) == cv as u32
                    {
                        // Found a 4 match.
                        l = match_len_limited(src, s as usize + 4, t as usize + 4) + 4;

                        // Look up the next long candidate (at nextS).
                        let mut l_candidate = self.b_table[next_hash_l2 as usize];

                        // Store the next match.
                        self.table[next_hash_s2 as usize] = TableEntry {
                            offset: next_s + cur,
                        };
                        let idx = next_hash_l2 as usize;
                        let old = self.b_table[idx].cur;
                        self.b_table[idx].cur = TableEntry {
                            offset: next_s + cur,
                        };
                        self.b_table[idx].prev = old;

                        // Check repeat at s + repOff.
                        const REP_OFF: i32 = 1;
                        let t2 = s - repeat + REP_OFF;
                        if load_le32(src, t2 as usize) == (cv >> (8 * REP_OFF)) as u32 {
                            let ml = match_len_limited(
                                src,
                                s as usize + 4 + REP_OFF as usize,
                                t2 as usize + 4,
                            ) + 4;
                            if ml > l {
                                t = t2;
                                l = ml;
                                s += REP_OFF;
                                broke = true;
                            }
                        }

                        if !broke {
                            // If the next long is a candidate, use that.
                            let mut t2 = l_candidate.cur.offset - cur;
                            if next_s - t2 < MAX_MATCH_OFFSET
                                && load_le32(src, t2 as usize) == next as u32
                            {
                                let ml =
                                    match_len_limited(src, next_s as usize + 4, t2 as usize + 4)
                                        + 4;
                                if ml > l {
                                    t = t2;
                                    s = next_s;
                                    l = ml;
                                }
                            }
                            // If the previous long is a candidate, use that.
                            t2 = l_candidate.prev.offset - cur;
                            if next_s - t2 < MAX_MATCH_OFFSET
                                && load_le32(src, t2 as usize) == next as u32
                            {
                                let ml =
                                    match_len_limited(src, next_s as usize + 4, t2 as usize + 4)
                                        + 4;
                                if ml > l {
                                    t = t2;
                                    s = next_s;
                                    l = ml;
                                    broke = true;
                                }
                            }
                        }
                        if !broke {
                            broke = true;
                        }
                        let _ = &mut l_candidate;
                    }
                }
                if broke {
                    break;
                }
                cv = next;
            }

            // Extend the 4-byte match as long as possible.
            if l == 0 {
                l = match_len_long(src, s as usize + 4, t as usize + 4) + 4;
            } else if l == MAX_MATCH_LENGTH {
                l += match_len_long(src, s as usize + l as usize, t as usize + l as usize);
            }

            // Try to locate a better match by checking the end-of-match.
            let s_at = s + l;
            if s_at < s_limit {
                const SKIP_BEGINNING: i32 = 2;
                let e_long_idx =
                    hash_len(load_le64(src, s_at as usize), TABLE_BITS, HASH_LONG_BYTES);
                let e_long = self.b_table[e_long_idx as usize];
                // Test current.
                let mut t2 = e_long.cur.offset - cur - l + SKIP_BEGINNING;
                let s2 = s + SKIP_BEGINNING;
                let off = s2 - t2;
                if off < MAX_MATCH_OFFSET {
                    if off > 0 && t2 >= 0 {
                        let l2 = match_len_long(src, s2 as usize, t2 as usize);
                        if l2 > l {
                            t = t2;
                            l = l2;
                            s = s2;
                        }
                    }
                    // Test previous entry.
                    t2 = e_long.prev.offset - cur - l + SKIP_BEGINNING;
                    let off = s2 - t2;
                    if off > 0 && off < MAX_MATCH_OFFSET && t2 >= 0 {
                        let l2 = match_len_long(src, s2 as usize, t2 as usize);
                        if l2 > l {
                            t = t2;
                            l = l2;
                            s = s2;
                        }
                    }
                }
            }

            // Extend backwards.
            while t > 0 && s > next_emit && src[(t - 1) as usize] == src[(s - 1) as usize] {
                s -= 1;
                t -= 1;
                l += 1;
            }
            if next_emit < s {
                for i in next_emit as usize..s as usize {
                    let v = src[i];
                    dst.tokens[dst.n] = u32::from(v);
                    dst.lit_hist[usize::from(v)] += 1;
                    dst.n += 1;
                }
            }

            dst.add_match_long(l, (s - t - BASE_MATCH_OFFSET) as u32);
            repeat = s - t;
            s += l;
            next_emit = s;
            if next_s >= s {
                s = next_s + 1;
            }

            if s >= s_limit {
                // Index after match end.
                let mut i = next_s + 1;
                while i < src.len() as i32 - 8 {
                    let cv = load_le64(src, i as usize);
                    self.table[hash_len(cv, TABLE_BITS, HASH_SHORT_BYTES) as usize] =
                        TableEntry { offset: i + cur };
                    let idx = hash_len(cv, TABLE_BITS, HASH_LONG_BYTES) as usize;
                    let old = self.b_table[idx].cur;
                    self.b_table[idx].cur = TableEntry { offset: i + cur };
                    self.b_table[idx].prev = old;
                    i += 2;
                }
                return self.emit_remainder(dst, src, next_emit);
            }

            // Store every long hash in-between and every second short.
            let mut i = next_s + 1;
            while i < s - 1 {
                let cv = load_le64(src, i as usize);
                let t = TableEntry { offset: i + cur };
                let t2 = TableEntry {
                    offset: t.offset + 1,
                };
                let idx = hash_len(cv, TABLE_BITS, HASH_LONG_BYTES) as usize;
                let old = self.b_table[idx].cur;
                self.b_table[idx].cur = t;
                self.b_table[idx].prev = old;
                let idx2 = hash_len(cv >> 8, TABLE_BITS, HASH_LONG_BYTES) as usize;
                let old2 = self.b_table[idx2].cur;
                self.b_table[idx2].cur = t2;
                self.b_table[idx2].prev = old2;
                self.table[hash_len(cv, TABLE_BITS, HASH_SHORT_BYTES) as usize] = t;
                i += 2;
            }
            cv = load_le64(src, s as usize);
        }
    }

    fn emit_remainder(&self, dst: &mut Tokens, src: &[u8], next_emit: i32) {
        if (next_emit as usize) < src.len() {
            // If nothing was added, don't encode literals.
            if dst.n == 0 {
                return;
            }
            for i in next_emit as usize..src.len() {
                let v = src[i];
                dst.tokens[dst.n] = u32::from(v);
                dst.lit_hist[usize::from(v)] += 1;
                dst.n += 1;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Level 1 fast encoder
// ---------------------------------------------------------------------------

/// Go's `fastEncL1`: a single small table with 5-byte hashes and sparse
/// indexing. This is `flate.BestSpeed`, the compressor PocketBase registers for
/// backup zip entries.
struct FastEncL1 {
    fast_gen: FastGen,
    table: Vec<TableEntry>,
}

impl FastEncL1 {
    fn new() -> Self {
        FastEncL1 {
            fast_gen: FastGen::new(),
            table: vec![TableEntry::default(); TABLE_SIZE],
        }
    }

    fn reset(&mut self) {
        self.fast_gen.reset();
    }

    /// Go's `fastEncL1.encode`.
    fn encode(&mut self, dst: &mut Tokens, block: &[u8]) {
        const INPUT_MARGIN: usize = 12 - 1;
        const MIN_NON_LITERAL_BLOCK_SIZE: usize = 1 + 1 + INPUT_MARGIN;
        const HASH_BYTES: u32 = 5;

        // Protect against e.cur wraparound.
        while i64::from(self.fast_gen.cur) >= BUFFER_RESET {
            if self.fast_gen.hist.is_empty() {
                self.table = vec![TableEntry::default(); TABLE_SIZE];
                self.fast_gen.cur = MAX_MATCH_OFFSET;
                break;
            }
            // Shift down everything in the table that isn't already too far away.
            let min_off = self.fast_gen.cur + self.fast_gen.hist.len() as i32 - MAX_MATCH_OFFSET;
            for entry in self.table.iter_mut() {
                let v = entry.offset;
                entry.offset = if v <= min_off {
                    0
                } else {
                    v - self.fast_gen.cur + MAX_MATCH_OFFSET
                };
            }
            self.fast_gen.cur = MAX_MATCH_OFFSET;
        }

        let s0 = self.fast_gen.add_block(block);
        if block.len() < MIN_NON_LITERAL_BLOCK_SIZE {
            // We do not fill the token table.
            // This will be picked up by caller.
            dst.n = block.len();
            return;
        }

        let cur = self.fast_gen.cur;
        let mut s = s0;
        // nextEmit is where in src the next emitLiterals should start from.
        let mut next_emit = s0;
        let src: &[u8] = &self.fast_gen.hist;
        // sLimit is when to stop looking for offset/length copies.
        let s_limit = src.len() as i32 - INPUT_MARGIN as i32;
        let mut cv = load_le64(src, s as usize);

        'outer: loop {
            const SKIP_LOG: u32 = 5;
            const DO_EVERY: i32 = 2;

            let mut next_s: i32;
            let mut candidate: TableEntry;
            let mut t: i32;
            loop {
                let next_hash = hash_len(cv, TABLE_BITS, HASH_BYTES) as usize;
                candidate = self.table[next_hash];
                next_s = s + DO_EVERY + ((s - next_emit) >> SKIP_LOG);
                if next_s > s_limit {
                    break 'outer;
                }

                let mut now = load_le64(src, next_s as usize);
                self.table[next_hash] = TableEntry { offset: s + cur };
                let next_hash = hash_len(now, TABLE_BITS, HASH_BYTES) as usize;
                t = candidate.offset - cur;
                if s - t < MAX_MATCH_OFFSET && (cv as u32) == load_le32(src, t as usize) {
                    self.table[next_hash] = TableEntry {
                        offset: next_s + cur,
                    };
                    break;
                }

                // Do one right away...
                cv = now;
                s = next_s;
                next_s += 1;
                candidate = self.table[next_hash];
                now >>= 8;
                self.table[next_hash] = TableEntry { offset: s + cur };

                t = candidate.offset - cur;
                if s - t < MAX_MATCH_OFFSET && (cv as u32) == load_le32(src, t as usize) {
                    self.table[next_hash] = TableEntry {
                        offset: next_s + cur,
                    };
                    break;
                }
                cv = now;
                s = next_s;
            }

            // A 4-byte match has been found. We'll later see if more than 4
            // bytes match. But, prior to the match, src[nextEmit:s] are
            // unmatched. Emit them as literal bytes.
            loop {
                // Invariant: we have a 4-byte match at s, and no need to emit
                // any literal bytes prior to s.
                // Extend the 4-byte match as long as possible.
                let mut l = match_len_long(src, s as usize + 4, t as usize + 4) + 4;

                // Extend backwards.
                while t > 0 && s > next_emit && src[(t - 1) as usize] == src[(s - 1) as usize] {
                    s -= 1;
                    t -= 1;
                    l += 1;
                }
                if next_emit < s {
                    for i in next_emit as usize..s as usize {
                        let v = src[i];
                        dst.tokens[dst.n] = u32::from(v);
                        dst.lit_hist[usize::from(v)] += 1;
                        dst.n += 1;
                    }
                }

                // Save the match found. Same as
                // `dst.AddMatchLong(l, uint32(s-t-baseMatchOffset))`.
                dst.add_match_long(l, (s - t - BASE_MATCH_OFFSET) as u32);
                s += l;
                next_emit = s;
                if next_s >= s {
                    s = next_s + 1;
                }
                if s >= s_limit {
                    // Index first pair after match end.
                    if s + l + 8 < src.len() as i32 {
                        let cv = load_le64(src, s as usize);
                        self.table[hash_len(cv, TABLE_BITS, HASH_BYTES) as usize] =
                            TableEntry { offset: s + cur };
                    }
                    break 'outer;
                }

                // We could immediately start working at s now, but to improve
                // compression we first update the hash table at s-2 and at s.
                let x = load_le64(src, (s - 2) as usize);
                let o = cur + s - 2;
                let prev_hash = hash_len(x, TABLE_BITS, HASH_BYTES) as usize;
                self.table[prev_hash] = TableEntry { offset: o };
                let x = x >> 16;
                let curr_hash = hash_len(x, TABLE_BITS, HASH_BYTES) as usize;
                candidate = self.table[curr_hash];
                self.table[curr_hash] = TableEntry { offset: o + 2 };

                t = candidate.offset - cur;
                if s - t > MAX_MATCH_OFFSET || (x as u32) != load_le32(src, t as usize) {
                    cv = x >> 8;
                    s += 1;
                    break;
                }
            }
        }

        // emitRemainder
        if (next_emit as usize) < src.len() {
            // If nothing was added, don't encode literals.
            if dst.n == 0 {
                return;
            }
            for i in next_emit as usize..src.len() {
                let v = src[i];
                dst.tokens[dst.n] = u32::from(v);
                dst.lit_hist[usize::from(v)] += 1;
                dst.n += 1;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Huffman codes
// ---------------------------------------------------------------------------

const MAX_BITS_LIMIT: usize = 16;
const CODEGEN_CODE_COUNT: usize = 19;
const BAD_CODE: u8 = 255;

/// Go's `hcode`: code length in the low byte, bit-reversed code above it.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct HCode(u32);

impl HCode {
    fn new(code: u16, length: u8) -> Self {
        HCode(u32::from(length) | (u32::from(code) << 8))
    }

    fn len(self) -> u8 {
        self.0 as u8
    }

    fn code64(self) -> u64 {
        u64::from(self.0 >> 8)
    }

    fn is_zero(self) -> bool {
        self.0 == 0
    }
}

#[derive(Clone, Copy, Default)]
struct LiteralNode {
    literal: u16,
    freq: u16,
}

impl LiteralNode {
    fn max_node() -> Self {
        LiteralNode {
            literal: u16::MAX,
            freq: u16::MAX,
        }
    }
}

/// Go's `huffmanEncoder`.
struct HuffmanEncoder {
    codes: Vec<HCode>,
    // Go's encoder keeps the scratch arrays on the struct; the port allocates
    // them locally in the methods that use them.
    #[allow(dead_code)]
    bit_count: [i32; 17],
    #[allow(dead_code)]
    freqcache: Vec<LiteralNode>,
}

impl HuffmanEncoder {
    fn new(size: usize) -> Self {
        // Go's `newHuffmanEncoder` allocates the next power-of-two capacity and
        // `writeTokens` re-slices the code array past its length, relying on
        // that spare capacity to be zero-initialised.
        let cap = 1usize << (32 - (size as u32 - 1).leading_zeros());
        HuffmanEncoder {
            codes: vec![HCode::default(); cap],
            bit_count: [0; 17],
            freqcache: vec![LiteralNode::default(); LITERAL_COUNT + 1],
        }
    }

    fn bit_length(&self, freq: &[u16]) -> i64 {
        let mut total: i64 = 0;
        for (i, &f) in freq.iter().enumerate() {
            if f != 0 {
                total += i64::from(f) * i64::from(self.codes[i].len());
            }
        }
        total
    }

    #[allow(dead_code)]
    fn bit_length_raw(&self, b: &[u8]) -> i64 {
        let mut total: i64 = 0;
        for &f in b {
            total += i64::from(std::cmp::max(
                1,
                i32::from(self.codes[usize::from(f)].len()),
            ));
        }
        total
    }

    /// Go's `canEncodeLen`: returns `i32::MAX` when the code cannot encode `freq`.
    fn can_encode_len(&self, freq: &[u16]) -> i64 {
        let mut total: i64 = 0;
        for (i, &f) in freq.iter().enumerate() {
            if f != 0 {
                let code = self.codes[i];
                if code.is_zero() {
                    return i32::MAX as i64;
                }
                total += i64::from(f) * i64::from(code.len());
            }
        }
        total
    }

    /// Go's `bitCounts`.
    fn bit_counts(&mut self, list: &mut Vec<LiteralNode>, max_bits: i32) -> Vec<i32> {
        if max_bits as usize >= MAX_BITS_LIMIT {
            panic!("flate: maxBits too large");
        }
        let n = list.len() as i32;
        list.push(LiteralNode::max_node());
        let max_bits = std::cmp::min(max_bits, n - 1);

        let mut levels = [LevelInfo::default(); MAX_BITS_LIMIT];
        let mut leaf_counts = [[0i32; MAX_BITS_LIMIT]; MAX_BITS_LIMIT];

        for level in 1..=max_bits {
            let l = &mut levels[level as usize];
            l.level = level;
            l.last_freq = i32::from(list[1].freq);
            l.next_char_freq = i32::from(list[2].freq);
            l.next_pair_freq = i32::from(list[0].freq) + i32::from(list[1].freq);
            leaf_counts[level as usize][level as usize] = 2;
            if level == 1 {
                levels[level as usize].next_pair_freq = i32::MAX;
            }
        }

        levels[max_bits as usize].needed = 2 * n - 4;

        let mut level = max_bits as usize;
        while level < 16 {
            let (next_pair_freq, next_char_freq) = {
                let l = &levels[level];
                (l.next_pair_freq, l.next_char_freq)
            };
            if next_pair_freq == i32::MAX && next_char_freq == i32::MAX {
                // We've run out of both leaves and pairs.
                let l = &mut levels[level];
                l.needed = 0;
                levels[level + 1].next_pair_freq = i32::MAX;
                level += 1;
                continue;
            }

            let prev_freq = levels[level].last_freq;
            if levels[level].next_char_freq < levels[level].next_pair_freq {
                // The next item on this row is a leaf node.
                let n = leaf_counts[level][level] + 1;
                levels[level].last_freq = levels[level].next_char_freq;
                leaf_counts[level][level] = n;
                let e = list[n as usize];
                if e.literal < u16::MAX {
                    levels[level].next_char_freq = i32::from(e.freq);
                } else {
                    levels[level].next_char_freq = i32::MAX;
                }
            } else {
                // The next item on this row is a pair from the previous row.
                levels[level].last_freq = levels[level].next_pair_freq;
                let save = leaf_counts[level][level];
                leaf_counts[level] = leaf_counts[level - 1];
                leaf_counts[level][level] = save;
                levels[level - 1].needed = 2;
            }

            levels[level].needed -= 1;
            if levels[level].needed == 0 {
                if levels[level].level == max_bits {
                    break;
                }
                let lf = levels[level].last_freq;
                levels[level + 1].next_pair_freq = prev_freq + lf;
                level += 1;
            } else {
                // If we stole from below, move down temporarily to replenish it.
                while levels[level - 1].needed > 0 {
                    level -= 1;
                }
            }
        }

        assert_eq!(
            leaf_counts[max_bits as usize][max_bits as usize], n,
            "leafCounts[maxBits][maxBits] != n"
        );

        let counts = leaf_counts[max_bits as usize];
        let mut bit_count = vec![0i32; (max_bits + 1) as usize];
        let mut bits = 1usize;
        let mut level = max_bits as usize;
        while level > 0 {
            bit_count[bits] = counts[level] - counts[level - 1];
            bits += 1;
            level -= 1;
        }
        // The caller's list must keep its original length: Go's `bitCounts`
        // writes the sentinel past `len(list)` without growing the slice.
        list.pop();
        bit_count
    }

    /// Go's `assignEncodingAndSize`.
    fn assign_encoding_and_size(&mut self, bit_count: &[i32], list: &mut Vec<LiteralNode>) {
        let mut code: u16 = 0;
        for (n, &bits) in bit_count.iter().enumerate() {
            code <<= 1;
            if n == 0 || bits == 0 {
                continue;
            }
            let take = bits as usize;
            let start = list.len() - take;
            list[start..].sort_by_key(|node| node.literal);
            let chunk: Vec<LiteralNode> = list[start..].to_vec();
            for node in chunk {
                self.codes[usize::from(node.literal)] =
                    HCode::new(reverse_bits(code, n as u8), n as u8);
                code += 1;
            }
            list.truncate(start);
        }
    }

    /// Go's `generate`.
    fn generate(&mut self, freq: &[u16], max_bits: i32) {
        let len = freq.len();
        let mut list: Vec<LiteralNode> = Vec::with_capacity(len + 1);
        for (i, &f) in freq.iter().enumerate() {
            if f != 0 {
                list.push(LiteralNode {
                    literal: i as u16,
                    freq: f,
                });
            } else {
                self.codes[i] = HCode::default();
            }
        }
        if list.len() <= 2 {
            for (i, node) in list.iter().enumerate() {
                self.codes[usize::from(node.literal)] = HCode::new(i as u16, 1);
            }
            return;
        }
        list.sort_by_key(|node| (i32::from(node.freq) << 10) + i32::from(node.literal));

        let bit_count = self.bit_counts(&mut list, max_bits);
        self.assign_encoding_and_size(&bit_count, &mut list);
    }
}

#[derive(Clone, Copy, Default)]
struct LevelInfo {
    level: i32,
    last_freq: i32,
    next_char_freq: i32,
    next_pair_freq: i32,
    needed: i32,
}

/// Go's `reverseBits`.
fn reverse_bits(x: u16, b: u8) -> u16 {
    (x << ((16u16.wrapping_sub(u16::from(b))) & 15)).reverse_bits()
}

/// Go's `fixedLiteralEncoding`.
fn fixed_literal_encoding() -> &'static HuffmanEncoder {
    use std::sync::OnceLock;
    static CELL: OnceLock<HuffmanEncoder> = OnceLock::new();
    CELL.get_or_init(|| {
        let mut h = HuffmanEncoder::new(LITERAL_COUNT);
        for ch in 0..LITERAL_COUNT as u16 {
            let (bits, size) = if ch < 144 {
                (ch + 48, 8u8)
            } else if ch < 256 {
                (ch + 400 - 144, 9)
            } else if ch < 280 {
                (ch - 256, 7)
            } else {
                (ch + 192 - 280, 8)
            };
            h.codes[usize::from(ch)] = HCode::new(reverse_bits(bits, size), size);
        }
        h
    })
}

/// Go's `fixedOffsetEncoding`.
fn fixed_offset_encoding() -> &'static HuffmanEncoder {
    use std::sync::OnceLock;
    static CELL: OnceLock<HuffmanEncoder> = OnceLock::new();
    CELL.get_or_init(|| {
        let mut h = HuffmanEncoder::new(30);
        for ch in 0..30 {
            h.codes[ch] = HCode::new(reverse_bits(ch as u16, 5), 5);
        }
        h
    })
}

// ---------------------------------------------------------------------------
// Huffman bit writer
// ---------------------------------------------------------------------------

const OFFSET_CODE_COUNT: usize = 30;
const BUFFER_FLUSH_SIZE: usize = 246;
const MAX_PREDEFINED_TOKENS: usize = 250;

/// Go's `codegenOrder`.
const CODEGEN_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// Go's `huffmanBitWriter`.
struct HuffmanBitWriter {
    out: Vec<u8>,
    /// `(start, len)` of every underlying `Write` call, in order. The PNG
    /// encoder needs these boundaries to reproduce Go's IDAT chunking.
    segments: Vec<(usize, usize)>,
    bits: u64,
    nbits: u8,
    nbytes: u8,
    wrote_huffman: bool,
    prev_header: i32,
    log_new_table_penalty: u32,
    bytes: [u8; 256 + 8],
    literal_freq: [u16; LITERAL_COUNT + 32],
    offset_freq: [u16; 32],
    codegen_freq: [u16; CODEGEN_CODE_COUNT],
    codegen: [u8; LITERAL_COUNT + OFFSET_CODE_COUNT + 1],
    literal_encoding: HuffmanEncoder,
    tmp_lit_encoding: HuffmanEncoder,
    offset_encoding: HuffmanEncoder,
    codegen_encoding: HuffmanEncoder,
}

impl HuffmanBitWriter {
    fn new(log_new_table_penalty: u32) -> Self {
        HuffmanBitWriter {
            out: Vec::new(),
            segments: Vec::new(),
            bits: 0,
            nbits: 0,
            nbytes: 0,
            wrote_huffman: false,
            prev_header: 0,
            log_new_table_penalty,
            bytes: [0; 256 + 8],
            literal_freq: [0; LITERAL_COUNT + 32],
            offset_freq: [0; 32],
            codegen_freq: [0; CODEGEN_CODE_COUNT],
            codegen: [0; LITERAL_COUNT + OFFSET_CODE_COUNT + 1],
            literal_encoding: HuffmanEncoder::new(LITERAL_COUNT),
            tmp_lit_encoding: HuffmanEncoder::new(LITERAL_COUNT),
            offset_encoding: HuffmanEncoder::new(OFFSET_CODE_COUNT),
            codegen_encoding: HuffmanEncoder::new(CODEGEN_CODE_COUNT),
        }
    }

    /// Records one underlying `Write` call (used for IDAT chunk boundaries).
    fn push(&mut self, b: &[u8]) {
        if b.is_empty() {
            return;
        }
        let start = self.out.len();
        self.out.extend_from_slice(b);
        self.segments.push((start, b.len()));
    }

    /// Go's `canReuse`.
    fn can_reuse(&self, t: &Tokens) -> bool {
        for (i, &v) in t.off_hist.iter().enumerate().take(OFFSET_CODE_COUNT) {
            if v != 0 && self.offset_encoding.codes[i].is_zero() {
                return false;
            }
        }
        for (i, &v) in t.extra_hist.iter().enumerate().take(LITERAL_COUNT - 256) {
            if v != 0 && self.literal_encoding.codes[256 + i].is_zero() {
                return false;
            }
        }
        for (i, &v) in t.lit_hist.iter().enumerate() {
            if v != 0 && self.literal_encoding.codes[i].is_zero() {
                return false;
            }
        }
        true
    }

    /// Go's `flush`.
    fn flush(&mut self) {
        if self.prev_header > 0 {
            // We owe an EOB.
            let code = self.literal_encoding.codes[256];
            self.write_code(code);
            self.prev_header = 0;
        }
        let mut n = self.nbytes as usize;
        while self.nbits != 0 {
            self.bytes[n] = self.bits as u8;
            self.bits >>= 8;
            if self.nbits > 8 {
                self.nbits -= 8;
            } else {
                self.nbits = 0;
            }
            n += 1;
        }
        self.bits = 0;
        if n > 0 {
            let chunk: Vec<u8> = self.bytes[..n].to_vec();
            self.push(&chunk);
        }
        self.nbytes = 0;
    }

    /// Go's `writeBits`.
    fn write_bits(&mut self, b: i32, nb: u8) {
        self.bits |= (b as u64) << (self.nbits & 63);
        self.nbits += nb;
        if self.nbits >= 48 {
            self.flush_bits();
        }
    }

    /// Go's `writeBytes`.
    fn write_bytes(&mut self, bytes: &[u8]) {
        if self.nbits & 7 != 0 {
            panic!("writeBytes with unfinished bits");
        }
        let mut n = self.nbytes as usize;
        while self.nbits != 0 {
            self.bytes[n] = self.bits as u8;
            self.bits >>= 8;
            self.nbits -= 8;
            n += 1;
        }
        if n != 0 {
            let chunk: Vec<u8> = self.bytes[..n].to_vec();
            self.push(&chunk);
        }
        self.nbytes = 0;
        self.push(bytes);
    }

    /// Go's `writeCode`.
    fn write_code(&mut self, c: HCode) {
        self.bits |= c.code64() << (self.nbits & 63);
        self.nbits += c.len();
        if self.nbits >= 48 {
            self.flush_bits();
        }
    }

    /// Go's `flushBits`.
    fn flush_bits(&mut self) {
        let bits = self.bits;
        self.bits >>= 48;
        self.nbits -= 48;
        let mut n = self.nbytes as usize;
        self.bytes[n..n + 8].copy_from_slice(&bits.to_le_bytes());
        n += 6;
        if n >= BUFFER_FLUSH_SIZE {
            let chunk: Vec<u8> = self.bytes[..n].to_vec();
            self.push(&chunk);
            n = 0;
        }
        self.nbytes = n as u8;
    }

    /// Go's `generateCodegen`.
    fn generate_codegen(&mut self, num_literals: usize, num_offsets: usize) {
        generate_codegen(
            &mut self.codegen,
            &mut self.codegen_freq,
            num_literals,
            num_offsets,
            &self.literal_encoding,
            &self.offset_encoding,
        );
    }

    /// Go's `codegens`.
    fn codegens(&self) -> usize {
        let mut num_codegens = CODEGEN_CODE_COUNT;
        while num_codegens > 4 && self.codegen_freq[CODEGEN_ORDER[num_codegens - 1]] == 0 {
            num_codegens -= 1;
        }
        num_codegens
    }

    /// Go's `headerSize`.
    fn header_size(&self) -> (i64, usize) {
        let num_codegens = self.codegens();
        let freq: Vec<u16> = self.codegen_freq.to_vec();
        let size = 3
            + 5
            + 5
            + 4
            + (3 * num_codegens) as i64
            + self.codegen_encoding.bit_length(&freq)
            + i64::from(self.codegen_freq[16]) * 2
            + i64::from(self.codegen_freq[17]) * 3
            + i64::from(self.codegen_freq[18]) * 7;
        (size, num_codegens)
    }

    /// Go's `dynamicReuseSize`.
    fn dynamic_reuse_size(&self, lit_enc: &HuffmanEncoder, off_enc: &HuffmanEncoder) -> i64 {
        lit_enc.bit_length(&self.literal_freq) + off_enc.bit_length(&self.offset_freq)
    }

    /// Go's `dynamicSize`.
    fn dynamic_size(
        &self,
        lit_enc: &HuffmanEncoder,
        off_enc: &HuffmanEncoder,
        extra_bits: i64,
    ) -> (i64, usize) {
        let (header, num_codegens) = self.header_size();
        let size = header
            + lit_enc.bit_length(&self.literal_freq)
            + off_enc.bit_length(&self.offset_freq)
            + extra_bits;
        (size, num_codegens)
    }

    /// Go's `extraBitSize`.
    fn extra_bit_size(&self) -> i64 {
        let mut total: i64 = 0;
        for i in 0..(LITERAL_COUNT - 257) {
            let n = self.literal_freq[257 + i];
            total += i64::from(n) * i64::from(LENGTH_EXTRA_BITS[i & 31]);
        }
        for i in 0..OFFSET_CODE_COUNT {
            let n = self.offset_freq[i];
            total += i64::from(n) * i64::from(OFFSET_EXTRA_BITS[i & 31]);
        }
        total
    }

    /// Go's `fixedSize`.
    fn fixed_size(&self, extra_bits: i64) -> i64 {
        3 + fixed_literal_encoding().bit_length(&self.literal_freq)
            + fixed_offset_encoding().bit_length(&self.offset_freq)
            + extra_bits
    }

    /// Go's `storedSize`.
    fn stored_size(&self, input: &[u8]) -> (i64, bool) {
        if input.len() <= MAX_STORE_BLOCK_SIZE {
            ((input.len() as i64 + 5) * 8, true)
        } else {
            (0, false)
        }
    }

    /// Go's `writeDynamicHeader`.
    fn write_dynamic_header(
        &mut self,
        num_literals: usize,
        num_offsets: usize,
        num_codegens: usize,
        is_eof: bool,
    ) {
        let first_bits: i32 = if is_eof { 5 } else { 4 };
        self.write_bits(first_bits, 3);
        self.write_bits(num_literals as i32 - 257, 5);
        self.write_bits(num_offsets as i32 - 1, 5);
        self.write_bits(num_codegens as i32 - 4, 4);

        for i in 0..num_codegens {
            let value = self.codegen_encoding.codes[CODEGEN_ORDER[i]].len();
            self.write_bits(i32::from(value), 3);
        }

        let mut i = 0usize;
        loop {
            let code_word = u32::from(self.codegen[i]);
            i += 1;
            if code_word == u32::from(BAD_CODE) {
                break;
            }
            let code = self.codegen_encoding.codes[code_word as usize];
            self.write_code(code);
            match code_word {
                16 => {
                    self.write_bits(i32::from(self.codegen[i]), 2);
                    i += 1;
                }
                17 => {
                    self.write_bits(i32::from(self.codegen[i]), 3);
                    i += 1;
                }
                18 => {
                    self.write_bits(i32::from(self.codegen[i]), 7);
                    i += 1;
                }
                _ => {}
            }
        }
    }

    /// Go's `writeStoredHeader`.
    fn write_stored_header(&mut self, length: usize, is_eof: bool) {
        if self.prev_header > 0 {
            let code = self.literal_encoding.codes[256];
            self.write_code(code);
            self.prev_header = 0;
        }
        if length == 0 && is_eof {
            self.write_fixed_header(is_eof);
            self.write_bits(0, 7);
            self.flush();
            return;
        }
        let flag: i32 = if is_eof { 1 } else { 0 };
        self.write_bits(flag, 3);
        self.flush();
        self.write_bits(length as i32, 16);
        self.write_bits(i32::from(!(length as u16)), 16);
    }

    /// Go's `writeFixedHeader`.
    fn write_fixed_header(&mut self, is_eof: bool) {
        if self.prev_header > 0 {
            let code = self.literal_encoding.codes[256];
            self.write_code(code);
            self.prev_header = 0;
        }
        let value: i32 = if is_eof { 3 } else { 2 };
        self.write_bits(value, 3);
    }

    /// Go's `writeBlockDynamic`.
    fn write_block_dynamic(&mut self, tokens: &mut Tokens, eof: bool, input: &[u8], sync: bool) {
        let sync = sync || eof;
        if sync {
            tokens.add_eob();
        } else {
            // Ensure we can always write EOB.
            tokens.extra_hist[0] = 1;
        }

        if (self.wrote_huffman || eof) && self.prev_header > 0 {
            let code = self.literal_encoding.codes[256];
            self.write_code(code);
            self.prev_header = 0;
            self.wrote_huffman = false;
        }

        if self.prev_header > 0 && !self.can_reuse(tokens) {
            let code = self.literal_encoding.codes[256];
            self.write_code(code);
            self.prev_header = 0;
        }

        let (num_literals, num_offsets) = self.index_tokens(tokens);
        let mut extra_bits: i64 = 0;
        let (ssize, storable) = self.stored_size(input);
        if storable || self.prev_header > 0 {
            extra_bits = self.extra_bit_size();
        }

        let mut size: i64;

        if self.prev_header > 0 {
            // Estimate the size of using a new table.
            let mut new_size = i64::from(self.prev_header) + tokens.estimated_bits();
            new_size += i64::from(self.literal_encoding.codes[256].len())
                + (new_size >> self.log_new_table_penalty);
            let reuse_size =
                self.dynamic_reuse_size(&self.literal_encoding, &self.offset_encoding) + extra_bits;
            if new_size < reuse_size {
                let code = self.literal_encoding.codes[256];
                self.write_code(code);
                size = new_size;
                self.prev_header = 0;
            } else {
                size = reuse_size;
            }

            if tokens.n < MAX_PREDEFINED_TOKENS {
                let pre_size = self.fixed_size(extra_bits) + 7;
                if pre_size < size {
                    if storable && ssize <= size {
                        self.write_stored_header(input.len(), eof);
                        self.write_bytes(input);
                        return;
                    }
                    self.write_fixed_header(eof);
                    if !sync {
                        tokens.add_eob();
                    }
                    let lit = fixed_literal_encoding();
                    let off = fixed_offset_encoding();
                    self.write_tokens(&tokens.tokens[..tokens.n], &lit.codes, &off.codes);
                    return;
                }
            }

            if storable && ssize <= size {
                self.write_stored_header(input.len(), eof);
                self.write_bytes(input);
                return;
            }
        }

        if self.prev_header == 0 {
            self.literal_freq[256] = 1;

            self.generate();
            self.generate_codegen(num_literals, num_offsets);
            let freq: Vec<u16> = self.codegen_freq.to_vec();
            self.codegen_encoding.generate(&freq, 7);

            let (dynamic_size, num_codegens) =
                self.dynamic_size(&self.literal_encoding, &self.offset_encoding, extra_bits);
            size = dynamic_size;

            if tokens.n < MAX_PREDEFINED_TOKENS {
                let pre_size = self.fixed_size(extra_bits);
                if pre_size <= size {
                    if storable && ssize <= pre_size {
                        self.write_stored_header(input.len(), eof);
                        self.write_bytes(input);
                        return;
                    }
                    self.write_fixed_header(eof);
                    if !sync {
                        tokens.add_eob();
                    }
                    let lit = fixed_literal_encoding();
                    let off = fixed_offset_encoding();
                    self.write_tokens(&tokens.tokens[..tokens.n], &lit.codes, &off.codes);
                    return;
                }
            }

            if storable && ssize <= size {
                self.write_stored_header(input.len(), eof);
                self.write_bytes(input);
                return;
            }

            self.write_dynamic_header(num_literals, num_offsets, num_codegens, eof);
            if !sync {
                self.prev_header = self.header_size().0 as i32;
            }
            self.wrote_huffman = false;
        }

        if sync {
            self.prev_header = 0;
        }
        // Write the tokens.
        let codes = std::mem::take(&mut self.literal_encoding.codes);
        let off_codes = std::mem::take(&mut self.offset_encoding.codes);
        self.write_tokens(&tokens.tokens[..tokens.n], &codes, &off_codes);
        self.literal_encoding.codes = codes;
        self.offset_encoding.codes = off_codes;
    }

    /// Go's `indexTokens`.
    fn index_tokens(&mut self, t: &Tokens) -> (usize, usize) {
        self.literal_freq[..256].copy_from_slice(&t.lit_hist);
        self.literal_freq[256..288].copy_from_slice(&t.extra_hist);
        self.offset_freq = t.off_hist;

        if t.n == 0 {
            return (0, 0);
        }
        let mut num_literals = self.literal_freq.len();
        while self.literal_freq[num_literals - 1] == 0 {
            num_literals -= 1;
        }
        let mut num_offsets = self.offset_freq.len();
        while num_offsets > 0 && self.offset_freq[num_offsets - 1] == 0 {
            num_offsets -= 1;
        }
        if num_offsets == 0 {
            self.offset_freq[0] = 1;
            num_offsets = 1;
        }
        (num_literals, num_offsets)
    }

    /// Go's `generate`.
    fn generate(&mut self) {
        let freq: Vec<u16> = self.literal_freq[..LITERAL_COUNT].to_vec();
        self.literal_encoding.generate(&freq, 15);
        let off: Vec<u16> = self.offset_freq[..OFFSET_CODE_COUNT].to_vec();
        self.offset_encoding.generate(&off, 15);
    }

    /// Go's `writeTokens`.
    fn write_tokens(&mut self, tokens: &[u32], len_codes: &[HCode], off_codes: &[HCode]) {
        if tokens.is_empty() {
            return;
        }
        let mut tokens = tokens;
        let mut defer_eob = false;
        if *tokens.last().unwrap() == 256 {
            tokens = &tokens[..tokens.len() - 1];
            defer_eob = true;
        }

        let lits = &len_codes[..256];
        let offs = &off_codes[..32];
        let lengths = &len_codes[LENGTH_CODES_START..LENGTH_CODES_START + 32];

        let (mut bits, mut nbits, mut nbytes) = (self.bits, self.nbits, self.nbytes);

        macro_rules! flush48 {
            () => {
                if nbits >= 48 {
                    self.bytes[nbytes as usize..nbytes as usize + 8]
                        .copy_from_slice(&bits.to_le_bytes());
                    bits >>= 48;
                    nbits -= 48;
                    nbytes += 6;
                    if nbytes as usize >= BUFFER_FLUSH_SIZE {
                        let chunk: Vec<u8> = self.bytes[..nbytes as usize].to_vec();
                        self.push(&chunk);
                        nbytes = 0;
                    }
                }
            };
        }

        for &t in tokens {
            if t < 256 {
                let c = lits[t as usize];
                bits |= c.code64() << (nbits & 63);
                nbits += c.len();
                flush48!();
                continue;
            }

            // Write the length.
            let length = ((t >> LENGTH_SHIFT) & 0xff) as u8;
            let len_code = usize::from(LENGTH_CODES[usize::from(length)] & 31);
            let c = lengths[len_code];
            bits |= c.code64() << (nbits & 63);
            nbits += c.len();
            flush48!();

            if len_code >= 8 {
                let extra_length_bits = LENGTH_EXTRA_BITS[len_code];
                let extra_length = i32::from(length) - i32::from(LENGTH_BASE[len_code]);
                bits |= (extra_length as u64) << (nbits & 63);
                nbits += extra_length_bits;
                flush48!();
            }

            // Write the offset.
            let offset = t & OFFSET_MASK;
            let off_code = ((offset >> 16) & 31) as usize;
            let c = offs[off_code];
            bits |= c.code64() << (nbits & 63);
            nbits += c.len();
            flush48!();

            if off_code >= 4 {
                let offset_comb = OFFSET_COMBINED[off_code];
                bits |= u64::from((offset - (offset_comb >> 8)) & MATCH_OFFSET_ONLY_MASK)
                    << (nbits & 63);
                nbits += (offset_comb & 0xff) as u8;
                flush48!();
            }
        }
        self.bits = bits;
        self.nbits = nbits;
        self.nbytes = nbytes;

        if defer_eob {
            let code = len_codes[256];
            self.write_code(code);
        }
    }

    /// Go's `writeBlockHuff`.
    fn write_block_huff(&mut self, eof: bool, input: &[u8], sync: bool) {
        self.literal_freq = [0; LITERAL_COUNT + 32];
        if !self.wrote_huffman {
            self.offset_freq = [0; 32];
        }

        let num_literals = 257;
        let num_offsets = 1;

        // Estimate size of literal encoding.
        const GUESS_HEADER_SIZE_BITS: i64 = 70 * 8;
        histogram(input, &mut self.literal_freq[..num_literals]);
        let (ssize, storable) = self.stored_size(input);
        if storable && input.len() > 1024 {
            let mut abs = 0.0f64;
            let avg = input.len() as f64 / 256.0;
            let max = input.len() as f64 * 2.0;
            for &v in self.literal_freq[..256].iter() {
                let diff = f64::from(v) - avg;
                abs += diff * diff;
                if abs >= max {
                    break;
                }
            }
            if abs < max {
                self.write_stored_header(input.len(), eof);
                self.write_bytes(input);
                return;
            }
        }
        self.literal_freq[256] = 1;
        let freq: Vec<u16> = self.literal_freq[..num_literals].to_vec();
        self.tmp_lit_encoding.generate(&freq, 15);
        let mut est_bits = self.tmp_lit_encoding.can_encode_len(&freq);
        if est_bits < i32::MAX as i64 {
            est_bits += i64::from(self.prev_header);
            if self.prev_header == 0 {
                est_bits += GUESS_HEADER_SIZE_BITS;
            }
            est_bits += est_bits >> self.log_new_table_penalty;
        }

        // Store bytes, if we don't get a reasonable improvement.
        if storable && ssize <= est_bits {
            self.write_stored_header(input.len(), eof);
            self.write_bytes(input);
            return;
        }

        if self.prev_header > 0 {
            let reuse_freq: Vec<u16> = self.literal_freq[..256].to_vec();
            let reuse_size = self.literal_encoding.can_encode_len(&reuse_freq);
            if est_bits < reuse_size {
                let code = self.literal_encoding.codes[256];
                self.write_code(code);
                self.prev_header = 0;
            }
        }

        if self.prev_header == 0 {
            std::mem::swap(&mut self.literal_encoding, &mut self.tmp_lit_encoding);
            generate_codegen(
                &mut self.codegen,
                &mut self.codegen_freq,
                num_literals,
                num_offsets,
                &self.literal_encoding,
                huff_offset_encoding(),
            );
            let freq: Vec<u16> = self.codegen_freq.to_vec();
            self.codegen_encoding.generate(&freq, 7);
            let num_codegens = self.codegens();
            self.write_dynamic_header(num_literals, num_offsets, num_codegens, eof);
            self.wrote_huffman = true;
            self.prev_header = self.header_size().0 as i32;
        }

        let encoding: Vec<HCode> = self.literal_encoding.codes[..256].to_vec();
        let (mut bits, mut nbits, mut nbytes) = (self.bits, self.nbits, self.nbytes);
        let mut input = input;

        while input.len() > 3 {
            if nbits >= 8 {
                let n = (nbits >> 3) as usize;
                self.bytes[nbytes as usize..nbytes as usize + 8]
                    .copy_from_slice(&bits.to_le_bytes());
                bits >>= ((n * 8) & 63) as u32;
                nbits -= (n * 8) as u8;
                nbytes += n as u8;
            }
            if nbytes as usize >= BUFFER_FLUSH_SIZE {
                let chunk: Vec<u8> = self.bytes[..nbytes as usize].to_vec();
                self.push(&chunk);
                nbytes = 0;
            }
            let a = encoding[usize::from(input[0])];
            let b = encoding[usize::from(input[1])];
            bits |= a.code64() << (nbits & 63);
            bits |= b.code64() << ((nbits as u32 + u32::from(a.len())) & 63);
            let c = encoding[usize::from(input[2])];
            nbits += b.len() + a.len();
            bits |= c.code64() << (nbits & 63);
            nbits += c.len();
            input = &input[3..];
        }

        for &t in input {
            if nbits >= 48 {
                self.bytes[nbytes as usize..nbytes as usize + 8]
                    .copy_from_slice(&bits.to_le_bytes());
                bits >>= 48;
                nbits -= 48;
                nbytes += 6;
                if nbytes as usize >= BUFFER_FLUSH_SIZE {
                    let chunk: Vec<u8> = self.bytes[..nbytes as usize].to_vec();
                    self.push(&chunk);
                    nbytes = 0;
                }
            }
            let c = encoding[usize::from(t)];
            bits |= c.code64() << (nbits & 63);
            nbits += c.len();
        }
        self.bits = bits;
        self.nbits = nbits;
        self.nbytes = nbytes;

        if self.nbits >= 48 {
            self.flush_bits();
        }

        if eof || sync {
            let code = self.literal_encoding.codes[256];
            self.write_code(code);
            self.prev_header = 0;
            self.wrote_huffman = false;
        }
    }
}

/// Go's `huffmanBitWriter.generateCodegen` as a free function so callers can
/// pass the `huffOffset` encoder (used by the Huffman-only block writer).
fn generate_codegen(
    codegen_buf: &mut [u8],
    codegen_freq: &mut [u16; CODEGEN_CODE_COUNT],
    num_literals: usize,
    num_offsets: usize,
    lit_enc: &HuffmanEncoder,
    off_enc: &HuffmanEncoder,
) {
    *codegen_freq = [0; CODEGEN_CODE_COUNT];
    // `codegen` doubles as a scratch copy of the code sizes and as the result.
    let mut codegen: Vec<u8> = codegen_buf.to_vec();
    for i in 0..num_literals {
        codegen[i] = lit_enc.codes[i].len();
    }
    for i in 0..num_offsets {
        codegen[num_literals + i] = off_enc.codes[i].len();
    }
    codegen[num_literals + num_offsets] = BAD_CODE;

    let mut size = codegen[0];
    let mut count: i64 = 1;
    let mut out_index = 0usize;
    let mut in_index = 1usize;
    while size != BAD_CODE {
        let next_size = codegen[in_index];
        in_index += 1;
        if next_size == size {
            count += 1;
            continue;
        }
        // We need to generate codegen indicating "count" of size.
        if size != 0 {
            codegen[out_index] = size;
            out_index += 1;
            codegen_freq[usize::from(size)] += 1;
            count -= 1;
            while count >= 3 {
                let n = std::cmp::min(6, count);
                codegen[out_index] = 16;
                out_index += 1;
                codegen[out_index] = (n - 3) as u8;
                out_index += 1;
                codegen_freq[16] += 1;
                count -= n;
            }
        } else {
            while count >= 11 {
                let n = std::cmp::min(138, count);
                codegen[out_index] = 18;
                out_index += 1;
                codegen[out_index] = (n - 11) as u8;
                out_index += 1;
                codegen_freq[18] += 1;
                count -= n;
            }
            if count >= 3 {
                codegen[out_index] = 17;
                out_index += 1;
                codegen[out_index] = (count - 3) as u8;
                out_index += 1;
                codegen_freq[17] += 1;
                count = 0;
            }
        }
        count -= 1;
        while count >= 0 {
            codegen[out_index] = size;
            out_index += 1;
            codegen_freq[usize::from(size)] += 1;
            count -= 1;
        }
        // Set up invariant for next time through the loop.
        size = next_size;
        count = 1;
    }
    // Marker indicating the end of the codegen.
    codegen[out_index] = BAD_CODE;
    codegen_buf[..codegen.len()].copy_from_slice(&codegen);
}

/// Go's `huffOffset`: a static offset encoder used for Huffman-only encoding.
fn huff_offset_encoding() -> &'static HuffmanEncoder {
    use std::sync::OnceLock;
    static CELL: OnceLock<HuffmanEncoder> = OnceLock::new();
    CELL.get_or_init(|| {
        let mut freq = [0u16; OFFSET_CODE_COUNT];
        freq[0] = 1;
        let mut h = HuffmanEncoder::new(OFFSET_CODE_COUNT);
        h.generate(&freq, 15);
        h
    })
}

/// Go's `histogram` (the split variant only affects speed, not counts).
fn histogram(b: &[u8], h: &mut [u16]) {
    let h = &mut h[..256];
    for &t in b {
        h[usize::from(t)] += 1;
    }
}

// ---------------------------------------------------------------------------
// Compressor (levels 1-6)
// ---------------------------------------------------------------------------

/// The Go `compress/flate` levels this module reproduces byte for byte.
///
/// Go's levels 1-6 share the `huffmanBitWriter` and the block-selection
/// heuristics; they differ only in the match finder (`fastEncL1` versus
/// `fastEncL6`), so only the two levels exercised by the Go oracle are ported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    /// Go's `flate.BestSpeed` (level 1), used by PocketBase backups.
    BestSpeed,
    /// Go's `flate.DefaultCompression` (level 6), used by `image/png`.
    Default,
}

/// Go's `newFastEnc`: dispatches to the encoder for the requested level.
enum FastEncoder {
    L1(FastEncL1),
    L6(FastEncL6),
}

impl FastEncoder {
    fn new(level: Level) -> Self {
        match level {
            Level::BestSpeed => FastEncoder::L1(FastEncL1::new()),
            Level::Default => FastEncoder::L6(FastEncL6::new()),
        }
    }

    fn encode(&mut self, dst: &mut Tokens, block: &[u8]) {
        match self {
            FastEncoder::L1(encoder) => encoder.encode(dst, block),
            FastEncoder::L6(encoder) => encoder.encode(dst, block),
        }
    }

    fn reset(&mut self) {
        match self {
            FastEncoder::L1(encoder) => encoder.reset(),
            FastEncoder::L6(encoder) => encoder.reset(),
        }
    }
}

/// Port of Go's `compressor` for levels 1-6.
pub struct Deflater {
    w: HuffmanBitWriter,
    fast: FastEncoder,
    tokens: Tokens,
    window: Vec<u8>,
    window_end: usize,
    #[allow(dead_code)]
    block_start: i32,
    sync: bool,
}

impl Deflater {
    fn new(level: Level) -> Self {
        Deflater {
            // Go sets `logNewTablePenalty = 7` for levels 1-6.
            w: HuffmanBitWriter::new(7),
            fast: FastEncoder::new(level),
            tokens: Tokens::new(),
            window: vec![0; MAX_STORE_BLOCK_SIZE],
            window_end: 0,
            block_start: 0,
            sync: false,
        }
    }

    fn fill_block(&mut self, b: &[u8]) -> usize {
        let n = std::cmp::min(self.window.len() - self.window_end, b.len());
        self.window[self.window_end..self.window_end + n].copy_from_slice(&b[..n]);
        self.window_end += n;
        n
    }

    fn write_stored_block(&mut self, buf: &[u8]) {
        self.w.write_stored_header(buf.len(), false);
        self.w.write_bytes(buf);
    }

    /// Go's `deflateFast`.
    fn deflate_fast(&mut self) {
        if self.window_end < self.window.len() {
            if !self.sync {
                return;
            }
            // Handle extremely small sizes.
            if self.window_end < 128 {
                if self.window_end == 0 {
                    return;
                }
                if self.window_end <= 32 {
                    let input = self.window[..self.window_end].to_vec();
                    self.write_stored_block(&input);
                } else {
                    let input = self.window[..self.window_end].to_vec();
                    self.w.write_block_huff(false, &input, true);
                }
                self.tokens.reset();
                self.window_end = 0;
                self.fast.reset();
                return;
            }
        }

        let block = self.window[..self.window_end].to_vec();
        self.fast.encode(&mut self.tokens, &block);

        if self.tokens.n == 0 {
            let input = block.clone();
            self.write_stored_block(&input);
        } else if self.tokens.n > self.window_end - (self.window_end >> 4) {
            // Removed less than 1/16th of the tokens: Huffman-compress the block.
            self.w.write_block_huff(false, &block, self.sync);
        } else {
            let mut tokens = std::mem::replace(&mut self.tokens, Tokens::new());
            self.w
                .write_block_dynamic(&mut tokens, false, &block, self.sync);
            std::mem::swap(&mut self.tokens, &mut tokens);
        }
        self.tokens.reset();
        self.window_end = 0;
    }

    /// Go's `(*compressor).write`.
    fn write(&mut self, mut b: &[u8]) {
        while !b.is_empty() {
            if self.window_end == self.window.len() || self.sync {
                self.deflate_fast();
            }
            let n = self.fill_block(b);
            b = &b[n..];
        }
    }

    /// Go's `(*compressor).close`.
    fn close(&mut self) {
        self.sync = true;
        self.deflate_fast();
        self.w.write_stored_header(0, true);
        self.w.flush();
    }

    fn into_output(mut self) -> (Vec<u8>, Vec<(usize, usize)>) {
        // Flush any tail bits still buffered in the byte queue.
        (
            std::mem::take(&mut self.w.out),
            std::mem::take(&mut self.w.segments),
        )
    }

    /// Appends the bytes produced since the last drain to `out`.
    ///
    /// The raw-deflate (`RawDeflateWriter`) path does not need the PNG segment
    /// boundaries, so they are dropped as well; that keeps streaming memory
    /// bounded to one block's worth of output.
    fn drain_output(&mut self, out: &mut Vec<u8>) {
        out.append(&mut self.w.out);
        self.w.segments.clear();
    }

    /// Compresses `data` into a zlib stream and reports the byte ranges of each
    /// underlying `Write` call so a caller can reproduce Go's buffering.
    pub fn compress_zlib_segments(data: &[u8]) -> ZlibStream {
        Self::compress_zlib_segments_at(Level::Default, data)
    }

    /// Like [`Deflater::compress_zlib_segments`] but for an explicit level.
    ///
    /// The zlib wrapper is the same for every level (`compress/zlib` always
    /// writes the FLEVEL for default compression), only the deflate payload
    /// depends on the level.
    pub fn compress_zlib_segments_at(level: Level, data: &[u8]) -> ZlibStream {
        let mut data_out = Vec::with_capacity(data.len() / 2 + 32);
        let mut segments = Vec::new();
        // zlib header: CMF 0x78 (deflate, 32K window), FLG 0x9c (FLEVEL=2,
        // default compression, FCHECK making the pair a multiple of 31).
        segments.push((0, 2));
        data_out.extend_from_slice(&[0x78, 0x9c]);

        let mut d = Deflater::new(level);
        d.write(data);
        d.close();
        let (flate, flate_segments) = d.into_output();
        let base = data_out.len();
        data_out.extend_from_slice(&flate);
        for (start, len) in flate_segments {
            segments.push((base + start, len));
        }

        let adler_start = data_out.len();
        data_out.extend_from_slice(&adler32(data).to_be_bytes());
        segments.push((adler_start, 4));

        ZlibStream {
            data: data_out,
            segments,
        }
    }
}

/// A zlib stream plus the write boundaries Go's `compress/zlib` produced.
pub struct ZlibStream {
    /// The complete zlib stream (header, deflate data, Adler-32).
    pub data: Vec<u8>,
    /// `(start, len)` of every underlying write, in order.
    pub segments: Vec<(usize, usize)>,
}

// ---------------------------------------------------------------------------
// zlib container
// ---------------------------------------------------------------------------

/// Adler-32 checksum (RFC 1950).
fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65521;
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for chunk in data.chunks(5552) {
        for &byte in chunk {
            a += u32::from(byte);
            b += a;
        }
        a %= MOD;
        b %= MOD;
    }
    (b << 16) | a
}

/// Compresses `data` into a zlib stream identical to Go's
/// `compress/zlib.NewWriter` (default compression) output.
pub fn zlib_compress(data: &[u8]) -> Vec<u8> {
    Deflater::compress_zlib_segments(data).data
}

// ---------------------------------------------------------------------------
// Raw DEFLATE container (RFC 1951)
// ---------------------------------------------------------------------------

/// Streaming raw DEFLATE compressor (no zlib wrapper), mirroring Go's
/// `compress/flate.Writer` at the requested level.
///
/// Bytes are appended to a caller-provided sink on every call so a writer of a
/// multi-gigabyte entry never has to keep the whole compressed stream (or the
/// whole input) in memory:
///
/// ```
/// use ferrobase_files::deflate::{Level, RawDeflateWriter};
///
/// let mut out = Vec::new();
/// let mut writer = RawDeflateWriter::new(Level::BestSpeed);
/// writer.write(b"hello hello hello", &mut out);
/// writer.finish(&mut out);
/// assert!(!out.is_empty());
/// ```
pub struct RawDeflateWriter {
    deflater: Deflater,
}

impl RawDeflateWriter {
    /// Creates a compressor for `level`.
    pub fn new(level: Level) -> Self {
        RawDeflateWriter {
            deflater: Deflater::new(level),
        }
    }

    /// Compresses `data`, appending the produced bytes to `out`.
    ///
    /// Any return value of the underlying writes is ignored: the caller's sink
    /// is a `Vec<u8>`, which always accepts the whole slice.
    pub fn write(&mut self, data: &[u8], out: &mut Vec<u8>) {
        self.deflater.write(data);
        self.deflater.drain_output(out);
    }

    /// Finishes the deflate stream, appending the trailing block and bytes.
    pub fn finish(mut self, out: &mut Vec<u8>) {
        self.deflater.close();
        self.deflater.drain_output(out);
    }
}

/// Compresses `data` into a raw DEFLATE stream identical to Go's
/// `compress/flate.NewWriter(w, level)` output.
pub fn deflate_compress(level: Level, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() / 2 + 32);
    let mut writer = RawDeflateWriter::new(level);
    writer.write(data, &mut out);
    writer.finish(&mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adler32_matches_reference() {
        assert_eq!(adler32(b""), 1);
        assert_eq!(adler32(b"abc"), 0x024d0127);
        assert_eq!(adler32(b"Wikipedia"), 0x11E60398);
    }

    #[test]
    fn compresses_and_decompresses() {
        let data: Vec<u8> = (0..5000u32).map(|i| (i * 7 % 251) as u8).collect();
        let compressed = zlib_compress(&data);
        assert_eq!(compressed[..2], [0x78, 0x9c]);
        let mut decoder = flate2::read::ZlibDecoder::new(std::io::Cursor::new(compressed));
        let mut out = Vec::new();
        std::io::Read::read_to_end(&mut decoder, &mut out).unwrap();
        assert_eq!(out, data);
    }
}
