//! Port of the `github.com/disintegration/imaging` resampling pipeline used by
//! PocketBase's thumbnail generator.
//!
//! PocketBase calls `imaging.Resize`/`imaging.Fit`/`imaging.Fill` with
//! `imaging.Linear` (a bilinear kernel, not Lanczos) and encodes the resulting
//! `*image.NRGBA`. Matching its output needs the exact kernel, the exact
//! crop/resize order (`imaging.Fill` crops first for sources >= 100x100 and
//! resizes first for smaller sources), the two-pass horizontal-then-vertical
//! resampling order and the alpha-aware rounding of Go's `clamp`.
//!
//! This module is a line-by-line port of `resize.go`, `tools.go` and
//! `scanner.go` (v1.6.2) operating on straight-alpha RGBA8 buffers.
//!
//! Go allows the compiler to contract `x*y + z` into a single fused
//! multiply-add. On the arm64 Go builds used by the PocketBase oracle the
//! contraction is observable at byte level, and it is *not* uniform:
//!
//! * `fu = (v+0.5)*du - 0.5` becomes `FMSUB`, so the product is not rounded
//!   before the subtraction ([`precompute_weights`]).
//! * `r/g/b += channel*aw` becomes `FMADD` against the already-rounded
//!   `aw = alpha*weight`.
//! * `a += aw` is re-materialised as `FMADD(alpha, weight, a)`, i.e. the fused
//!   product of the *unrounded* `alpha*weight` is added to `a`.
//!
//! The last point makes the accumulated alpha differ by one ulp from a naive
//! `a += alpha*weight`, which is enough to flip `clamp` on exact `.5` ties and
//! produce +/-1 pixel differences. Reproducing the three contractions exactly
//! is what makes the output pixel-identical; do not "simplify" them.
//!
//! amd64 builds of Go do *not* contract, and the resulting pixels genuinely
//! differ from arm64 for some thumbnails, so the contraction is applied only on
//! `aarch64` (see [`fma`]) and the golden fixtures are kept per architecture.

/// A straight-alpha RGBA8 image, the equivalent of Go's `image.NRGBA`.
#[derive(Clone, Debug)]
pub struct Nrgba {
    width: usize,
    height: usize,
    pixels: Vec<u8>,
}

impl Nrgba {
    /// Wraps an RGBA8 buffer. `pixels.len()` must be `width * height * 4`.
    pub fn from_rgba8(width: u32, height: u32, pixels: Vec<u8>) -> Self {
        let width = width as usize;
        let height = height as usize;
        debug_assert_eq!(pixels.len(), width * height * 4);
        Nrgba {
            width,
            height,
            pixels,
        }
    }

    /// Creates a transparent image of the given size (Go's `image.NewNRGBA`).
    fn new(width: usize, height: usize) -> Self {
        Nrgba {
            width,
            height,
            pixels: vec![0; width * height * 4],
        }
    }

    /// Image width in pixels.
    pub fn width(&self) -> u32 {
        self.width as u32
    }

    /// Image height in pixels.
    pub fn height(&self) -> u32 {
        self.height as u32
    }

    /// Raw RGBA8 pixels.
    pub fn as_raw(&self) -> &[u8] {
        &self.pixels
    }

    /// Returns `true` when every pixel is fully opaque (Go's
    /// `(*image.NRGBA).Opaque`).
    pub fn is_opaque(&self) -> bool {
        self.pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| pixel[3] == 0xff)
    }

    fn pixel(&self, x: usize, y: usize) -> &[u8] {
        let offset = (y * self.width + x) * 4;
        &self.pixels[offset..offset + 4]
    }
}

/// Where a cropped region is anchored, mirroring `imaging.Anchor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Anchor {
    /// Center of the source (`imaging.Center`).
    Center,
    /// Top center (`imaging.Top`).
    Top,
    /// Bottom center (`imaging.Bottom`).
    Bottom,
}

/// Go's `imaging.Linear` resampling filter.
const LINEAR_SUPPORT: f64 = 1.0;

fn linear_kernel(x: f64) -> f64 {
    let x = x.abs();
    if x < 1.0 { 1.0 - x } else { 0.0 }
}

/// Go's `imaging.clamp`: rounds and clamps a float to a byte.
fn clamp_byte(x: f64) -> u8 {
    let v = (x + 0.5) as i64;
    if v > 255 {
        255
    } else if v > 0 {
        v as u8
    } else {
        0
    }
}

/// Fused multiply-add helper that reproduces Go's contraction choice.
///
/// The Go spec allows an implementation to fuse `a*b + c` into a single
/// rounding step, and the gc compiler's backends disagree: arm64 contracts to
/// `FMADD`/`FMSUB`, while amd64 emits separate `MULSD`/`ADDSD` instructions.
/// Rust never contracts implicitly (no fast-math), so `a * b + c` already
/// matches the amd64 backend exactly; on aarch64 the fusion has to be spelled
/// out with [`f64::mul_add`].
///
/// Getting this wrong shifts a handful of samples by one ulp at 8-bit
/// precision, which flips `clamp` on `.5` ties and changes individual output
/// pixels (and therefore the encoded bytes). The oracle matrices for the two
/// architectures genuinely differ, so the golden files are kept per-arch.
#[inline(always)]
fn fma(a: f64, b: f64, c: f64) -> f64 {
    #[cfg(target_arch = "aarch64")]
    {
        a.mul_add(b, c)
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        a * b + c
    }
}

#[derive(Clone, Copy)]
struct IndexWeight {
    index: usize,
    weight: f64,
}

/// Port of `imaging.precomputeWeights`.
fn precompute_weights(dst_size: usize, src_size: usize) -> Vec<Vec<IndexWeight>> {
    let du = src_size as f64 / dst_size as f64;
    let scale = if du < 1.0 { 1.0 } else { du };
    let ru = (scale * LINEAR_SUPPORT).ceil();

    let mut out = Vec::with_capacity(dst_size);
    for v in 0..dst_size {
        // Go fuses `(v+0.5)*du - 0.5` into a single FMA on arm64 only; the
        // amd64 backend rounds the product first. See [`fma`].
        let fu = fma(v as f64 + 0.5, du, -0.5);

        let mut begin = (fu - ru).ceil() as i64;
        if begin < 0 {
            begin = 0;
        }
        let mut end = (fu + ru).floor() as i64;
        if end > src_size as i64 - 1 {
            end = src_size as i64 - 1;
        }

        let mut row = Vec::new();
        let mut sum = 0.0;
        for u in begin..=end {
            let weight = linear_kernel((u as f64 - fu) / scale);
            if weight != 0.0 {
                sum += weight;
                row.push(IndexWeight {
                    index: u as usize,
                    weight,
                });
            }
        }
        if sum != 0.0 {
            for entry in &mut row {
                entry.weight /= sum;
            }
        }
        out.push(row);
    }
    out
}

/// Port of `imaging.resizeHorizontal`.
fn resize_horizontal(src: &Nrgba, width: usize) -> Nrgba {
    let mut dst = Nrgba::new(width, src.height);
    let weights = precompute_weights(width, src.width);
    for y in 0..src.height {
        for (x, row) in weights.iter().enumerate() {
            let mut r = 0.0;
            let mut g = 0.0;
            let mut b = 0.0;
            let mut a = 0.0;
            for w in row {
                let s = src.pixel(w.index, y);
                let aw = f64::from(s[3]) * w.weight;
                // Go: `r += channel*aw`, contracted to FMADD against the
                // rounded `aw` on arm64.
                r = fma(f64::from(s[0]), aw, r);
                g = fma(f64::from(s[1]), aw, g);
                b = fma(f64::from(s[2]), aw, b);
                // Go: `a += aw`, re-materialised as a fused
                // `a + alpha*weight` (the product is *not* rounded first).
                a = fma(f64::from(s[3]), w.weight, a);
            }
            if a != 0.0 {
                let a_inv = 1.0 / a;
                let offset = (y * width + x) * 4;
                dst.pixels[offset] = clamp_byte(r * a_inv);
                dst.pixels[offset + 1] = clamp_byte(g * a_inv);
                dst.pixels[offset + 2] = clamp_byte(b * a_inv);
                dst.pixels[offset + 3] = clamp_byte(a);
            }
        }
    }
    dst
}

/// Port of `imaging.resizeVertical`.
fn resize_vertical(src: &Nrgba, height: usize) -> Nrgba {
    let mut dst = Nrgba::new(src.width, height);
    let weights = precompute_weights(height, src.height);
    for x in 0..src.width {
        for (y, column) in weights.iter().enumerate() {
            let mut r = 0.0;
            let mut g = 0.0;
            let mut b = 0.0;
            let mut a = 0.0;
            for w in column {
                let s = src.pixel(x, w.index);
                let aw = f64::from(s[3]) * w.weight;
                // Same contractions as `resize_horizontal` (see above).
                r = fma(f64::from(s[0]), aw, r);
                g = fma(f64::from(s[1]), aw, g);
                b = fma(f64::from(s[2]), aw, b);
                a = fma(f64::from(s[3]), w.weight, a);
            }
            if a != 0.0 {
                let a_inv = 1.0 / a;
                let offset = (y * src.width + x) * 4;
                dst.pixels[offset] = clamp_byte(r * a_inv);
                dst.pixels[offset + 1] = clamp_byte(g * a_inv);
                dst.pixels[offset + 2] = clamp_byte(b * a_inv);
                dst.pixels[offset + 3] = clamp_byte(a);
            }
        }
    }
    dst
}

/// Port of `imaging.Resize`. `0` for one of the dimensions preserves the
/// aspect ratio, exactly like Go.
pub fn resize(src: &Nrgba, mut width: usize, mut height: usize) -> Nrgba {
    if src.width == 0 || src.height == 0 {
        return Nrgba::new(0, 0);
    }
    if width == 0 && height == 0 {
        return Nrgba::new(0, 0);
    }
    if width == 0 {
        // Go: int(math.Max(1.0, math.Floor(tmpW+0.5)))
        let scaled = height as f64 * src.width as f64 / src.height as f64;
        width = ((scaled + 0.5).floor().max(1.0)) as usize;
    }
    if height == 0 {
        let scaled = width as f64 * src.height as f64 / src.width as f64;
        height = ((scaled + 0.5).floor().max(1.0)) as usize;
    }

    if src.width != width && src.height != height {
        resize_vertical(&resize_horizontal(src, width), height)
    } else if src.width != width {
        resize_horizontal(src, width)
    } else if src.height != height {
        resize_vertical(src, height)
    } else {
        src.clone()
    }
}

/// Port of `imaging.Crop`. The rectangle is clamped to the source bounds.
pub fn crop(src: &Nrgba, min_x: i64, min_y: i64, width: i64, height: i64) -> Nrgba {
    // image.Rect(...).Intersect(srcBounds).Sub(srcBounds.Min)
    let min_x = min_x.max(0);
    let min_y = min_y.max(0);
    let max_x = (min_x + width).min(src.width as i64);
    let max_y = (min_y + height).min(src.height as i64);
    if max_x <= min_x || max_y <= min_y {
        return Nrgba::new(0, 0);
    }
    let (crop_w, crop_h) = ((max_x - min_x) as usize, (max_y - min_y) as usize);
    let mut dst = Nrgba::new(crop_w, crop_h);
    for y in 0..crop_h {
        let src_offset = ((min_y as usize + y) * src.width + min_x as usize) * 4;
        let dst_offset = y * crop_w * 4;
        dst.pixels[dst_offset..dst_offset + crop_w * 4]
            .copy_from_slice(&src.pixels[src_offset..src_offset + crop_w * 4]);
    }
    dst
}

/// Port of `imaging.anchorPt` for the anchors PocketBase uses.
fn anchor_point(
    src_width: i64,
    src_height: i64,
    width: i64,
    height: i64,
    anchor: Anchor,
) -> (i64, i64) {
    let x = (src_width - width) / 2;
    let y = match anchor {
        Anchor::Top => 0,
        Anchor::Bottom => src_height - height,
        Anchor::Center => (src_height - height) / 2,
    };
    (x, y)
}

/// Port of `imaging.CropAnchor`.
pub fn crop_anchor(src: &Nrgba, width: i64, height: i64, anchor: Anchor) -> Nrgba {
    let (x, y) = anchor_point(src.width as i64, src.height as i64, width, height, anchor);
    crop(src, x, y, width, height)
}

/// Port of `imaging.Fit`.
pub fn fit(src: &Nrgba, max_width: usize, max_height: usize) -> Nrgba {
    if max_width == 0 || max_height == 0 || src.width == 0 || src.height == 0 {
        return Nrgba::new(0, 0);
    }
    if src.width <= max_width && src.height <= max_height {
        return src.clone();
    }
    let src_ratio = src.width as f64 / src.height as f64;
    let max_ratio = max_width as f64 / max_height as f64;
    let (new_width, new_height) = if src_ratio > max_ratio {
        let width = max_width;
        (width, (width as f64 / src_ratio) as usize)
    } else {
        let height = max_height;
        ((height as f64 * src_ratio) as usize, height)
    };
    resize(src, new_width, new_height)
}

/// Port of `imaging.cropAndResize`.
fn crop_and_resize(src: &Nrgba, width: usize, height: usize, anchor: Anchor) -> Nrgba {
    let src_ratio = src.width as f64 / src.height as f64;
    let dst_ratio = width as f64 / height as f64;
    let tmp = if src_ratio < dst_ratio {
        let crop_height = src.width as f64 * height as f64 / width as f64;
        let crop_height = ((crop_height.max(1.0)) + 0.5) as i64;
        crop_anchor(src, src.width as i64, crop_height, anchor)
    } else {
        let crop_width = src.height as f64 * width as f64 / height as f64;
        let crop_width = ((crop_width.max(1.0)) + 0.5) as i64;
        crop_anchor(src, crop_width, src.height as i64, anchor)
    };
    resize(&tmp, width, height)
}

/// Port of `imaging.resizeAndCrop`.
fn resize_and_crop(src: &Nrgba, width: usize, height: usize, anchor: Anchor) -> Nrgba {
    let src_ratio = src.width as f64 / src.height as f64;
    let dst_ratio = width as f64 / height as f64;
    let tmp = if src_ratio < dst_ratio {
        resize(src, width, 0)
    } else {
        resize(src, 0, height)
    };
    crop_anchor(&tmp, width as i64, height as i64, anchor)
}

/// Port of `imaging.Fill`.
///
/// Note PocketBase (via imaging) crops first for sources of at least 100x100
/// pixels and resizes first for smaller sources; the two paths are not
/// pixel-equivalent.
pub fn fill(src: &Nrgba, width: usize, height: usize, anchor: Anchor) -> Nrgba {
    if width == 0 || height == 0 || src.width == 0 || src.height == 0 {
        return Nrgba::new(0, 0);
    }
    if src.width == width && src.height == height {
        return src.clone();
    }
    if src.width >= 100 && src.height >= 100 {
        crop_and_resize(src, width, height, anchor)
    } else {
        resize_and_crop(src, width, height, anchor)
    }
}

/// Applies one of the eight EXIF orientation transforms, mirroring Go's
/// `imaging.fixOrientation` (used by `imaging.Decode` with
/// `imaging.AutoOrientation(true)`).
///
/// The orientation values are the EXIF/TIFF `Orientation` tag values:
///
/// | Value | Operation | Source index of destination `(x, y)` |
/// | --- | --- | --- |
/// | 2 | mirror horizontally | `(w-1-x, y)` |
/// | 3 | rotate 180° | `(w-1-x, h-1-y)` |
/// | 4 | mirror vertically | `(x, h-1-y)` |
/// | 5 | transpose (mirror on the main diagonal) | `(y, x)` |
/// | 6 | rotate 90° clockwise | `(y, h-1-x)` |
/// | 7 | transverse (mirror on the anti-diagonal) | `(w-1-y, h-1-x)` |
/// | 8 | rotate 90° counter-clockwise | `(w-1-y, x)` |
///
/// Values 1, 0 and anything else leave the image unchanged. Because the
/// transforms are pure permutations of straight-alpha pixels they introduce no
/// rounding; Go's scanner copies `*image.NRGBA` bytes verbatim.
pub fn fix_orientation(src: &Nrgba, orientation: u8) -> Nrgba {
    let (w, h) = (src.width, src.height);
    if w == 0 || h == 0 {
        return src.clone();
    }
    match orientation {
        2 => map_pixels(src, w, h, |x, y| (w - 1 - x, y)),
        3 => map_pixels(src, w, h, |x, y| (w - 1 - x, h - 1 - y)),
        4 => map_pixels(src, w, h, |x, y| (x, h - 1 - y)),
        5 => map_pixels(src, h, w, |x, y| (y, x)),
        6 => map_pixels(src, h, w, |x, y| (y, h - 1 - x)),
        7 => map_pixels(src, h, w, |x, y| (w - 1 - y, h - 1 - x)),
        8 => map_pixels(src, h, w, |x, y| (w - 1 - y, x)),
        _ => src.clone(),
    }
}

/// Builds a `width`x`height` image by pulling every destination pixel from
/// `source_index`.
fn map_pixels(
    src: &Nrgba,
    width: usize,
    height: usize,
    source_index: impl Fn(usize, usize) -> (usize, usize),
) -> Nrgba {
    let mut dst = Nrgba::new(width, height);
    for y in 0..height {
        for x in 0..width {
            let (src_x, src_y) = source_index(x, y);
            let offset = (y * width + x) * 4;
            dst.pixels[offset..offset + 4].copy_from_slice(src.pixel(src_x, src_y));
        }
    }
    dst
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(width: u32, height: u32, color: [u8; 4]) -> Nrgba {
        let mut pixels = Vec::with_capacity(width as usize * height as usize * 4);
        for _ in 0..width * height {
            pixels.extend_from_slice(&color);
        }
        Nrgba::from_rgba8(width, height, pixels)
    }

    /// The Go arm64 compiler fuses `(v+0.5)*du - 0.5`; the fused round-off is
    /// what the kernel weights (and therefore every pixel) depend on.
    #[test]
    fn weights_use_go_fused_interpolation_coordinates() {
        let weights = precompute_weights(63, 50);
        let row = &weights[10];
        assert_eq!(row.len(), 2);
        assert_eq!(row[0].index, 7);
        // Which value is correct follows the same architecture split as [`fma`]:
        // the oracle matrices are kept per arch, so the expected weights are too.
        // The other branch's numbers are pinned as a `ne`, so a build that
        // silently starts fusing (or stops) cannot pass by accident.
        #[cfg(target_arch = "aarch64")]
        {
            assert_eq!(row[0].weight, 0.16666666666666696);
            assert_eq!(row[1].weight, 0.8333333333333330);
            assert_ne!(row[0].weight, 0.16666666666666785);
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            assert_eq!(row[0].weight, 0.16666666666666785);
            assert_eq!(row[1].weight, 0.8333333333333321);
            assert_ne!(row[0].weight, 0.16666666666666696);
        }
    }

    #[test]
    fn clones_identical_sizes() {
        let src = image(10, 10, [1, 2, 3, 4]);
        let out = resize(&src, 10, 10);
        assert_eq!(out.as_raw(), src.as_raw());
    }

    #[test]
    fn preserves_aspect_ratio_with_go_rounding() {
        let src = image(300, 200, [0, 0, 0, 255]);
        assert_eq!(resize(&src, 0, 100).width(), 150);
        assert_eq!(resize(&src, 500, 0).height(), 333);
    }

    #[test]
    fn crop_clamps_to_bounds() {
        let src = image(10, 10, [0, 0, 0, 255]);
        let out = crop(&src, 8, 8, 10, 10);
        assert_eq!((out.width(), out.height()), (2, 2));
        let out = crop(&src, 20, 20, 10, 10);
        assert_eq!((out.width(), out.height()), (0, 0));
    }

    #[test]
    fn fit_never_upscales() {
        let src = image(40, 20, [0, 0, 0, 255]);
        let out = fit(&src, 100, 100);
        assert_eq!((out.width(), out.height()), (40, 20));
        let out = fit(&src, 20, 20);
        assert_eq!((out.width(), out.height()), (20, 10));
    }

    #[test]
    fn fill_matches_expected_geometry_for_both_paths() {
        let large = image(300, 200, [0, 0, 0, 255]);
        let out = fill(&large, 100, 100, Anchor::Top);
        assert_eq!((out.width(), out.height()), (100, 100));

        let small = image(50, 40, [0, 0, 0, 255]);
        let out = fill(&small, 100, 100, Anchor::Center);
        assert_eq!((out.width(), out.height()), (100, 100));
    }

    /// Pixels are labelled with their source coordinates: R = x, G = y.
    fn coordinate_image() -> Nrgba {
        let mut pixels = Vec::new();
        for y in 0..2u8 {
            for x in 0..3u8 {
                pixels.extend_from_slice(&[x, y, 0, 255]);
            }
        }
        Nrgba::from_rgba8(3, 2, pixels)
    }

    fn source_of(pixel: &[u8]) -> (u8, u8) {
        (pixel[0], pixel[1])
    }

    fn check(orientation: u8, expected: &[&[(u8, u8)]]) {
        let src = coordinate_image();
        let out = fix_orientation(&src, orientation);
        let width = out.width() as usize;
        for (y, row) in expected.iter().enumerate() {
            for (x, expected_source) in row.iter().enumerate() {
                let offset = (y * width + x) * 4;
                assert_eq!(
                    source_of(&out.as_raw()[offset..offset + 4]),
                    *expected_source,
                    "orientation {orientation} destination ({x}, {y})"
                );
            }
        }
    }

    #[test]
    fn orientation_one_and_unknown_values_are_identity() {
        let src = coordinate_image();
        for orientation in [0, 1, 9, 255] {
            let out = fix_orientation(&src, orientation);
            assert_eq!(out.as_raw(), src.as_raw(), "orientation {orientation}");
            assert_eq!((out.width(), out.height()), (3, 2));
        }
    }

    #[test]
    fn orientation_transforms_permute_pixels_like_go() {
        // 3x2 labels:
        //   (0,0) (1,0) (2,0)
        //   (0,1) (1,1) (2,1)
        check(
            2, // mirror horizontally
            &[&[(2, 0), (1, 0), (0, 0)], &[(2, 1), (1, 1), (0, 1)]],
        );
        check(
            3, // rotate 180
            &[&[(2, 1), (1, 1), (0, 1)], &[(2, 0), (1, 0), (0, 0)]],
        );
        check(
            4, // mirror vertically
            &[&[(0, 1), (1, 1), (2, 1)], &[(0, 0), (1, 0), (2, 0)]],
        );
        check(
            5,
            &[&[(0, 0), (0, 1)], &[(1, 0), (1, 1)], &[(2, 0), (2, 1)]],
        );
        check(
            6,
            &[&[(0, 1), (0, 0)], &[(1, 1), (1, 0)], &[(2, 1), (2, 0)]],
        );
        check(
            7,
            &[&[(2, 1), (2, 0)], &[(1, 1), (1, 0)], &[(0, 1), (0, 0)]],
        );
        check(
            8,
            &[&[(2, 0), (2, 1)], &[(1, 0), (1, 1)], &[(0, 0), (0, 1)]],
        );
    }
}
