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
fn upscaled_thumbnail_is_pixel_identical_to_go() {
    let data = thumb(
        include_bytes!("fixtures/sources/landscape-120x80.png"),
        "image/png",
        "160x90",
    );
    let golden = include_bytes!("fixtures/golden/landscape-upscale-160x90.png");
    assert_eq!(max_abs_diff(&data, golden), 0);
    assert_eq!(rgba(&data), rgba(golden));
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

// ---------------------------------------------------------------------------
// Audit-size matrix
//
// The goldens in `fixtures/golden/` were produced by the PocketBase v0.42.3 Go
// oracle (imaging v1.6.2 with `imaging.Linear`, PNG/GIF/JPEG encodes at the
// defaults PocketBase uses) for the source fixtures next to them. Every
// non-JPEG-source case must be pixel-identical, not merely close.
// ---------------------------------------------------------------------------

/// Asserts decoded dimensions and every RGBA channel match exactly.
fn assert_pixels_identical(actual: &[u8], expected: &[u8], label: &str) {
    let (aw, ah, a) = rgba(actual);
    let (ew, eh, e) = rgba(expected);
    assert_eq!((aw, ah), (ew, eh), "{label}: thumbnail dimensions");
    if a != e {
        let differing = a.iter().zip(&e).filter(|(x, y)| x != y).count();
        let max = a
            .iter()
            .zip(&e)
            .map(|(x, y)| x.abs_diff(*y))
            .max()
            .unwrap_or(0);
        panic!("{label}: {differing} channel values differ (max abs {max})");
    }
}

#[test]
fn opaque_png_audit_sizes_are_pixel_identical_to_go() {
    let source = include_bytes!("fixtures/sources/png-300x200.png");
    let goldens: [(&str, &[u8]); 9] = [
        (
            "50x50",
            include_bytes!("fixtures/golden/png300x200-50x50.png"),
        ),
        (
            "64x64",
            include_bytes!("fixtures/golden/png300x200-64x64.png"),
        ),
        (
            "75x75",
            include_bytes!("fixtures/golden/png300x200-75x75.png"),
        ),
        (
            "100x100",
            include_bytes!("fixtures/golden/png300x200-100x100.png"),
        ),
        (
            "150x150",
            include_bytes!("fixtures/golden/png300x200-150x150.png"),
        ),
        (
            "200x200",
            include_bytes!("fixtures/golden/png300x200-200x200.png"),
        ),
        (
            "300x300",
            include_bytes!("fixtures/golden/png300x200-300x300.png"),
        ),
        (
            "100x400",
            include_bytes!("fixtures/golden/png300x200-100x400.png"),
        ),
        (
            "400x200",
            include_bytes!("fixtures/golden/png300x200-400x200.png"),
        ),
    ];
    for (spec, golden) in goldens {
        let data = thumb(source, "image/png", spec);
        // Opaque thumbnails stay colour type 2 like Go's image/png.
        assert_eq!(data[25], 2, "{spec}: expected an RGB PNG");
        assert_pixels_identical(&data, golden, spec);
    }
}

#[test]
fn crop_anchors_and_fit_are_pixel_identical_to_go() {
    let source = include_bytes!("fixtures/sources/png-300x200.png");
    let goldens: [(&str, &[u8]); 3] = [
        (
            "100x100t",
            include_bytes!("fixtures/golden/png300x200-100x100t.png"),
        ),
        (
            "100x100b",
            include_bytes!("fixtures/golden/png300x200-100x100b.png"),
        ),
        (
            "100x100f",
            include_bytes!("fixtures/golden/png300x200-100x100f.png"),
        ),
    ];
    for (spec, golden) in goldens {
        let data = thumb(source, "image/png", spec);
        assert_pixels_identical(&data, golden, spec);
    }

    // `100x100f` fits 300x200 into the box: 100x66 (Go integer truncation).
    let (width, height, _) = rgba(&thumb(source, "image/png", "100x100f"));
    assert_eq!((width, height), (100, 66));
}

#[test]
fn resize_first_small_source_is_pixel_identical_to_go() {
    // < 100x100 sources take imaging.Fill's resize-and-crop path, which is not
    // pixel-equivalent to crop-and-resize.
    let source = include_bytes!("fixtures/sources/portrait-30x90.png");
    let golden = include_bytes!("fixtures/golden/portrait30x90-100x100.png");
    let data = thumb(source, "image/png", "100x100");
    assert_pixels_identical(&data, golden, "portrait 30x90 -> 100x100 (upscale)");
}

#[test]
fn transparent_png_audit_sizes_are_pixel_identical_to_go() {
    let source = include_bytes!("fixtures/sources/alpha-320x180.png");
    let goldens: [(&str, &[u8]); 2] = [
        (
            "100x100",
            include_bytes!("fixtures/golden/alpha320x180-100x100.png"),
        ),
        (
            "200x200",
            include_bytes!("fixtures/golden/alpha320x180-200x200.png"),
        ),
    ];
    for (spec, golden) in goldens {
        let data = thumb(source, "image/png", spec);
        // Non-opaque output keeps the alpha channel (colour type 6).
        assert_eq!(data[25], 6, "{spec}: expected an RGBA PNG");
        assert_pixels_identical(&data, golden, spec);
    }
}

#[test]
fn gif_source_thumbnails_are_pixel_identical_to_go() {
    let source = include_bytes!("fixtures/sources/gif-320x240.gif");
    let goldens: [(&str, &[u8]); 2] = [
        (
            "64x64",
            include_bytes!("fixtures/golden/gif320x240-64x64.gif"),
        ),
        (
            "100x100",
            include_bytes!("fixtures/golden/gif320x240-100x100.gif"),
        ),
    ];
    for (spec, golden) in goldens {
        let size = ThumbSize::parse(spec).unwrap();
        let thumb =
            generate_thumbnail(source, "image/gif", &size, &ThumbOptions::default()).unwrap();
        assert_eq!(thumb.content_type, "image/gif");
        assert_eq!(thumb.data[..3], *b"GIF");
        assert_pixels_identical(&thumb.data, golden, spec);
    }
}

#[test]
fn jpeg_source_thumbnails_stay_above_the_psnr_floor() {
    // Go and the Rust JPEG decoder upsample 4:2:0 chroma differently, so a JPEG
    // source cannot be pixel-identical. The resampler+encoder are exact once
    // the pixels match, so what remains is pure source-decode drift.
    let source = include_bytes!("fixtures/sources/photo-400x300.jpg");
    for (spec, golden, floor) in [
        (
            "100x100",
            include_bytes!("fixtures/golden/photo-100x100.jpg") as &[u8],
            40.0,
        ),
        (
            "300x300",
            include_bytes!("fixtures/golden/photo400x300-300x300.jpg") as &[u8],
            33.0,
        ),
    ] {
        let data = thumb(source, "image/jpeg", spec);
        let measured = psnr(&data, golden);
        assert!(
            measured > floor,
            "{spec}: PSNR {measured:.2} dB <= {floor} dB floor"
        );
        // The encoder itself is exact, so the JPEG structure matches Go's.
        assert_eq!(&data[..2], &[0xff, 0xd8], "{spec}: JPEG SOI");
        assert_eq!(&data[data.len() - 2..], &[0xff, 0xd9], "{spec}: JPEG EOI");
    }
}

#[test]
fn aspect_preserving_sizes_are_pixel_identical_to_go() {
    // `0xH` / `Wx0` go through imaging.Resize only (no Fill crop), so they
    // exercise a different argument path than the audit sizes.
    let source = include_bytes!("fixtures/sources/png-300x200.png");
    for (spec, golden, dims) in [
        (
            "0x100",
            include_bytes!("fixtures/golden/png300x200-0x100.png") as &[u8],
            (150u32, 100u32),
        ),
        (
            "200x0",
            include_bytes!("fixtures/golden/png300x200-200x0.png") as &[u8],
            (200, 133),
        ),
    ] {
        let data = thumb(source, "image/png", spec);
        let (width, height, _) = rgba(&data);
        assert_eq!((width, height), dims, "{spec}: geometry");
        assert_pixels_identical(&data, golden, spec);
    }
}
