//! A tiny BMP reader and writer, just enough for the shared clipboard.
//!
//! The clipboard agent moves pictures as BMP files, the one raster format
//! both the Windows and the Linux agents understand. The host clipboard,
//! through `arboard`, deals in raw RGBA instead, so here we translate.
//!
//! We write a plain 24-bit, bottom-up, uncompressed bitmap, and we read
//! back the uncompressed 24- and 32-bit ones that the agents send. Pictures
//! on a clipboard are opaque, so the alpha channel is not carried across.

const FILE_HEADER: usize = 14;
const INFO_HEADER: usize = 40;

fn u16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().unwrap()))
}

fn i32(b: &[u8], at: usize) -> Option<i32> {
    Some(i32::from_le_bytes(b.get(at..at + 4)?.try_into().unwrap()))
}

fn u32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().unwrap()))
}

/// Turns RGBA pixels (row by row, top to bottom) into the bytes of a 24-bit
/// BMP file.
pub fn encode(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let (w, h) = (width as usize, height as usize);
    debug_assert_eq!(rgba.len(), w * h * 4);
    let stride = (w * 3 + 3) & !3;
    let data = stride * h;
    let size = FILE_HEADER + INFO_HEADER + data;
    let mut b = Vec::with_capacity(size);
    // File header.
    b.extend_from_slice(b"BM");
    b.extend_from_slice(&(size as u32).to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes()); // reserved
    b.extend_from_slice(&((FILE_HEADER + INFO_HEADER) as u32).to_le_bytes());
    // Info header.
    b.extend_from_slice(&(INFO_HEADER as u32).to_le_bytes());
    b.extend_from_slice(&(width as i32).to_le_bytes());
    b.extend_from_slice(&(height as i32).to_le_bytes()); // positive: bottom-up
    b.extend_from_slice(&1u16.to_le_bytes()); // planes
    b.extend_from_slice(&24u16.to_le_bytes()); // bits per pixel
    b.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    b.extend_from_slice(&(data as u32).to_le_bytes());
    b.extend_from_slice(&2835i32.to_le_bytes()); // 72 dpi across
    b.extend_from_slice(&2835i32.to_le_bytes()); // 72 dpi down
    b.extend_from_slice(&0u32.to_le_bytes()); // colours used
    b.extend_from_slice(&0u32.to_le_bytes()); // colours important
                                              // Pixels, from the bottom row up, as blue-green-red with padding.
    for y in (0..h).rev() {
        let row = &rgba[y * w * 4..(y + 1) * w * 4];
        for px in row.chunks_exact(4) {
            b.push(px[2]);
            b.push(px[1]);
            b.push(px[0]);
        }
        b.resize(b.len() + (stride - w * 3), 0);
    }
    b
}

/// Reads an uncompressed 24- or 32-bit BMP file into RGBA pixels (row by
/// row, top to bottom), with width and height. Returns `None` for anything
/// else, or for a file too short for what its header promises.
pub fn decode(b: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if b.get(0..2)? != b"BM" {
        return None;
    }
    let offset = u32(b, 10)? as usize;
    let width = i32(b, 18)?;
    let height = i32(b, 22)?;
    let bits = u16(b, 28)?;
    let compression = u32(b, 30)?;
    // BI_RGB, or BI_BITFIELDS which 32-bit images use for plain BGRA too.
    if !(compression == 0 || (compression == 3 && bits == 32)) {
        return None;
    }
    if width <= 0 || height == 0 || !(bits == 24 || bits == 32) {
        return None;
    }
    let w = width as usize;
    let top_down = height < 0;
    let h = height.unsigned_abs() as usize;
    // Guard against a width or height that would overflow a size.
    let bytes = w.checked_mul(bits as usize / 8)?;
    let stride = (bytes + 3) & !3;
    let needed = offset.checked_add(stride.checked_mul(h)?)?;
    if b.len() < needed {
        return None;
    }
    let step = bits as usize / 8;
    let mut rgba = vec![0u8; w * h * 4];
    for y in 0..h {
        let src = if top_down { y } else { h - 1 - y };
        let row = &b[offset + src * stride..];
        let out = &mut rgba[y * w * 4..];
        for x in 0..w {
            let p = &row[x * step..];
            let o = x * 4;
            out[o] = p[2]; // red
            out[o + 1] = p[1]; // green
            out[o + 2] = p[0]; // blue
            out[o + 3] = 255; // opaque
        }
    }
    Some((w as u32, h as u32, rgba))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_survives_the_round_trip() {
        // Two by two, with four different colours.
        let rgba = vec![
            10, 20, 30, 255, // top-left
            40, 50, 60, 255, // top-right
            70, 80, 90, 255, // bottom-left
            100, 110, 120, 255, // bottom-right
        ];
        let bmp = encode(2, 2, &rgba);
        assert_eq!(&bmp[0..2], b"BM");
        let (w, h, back) = decode(&bmp).unwrap();
        assert_eq!((w, h), (2, 2));
        assert_eq!(back, rgba);
    }

    #[test]
    fn padding_of_odd_widths_is_handled() {
        // Three pixels a row: 9 bytes, padded to 12.
        let rgba: Vec<u8> = (0..3 * 4).map(|i| i as u8).collect();
        let (w, h, back) = decode(&encode(3, 1, &rgba)).unwrap();
        assert_eq!((w, h), (3, 1));
        // The alpha is forced opaque, the colours are kept.
        for x in 0..3 {
            assert_eq!(back[x * 4..x * 4 + 3], rgba[x * 4..x * 4 + 3]);
            assert_eq!(back[x * 4 + 3], 255);
        }
    }

    #[test]
    fn a_top_down_thirty_two_bit_bitmap_reads() {
        // One red pixel, top-down (negative height), 32-bit BGRA.
        let mut b = Vec::new();
        b.extend_from_slice(b"BM");
        b.extend_from_slice(&(FILE_HEADER as u32 + INFO_HEADER as u32 + 4).to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&((FILE_HEADER + INFO_HEADER) as u32).to_le_bytes());
        b.extend_from_slice(&(INFO_HEADER as u32).to_le_bytes());
        b.extend_from_slice(&1i32.to_le_bytes());
        b.extend_from_slice(&(-1i32).to_le_bytes()); // top-down
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&32u16.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&4u32.to_le_bytes());
        b.extend_from_slice(&[0; 16]);
        b.extend_from_slice(&[0, 0, 255, 0]); // B G R X
        let (w, h, rgba) = decode(&b).unwrap();
        assert_eq!((w, h), (1, 1));
        assert_eq!(rgba, vec![255, 0, 0, 255]);
    }

    #[test]
    fn rubbish_is_refused() {
        assert!(decode(b"not a bitmap").is_none());
        assert!(decode(b"").is_none());
        // Claims a size far beyond the bytes present.
        let mut bmp = encode(1, 1, &[1, 2, 3, 4]);
        bmp[18..22].copy_from_slice(&10_000i32.to_le_bytes());
        assert!(decode(&bmp).is_none());
    }
}
