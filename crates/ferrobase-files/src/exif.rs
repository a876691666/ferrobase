//! Minimal EXIF `Orientation` reader for JPEGs.
//!
//! This is a byte-for-byte port of `imaging.readOrientation` (v1.6.2), the
//! function behind `imaging.AutoOrientation(true)` which PocketBase enables in
//! `tools/filesystem/filesystem.go:createThumb`. It is deliberately not a
//! general EXIF parser: matching Go's error handling matters, because Go
//! silently treats every malformed or unexpected layout as "no orientation".
//!
//! The observable rules, all replicated here:
//!
//! * Only a JPEG stream (SOI marker) is inspected. PNG `eXIf` chunks and TIFF
//!   tags are ignored, exactly like Go.
//! * Only the **first** APP1 segment is examined. A non-EXIF APP1 (for example
//!   Adobe XMP, which is also APP1) makes Go stop looking, so a later EXIF
//!   APP1 in the same file is ignored.
//! * The APP1 length field is not used after the segment is found, and the
//!   TIFF magic (`42`) is not validated. The parser walks the bytes the way
//!   Go's `io.Reader` does and gives up on the first short read.
//! * Tag values outside `1..=8` are treated as unspecified, as is a missing
//!   tag, a missing EXIF header, an invalid byte order or a first-IFD offset
//!   smaller than 8.

/// JPEG Start Of Image marker (`0xffd8`).
const MARKER_SOI: u16 = 0xffd8;
/// JPEG APP1 marker (`0xffe1`), used by both EXIF and XMP.
const MARKER_APP1: u16 = 0xffe1;
/// The four ASCII bytes `Exif` at the start of an EXIF APP1 payload.
const EXIF_HEADER: u32 = 0x4578_6966;
/// TIFF byte order mark for big-endian files (`MM`).
const BYTE_ORDER_BE: u16 = 0x4d4d;
/// TIFF byte order mark for little-endian files (`II`).
const BYTE_ORDER_LE: u16 = 0x4949;
/// TIFF tag `0x0112`, `Orientation`.
const ORIENTATION_TAG: u16 = 0x0112;

#[derive(Clone, Copy)]
enum ByteOrder {
    Big,
    Little,
}

/// A cursor over the JPEG bytes. Every read is fallible: Go's `binary.Read`
/// and `io.CopyN` failures all collapse to "no orientation".
struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Reader { data, pos: 0 }
    }

    fn read_u16_be(&mut self) -> Option<u16> {
        let bytes = self.data.get(self.pos..self.pos + 2)?;
        self.pos += 2;
        Some(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn read_u16(&mut self, order: ByteOrder) -> Option<u16> {
        let bytes = self.data.get(self.pos..self.pos + 2)?;
        self.pos += 2;
        Some(match order {
            ByteOrder::Big => u16::from_be_bytes([bytes[0], bytes[1]]),
            ByteOrder::Little => u16::from_le_bytes([bytes[0], bytes[1]]),
        })
    }

    fn read_u32(&mut self, order: ByteOrder) -> Option<u32> {
        let bytes = self.data.get(self.pos..self.pos + 4)?;
        self.pos += 4;
        Some(match order {
            ByteOrder::Big => u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            ByteOrder::Little => u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        })
    }

    /// Advances by `count` bytes; fails instead of advancing past the end.
    fn skip(&mut self, count: usize) -> Option<()> {
        let end = self.pos.checked_add(count)?;
        if end > self.data.len() {
            return None;
        }
        self.pos = end;
        Some(())
    }
}

/// Returns the EXIF orientation (1-8) stored in the first JPEG APP1 segment.
///
/// `None` means "unspecified": PocketBase's `imaging.Decode` leaves the image
/// untouched in that case.
pub(crate) fn jpeg_orientation(data: &[u8]) -> Option<u8> {
    let mut reader = Reader::new(data);

    if reader.read_u16_be()? != MARKER_SOI {
        return None;
    }

    // Find the first APP1 marker (Go: `for { ... if marker == markerAPP1 break }`).
    loop {
        let marker = reader.read_u16_be()?;
        let size = reader.read_u16_be()?;
        if marker >> 8 != 0xff {
            return None;
        }
        if marker == MARKER_APP1 {
            break;
        }
        if size < 2 {
            return None;
        }
        reader.skip(usize::from(size - 2))?;
    }

    // EXIF signature: `Exif` then two skipped bytes (normally `\0\0`).
    if reader.read_u16_be()? != (EXIF_HEADER >> 16) as u16
        || reader.read_u16_be()? != (EXIF_HEADER & 0xffff) as u16
    {
        return None;
    }
    reader.skip(2)?;

    let order = match reader.read_u16_be()? {
        BYTE_ORDER_BE => ByteOrder::Big,
        BYTE_ORDER_LE => ByteOrder::Little,
        _ => return None,
    };
    // TIFF magic: read and ignored by Go.
    reader.skip(2)?;

    let offset = reader.read_u32(order)?;
    if offset < 8 {
        return None;
    }
    reader.skip(usize::try_from(offset - 8).ok()?)?;

    let num_tags = reader.read_u16(order)?;
    for _ in 0..num_tags {
        let tag = reader.read_u16(order)?;
        if tag != ORIENTATION_TAG {
            // type (2) + count (4) + value/offset (4)
            reader.skip(10)?;
            continue;
        }
        // type + count, then the SHORT value in the first two value bytes.
        reader.skip(6)?;
        let value = reader.read_u16(order)?;
        return (1..=8).contains(&value).then_some(value as u8);
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exif_app1(value: u16, order: ByteOrder) -> Vec<u8> {
        let bytes = |value: u16| match order {
            ByteOrder::Big => value.to_be_bytes(),
            ByteOrder::Little => value.to_le_bytes(),
        };
        let mut segment = Vec::new();
        segment.extend_from_slice(&[0xff, 0xe1]);
        segment.extend_from_slice(&[0x00, 0x22]);
        segment.extend_from_slice(b"Exif\0\0");
        segment.extend_from_slice(match order {
            ByteOrder::Big => b"MM",
            ByteOrder::Little => b"II",
        });
        segment.extend_from_slice(&bytes(0x2a));
        segment.extend_from_slice(&match order {
            ByteOrder::Big => 8u32.to_be_bytes(),
            ByteOrder::Little => 8u32.to_le_bytes(),
        });
        segment.extend_from_slice(&bytes(1)); // number of tags
        segment.extend_from_slice(&bytes(0x0112)); // tag
        segment.extend_from_slice(&bytes(3)); // type SHORT
        segment.extend_from_slice(&match order {
            ByteOrder::Big => 1u32.to_be_bytes(),
            ByteOrder::Little => 1u32.to_le_bytes(),
        });
        let value_bytes = bytes(value);
        // The SHORT value is left-justified in the 4-byte value/offset field.
        segment.extend_from_slice(&value_bytes);
        segment.extend_from_slice(&[0, 0]);
        segment.extend_from_slice(&[0, 0, 0, 0]); // next IFD
        segment
    }

    /// A minimal JPEG: SOI + APP0 (16-byte segment) + `segment` + SOS bytes.
    fn jpeg_with(segment: &[u8]) -> Vec<u8> {
        let mut jpeg = vec![0xff, 0xd8];
        jpeg.extend_from_slice(&[0xff, 0xe0, 0x00, 0x04, 0x00, 0x00]);
        jpeg.extend_from_slice(segment);
        jpeg.extend_from_slice(&[0xff, 0xda, 0x00, 0x02]);
        jpeg
    }

    #[test]
    fn reads_all_eight_orientations_in_both_byte_orders() {
        for order in [ByteOrder::Little, ByteOrder::Big] {
            for value in 1..=8u16 {
                let jpeg = jpeg_with(&exif_app1(value, order));
                assert_eq!(jpeg_orientation(&jpeg), Some(value as u8));
            }
        }
    }

    #[test]
    fn rejects_out_of_range_and_missing_values() {
        for value in [0u16, 9, 0xffff] {
            let jpeg = jpeg_with(&exif_app1(value, ByteOrder::Little));
            assert_eq!(jpeg_orientation(&jpeg), None, "value {value}");
        }
        assert_eq!(jpeg_orientation(b"not a jpeg"), None);
        assert_eq!(jpeg_orientation(&[]), None);
        assert_eq!(jpeg_orientation(&[0xff, 0xd8]), None);
    }

    #[test]
    fn only_the_first_app1_segment_is_inspected() {
        // Go breaks out of the marker loop on the first APP1, then checks the
        // header. An XMP APP1 therefore hides a later EXIF APP1.
        let xmp = {
            let payload = b"http://ns.adobe.com/xap/1.0/\0<x:xmpmeta/>";
            let mut segment = vec![0xff, 0xe1];
            segment.extend_from_slice(&(payload.len() as u16 + 2).to_be_bytes());
            segment.extend_from_slice(payload);
            segment
        };
        let mut jpeg = jpeg_with(&xmp);
        jpeg.extend_from_slice(&exif_app1(6, ByteOrder::Little));
        jpeg.extend_from_slice(&[0xff, 0xda, 0x00, 0x02]);
        assert_eq!(jpeg_orientation(&jpeg), None);

        // The EXIF segment alone is still read.
        let jpeg = jpeg_with(&exif_app1(6, ByteOrder::Little));
        assert_eq!(jpeg_orientation(&jpeg), Some(6));
    }

    #[test]
    fn skips_non_orientation_tags_before_the_tag() {
        let mut segment = Vec::new();
        segment.extend_from_slice(&[0xff, 0xe1, 0x00, 0x2e]);
        segment.extend_from_slice(b"Exif\0\0II");
        segment.extend_from_slice(&0x2au16.to_le_bytes());
        segment.extend_from_slice(&8u32.to_le_bytes());
        segment.extend_from_slice(&2u16.to_le_bytes());
        // Make (0x010f), ASCII, 4 bytes, inline "abc\0".
        segment.extend_from_slice(&0x010fu16.to_le_bytes());
        segment.extend_from_slice(&2u16.to_le_bytes());
        segment.extend_from_slice(&4u32.to_le_bytes());
        segment.extend_from_slice(b"abc\0");
        // Orientation = 7.
        segment.extend_from_slice(&0x0112u16.to_le_bytes());
        segment.extend_from_slice(&3u16.to_le_bytes());
        segment.extend_from_slice(&1u32.to_le_bytes());
        segment.extend_from_slice(&7u16.to_le_bytes());
        segment.extend_from_slice(&[0, 0]);
        segment.extend_from_slice(&[0, 0, 0, 0]);
        let jpeg = jpeg_with(&segment);
        assert_eq!(jpeg_orientation(&jpeg), Some(7));
    }

    #[test]
    fn treats_malformed_structures_as_unspecified() {
        // Invalid byte order mark (first byte of the TIFF header).
        let mut jpeg = jpeg_with(&exif_app1(6, ByteOrder::Little));
        jpeg[18] = b'X';
        assert_eq!(jpeg_orientation(&jpeg), None);

        // First-IFD offset smaller than 8.
        let mut segment = exif_app1(6, ByteOrder::Little);
        segment[14..18].copy_from_slice(&4u32.to_le_bytes());
        assert_eq!(jpeg_orientation(&jpeg_with(&segment)), None);

        // Truncated after the EXIF header.
        let jpeg = jpeg_with(&exif_app1(6, ByteOrder::Little));
        assert_eq!(jpeg_orientation(&jpeg[..16]), None);

        // APP1 with a declared length below 2 and no EXIF payload: Go breaks
        // on the marker before checking the length, so this is "unspecified".
        let mut jpeg = vec![0xff, 0xd8];
        jpeg.extend_from_slice(&[0xff, 0xe1, 0x00, 0x00]);
        assert_eq!(jpeg_orientation(&jpeg), None);
    }

    #[test]
    fn skips_other_jpeg_segments_before_app1() {
        let mut jpeg = vec![0xff, 0xd8];
        // APP0 with a 2-byte payload, then a zero-length COM segment.
        jpeg.extend_from_slice(&[0xff, 0xe0, 0x00, 0x04, 0x00, 0x00]);
        jpeg.extend_from_slice(&[0xff, 0xfe, 0x00, 0x02]);
        jpeg.extend_from_slice(&exif_app1(4, ByteOrder::Big));
        jpeg.extend_from_slice(&[0xff, 0xda, 0x00, 0x02]);
        assert_eq!(jpeg_orientation(&jpeg), Some(4));
    }
}
