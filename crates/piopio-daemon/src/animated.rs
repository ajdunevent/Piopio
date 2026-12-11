//! Whether a picture moves: a GIF with more than one frame, an APNG, or
//! an animated WebP. Shared by the daemon and the window (included by
//! path), so both agree.
//!
//! A GIF is walked block by block, skipping each frame's data, until a
//! second frame turns up: a real-world GIF's first frame alone is often
//! larger than any fixed amount read from its start, and counting marker
//! bytes in pixel data could find frames that aren't there.

use std::io::{BufRead, BufReader, Read, Seek};

/// Whether the picture `reader` holds moves. Reads no more than it needs.
pub fn is_animated(reader: impl Read + Seek) -> bool {
    let mut r = BufReader::new(reader);
    let Ok(head) = r.fill_buf() else {
        return false;
    };
    if head.starts_with(b"GIF8") {
        return gif_has_two_frames(&mut r).unwrap_or(false);
    }
    if head.starts_with(b"\x89PNG") {
        return apng(&mut r).unwrap_or(false);
    }
    if head.len() > 20 && &head[..4] == b"RIFF" && &head[8..16] == b"WEBPVP8X" {
        // The extended header's animation flag.
        return head[20] & 0x02 != 0;
    }
    false
}

fn byte(r: &mut impl Read) -> std::io::Result<u8> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}

fn skip<R: Read + Seek>(r: &mut BufReader<R>, n: i64) -> std::io::Result<()> {
    r.seek_relative(n)
}

/// Skips a run of data sub-blocks, up to the empty one that ends it.
fn skip_sub_blocks<R: Read + Seek>(r: &mut BufReader<R>) -> std::io::Result<()> {
    loop {
        match byte(r)? {
            0 => return Ok(()),
            n => skip(r, n as i64)?,
        }
    }
}

fn gif_has_two_frames<R: Read + Seek>(r: &mut BufReader<R>) -> std::io::Result<bool> {
    // Header, then the logical screen descriptor.
    let mut screen = [0u8; 13];
    r.read_exact(&mut screen)?;
    let packed = screen[10];
    if packed & 0x80 != 0 {
        skip(r, 3 << ((packed & 0x07) + 1))?;
    }
    let mut frames = 0;
    loop {
        match byte(r)? {
            // An image: a frame.
            0x2C => {
                frames += 1;
                if frames > 1 {
                    return Ok(true);
                }
                let mut descriptor = [0u8; 9];
                r.read_exact(&mut descriptor)?;
                let packed = descriptor[8];
                if packed & 0x80 != 0 {
                    skip(r, 3 << ((packed & 0x07) + 1))?;
                }
                // LZW minimum code size, then the image data.
                byte(r)?;
                skip_sub_blocks(r)?;
            }
            // An extension: its label, then its data.
            0x21 => {
                byte(r)?;
                skip_sub_blocks(r)?;
            }
            // The trailer, or not a GIF after all.
            _ => return Ok(false),
        }
    }
}

/// An APNG says so (acTL) before its image data (IDAT).
fn apng<R: Read + Seek>(r: &mut BufReader<R>) -> std::io::Result<bool> {
    skip(r, 8)?;
    loop {
        let mut chunk = [0u8; 8];
        r.read_exact(&mut chunk)?;
        let length = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as i64;
        match &chunk[4..8] {
            b"acTL" => return Ok(true),
            b"IDAT" | b"IEND" => return Ok(false),
            // Its data and CRC.
            _ => skip(r, length + 4)?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// A GIF of `frames` frames of `w`×`h`, each's data `data` bytes long
    /// (in sub-blocks of 255), as a camera roll's GIF might be.
    fn gif(frames: usize, w: u16, h: u16, data: usize) -> Vec<u8> {
        let mut g = b"GIF89a".to_vec();
        g.extend(w.to_le_bytes());
        g.extend(h.to_le_bytes());
        // A global color table of 2 colors.
        g.extend([0x80, 0, 0]);
        g.extend([0, 0, 0, 255, 255, 255]);
        // Looping (NETSCAPE2.0).
        g.extend([0x21, 0xFF, 11]);
        g.extend(b"NETSCAPE2.0");
        g.extend([3, 1, 0, 0, 0]);
        for _ in 0..frames {
            // Graphic control extension.
            g.extend([0x21, 0xF9, 4, 0, 10, 0, 0, 0]);
            g.push(0x2C);
            g.extend([0, 0, 0, 0]);
            g.extend(w.to_le_bytes());
            g.extend(h.to_le_bytes());
            g.push(0);
            g.push(2);
            let mut left = data;
            while left > 0 {
                let n = left.min(255);
                g.push(n as u8);
                // Bytes that look like a graphic control extension's start.
                g.extend(std::iter::repeat_n(0x21, n));
                left -= n;
            }
            g.push(0);
        }
        g.push(0x3B);
        g
    }

    #[test]
    fn gifs() {
        // A second frame well past the first 64 KB.
        assert!(is_animated(Cursor::new(gif(3, 400, 300, 200_000))));
        assert!(!is_animated(Cursor::new(gif(1, 400, 300, 200_000))));
        assert!(is_animated(Cursor::new(gif(2, 4, 4, 10))));
        // Cut short: not known to move.
        let mut cut = gif(2, 400, 300, 200_000);
        cut.truncate(1000);
        assert!(!is_animated(Cursor::new(cut)));
    }

    #[test]
    fn others() {
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend([0, 0, 0, 13]);
        png.extend(b"IHDR");
        png.extend([0; 13 + 4]);
        let mut apng = png.clone();
        apng.extend([0, 0, 0, 8]);
        apng.extend(b"acTL");
        let mut still = png;
        still.extend([0, 0, 0, 0]);
        still.extend(b"IDAT");
        assert!(is_animated(Cursor::new(apng)));
        assert!(!is_animated(Cursor::new(still)));
        assert!(!is_animated(Cursor::new(b"not a picture".to_vec())));
        let mut webp = b"RIFF\0\0\0\0WEBPVP8X\0\0\0\0".to_vec();
        webp.push(0x02);
        webp.extend_from_slice(&[0; 8]);
        assert!(is_animated(Cursor::new(webp)));
    }
}
