//! Interop helper: writes one upload (plus thumbnails) into a PocketBase-style
//! storage directory, or inspects an existing one.
//!
//! ```text
//! # write a file + thumbs into /tmp/fb-data/storage
//! cargo run -p ferrobase-files --example interop -- /tmp/fb-data
//!
//! # inspect files written by Go PocketBase (same directory layout)
//! cargo run -p ferrobase-files --example interop -- /tmp/pb-data --inspect
//! ```

use std::error::Error;
use std::io::Cursor;

use ferrobase_files::{SaveOptions, Storage, ThumbOptions, ThumbSize, Upload, storage_root};
use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};

fn png(width: u32, height: u32) -> Vec<u8> {
    let image = RgbaImage::from_fn(width, height, |x, y| {
        Rgba([(x % 256) as u8, (y % 256) as u8, 64, 255])
    });
    let mut buffer = Vec::new();
    DynamicImage::ImageRgba8(image)
        .write_to(&mut Cursor::new(&mut buffer), ImageFormat::Png)
        .expect("encode png");
    buffer
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let data_dir = args
        .next()
        .unwrap_or_else(|| "/tmp/ferrobase-interop".to_string());
    let flags: Vec<String> = args.collect();
    let inspect = flags.iter().any(|flag| flag == "--inspect");
    let names = flags.iter().any(|flag| flag == "--names");

    if names {
        let samples = [
            "",
            ".png",
            ".tar.gz",
            "a.tar.gz",
            "....abc",
            "a.b.c.?.?.?.2",
            "a.b.c.d.tar.gz",
            "abcd",
            ".abcd.123.",
            "a  b! c d  . 456",
            "UPPER Case.JPG",
            "测试 图片.png",
            "file.tar.GZ",
            "no-extension",
            "photo.photo.jpeg",
        ];
        for name in samples {
            println!(
                "{:?} => {}",
                name,
                ferrobase_files::normalize_filename_with_content(name, b"abc")
            );
        }
        return Ok(());
    }

    let storage = Storage::local(&data_dir)?;
    if !inspect {
        let stored = storage.save(
            "collection12345",
            "record123456789",
            Upload::new(png(300, 200), "My Photo.PNG"),
            &SaveOptions::default(),
        )?;
        println!("stored name: {}", stored.name);
        println!("stored type: {}", stored.content_type);

        for value in ["100x100", "0x100", "100x100f"] {
            let size = ThumbSize::parse(value)?;
            if let Some(thumb) = storage.ensure_thumb(
                "collection12345",
                "record123456789",
                &stored.name,
                &size,
                &ThumbOptions::default(),
            )? {
                println!("thumb {}: {} ({})", value, thumb.name, thumb.content_type);
            }
        }
    }

    println!("storage root: {}", storage_root(&data_dir).display());
    for object in storage.list("")? {
        let attributes = storage.object_store().attributes(&object.key)?;
        let mut line = format!(
            "  {} ({} bytes, {})",
            object.key, attributes.size, attributes.content_type
        );
        if let Some(original) = attributes.metadata.get("original-filename") {
            line.push_str(&format!(" original={original}"));
        }
        if object.key.contains("/thumbs_") {
            let data = storage.object_store().read(&object.key)?;
            if let Ok(image) = image::load_from_memory(&data.data) {
                line.push_str(&format!(" dims={}x{}", image.width(), image.height()));
            }
        }
        println!("{line}");
    }
    Ok(())
}
