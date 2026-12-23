//! An image's width and height from its first bytes (Photo wall lays photos out at their real
//! proportions before any of them is decoded). JPEG honours the EXIF rotation phones write.

/// (width, height) as the image is meant to be seen, or None for anything it can't read.
pub(super) fn dims(path: &std::path::Path) -> Option<(u32, u32)> {
    use std::io::Read;
    let mut b = Vec::new();
    std::fs::File::open(path).ok()?.take(256 * 1024).read_to_end(&mut b).ok()?;
    parse(&b)
}

pub(super) fn parse(b: &[u8]) -> Option<(u32, u32)> {
    let be16 = |i: usize| b.get(i..i + 2).map(|s| u16::from_be_bytes([s[0], s[1]]) as u32);
    let le16 = |i: usize| b.get(i..i + 2).map(|s| u16::from_le_bytes([s[0], s[1]]) as u32);
    let be32 = |i: usize| b.get(i..i + 4).map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]));
    let le32 = |i: usize| b.get(i..i + 4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]));
    let le24 = |i: usize| b.get(i..i + 3).map(|s| s[0] as u32 | (s[1] as u32) << 8 | (s[2] as u32) << 16);
    let ok = |w: u32, h: u32| (w > 0 && h > 0).then_some((w, h));
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        return ok(be32(16)?, be32(20)?);
    }
    if b.starts_with(b"GIF8") {
        return ok(le16(6)?, le16(8)?);
    }
    if b.starts_with(b"BM") {
        return ok(le32(18)? as i32 as u32, (le32(22)? as i32).unsigned_abs());
    }
    if b.starts_with(b"RIFF") && b.get(8..12) == Some(b"WEBP") {
        return match b.get(12..16)? {
            b"VP8X" => ok(le24(24)? + 1, le24(27)? + 1),
            b"VP8 " => ok(le16(26)? & 0x3FFF, le16(28)? & 0x3FFF),
            b"VP8L" => {
                let v = le32(21)?;
                ok((v & 0x3FFF) + 1, ((v >> 14) & 0x3FFF) + 1)
            }
            _ => None,
        };
    }
    if b.starts_with(&[0xFF, 0xD8]) {
        let (mut i, mut turned) = (2, false);
        while i + 4 <= b.len() {
            if b[i] != 0xFF {
                return None;
            }
            let m = b[i + 1];
            let len = be16(i + 2)? as usize;
            if m == 0xE1 && b.get(i + 4..i + 10) == Some(b"Exif\0\0") {
                turned = matches!(exif_orientation(b.get(i + 10..i + 2 + len)?), Some(5..=8));
            }
            // A frame header: SOF0–SOF15 except DHT (C4), JPG (C8) and DAC (CC)
            if (0xC0..=0xCF).contains(&m) && !matches!(m, 0xC4 | 0xC8 | 0xCC) {
                let (h, w) = (be16(i + 5)?, be16(i + 7)?);
                return if turned { ok(h, w) } else { ok(w, h) };
            }
            i += 2 + len;
        }
    }
    None
}

/// The Orientation tag (0x0112) of an EXIF TIFF block.
fn exif_orientation(t: &[u8]) -> Option<u16> {
    let le = t.get(0..2)? == b"II";
    let u16_at = |i: usize| t.get(i..i + 2).map(|s| if le { u16::from_le_bytes([s[0], s[1]]) } else { u16::from_be_bytes([s[0], s[1]]) });
    let u32_at = |i: usize| t.get(i..i + 4).map(|s| if le { u32::from_le_bytes([s[0], s[1], s[2], s[3]]) } else { u32::from_be_bytes([s[0], s[1], s[2], s[3]]) });
    let ifd = u32_at(4)? as usize;
    let n = u16_at(ifd)? as usize;
    (0..n).map(|k| ifd + 2 + k * 12).find(|&e| u16_at(e) == Some(0x0112)).and_then(|e| u16_at(e + 8))
}

#[cfg(test)]
mod tests {
    use super::parse;

    fn be16(v: u16) -> [u8; 2] {
        v.to_be_bytes()
    }

    #[test]
    fn png() {
        let mut b = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        b.extend(640u32.to_be_bytes());
        b.extend(480u32.to_be_bytes());
        assert_eq!(parse(&b), Some((640, 480)));
    }

    #[test]
    fn gif_and_bmp() {
        let mut g = b"GIF89a".to_vec();
        g.extend(300u16.to_le_bytes());
        g.extend(200u16.to_le_bytes());
        assert_eq!(parse(&g), Some((300, 200)));
        let mut m = b"BM".to_vec();
        m.resize(18, 0);
        m.extend(800i32.to_le_bytes());
        m.extend((-600i32).to_le_bytes()); // top-down bitmaps store a negative height
        assert_eq!(parse(&m), Some((800, 600)));
    }

    #[test]
    fn webp() {
        let mut b = b"RIFF\0\0\0\0WEBPVP8X".to_vec();
        b.extend([0u8; 8]); // chunk size + flags
        b.extend(&(1919u32).to_le_bytes()[..3]); // width - 1, 24 bits
        b.extend(&(1079u32).to_le_bytes()[..3]); // height - 1
        assert_eq!(parse(&b), Some((1920, 1080)));
    }

    fn jpeg(orientation: Option<u16>, w: u16, h: u16) -> Vec<u8> {
        let mut b = vec![0xFF, 0xD8];
        if let Some(o) = orientation {
            // APP1 Exif, big-endian TIFF, IFD0 with one entry: Orientation
            let mut tiff = b"MM\0\x2a\0\0\0\x08".to_vec();
            tiff.extend(be16(1));
            tiff.extend(be16(0x0112));
            tiff.extend(be16(3));
            tiff.extend(1u32.to_be_bytes());
            tiff.extend(be16(o));
            tiff.extend([0, 0]);
            tiff.extend(0u32.to_be_bytes());
            let mut app = b"Exif\0\0".to_vec();
            app.extend(tiff);
            b.extend([0xFF, 0xE1]);
            b.extend(be16(app.len() as u16 + 2));
            b.extend(app);
        }
        b.extend([0xFF, 0xDB, 0x00, 0x04, 0, 0]); // a table to skip
        b.extend([0xFF, 0xC0, 0x00, 0x11, 0x08]);
        b.extend(be16(h));
        b.extend(be16(w));
        b.extend([3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
        b
    }

    #[test]
    fn jpeg_reads_its_frame_and_turns_with_the_phone() {
        assert_eq!(parse(&jpeg(None, 4032, 3024)), Some((4032, 3024)));
        assert_eq!(parse(&jpeg(Some(1), 4032, 3024)), Some((4032, 3024)));
        // Orientation 6: taken upright, stored sideways — shown 3024 wide, 4032 tall
        assert_eq!(parse(&jpeg(Some(6), 4032, 3024)), Some((3024, 4032)));
        assert_eq!(parse(&jpeg(Some(8), 4032, 3024)), Some((3024, 4032)));
    }

    #[test]
    fn junk_is_none() {
        assert_eq!(parse(b"hello"), None);
        assert_eq!(parse(&[0xFF, 0xD8, 0xFF]), None);
        assert_eq!(parse(&[]), None);
    }
}
