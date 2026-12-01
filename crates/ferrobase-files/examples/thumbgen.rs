//! Differential thumbnail oracle for byte-level comparison with Go.
//!
//! Mirrors the argument surface of the Go oracle used during the byte-exactness
//! work (`imaging.Decode(AutoOrientation)` + `imaging.Fill/Resize/Fit` +
//! `imaging.Encode`), so a shell loop can run both implementations over the same
//! matrix and `cmp` the results.
//!
//! ```text
//! cargo run -p ferrobase-files --example thumbgen -- \
//!     -src photo.jpg -ct image/jpeg -size 100x100 -out thumb.jpg
//! ```

use std::error::Error;

use ferrobase_files::thumbs::{ThumbOptions, ThumbSize, generate_thumbnail};

fn main() -> Result<(), Box<dyn Error>> {
    let mut src = String::new();
    let mut content_type = String::from("image/png");
    let mut size = String::from("100x100");
    let mut out = String::new();

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-src" => src = args.next().ok_or("missing -src value")?,
            "-ct" => content_type = args.next().ok_or("missing -ct value")?,
            "-size" => size = args.next().ok_or("missing -size value")?,
            "-out" => out = args.next().ok_or("missing -out value")?,
            other => return Err(format!("unknown argument: {other}").into()),
        }
    }
    if src.is_empty() || out.is_empty() {
        return Err(
            "usage: thumbgen -src <file> [-ct <mime>] [-size <WxH[tbf]>] -out <file>".into(),
        );
    }

    let original = std::fs::read(&src)?;
    let thumb = generate_thumbnail(
        &original,
        &content_type,
        &ThumbSize::parse(&size)?,
        &ThumbOptions::default(),
    )?;
    std::fs::write(&out, &thumb.data)?;
    println!("{}x{}", thumb.width, thumb.height);
    Ok(())
}
