//! Go-compatible GIF encoding for thumbnails.
//!
//! PocketBase encodes GIF thumbnails through `imaging.Encode`, which delegates
//! to Go's `image/gif.Encode` with the defaults: the fixed `palette.Plan9`
//! color table and Floyd-Steinberg error diffusion (`draw.FloydSteinberg`) in
//! 16-bit premultiplied RGBA space. The `image` crate instead quantizes with
//! its own algorithm, so this module reproduces Go's palette and dithering and
//! writes the indexed frame with the `gif` crate.

use std::borrow::Cow;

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

/// Encodes an NRGBA image as a single-frame GIF using Go's Plan9 palette and
/// Floyd-Steinberg dithering.
pub fn encode(image: &Nrgba) -> Vec<u8> {
    let width = image.width() as u16;
    let height = image.height() as u16;
    let indices = quantize(image);
    let mut palette = Vec::with_capacity(256 * 3);
    for color in PLAN9_RGBA.iter() {
        palette.extend_from_slice(&color[..3]);
    }

    let mut output = Vec::new();
    {
        let mut encoder = gif::Encoder::new(&mut output, width, height, &palette)
            .expect("gif header encoding cannot fail");
        let frame = gif::Frame {
            width,
            height,
            buffer: Cow::Owned(indices),
            ..Default::default()
        };
        encoder
            .write_frame(&frame)
            .expect("gif frame encoding cannot fail");
    }
    output
}
