//! Fixed-fixture parity tests for the PocketBase thumbnail pipeline.
//!
//! The golden thumbnails were produced by PocketBase v0.42.3's
//! `tools/filesystem` pipeline (`imaging.Decode(AutoOrientation)`,
//! `imaging.Fill/Resize/Fit` with `imaging.Linear`, then `imaging.Encode`).
//! PNG/GIF goldens are compared by decoded pixels (the Rust PNG/zlib byte
//! stream is not identical to Go's); the JPEG golden is compared byte for byte
//! because the ported encoder reproduces Go's output exactly when the input
//! pixels match.

use ferrobase_files::thumbs::{ThumbOptions, ThumbSize, generate_thumbnail};
use image::GenericImageView;

fn thumb(source: &[u8], content_type: &str, spec: &str) -> Vec<u8> {
    let size = ThumbSize::parse(spec).unwrap();
    let thumb = generate_thumbnail(source, content_type, &size, &ThumbOptions::default()).unwrap();
    thumb.data
}

fn rgba(bytes: &[u8]) -> (u32, u32, Vec<u8>) {
    let decoded = image::load_from_memory(bytes).unwrap();
    let (width, height) = decoded.dimensions();
    (width, height, decoded.to_rgba8().into_raw())
}

/// Mean absolute error per byte and peak-signal-to-noise ratio (RGB channels).
fn psnr(actual: &[u8], expected: &[u8]) -> f64 {
    let (actual, expected) = (
        image::load_from_memory(actual).unwrap().to_rgba8(),
        image::load_from_memory(expected).unwrap().to_rgba8(),
    );
    assert_eq!(actual.dimensions(), expected.dimensions());
    let mut squared = 0.0;
    for (a, e) in actual.pixels().zip(expected.pixels()) {
        for channel in 0..3 {
            let diff = f64::from(a[channel]) - f64::from(e[channel]);
            squared += diff * diff;
        }
    }
    let count = f64::from(actual.width()) * f64::from(actual.height()) * 3.0;
    let mse = squared / count;
    if mse == 0.0 {
        f64::INFINITY
    } else {
        10.0 * (255.0f64 * 255.0 / mse).log10()
    }
}

fn max_abs_diff(actual: &[u8], expected: &[u8]) -> u8 {
    let (actual, expected) = (
        image::load_from_memory(actual).unwrap().to_rgba8(),
        image::load_from_memory(expected).unwrap().to_rgba8(),
    );
    assert_eq!(actual.dimensions(), expected.dimensions());
    actual
        .as_raw()
        .iter()
        .zip(expected.as_raw())
        .map(|(a, e)| a.abs_diff(*e))
        .max()
        .unwrap_or(0)
}

#[test]
fn opaque_png_matches_go_pixels_and_uses_rgb() {
    let data = thumb(
        include_bytes!("fixtures/sources/landscape-120x80.png"),
        "image/png",
        "40x40",
    );
    let golden = include_bytes!("fixtures/golden/landscape-40x40.png");

    // Go's image/png drops the alpha channel for fully opaque images
    // (colour type 2).
    assert_eq!(data[25], 2, "expected an RGB PNG");
    assert_eq!(rgba(&data), rgba(golden));
}

#[test]
fn jpeg_thumbnail_is_byte_identical_to_go() {
    // Feed a PNG source so the decoded pixels match exactly; the ported encoder
    // then reproduces Go's JPEG byte stream, including 4:2:0 subsampling.
    let data = thumb(
        include_bytes!("fixtures/sources/landscape-120x80.png"),
        "image/jpeg",
        "40x40",
    );
    assert_eq!(data, include_bytes!("fixtures/golden/landscape-40x40.jpg"));
}

#[test]
fn gif_thumbnail_uses_go_plan9_palette_and_dithering() {
    let data = thumb(
        include_bytes!("fixtures/sources/landscape-120x80.png"),
        "image/gif",
        "40x40",
    );
    let golden = include_bytes!("fixtures/golden/landscape-40x40.gif");
    assert_eq!(data[..3], *b"GIF");
    assert_eq!(rgba(&data), rgba(golden));
}

#[test]
fn fit_matches_go_geometry_and_pixels() {
    let data = thumb(
        include_bytes!("fixtures/sources/landscape-120x80.png"),
        "image/png",
        "40x40f",
    );
    let golden = include_bytes!("fixtures/golden/landscape-40x40f.png");
    let (width, height, _) = rgba(&data);
    // imaging.Fit: 120x80 into 40x40 -> 40x26 (integer truncation).
    assert_eq!((width, height), (40, 26));
    assert_eq!(rgba(&data), rgba(golden));
}

#[test]
fn small_source_uses_resize_then_crop_like_go() {
    // Sources smaller than 100x100 take imaging.Fill's resize-and-crop path.
    let data = thumb(
        include_bytes!("fixtures/sources/portrait-30x90.png"),
        "image/png",
        "20x20",
    );
    let golden = include_bytes!("fixtures/golden/portrait-20x20.png");
    assert_eq!(rgba(&data), rgba(golden));
}

#[test]
fn transparent_png_keeps_alpha_and_matches_go() {
    let data = thumb(
        include_bytes!("fixtures/sources/alpha-64x48.png"),
        "image/png",
        "24x24",
    );
    let golden = include_bytes!("fixtures/golden/alpha-24x24.png");

    // Non-opaque images stay RGBA (colour type 6) and keep their alpha values.
    assert_eq!(data[25], 6, "expected an RGBA PNG");
    let (_, _, pixels) = rgba(&data);
    let (_, _, golden_pixels) = rgba(golden);
    assert_eq!(pixels, golden_pixels);
    assert!(pixels.chunks_exact(4).any(|pixel| pixel[3] != 0xff));
}

#[test]
fn upscaled_thumbnail_stays_within_one_level_of_go() {
    let data = thumb(
        include_bytes!("fixtures/sources/landscape-120x80.png"),
        "image/png",
        "160x90",
    );
    let golden = include_bytes!("fixtures/golden/landscape-upscale-160x90.png");
    assert!(max_abs_diff(&data, golden) <= 1);
    assert!(psnr(&data, golden) > 60.0);
}

#[test]
fn jpeg_source_thumbnail_stays_close_to_go() {
    // Go and the Rust JPEG decoder upsample 4:2:0 chroma differently, so a
    // JPEG source cannot be pixel-identical; the resampling/encoding pipeline
    // still keeps the result well above the 40 dB target.
    let data = thumb(
        include_bytes!("fixtures/sources/photo-400x300.jpg"),
        "image/jpeg",
        "100x100",
    );
    let golden = include_bytes!("fixtures/golden/photo-100x100.jpg");
    assert!(
        psnr(&data, golden) > 40.0,
        "PSNR {} dB",
        psnr(&data, golden)
    );
}
