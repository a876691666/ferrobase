//! Fixed-fixture **byte** parity tests for the PocketBase thumbnail pipeline.
//!
//! The goldens in `fixtures/golden/` were produced by the PocketBase v0.42.3
//! Go oracle (`imaging.Decode(AutoOrientation(true))`, `imaging.Fill/Resize/Fit`
//! with `imaging.Linear`, then `imaging.Encode`; Go 1.27 for the deflate/png
//! encoders) on darwin/arm64. `fixtures/golden-x86_64/` holds the same matrix
//! produced by the amd64 build of the same oracle.
//!
//! Two goldens sets are needed because Go contracts `a*b + c` into an FMA on
//! arm64 but not on amd64, so the bilinear resampler's fixed-point weights can
//! differ by one unit depending on the architecture. `resample.rs` reproduces
//! that contraction only on aarch64 (see `resample::fma`), and the tests below
//! select the matching golden set.
//!
//! Every assertion here is on the encoded bytes, not decoded pixels: the
//! encoders are ports of Go's `image/png`, `image/gif` and `image/jpeg` and must
//! reproduce the oracle bit for bit.

use ferrobase_files::thumbs::{ThumbOptions, ThumbSize, generate_thumbnail};

#[cfg(target_arch = "aarch64")]
macro_rules! golden {
    ($name:expr) => {
        include_bytes!(concat!("fixtures/golden/", $name))
    };
}

#[cfg(not(target_arch = "aarch64"))]
macro_rules! golden {
    ($name:expr) => {
        include_bytes!(concat!("fixtures/golden-x86_64/", $name))
    };
}

/// The six EXIF orientation test sizes: both crop anchors, fit, and the two
/// aspect-only forms (`0xH`, `Wx0`).
macro_rules! exif_png_cases {
    ($orientation:literal) => {
        [
            (
                "100x75",
                golden!(concat!("exif-orientation-", $orientation, "-100x75.png")),
            ),
            (
                "100x75t",
                golden!(concat!("exif-orientation-", $orientation, "-100x75t.png")),
            ),
            (
                "100x75b",
                golden!(concat!("exif-orientation-", $orientation, "-100x75b.png")),
            ),
            (
                "100x75f",
                golden!(concat!("exif-orientation-", $orientation, "-100x75f.png")),
            ),
            (
                "0x48",
                golden!(concat!("exif-orientation-", $orientation, "-0x48.png")),
            ),
            (
                "64x0",
                golden!(concat!("exif-orientation-", $orientation, "-64x0.png")),
            ),
        ]
    };
}

fn thumb(source: &[u8], content_type: &str, spec: &str) -> Vec<u8> {
    let size = ThumbSize::parse(spec).unwrap();
    let thumb = generate_thumbnail(source, content_type, &size, &ThumbOptions::default()).unwrap();
    thumb.data
}

/// Compares two byte streams, reporting where they first diverge.
fn assert_bytes_identical(actual: &[u8], expected: &[u8], label: &str) {
    if actual == expected {
        return;
    }
    let first = actual
        .iter()
        .zip(expected)
        .position(|(a, b)| a != b)
        .unwrap_or(actual.len().min(expected.len()));
    let window = |bytes: &[u8]| {
        let start = first.saturating_sub(8);
        let end = (first + 8).min(bytes.len());
        bytes[start..end].to_vec()
    };
    panic!(
        "{label}: bytes differ (actual {} bytes, expected {} bytes, first difference at {first})\n\
         actual  : {:02x?}\n\
         expected: {:02x?}",
        actual.len(),
        expected.len(),
        window(actual),
        window(expected),
    );
}

fn dimensions(bytes: &[u8]) -> (u32, u32) {
    let decoded = image::load_from_memory(bytes).unwrap();
    (decoded.width(), decoded.height())
}

// ---------------------------------------------------------------------------
// Format-specific encoders
// ---------------------------------------------------------------------------

#[test]
fn opaque_png_is_byte_identical_to_go() {
    let data = thumb(
        include_bytes!("fixtures/sources/landscape-120x80.png"),
        "image/png",
        "40x40",
    );
    // Go's image/png drops the alpha channel for fully opaque images
    // (colour type 2, IHDR byte 25).
    assert_eq!(data[25], 2, "expected an RGB PNG");
    assert_bytes_identical(&data, golden!("landscape-40x40.png"), "opaque PNG");
}

#[test]
fn jpeg_thumbnail_is_byte_identical_to_go() {
    // Fed a PNG source (so the decoded pixels match exactly), the ported JPEG
    // encoder reproduces Go's byte stream including 4:2:0 subsampling.
    let data = thumb(
        include_bytes!("fixtures/sources/landscape-120x80.png"),
        "image/jpeg",
        "40x40",
    );
    assert_bytes_identical(&data, golden!("landscape-40x40.jpg"), "JPEG from PNG");
}

#[test]
fn gif_thumbnail_is_byte_identical_to_go() {
    let data = thumb(
        include_bytes!("fixtures/sources/landscape-120x80.png"),
        "image/gif",
        "40x40",
    );
    assert_eq!(&data[..6], b"GIF89a", "GIF header");
    assert_bytes_identical(&data, golden!("landscape-40x40.gif"), "GIF from PNG");
}

// ---------------------------------------------------------------------------
// Geometry paths
// ---------------------------------------------------------------------------

#[test]
fn fit_is_byte_identical_to_go() {
    let data = thumb(
        include_bytes!("fixtures/sources/landscape-120x80.png"),
        "image/png",
        "40x40f",
    );
    // imaging.Fit: 120x80 into 40x40 -> 40x26 (integer truncation).
    assert_eq!(dimensions(&data), (40, 26));
    assert_bytes_identical(&data, golden!("landscape-40x40f.png"), "fit");
}

#[test]
fn small_source_uses_resize_then_crop_like_go() {
    // Sources smaller than 100x100 take imaging.Fill's resize-and-crop path.
    let data = thumb(
        include_bytes!("fixtures/sources/portrait-30x90.png"),
        "image/png",
        "20x20",
    );
    assert_bytes_identical(&data, golden!("portrait-20x20.png"), "resize+crop");
}

#[test]
fn transparent_png_keeps_alpha_and_is_byte_identical_to_go() {
    let data = thumb(
        include_bytes!("fixtures/sources/alpha-64x48.png"),
        "image/png",
        "24x24",
    );
    // Non-opaque images stay RGBA (colour type 6) and keep their alpha values.
    assert_eq!(data[25], 6, "expected an RGBA PNG");
    assert_bytes_identical(&data, golden!("alpha-24x24.png"), "transparent PNG");
    assert!(
        data.windows(4).any(|p| p[3] != 0xff),
        "alpha channel should not be fully opaque"
    );
}

#[test]
fn upscaled_thumbnail_is_byte_identical_to_go() {
    let data = thumb(
        include_bytes!("fixtures/sources/landscape-120x80.png"),
        "image/png",
        "160x90",
    );
    assert_bytes_identical(&data, golden!("landscape-upscale-160x90.png"), "upscale");
}

// ---------------------------------------------------------------------------
// Audit-size matrix
// ---------------------------------------------------------------------------

#[test]
fn opaque_png_audit_sizes_are_byte_identical_to_go() {
    let source = include_bytes!("fixtures/sources/png-300x200.png");
    let goldens: [(&str, &[u8]); 9] = [
        ("50x50", golden!("png300x200-50x50.png")),
        ("64x64", golden!("png300x200-64x64.png")),
        ("75x75", golden!("png300x200-75x75.png")),
        ("100x100", golden!("png300x200-100x100.png")),
        ("150x150", golden!("png300x200-150x150.png")),
        ("200x200", golden!("png300x200-200x200.png")),
        ("300x300", golden!("png300x200-300x300.png")),
        ("100x400", golden!("png300x200-100x400.png")),
        ("400x200", golden!("png300x200-400x200.png")),
    ];
    for (spec, expected) in goldens {
        let data = thumb(source, "image/png", spec);
        // Opaque thumbnails stay colour type 2 like Go's image/png.
        assert_eq!(data[25], 2, "{spec}: expected an RGB PNG");
        assert_bytes_identical(&data, expected, spec);
    }
}

#[test]
fn crop_anchors_and_fit_are_byte_identical_to_go() {
    let source = include_bytes!("fixtures/sources/png-300x200.png");
    let goldens: [(&str, &[u8]); 3] = [
        ("100x100t", golden!("png300x200-100x100t.png")),
        ("100x100b", golden!("png300x200-100x100b.png")),
        ("100x100f", golden!("png300x200-100x100f.png")),
    ];
    for (spec, expected) in goldens {
        let data = thumb(source, "image/png", spec);
        assert_bytes_identical(&data, expected, spec);
    }

    // `100x100f` fits 300x200 into the box: 100x66 (Go integer truncation).
    assert_eq!(
        dimensions(&thumb(source, "image/png", "100x100f")),
        (100, 66)
    );
}

#[test]
fn resize_first_small_source_is_byte_identical_to_go() {
    // < 100x100 sources take imaging.Fill's resize-and-crop path, which is not
    // pixel-equivalent to crop-and-resize.
    let source = include_bytes!("fixtures/sources/portrait-30x90.png");
    let data = thumb(source, "image/png", "100x100");
    assert_bytes_identical(
        &data,
        golden!("portrait30x90-100x100.png"),
        "portrait 30x90 -> 100x100 (upscale)",
    );
}

#[test]
fn transparent_png_audit_sizes_are_byte_identical_to_go() {
    let source = include_bytes!("fixtures/sources/alpha-320x180.png");
    let goldens: [(&str, &[u8]); 2] = [
        ("100x100", golden!("alpha320x180-100x100.png")),
        ("200x200", golden!("alpha320x180-200x200.png")),
    ];
    for (spec, expected) in goldens {
        let data = thumb(source, "image/png", spec);
        // Non-opaque output keeps the alpha channel (colour type 6).
        assert_eq!(data[25], 6, "{spec}: expected an RGBA PNG");
        assert_bytes_identical(&data, expected, spec);
    }
}

#[test]
fn gif_source_thumbnails_are_byte_identical_to_go() {
    let source = include_bytes!("fixtures/sources/gif-320x240.gif");
    let goldens: [(&str, &[u8]); 2] = [
        ("64x64", golden!("gif320x240-64x64.gif")),
        ("100x100", golden!("gif320x240-100x100.gif")),
    ];
    for (spec, expected) in goldens {
        let size = ThumbSize::parse(spec).unwrap();
        let thumb =
            generate_thumbnail(source, "image/gif", &size, &ThumbOptions::default()).unwrap();
        assert_eq!(thumb.content_type, "image/gif");
        assert_eq!(&thumb.data[..6], b"GIF89a", "{spec}: GIF header");
        assert_bytes_identical(&thumb.data, expected, spec);
    }
}

#[test]
fn aspect_preserving_sizes_are_byte_identical_to_go() {
    // `0xH` / `Wx0` go through imaging.Resize only (no Fill crop), so they
    // exercise a different argument path than the audit sizes.
    let source = include_bytes!("fixtures/sources/png-300x200.png");
    for (spec, expected, dims) in [
        (
            "0x100",
            golden!("png300x200-0x100.png") as &[u8],
            (150u32, 100u32),
        ),
        (
            "200x0",
            golden!("png300x200-200x0.png") as &[u8],
            (200, 133),
        ),
    ] {
        let data = thumb(source, "image/png", spec);
        assert_eq!(dimensions(&data), dims, "{spec}: geometry");
        assert_bytes_identical(&data, expected, spec);
    }
}

// ---------------------------------------------------------------------------
// JPEG source decoding
//
// These fixtures cover every JPEG colour layout Go's decoder supports: 4:4:4,
// 4:2:2, 4:2:0, 4:4:0 and 4:1:1 subsampling, progressive scans, grayscale and
// CMYK (Adobe APP14). Byte equality here is what proves the ported decoder's
// IDCT rounding, chroma upsampling and colour conversion match Go exactly.
// ---------------------------------------------------------------------------

#[test]
fn jpeg_sources_decode_byte_identically_to_go() {
    // For each source: the lossless PNG encode (decode check) at three sizes and
    // the real JPEG->JPEG thumbnail path at 64x64.
    type Case = (
        &'static [u8],
        [(&'static str, &'static [u8]); 3],
        &'static [u8],
    );
    let cases: [Case; 8] = [
        (
            include_bytes!("fixtures/sources/jpeg-444-96x72.jpg"),
            [
                ("64x64", golden!("jpeg-444-96x72-64x64.png")),
                ("32x32f", golden!("jpeg-444-96x72-32x32f.png")),
                ("0x40", golden!("jpeg-444-96x72-0x40.png")),
            ],
            golden!("jpeg-444-96x72-64x64.jpg"),
        ),
        (
            include_bytes!("fixtures/sources/jpeg-422-96x72.jpg"),
            [
                ("64x64", golden!("jpeg-422-96x72-64x64.png")),
                ("32x32f", golden!("jpeg-422-96x72-32x32f.png")),
                ("0x40", golden!("jpeg-422-96x72-0x40.png")),
            ],
            golden!("jpeg-422-96x72-64x64.jpg"),
        ),
        (
            include_bytes!("fixtures/sources/jpeg-420-96x72.jpg"),
            [
                ("64x64", golden!("jpeg-420-96x72-64x64.png")),
                ("32x32f", golden!("jpeg-420-96x72-32x32f.png")),
                ("0x40", golden!("jpeg-420-96x72-0x40.png")),
            ],
            golden!("jpeg-420-96x72-64x64.jpg"),
        ),
        (
            include_bytes!("fixtures/sources/jpeg-440-96x72.jpg"),
            [
                ("64x64", golden!("jpeg-440-96x72-64x64.png")),
                ("32x32f", golden!("jpeg-440-96x72-32x32f.png")),
                ("0x40", golden!("jpeg-440-96x72-0x40.png")),
            ],
            golden!("jpeg-440-96x72-64x64.jpg"),
        ),
        (
            include_bytes!("fixtures/sources/jpeg-411-96x72.jpg"),
            [
                ("64x64", golden!("jpeg-411-96x72-64x64.png")),
                ("32x32f", golden!("jpeg-411-96x72-32x32f.png")),
                ("0x40", golden!("jpeg-411-96x72-0x40.png")),
            ],
            golden!("jpeg-411-96x72-64x64.jpg"),
        ),
        (
            include_bytes!("fixtures/sources/jpeg-progressive-96x72.jpg"),
            [
                ("64x64", golden!("jpeg-progressive-96x72-64x64.png")),
                ("32x32f", golden!("jpeg-progressive-96x72-32x32f.png")),
                ("0x40", golden!("jpeg-progressive-96x72-0x40.png")),
            ],
            golden!("jpeg-progressive-96x72-64x64.jpg"),
        ),
        (
            include_bytes!("fixtures/sources/jpeg-gray-96x72.jpg"),
            [
                ("64x64", golden!("jpeg-gray-96x72-64x64.png")),
                ("32x32f", golden!("jpeg-gray-96x72-32x32f.png")),
                ("0x40", golden!("jpeg-gray-96x72-0x40.png")),
            ],
            golden!("jpeg-gray-96x72-64x64.jpg"),
        ),
        (
            include_bytes!("fixtures/sources/jpeg-cmyk-96x72.jpg"),
            [
                ("64x64", golden!("jpeg-cmyk-96x72-64x64.png")),
                ("32x32f", golden!("jpeg-cmyk-96x72-32x32f.png")),
                ("0x40", golden!("jpeg-cmyk-96x72-0x40.png")),
            ],
            golden!("jpeg-cmyk-96x72-64x64.jpg"),
        ),
    ];
    for (index, (source, pngs, jpeg)) in cases.into_iter().enumerate() {
        // PNG output isolates the decoder: the encoder is lossless.
        for (spec, expected) in pngs {
            let data = thumb(source, "image/png", spec);
            assert_bytes_identical(&data, expected, &format!("case {index} {spec} png"));
        }
        // The real PocketBase path: a JPEG source yields a JPEG thumbnail.
        let data = thumb(source, "image/jpeg", "64x64");
        assert_eq!(&data[..2], &[0xff, 0xd8], "JPEG SOI");
        assert_bytes_identical(&data, jpeg, &format!("case {index} 64x64 jpeg"));
    }
}

#[test]
fn jpeg_source_audit_matrix_is_byte_identical_to_go() {
    // photo-400x300.jpg is a real 4:2:0 photo: 100x100 and 300x300 both take
    // the Fill crop path.
    let source = include_bytes!("fixtures/sources/photo-400x300.jpg");
    for (spec, expected) in [
        ("100x100", golden!("photo-100x100.jpg") as &[u8]),
        ("300x300", golden!("photo400x300-300x300.jpg") as &[u8]),
    ] {
        let data = thumb(source, "image/jpeg", spec);
        assert_bytes_identical(&data, expected, spec);
    }
}

// ---------------------------------------------------------------------------
// EXIF orientation
//
// `exif-orientation-N.jpg` fixtures are the same 96x72 4:2:0 JPEG with only
// an APP1/Exif segment (Orientation = N, little-endian) inserted after APP0,
// so they decode to identical pixels and differ solely in metadata. The
// goldens come from `imaging.Decode(..., imaging.AutoOrientation(true))` at
// the same sizes, i.e. the orientation transform runs before Fill/Resize/Fit.
// ---------------------------------------------------------------------------

#[test]
fn exif_orientations_1_to_8_are_byte_identical_to_go() {
    type Case = (&'static [u8], [(&'static str, &'static [u8]); 6]);
    let cases: [Case; 8] = [
        (
            include_bytes!("fixtures/sources/exif-orientation-1.jpg"),
            exif_png_cases!("1"),
        ),
        (
            include_bytes!("fixtures/sources/exif-orientation-2.jpg"),
            exif_png_cases!("2"),
        ),
        (
            include_bytes!("fixtures/sources/exif-orientation-3.jpg"),
            exif_png_cases!("3"),
        ),
        (
            include_bytes!("fixtures/sources/exif-orientation-4.jpg"),
            exif_png_cases!("4"),
        ),
        (
            include_bytes!("fixtures/sources/exif-orientation-5.jpg"),
            exif_png_cases!("5"),
        ),
        (
            include_bytes!("fixtures/sources/exif-orientation-6.jpg"),
            exif_png_cases!("6"),
        ),
        (
            include_bytes!("fixtures/sources/exif-orientation-7.jpg"),
            exif_png_cases!("7"),
        ),
        (
            include_bytes!("fixtures/sources/exif-orientation-8.jpg"),
            exif_png_cases!("8"),
        ),
    ];
    for (index, (source, sizes)) in cases.into_iter().enumerate() {
        let orientation = index + 1;
        for (spec, expected) in sizes {
            // PNG output is lossless, so byte equality proves the transformed
            // pixels (not just the resized geometry) match Go.
            let data = thumb(source, "image/png", spec);
            assert_bytes_identical(
                &data,
                expected,
                &format!("orientation {orientation} {spec}"),
            );
        }
    }
}

#[test]
fn exif_orientation_6_on_a_large_photo_is_byte_identical_to_go() {
    // A 400x300 source crosses imaging.Fill's `>= 100x100` crop-first path, so
    // this covers orientation-then-crop rather than orientation-then-resize.
    let source = include_bytes!("fixtures/sources/exif-orientation-6-large.jpg");
    for (spec, expected) in [
        (
            "100x75",
            golden!("exif-orientation-6-large-100x75.png") as &[u8],
        ),
        (
            "100x75t",
            golden!("exif-orientation-6-large-100x75t.png") as &[u8],
        ),
        (
            "100x75b",
            golden!("exif-orientation-6-large-100x75b.png") as &[u8],
        ),
        (
            "100x75f",
            golden!("exif-orientation-6-large-100x75f.png") as &[u8],
        ),
        (
            "0x48",
            golden!("exif-orientation-6-large-0x48.png") as &[u8],
        ),
        (
            "64x0",
            golden!("exif-orientation-6-large-64x0.png") as &[u8],
        ),
    ] {
        let data = thumb(source, "image/png", spec);
        // Orientation 6 swaps the 400x300 source to 300x400 before resizing.
        assert_bytes_identical(&data, expected, spec);
    }
    // `0x48` on the rotated 300x400 image is 36x48.
    assert_eq!(dimensions(&thumb(source, "image/png", "0x48")), (36, 48));
}

#[test]
fn exif_oriented_jpeg_output_is_byte_identical_to_go() {
    let goldens: [&[u8]; 8] = [
        golden!("exif-orientation-1-100x75.jpg"),
        golden!("exif-orientation-2-100x75.jpg"),
        golden!("exif-orientation-3-100x75.jpg"),
        golden!("exif-orientation-4-100x75.jpg"),
        golden!("exif-orientation-5-100x75.jpg"),
        golden!("exif-orientation-6-100x75.jpg"),
        golden!("exif-orientation-7-100x75.jpg"),
        golden!("exif-orientation-8-100x75.jpg"),
    ];
    let sources: [&[u8]; 8] = [
        include_bytes!("fixtures/sources/exif-orientation-1.jpg"),
        include_bytes!("fixtures/sources/exif-orientation-2.jpg"),
        include_bytes!("fixtures/sources/exif-orientation-3.jpg"),
        include_bytes!("fixtures/sources/exif-orientation-4.jpg"),
        include_bytes!("fixtures/sources/exif-orientation-5.jpg"),
        include_bytes!("fixtures/sources/exif-orientation-6.jpg"),
        include_bytes!("fixtures/sources/exif-orientation-7.jpg"),
        include_bytes!("fixtures/sources/exif-orientation-8.jpg"),
    ];
    for (index, (source, expected)) in sources.into_iter().zip(goldens).enumerate() {
        // The PocketBase path: `image/jpeg` stays JPEG.
        let data = thumb(source, "image/jpeg", "100x75");
        assert_eq!(&data[..2], &[0xff, 0xd8], "JPEG SOI");
        assert_bytes_identical(&data, expected, &format!("orientation {} jpeg", index + 1));
    }
}

#[test]
fn exif_metadata_edge_cases_match_go() {
    // Big-endian EXIF produces the same thumbnail as the little-endian file.
    let big_endian = thumb(
        include_bytes!("fixtures/sources/exif-orientation-6-be.jpg"),
        "image/png",
        "100x75",
    );
    assert_bytes_identical(
        &big_endian,
        golden!("exif-orientation-6-100x75.png"),
        "big-endian orientation 6",
    );

    // Go's readOrientation treats all of these as "unspecified": an
    // out-of-range value, a non-EXIF (XMP) APP1 before the EXIF one, and an
    // EXIF block without an Orientation tag. All must be pixel-identical to
    // orientation 1.
    for (name, source) in [
        (
            "orientation 9",
            include_bytes!("fixtures/sources/exif-orientation-invalid-9.jpg") as &[u8],
        ),
        (
            "XMP APP1 first",
            include_bytes!("fixtures/sources/exif-xmp-first.jpg"),
        ),
        (
            "no orientation tag",
            include_bytes!("fixtures/sources/exif-missing-tag.jpg"),
        ),
    ] {
        let data = thumb(source, "image/png", "100x75");
        assert_bytes_identical(&data, golden!("exif-orientation-1-100x75.png"), name);
    }
}
