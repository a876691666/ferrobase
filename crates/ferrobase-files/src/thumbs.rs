//! PocketBase-compatible thumbnail generation.
//!
//! Thumbnail sizes use the exact grammar from
//! `tools/filesystem/filesystem.go:ThumbSizeRegex`: `^(\d+)x(\d+)(t|b|f)?$`.
//!
//! | Form | Behavior |
//! | --- | --- |
//! | `0xH` (`0x100`) | resize to `H` height, preserving the aspect ratio |
//! | `Wx0` (`300x0`) | resize to `W` width, preserving the aspect ratio |
//! | `WxH` (`300x100`) | resize and crop to a `WxH` viewbox from the center |
//! | `WxHt` (`300x100t`) | resize and crop from the top |
//! | `WxHb` (`300x100b`) | resize and crop from the bottom |
//! | `WxHf` (`300x100f`) | fit inside the viewbox without cropping, no upscale |
//!
//! The encoded format follows PocketBase: JPEG stays JPEG, GIF stays GIF,
//! TIFF stays TIFF, BMP stays BMP and everything else (including WebP, which
//! the Rust encoder cannot write) becomes PNG.
//!
//! The resampling pipeline mirrors PocketBase's `disintegration/imaging`
//! calls exactly: `imaging.Linear` (bilinear), `Fill`'s crop-first order for
//! sources of at least 100x100 pixels, and the same aspect-ratio rounding. The
//! floating-point details that matter are in [`crate::resample`]: the weights
//! are float64, but Go's arm64 compiler contracts three expressions into fused
//! multiply-adds while amd64 does not, so the port emits the FMA form only on
//! `aarch64`. That is what makes the resampled pixels identical to PocketBase
//! on both architectures rather than merely close.
//!
//! ## Byte-identical output
//!
//! Thumbnails are **byte-identical** to PocketBase v0.42.3 (Go 1.27) for every
//! supported source format, size and anchor:
//!
//! * PNG output goes through [`crate::png_encoder`], a port of Go's `image/png`
//!   filter selection plus [`crate::deflate`], a port of Go 1.27's
//!   `compress/flate` level 6 and its zlib framing. IDAT chunks are split at
//!   the same `bufio` boundaries Go produces.
//! * GIF output goes through [`crate::gif_encoder`], a port of `image/gif`'s
//!   `Encode` (GIF89a header, `palette.Plan9` global colour table, LZW
//!   minimum code size 8) and of `imaging`'s 256-colour Floyd-Steinberg
//!   quantizer.
//! * JPEG output goes through [`crate::jpeg_encoder`], a port of
//!   `image/jpeg`'s encoder (quality 95, 4:2:0, Go's quantisation tables).
//! * JPEG *sources* are decoded by [`crate::jpeg_decoder`], a port of Go's
//!   `image/jpeg`: the Loeffler IDCT of Go 1.27, Go's plane layout, and
//!   `imaging`'s nearest-neighbour chroma upsampling and fixed-point
//!   YCbCr-to-RGB conversion. Baseline, progressive, grayscale, CMYK and all
//!   standard and flex subsamplings are supported.
//!
//! The golden fixtures under `tests/fixtures/golden/` (darwin/arm64) and
//! `tests/fixtures/golden-x86_64/` (darwin/amd64) hold the oracle bytes for
//! both architectures, and `tests/thumbnails_parity.rs` compares encoded bytes
//! rather than decoded pixels.
//!
//! Input-side metadata is handled like Go as well: a JPEG's EXIF
//! `Orientation` tag (values 1-8) is applied **before** resizing, mirroring
//! `imaging.Decode(..., imaging.AutoOrientation(true))`. The reader is a port
//! of `imaging.readOrientation` (see `crate::exif`), so only the first JPEG
//! APP1 segment is inspected, non-EXIF APP1 segments are ignored, and
//! malformed/tag-less EXIF counts as "no orientation" exactly like Go.

use std::io::Cursor;

use image::ImageEncoder;
use image::codecs::bmp::BmpEncoder;
use image::codecs::tiff::TiffEncoder;
use image::{ExtendedColorType, ImageFormat};

use crate::error::{Result, StorageError};
use crate::mime;
use crate::resample::{self, Anchor, Nrgba};
use crate::{gif_encoder, jpeg_decoder, jpeg_encoder, png_encoder};

/// Default thumbnail size used by PocketBase when a `thumb` query parameter
/// matches neither the field settings nor [`crate::DEFAULT_THUMB_SIZE`].
pub const DEFAULT_THUMB_SIZE: &str = "100x100";

/// Default maximum number of source pixels that may be decoded for a
/// thumbnail (100 megapixels, same as `PB_THUMBS_MAX_SOURCE_PIXELS`).
pub const DEFAULT_MAX_SOURCE_PIXELS: u64 = 100 << 20;

/// Default JPEG quality used when encoding JPEG thumbnails (Go's
/// `imaging.Encode` default).
pub const DEFAULT_JPEG_QUALITY: u8 = 95;

/// Where the source image is anchored when cropping to a `WxH` viewbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThumbAnchor {
    /// Crop from the center (`WxH`).
    Center,
    /// Crop from the top (`WxHt`).
    Top,
    /// Crop from the bottom (`WxHb`).
    Bottom,
    /// Fit inside the viewbox without cropping (`WxHf`).
    Fit,
}

/// A parsed thumbnail size such as `100x100`, `0x300` or `300x100t`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThumbSize {
    /// Requested width in pixels; `0` means "derive from height".
    pub width: u32,
    /// Requested height in pixels; `0` means "derive from width".
    pub height: u32,
    /// Crop/fit behavior.
    pub anchor: ThumbAnchor,
}

impl ThumbSize {
    /// The PocketBase default size: `100x100` center crop.
    pub const DEFAULT: ThumbSize = ThumbSize {
        width: 100,
        height: 100,
        anchor: ThumbAnchor::Center,
    };

    /// Parses a thumbnail size string.
    ///
    /// Returns [`StorageError::InvalidThumbSize`] when the value does not match
    /// `^(\d+)x(\d+)(t|b|f)?$` or when both dimensions are zero.
    pub fn parse(value: &str) -> Result<Self> {
        let (dimensions, anchor) = match value.chars().last() {
            Some('t') => (&value[..value.len() - 1], ThumbAnchor::Top),
            Some('b') => (&value[..value.len() - 1], ThumbAnchor::Bottom),
            Some('f') => (&value[..value.len() - 1], ThumbAnchor::Fit),
            _ => (value, ThumbAnchor::Center),
        };

        let (width, height) = dimensions
            .split_once('x')
            .ok_or_else(|| StorageError::InvalidThumbSize(value.to_string()))?;
        if width.is_empty()
            || height.is_empty()
            || !width.chars().all(|c| c.is_ascii_digit())
            || !height.chars().all(|c| c.is_ascii_digit())
        {
            return Err(StorageError::InvalidThumbSize(value.to_string()));
        }

        let width: u32 = width
            .parse()
            .map_err(|_| StorageError::InvalidThumbSize(value.to_string()))?;
        let height: u32 = height
            .parse()
            .map_err(|_| StorageError::InvalidThumbSize(value.to_string()))?;
        if width == 0 && height == 0 {
            return Err(StorageError::InvalidThumbSize(value.to_string()));
        }

        Ok(ThumbSize {
            width,
            height,
            anchor,
        })
    }

    /// Returns `true` for sizes the files API may serve without consulting a
    /// file field configuration (`100x100`).
    pub fn is_default(&self) -> bool {
        *self == ThumbSize::DEFAULT
    }
}

/// Returns `true` when the files API may serve the requested `thumb` value.
///
/// PocketBase accepts [`DEFAULT_THUMB_SIZE`] plus every size configured on the
/// file field (`FileField.Thumbs`, compared as exact strings). A request for an
/// unlisted size is served with the original file instead of a thumbnail.
pub fn is_servable_thumb_size(requested: &str, field_thumbs: &[String]) -> bool {
    requested == DEFAULT_THUMB_SIZE || field_thumbs.iter().any(|thumb| thumb == requested)
}

impl std::fmt::Display for ThumbSize {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let suffix = match self.anchor {
            ThumbAnchor::Center => "",
            ThumbAnchor::Top => "t",
            ThumbAnchor::Bottom => "b",
            ThumbAnchor::Fit => "f",
        };
        write!(f, "{}x{}{}", self.width, self.height, suffix)
    }
}

/// Options controlling thumbnail generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThumbOptions {
    /// Maximum number of pixels in the source image; larger images are
    /// rejected before decoding.
    pub max_source_pixels: u64,
    /// JPEG quality used when the thumbnail is encoded as JPEG.
    pub jpeg_quality: u8,
    /// Whether the requested viewbox may be larger than the source image.
    ///
    /// Defaults to `true`, matching Go's `imaging.Resize`/`imaging.Fill`
    /// (only `WxHf` never upscales in PocketBase). Set to `false` to clamp the
    /// output to the source dimensions.
    pub allow_upscale: bool,
}

impl Default for ThumbOptions {
    fn default() -> Self {
        ThumbOptions {
            max_source_pixels: DEFAULT_MAX_SOURCE_PIXELS,
            jpeg_quality: DEFAULT_JPEG_QUALITY,
            allow_upscale: true,
        }
    }
}

/// A generated thumbnail, ready to be written next to the original file.
#[derive(Debug, Clone)]
pub struct Thumbnail {
    /// Encoded image bytes.
    pub data: Vec<u8>,
    /// Content type of the encoded bytes.
    pub content_type: String,
    /// Encoded width in pixels.
    pub width: u32,
    /// Encoded height in pixels.
    pub height: u32,
}

/// Generates a thumbnail from `original` bytes.
///
/// `source_content_type` is the stored content type of the original file and
/// decides the output format (see the module docs). Animated GIFs use their
/// first frame, like Go's `imaging.Decode`.
pub fn generate_thumbnail(
    original: &[u8],
    source_content_type: &str,
    size: &ThumbSize,
    options: &ThumbOptions,
) -> Result<Thumbnail> {
    if size.width == 0 && size.height == 0 {
        return Err(StorageError::InvalidThumbSize(size.to_string()));
    }

    let dimensions = image::ImageReader::new(Cursor::new(original))
        .with_guessed_format()
        .map_err(|err| StorageError::Thumbnail(format!("failed to read image header: {err}")))?
        .into_dimensions()
        .map_err(|err| StorageError::Thumbnail(format!("image header decoding failed: {err}")))?;

    let pixels = u64::from(dimensions.0) * u64::from(dimensions.1);
    if pixels > options.max_source_pixels {
        return Err(StorageError::Thumbnail(format!(
            "the original image is too large ({}x{}) and exceeds the maximum of {} pixels",
            dimensions.0, dimensions.1, options.max_source_pixels
        )));
    }

    let source = decode_source(original)?;
    let resized = transform(&source, size, options);
    let (width, height) = (resized.width(), resized.height());
    let (format, content_type) = output_format(source_content_type);
    let data = encode(&resized, format, options)?;

    Ok(Thumbnail {
        data,
        content_type: content_type.to_string(),
        width,
        height,
    })
}

/// Decides the output format and content type for a thumbnail.
///
/// Only the exact `image/jpeg` type stays JPEG; `image/jpg` falls back to PNG,
/// matching PocketBase's `switch originalContentType` in
/// `tools/filesystem/filesystem.go:createThumb`.
pub fn output_format(source_content_type: &str) -> (ImageFormat, &'static str) {
    match mime::normalize_mime(source_content_type).as_str() {
        "image/jpeg" => (ImageFormat::Jpeg, "image/jpeg"),
        "image/gif" => (ImageFormat::Gif, "image/gif"),
        "image/tiff" => (ImageFormat::Tiff, "image/tiff"),
        "image/bmp" => (ImageFormat::Bmp, "image/bmp"),
        _ => (ImageFormat::Png, "image/png"),
    }
}

/// Decodes the source image into the straight-alpha RGBA layout Go's thumbnail
/// pipeline works on.
///
/// JPEGs go through [`crate::jpeg_decoder`], a port of Go's `image/jpeg` +
/// `imaging` scanner: the decoded chroma planes, the IDCT rounding and the
/// nearest-neighbour chroma upsampling all have to match Go or the resampled
/// thumbnail (and therefore the encoded bytes) drifts. Everything else uses the
/// `image` crate, which already matches Go for the formats PocketBase can
/// thumbnail. If the port ever rejects a JPEG the `image` crate is used as a
/// best-effort fallback instead of failing the request.
///
/// A JPEG's EXIF `Orientation` tag is applied here, before any resizing, which
/// is where `imaging.Decode(..., imaging.AutoOrientation(true))` applies it in
/// PocketBase. Orientation is sniffed from the JPEG bytes rather than from the
/// stored content type, so a JPEG uploaded as `image/png` is still rotated the
/// way Go's `image.Decode` would rotate it.
fn decode_source(original: &[u8]) -> Result<Nrgba> {
    let orientation = crate::exif::jpeg_orientation(original);
    if original.starts_with(&[0xff, 0xd8])
        && let Ok(decoded) = jpeg_decoder::decode(original)
    {
        return Ok(apply_orientation(
            Nrgba::from_rgba8(decoded.width, decoded.height, decoded.rgba),
            orientation,
        ));
    }
    let decoded = image::load_from_memory(original)
        .map_err(|err| StorageError::Thumbnail(format!("image decoding failed: {err}")))?;
    let rgba = decoded.to_rgba8();
    let (width, height) = rgba.dimensions();
    Ok(apply_orientation(
        Nrgba::from_rgba8(width, height, rgba.into_raw()),
        orientation,
    ))
}

/// Applies Go's `fixOrientation` for EXIF values 2-8; 1/0/unset are identity.
fn apply_orientation(source: Nrgba, orientation: Option<u8>) -> Nrgba {
    match orientation {
        Some(value) if value > 1 => resample::fix_orientation(&source, value),
        _ => source,
    }
}

fn transform(source: &Nrgba, size: &ThumbSize, options: &ThumbOptions) -> Nrgba {
    let (source_width, source_height) = (source.width(), source.height());
    if source_width == 0 || source_height == 0 {
        return source.clone();
    }

    // Go: `if width == 0 || height == 0` -> imaging.Resize (the `f`/`t`/`b`
    // suffix is ignored for aspect-only sizes).
    if size.width == 0 || size.height == 0 {
        if !options.allow_upscale
            && ((size.width == 0 && size.height > source_height)
                || (size.height == 0 && size.width > source_width))
        {
            return source.clone();
        }
        return resample::resize(source, size.width as usize, size.height as usize);
    }

    if size.anchor == ThumbAnchor::Fit {
        return resample::fit(source, size.width as usize, size.height as usize);
    }

    let (width, height) = if options.allow_upscale {
        (size.width as usize, size.height as usize)
    } else {
        clamp_box(source_width, source_height, size)
    };
    if width == 0 || height == 0 {
        return source.clone();
    }

    let anchor = match size.anchor {
        ThumbAnchor::Top => Anchor::Top,
        ThumbAnchor::Bottom => Anchor::Bottom,
        _ => Anchor::Center,
    };
    resample::fill(source, width, height, anchor)
}

/// Clamps the requested viewbox to the source while preserving its aspect
/// ratio. Only used when `ThumbOptions::allow_upscale` is explicitly disabled;
/// PocketBase itself always upscales.
fn clamp_box(source_width: u32, source_height: u32, size: &ThumbSize) -> (usize, usize) {
    let mut width = size.width;
    let mut height = size.height;
    if width > source_width || height > source_height {
        let scale = f64::min(
            f64::from(source_width) / f64::from(width),
            f64::from(source_height) / f64::from(height),
        );
        width = ((f64::from(width) * scale).round() as u32).max(1);
        height = ((f64::from(height) * scale).round() as u32).max(1);
    }
    (width as usize, height as usize)
}

fn encode(image: &Nrgba, format: ImageFormat, options: &ThumbOptions) -> Result<Vec<u8>> {
    let mut buffer = Vec::new();
    let error =
        |err: image::ImageError| StorageError::Thumbnail(format!("image encoding failed: {err}"));

    match format {
        ImageFormat::Jpeg => {
            // Go's image/jpeg baseline encoder (4:2:0, quality from options).
            return Ok(jpeg_encoder::encode(image, options.jpeg_quality));
        }
        ImageFormat::Png => {
            // Direct port of Go's image/png encoder (adaptive filters + Go's
            // compress/flate level 6 stream), so the bytes match the oracle.
            return Ok(png_encoder::encode(image));
        }
        ImageFormat::Gif => {
            return Ok(gif_encoder::encode(image));
        }
        ImageFormat::Tiff => {
            TiffEncoder::new(Cursor::new(&mut buffer))
                .write_image(
                    image.as_raw(),
                    image.width(),
                    image.height(),
                    ExtendedColorType::Rgba8,
                )
                .map_err(error)?;
        }
        ImageFormat::Bmp => {
            BmpEncoder::new(&mut Cursor::new(&mut buffer))
                .write_image(
                    image.as_raw(),
                    image.width(),
                    image.height(),
                    ExtendedColorType::Rgba8,
                )
                .map_err(error)?;
        }
        _ => {
            return Err(StorageError::Thumbnail(
                "unsupported thumbnail output format".into(),
            ));
        }
    }

    Ok(buffer)
}

/// Builds the thumbnail filename for a stored filename
/// (`100x100_<filename>`), matching `apis/file.go`.
pub fn thumb_filename(size: &ThumbSize, filename: &str) -> String {
    format!("{size}_{filename}")
}

/// Builds the thumbnail directory name for a stored filename
/// (`thumbs_<filename>`), matching `apis/file.go`.
pub fn thumbs_dir_name(filename: &str) -> String {
    format!("{}{filename}", crate::THUMBS_DIR_PREFIX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::jpeg::JpegEncoder;
    use image::{DynamicImage, Rgba, RgbaImage};

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = RgbaImage::from_fn(width, height, |x, y| {
            Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255])
        });
        let mut buffer = Vec::new();
        DynamicImage::ImageRgba8(image)
            .write_to(&mut Cursor::new(&mut buffer), ImageFormat::Png)
            .unwrap();
        buffer
    }

    fn jpeg(width: u32, height: u32) -> Vec<u8> {
        let image = RgbaImage::from_fn(width, height, |x, y| {
            Rgba([(x % 256) as u8, (y % 256) as u8, 64, 255])
        });
        let mut buffer = Vec::new();
        JpegEncoder::new_with_quality(&mut buffer, 90)
            .encode_image(&image)
            .unwrap();
        buffer
    }

    fn decoded_dimensions(bytes: &[u8]) -> (u32, u32) {
        let image = image::load_from_memory(bytes).unwrap();
        (image.width(), image.height())
    }

    #[test]
    fn parses_thumb_sizes() {
        assert_eq!(
            ThumbSize::parse("100x100").unwrap(),
            ThumbSize {
                width: 100,
                height: 100,
                anchor: ThumbAnchor::Center
            }
        );
        assert_eq!(
            ThumbSize::parse("300x100t").unwrap().anchor,
            ThumbAnchor::Top
        );
        assert_eq!(
            ThumbSize::parse("300x100b").unwrap().anchor,
            ThumbAnchor::Bottom
        );
        assert_eq!(
            ThumbSize::parse("300x100F").unwrap_err().to_string(),
            "invalid thumbnail size: 300x100F"
        );
        assert_eq!(ThumbSize::parse("0x300").unwrap().width, 0);
        assert_eq!(ThumbSize::parse("500x0").unwrap().height, 0);
        assert!(ThumbSize::parse("100x100f").is_ok());
        assert!(ThumbSize::parse("0x0").is_err());
        assert!(ThumbSize::parse("100").is_err());
        assert!(ThumbSize::parse("axb").is_err());
        assert!(ThumbSize::parse("100X100").is_err());
        assert!(ThumbSize::parse("-100x100").is_err());
        assert_eq!(ThumbSize::parse("0x300").unwrap().to_string(), "0x300");
        assert_eq!(
            ThumbSize::parse("300x100t").unwrap().to_string(),
            "300x100t"
        );
    }

    #[test]
    fn generates_center_cropped_thumb() {
        let source = png(300, 200);
        let thumb = generate_thumbnail(
            &source,
            "image/png",
            &ThumbSize::DEFAULT,
            &ThumbOptions::default(),
        )
        .unwrap();
        assert_eq!((thumb.width, thumb.height), (100, 100));
        assert_eq!(thumb.content_type, "image/png");
        assert_eq!(decoded_dimensions(&thumb.data), (100, 100));
    }

    #[test]
    fn generates_aspect_preserving_thumb() {
        let source = png(300, 200);

        let height_only = generate_thumbnail(
            &source,
            "image/png",
            &ThumbSize::parse("0x100").unwrap(),
            &ThumbOptions::default(),
        )
        .unwrap();
        assert_eq!((height_only.width, height_only.height), (150, 100));

        let width_only = generate_thumbnail(
            &source,
            "image/png",
            &ThumbSize::parse("500x0").unwrap(),
            &ThumbOptions::default(),
        )
        .unwrap();
        assert_eq!((width_only.width, width_only.height), (500, 333));
    }

    #[test]
    fn fit_never_upscales_but_fill_does() {
        let source = png(40, 20);
        let fit = ThumbSize::parse("100x100f").unwrap();
        let thumb =
            generate_thumbnail(&source, "image/png", &fit, &ThumbOptions::default()).unwrap();
        assert_eq!((thumb.width, thumb.height), (40, 20));

        let fill = ThumbSize::parse("100x100").unwrap();
        let thumb =
            generate_thumbnail(&source, "image/png", &fill, &ThumbOptions::default()).unwrap();
        assert_eq!((thumb.width, thumb.height), (100, 100));
    }

    #[test]
    fn supports_crop_anchors() {
        let source = png(100, 300);
        for (value, expected) in [
            ("100x100t", (100u32, 100u32)),
            ("100x100b", (100u32, 100u32)),
            ("100x100", (100u32, 100u32)),
        ] {
            let thumb = generate_thumbnail(
                &source,
                "image/png",
                &ThumbSize::parse(value).unwrap(),
                &ThumbOptions::default(),
            )
            .unwrap();
            assert_eq!((thumb.width, thumb.height), expected, "{value}");
        }
    }

    /// A red top half / blue bottom half image proves the anchor really
    /// changes which source region is kept (not just the output dimensions).
    #[test]
    fn crop_anchors_select_the_requested_region() {
        let source_image = RgbaImage::from_fn(100, 300, |_, y| {
            if y < 150 {
                Rgba([255, 0, 0, 255])
            } else {
                Rgba([0, 0, 255, 255])
            }
        });
        let mut source = Vec::new();
        DynamicImage::ImageRgba8(source_image)
            .write_to(&mut Cursor::new(&mut source), ImageFormat::Png)
            .unwrap();

        let generate = |value: &str| {
            generate_thumbnail(
                &source,
                "image/png",
                &ThumbSize::parse(value).unwrap(),
                &ThumbOptions::default(),
            )
            .unwrap()
        };
        let top = generate("100x100t");
        let bottom = generate("100x100b");
        let center = generate("100x100");

        let top_pixels = image::load_from_memory(&top.data).unwrap().to_rgba8();
        let bottom_pixels = image::load_from_memory(&bottom.data).unwrap().to_rgba8();
        let center_pixels = image::load_from_memory(&center.data).unwrap().to_rgba8();

        assert_eq!(top_pixels.get_pixel(50, 0), &Rgba([255, 0, 0, 255]));
        assert_eq!(top_pixels.get_pixel(50, 99), &Rgba([255, 0, 0, 255]));
        assert_eq!(bottom_pixels.get_pixel(50, 0), &Rgba([0, 0, 255, 255]));
        assert_eq!(bottom_pixels.get_pixel(50, 99), &Rgba([0, 0, 255, 255]));
        // Center crop starts at y=100: the first 50 rows are red, the rest blue.
        assert_eq!(center_pixels.get_pixel(50, 0), &Rgba([255, 0, 0, 255]));
        assert_eq!(center_pixels.get_pixel(50, 99), &Rgba([0, 0, 255, 255]));
    }

    #[test]
    fn can_disable_upscaling_explicitly() {
        let source = png(40, 20);
        let options = ThumbOptions {
            allow_upscale: false,
            ..ThumbOptions::default()
        };
        let thumb = generate_thumbnail(
            &source,
            "image/png",
            &ThumbSize::parse("100x100").unwrap(),
            &options,
        )
        .unwrap();
        assert_eq!((thumb.width, thumb.height), (20, 20));

        let aspect = generate_thumbnail(
            &source,
            "image/png",
            &ThumbSize::parse("0x100").unwrap(),
            &options,
        )
        .unwrap();
        assert_eq!((aspect.width, aspect.height), (40, 20));
    }

    #[test]
    fn keeps_jpeg_format_and_transparency_rules() {
        let source = jpeg(300, 200);
        let thumb = generate_thumbnail(
            &source,
            "image/jpeg",
            &ThumbSize::DEFAULT,
            &ThumbOptions::default(),
        )
        .unwrap();
        assert_eq!(thumb.content_type, "image/jpeg");
        assert_eq!(thumb.data[..2], [0xff, 0xd8]);

        // WebP cannot be encoded by the `image` crate, so it falls back to PNG.
        let (_, content_type) = output_format("image/webp");
        assert_eq!(content_type, "image/png");
        assert_eq!(output_format("image/tiff").1, "image/tiff");
        assert_eq!(output_format("image/bmp").1, "image/bmp");
        assert_eq!(output_format("image/gif").1, "image/gif");
    }

    #[test]
    fn rejects_oversized_source_images() {
        let source = png(200, 200);
        let options = ThumbOptions {
            max_source_pixels: 100,
            ..ThumbOptions::default()
        };
        let err =
            generate_thumbnail(&source, "image/png", &ThumbSize::DEFAULT, &options).unwrap_err();
        assert!(err.to_string().contains("too large"));
    }

    #[test]
    fn rejects_invalid_image_data() {
        let err = generate_thumbnail(
            b"not an image",
            "image/png",
            &ThumbSize::DEFAULT,
            &ThumbOptions::default(),
        )
        .unwrap_err();
        assert!(matches!(err, StorageError::Thumbnail(_)));
    }

    #[test]
    fn builds_thumb_names() {
        assert_eq!(
            thumb_filename(&ThumbSize::DEFAULT, "photo_ab12cd34ef.png"),
            "100x100_photo_ab12cd34ef.png"
        );
        assert_eq!(
            thumbs_dir_name("photo_ab12cd34ef.png"),
            "thumbs_photo_ab12cd34ef.png"
        );
    }

    #[test]
    fn accepts_only_default_or_configured_thumb_sizes() {
        let configured = vec!["300x300".to_string(), "0x200".to_string()];
        assert!(is_servable_thumb_size("100x100", &configured));
        assert!(is_servable_thumb_size("300x300", &configured));
        assert!(is_servable_thumb_size("0x200", &configured));
        assert!(!is_servable_thumb_size("50x50", &configured));
        assert!(!is_servable_thumb_size("", &configured));
        assert!(!is_servable_thumb_size("100X100", &configured));
    }

    #[test]
    fn image_jpg_content_type_falls_back_to_png_like_go() {
        assert_eq!(output_format("image/jpeg").1, "image/jpeg");
        assert_eq!(output_format("image/jpg").1, "image/png");
        assert_eq!(
            generate_thumbnail(
                &png(20, 20),
                "image/jpg",
                &ThumbSize::DEFAULT,
                &ThumbOptions::default()
            )
            .unwrap()
            .content_type,
            "image/png"
        );
    }
}
