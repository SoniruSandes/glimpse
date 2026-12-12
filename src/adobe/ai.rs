//! Illustrator and EPS helpers.
//!
//! Illustrator files are PDFs inside when saved with "Create PDF Compatible File" (the default), and the app already
//! shows those. What is added here is for the other cases: EPS files from Illustrator carry a bitmap preview in a
//! small binary header ("DOS EPS": magic C5 D0 D3 C6), and any Illustrator file has an XMP thumbnail.

/// The TIFF preview of a DOS-EPS file, if it has one. (The WMF variant is not handled.)
pub fn dos_eps_tiff(data: &[u8]) -> Option<&[u8]> {
    if data.len() < 30 || data[..4] != [0xC5, 0xD0, 0xD3, 0xC6] {
        return None;
    }
    let le = |at: usize| u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]) as usize;
    let (off, len) = (le(20), le(24));
    if len == 0 {
        return None;
    }
    data.get(off..off.checked_add(len)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiff_preview() {
        let mut d = vec![0u8; 40];
        d[..4].copy_from_slice(&[0xC5, 0xD0, 0xD3, 0xC6]);
        d[20..24].copy_from_slice(&30u32.to_le_bytes());
        d[24..28].copy_from_slice(&4u32.to_le_bytes());
        d[30..34].copy_from_slice(b"II*\0");
        assert_eq!(dos_eps_tiff(&d), Some(&b"II*\0"[..]));
        assert_eq!(dos_eps_tiff(b"%!PS-Adobe-3.0 EPSF-3.0 xxxxxxxxxxxxxxxxxxxx"), None);
    }
}
