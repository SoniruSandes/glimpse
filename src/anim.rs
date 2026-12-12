//! Is a GIF / PNG / WebP an animation? (Those are played like a video, in a window with the picture's shape.)

use std::{
    fs::File,
    io::{BufReader, Read, Seek, SeekFrom},
    path::Path,
};

pub fn is_animated(path: &Path, ext: &str) -> bool {
    let Ok(file) = File::open(path) else { return false };
    let mut r = BufReader::new(file);
    let found = match ext {
        "gif" => gif_frames(&mut r) > 1,
        "png" | "apng" => png_animated(&mut r),
        "webp" => webp_animated(&mut r),
        _ => false,
    };
    found
}

fn skip_sub_blocks<R: Read + Seek>(r: &mut R) -> Option<()> {
    loop {
        let mut n = [0u8; 1];
        r.read_exact(&mut n).ok()?;
        if n[0] == 0 {
            return Some(());
        }
        r.seek(SeekFrom::Current(n[0] as i64)).ok()?;
    }
}

/// Number of picture frames (stops counting at 2).
fn gif_frames<R: Read + Seek>(r: &mut R) -> u32 {
    let mut head = [0u8; 13];
    if r.read_exact(&mut head).is_err() || &head[..3] != b"GIF" {
        return 0;
    }
    if head[10] & 0x80 != 0 {
        let size = 3i64 * (1i64 << ((head[10] & 7) + 1));
        if r.seek(SeekFrom::Current(size)).is_err() {
            return 0;
        }
    }
    let mut frames = 0;
    loop {
        let mut b = [0u8; 1];
        if r.read_exact(&mut b).is_err() {
            return frames;
        }
        match b[0] {
            0x21 => {
                // extension: label, then data blocks
                if r.read_exact(&mut b).is_err() || skip_sub_blocks(r).is_none() {
                    return frames;
                }
            }
            0x2C => {
                let mut d = [0u8; 9];
                if r.read_exact(&mut d).is_err() {
                    return frames;
                }
                if d[8] & 0x80 != 0 {
                    let size = 3i64 * (1i64 << ((d[8] & 7) + 1));
                    if r.seek(SeekFrom::Current(size)).is_err() {
                        return frames;
                    }
                }
                // LZW minimum code size, then the data
                if r.seek(SeekFrom::Current(1)).is_err() || skip_sub_blocks(r).is_none() {
                    return frames;
                }
                frames += 1;
                if frames > 1 {
                    return frames;
                }
            }
            _ => return frames, // trailer (0x3B) or garbage
        }
    }
}

/// An "acTL" chunk before the first picture data.
fn png_animated<R: Read + Seek>(r: &mut R) -> bool {
    let mut sig = [0u8; 8];
    if r.read_exact(&mut sig).is_err() || sig != [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return false;
    }
    for _ in 0..64 {
        let mut h = [0u8; 8];
        if r.read_exact(&mut h).is_err() {
            return false;
        }
        let len = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as i64;
        match &h[4..8] {
            b"acTL" => return true,
            b"IDAT" | b"IEND" => return false,
            _ => {}
        }
        if r.seek(SeekFrom::Current(len + 4)).is_err() {
            return false;
        }
    }
    false
}

/// A "VP8X" header with the animation flag.
fn webp_animated<R: Read>(r: &mut R) -> bool {
    let mut h = [0u8; 21];
    if r.read_exact(&mut h).is_err() {
        return false;
    }
    &h[..4] == b"RIFF" && &h[8..12] == b"WEBP" && &h[12..16] == b"VP8X" && h[20] & 0x02 != 0
}
