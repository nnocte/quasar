use base64::{engine::general_purpose::STANDARD, Engine as _};
use std::io::Read;

#[derive(Debug, Clone, PartialEq)]
pub enum CursorImageData {
    Png(Vec<u8>),
    Rgba { width: u32, height: u32, pixels: Vec<u8> },
}

#[derive(Debug, Clone, PartialEq)]
pub struct CursorImage {
    pub hotspot_x: u32,
    pub hotspot_y: u32,
    pub width: u32,
    pub height: u32,
    pub data: CursorImageData,
}

pub fn inflate_cursor_resource(resource_b64: &str) -> Option<Vec<u8>> {
    let compressed = STANDARD.decode(resource_b64.trim()).ok()?;
    if compressed.is_empty() {
        return None;
    }
    if compressed.starts_with(&[0x1f, 0x8b]) {
        let mut out = Vec::with_capacity(compressed.len().saturating_mul(2));
        if flate2::read::GzDecoder::new(&compressed[..]).read_to_end(&mut out).is_ok() && !out.is_empty() {
            return Some(out);
        }
    }
    for mode in 0..3 {
        let mut out = Vec::with_capacity(compressed.len().saturating_mul(2));
        let ok = match mode {
            0 => flate2::read::ZlibDecoder::new(&compressed[..]).read_to_end(&mut out).is_ok(),
            1 => flate2::read::GzDecoder::new(&compressed[..]).read_to_end(&mut out).is_ok(),
            _ => flate2::read::DeflateDecoder::new(&compressed[..]).read_to_end(&mut out).is_ok(),
        };
        if ok && !out.is_empty() {
            return Some(out);
        }
    }
    None
}

pub fn decode_cursor_bytes(resource: &str, zipped: bool) -> Option<Vec<u8>> {
    let trimmed = resource.trim();
    if trimmed.is_empty() {
        return None;
    }
    if zipped {
        inflate_cursor_resource(trimmed)
    } else {
        STANDARD.decode(trimmed).ok()
    }
}

fn u16le(b: &[u8], off: usize) -> Option<u16> {
    b.get(off..off + 2).map(|s| u16::from_le_bytes([s[0], s[1]]))
}

fn u32le(b: &[u8], off: usize) -> Option<u32> {
    b.get(off..off + 4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn i32le(b: &[u8], off: usize) -> Option<i32> {
    b.get(off..off + 4).map(|s| i32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

pub fn parse_cursor(data: &[u8]) -> Option<CursorImage> {
    if u16le(data, 0)? != 0 {
        return None;
    }
    let kind = u16le(data, 2)?;
    let count = u16le(data, 4)? as usize;
    if (kind != 1 && kind != 2) || count == 0 {
        return None;
    }
    let mut png_entry: Option<(usize, usize, u32, u32, u32, u32)> = None;
    let mut dib_entry: Option<(usize, usize, u32, u32, u32, u32)> = None;

    for i in 0..count {
        let base = 6usize.checked_add(i.checked_mul(16)?)?;
        let w_byte = *data.get(base)?;
        let h_byte = *data.get(base + 1)?;
        let width = if w_byte == 0 { 256 } else { w_byte as u32 };
        let height = if h_byte == 0 { 256 } else { h_byte as u32 };
        let (hotspot_x, hotspot_y) = if kind == 2 {
            (
                (u16le(data, base + 4)? as u32).min(width.saturating_sub(1)),
                (u16le(data, base + 6)? as u32).min(height.saturating_sub(1)),
            )
        } else {
            (0, 0)
        };
        let size = u32le(data, base + 8)? as usize;
        let offset = u32le(data, base + 12)? as usize;
        let end = offset.checked_add(size)?;
        if size == 0 || end > data.len() {
            continue;
        }
        let payload = &data[offset..end];
        if payload.starts_with(b"\x89PNG\r\n\x1a\n") || payload.starts_with(b"\x89PNG") {
            let cand = (offset, size, width, height, hotspot_x, hotspot_y);
            if png_entry.is_none() || width * height > png_entry.map(|e| e.2 * e.3).unwrap_or(0) {
                png_entry = Some(cand);
            }
        } else if dib_entry.is_none() {
            dib_entry = Some((offset, size, width, height, hotspot_x, hotspot_y));
        }
    }

    if let Some((offset, size, width, height, hx, hy)) = png_entry {
        return Some(CursorImage {
            hotspot_x: hx,
            hotspot_y: hy,
            width,
            height,
            data: CursorImageData::Png(data[offset..offset + size].to_vec()),
        });
    }
    let (offset, size, dir_w, dir_h, hx, hy) = dib_entry?;
    let (width, height, pixels) = decode_dib(&data[offset..offset + size], dir_w, dir_h)?;
    Some(CursorImage {
        hotspot_x: hx.min(width.saturating_sub(1)),
        hotspot_y: hy.min(height.saturating_sub(1)),
        width,
        height,
        data: CursorImageData::Rgba { width, height, pixels },
    })
}

fn mask_bit(mask: Option<&[u8]>, stride: usize, row: usize, col: usize) -> bool {
    let Some(m) = mask else { return false };
    let Some(&byte) = m.get(row * stride + col / 8) else { return false };
    ((byte >> (7 - (col % 8))) & 1) == 1
}

fn decode_dib(dib: &[u8], dir_width: u32, dir_height: u32) -> Option<(u32, u32, Vec<u8>)> {
    if dib.len() < 40 {
        return None;
    }
    let header_size = u32le(dib, 0)? as usize;
    if header_size < 40 || header_size > dib.len() {
        return None;
    }
    let bi_width = i32le(dib, 4)?;
    let bi_height = i32le(dib, 8)?;
    let bit_count = u16le(dib, 14)? as usize;
    let compression = u32le(dib, 16)?;
    let clr_used = u32le(dib, 32)? as usize;
    if compression != 0 && !(compression == 3 && bit_count == 32) {
        return None;
    }

    let width = if bi_width > 0 { bi_width as u32 } else { dir_width };
    let top_down = bi_height < 0;
    let abs_h = bi_height.unsigned_abs();
    let height = if dir_height > 0 && abs_h >= dir_height {
        dir_height
    } else {
        abs_h / 2
    };
    if width == 0 || height == 0 || width > 1024 || height > 1024 {
        return None;
    }

    let palette_entries = match bit_count {
        1 => if clr_used == 0 { 2 } else { clr_used.min(2) },
        4 => if clr_used == 0 { 16 } else { clr_used.min(16) },
        8 => if clr_used == 0 { 256 } else { clr_used.min(256) },
        24 | 32 => clr_used,
        _ => return None,
    };
    let extra_masks = if compression == 3 && header_size == 40 { 12usize } else { 0usize };
    let palette_start = header_size.checked_add(extra_masks)?;
    let palette_bytes = palette_entries.checked_mul(4)?;
    let xor_start = palette_start.checked_add(palette_bytes)?;
    let palette = dib.get(palette_start..xor_start)?;

    let xor_row_stride = (width as usize * bit_count).div_ceil(32) * 4;
    let xor_len = xor_row_stride.checked_mul(height as usize)?;
    let xor = dib.get(xor_start..xor_start.checked_add(xor_len)?)?;

    let and_start = xor_start + xor_len;
    let and_row_stride = (width as usize).div_ceil(32) * 4;
    let and_len = and_row_stride.saturating_mul(height as usize);
    let and = if and_start + and_len <= dib.len() {
        Some(&dib[and_start..and_start + and_len])
    } else {
        None
    };

    let has_alpha_channel = if bit_count == 32 {
        (0..height as usize).any(|r| {
            let row_base = r * xor_row_stride;
            (0..width as usize).any(|c| xor[row_base + c * 4 + 3] != 0)
        })
    } else {
        false
    };

    let mut rgba = vec![0u8; (width * height * 4) as usize];
    for row in 0..height as usize {
        let src_row = if top_down { row } else { height as usize - 1 - row };
        for col in 0..width as usize {
            let d = (row * width as usize + col) * 4;
            match bit_count {
                32 => {
                    let s = src_row * xor_row_stride + col * 4;
                    rgba[d] = xor[s + 2];
                    rgba[d + 1] = xor[s + 1];
                    rgba[d + 2] = xor[s];
                    rgba[d + 3] = if has_alpha_channel {
                        xor[s + 3]
                    } else if mask_bit(and, and_row_stride, src_row, col) {
                        0
                    } else {
                        255
                    };
                }
                24 => {
                    let s = src_row * xor_row_stride + col * 3;
                    rgba[d] = xor[s + 2];
                    rgba[d + 1] = xor[s + 1];
                    rgba[d + 2] = xor[s];
                    rgba[d + 3] = if mask_bit(and, and_row_stride, src_row, col) { 0 } else { 255 };
                }
                8 => {
                    let idx = xor[src_row * xor_row_stride + col] as usize;
                    let p = idx * 4;
                    if p + 3 < palette.len() {
                        rgba[d] = palette[p + 2];
                        rgba[d + 1] = palette[p + 1];
                        rgba[d + 2] = palette[p];
                    }
                    rgba[d + 3] = if mask_bit(and, and_row_stride, src_row, col) { 0 } else { 255 };
                }
                4 => {
                    let byte = xor[src_row * xor_row_stride + col / 2];
                    let idx = if col % 2 == 0 { (byte >> 4) as usize } else { (byte & 0x0F) as usize };
                    let p = idx * 4;
                    if p + 3 < palette.len() {
                        rgba[d] = palette[p + 2];
                        rgba[d + 1] = palette[p + 1];
                        rgba[d + 2] = palette[p];
                    }
                    rgba[d + 3] = if mask_bit(and, and_row_stride, src_row, col) { 0 } else { 255 };
                }
                1 => {
                    let xor_bit = ((xor[src_row * xor_row_stride + col / 8] >> (7 - (col % 8))) & 1) == 1;
                    let and_bit = mask_bit(and, and_row_stride, src_row, col);
                    match (and_bit, xor_bit) {
                        (true, false) => {
                            rgba[d + 3] = 0;
                        }
                        (true, true) => {
                            rgba[d] = 255;
                            rgba[d + 1] = 255;
                            rgba[d + 2] = 255;
                            rgba[d + 3] = 192;
                        }
                        (false, idx_bit) => {
                            let idx = usize::from(idx_bit);
                            let p = idx * 4;
                            if p + 3 < palette.len() {
                                rgba[d] = palette[p + 2];
                                rgba[d + 1] = palette[p + 1];
                                rgba[d + 2] = palette[p];
                            } else if idx_bit {
                                rgba[d] = 255;
                                rgba[d + 1] = 255;
                                rgba[d + 2] = 255;
                            }
                            rgba[d + 3] = 255;
                        }
                    }
                }
                _ => return None,
            }
        }
    }
    Some((width, height, rgba))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn make_cur_png() -> Vec<u8> {
        let png = b"\x89PNG\r\n\x1a\nfakepayload";
        let mut data = Vec::new();
        data.extend(0u16.to_le_bytes());
        data.extend(2u16.to_le_bytes());
        data.extend(1u16.to_le_bytes());
        data.push(32);
        data.push(32);
        data.push(0);
        data.push(0);
        data.extend(3u16.to_le_bytes());
        data.extend(5u16.to_le_bytes());
        data.extend((png.len() as u32).to_le_bytes());
        data.extend(22u32.to_le_bytes());
        data.extend(png);
        data
    }

    #[test]
    fn parse_png_cursor() {
        let img = parse_cursor(&make_cur_png()).expect("cursor");
        assert_eq!(img.width, 32);
        assert_eq!(img.hotspot_x, 3);
        assert_eq!(img.hotspot_y, 5);
        match img.data {
            CursorImageData::Png(p) => assert!(p.starts_with(b"\x89PNG")),
            _ => panic!("expected png"),
        }
    }

    #[test]
    fn ico_ignores_planes_and_bpp_as_hotspot() {
        let png = b"\x89PNG\r\n\x1a\nfakepayload";
        let mut data = Vec::new();
        data.extend(0u16.to_le_bytes());
        data.extend(1u16.to_le_bytes());
        data.extend(1u16.to_le_bytes());
        data.push(32);
        data.push(32);
        data.push(0);
        data.push(0);
        data.extend(1u16.to_le_bytes());
        data.extend(32u16.to_le_bytes());
        data.extend((png.len() as u32).to_le_bytes());
        data.extend(22u32.to_le_bytes());
        data.extend(png);
        let img = parse_cursor(&data).expect("ico");
        assert_eq!((img.hotspot_x, img.hotspot_y), (0, 0));
    }

    #[test]
    fn argb32_dib_preserves_transparent_background() {
        let mut dib = Vec::new();
        dib.extend(40u32.to_le_bytes());
        dib.extend(2i32.to_le_bytes());
        dib.extend(4i32.to_le_bytes());
        dib.extend(1u16.to_le_bytes());
        dib.extend(32u16.to_le_bytes());
        dib.extend([0u8; 24]);
        dib.extend([0, 0, 0, 0]);
        dib.extend([10, 20, 30, 200]);
        dib.extend([40, 50, 60, 255]);
        dib.extend([0, 0, 0, 0]);
        dib.extend([0u8; 8]);

        let mut cur = Vec::new();
        cur.extend(0u16.to_le_bytes());
        cur.extend(2u16.to_le_bytes());
        cur.extend(1u16.to_le_bytes());
        cur.extend([2u8, 2, 0, 0]);
        cur.extend(1u16.to_le_bytes());
        cur.extend(1u16.to_le_bytes());
        cur.extend((dib.len() as u32).to_le_bytes());
        cur.extend(22u32.to_le_bytes());
        cur.extend(dib);

        let img = parse_cursor(&cur).expect("argb dib");
        match img.data {
            CursorImageData::Rgba { pixels, .. } => {
                assert_eq!(&pixels[0..4], &[60, 50, 40, 255]);
                assert_eq!(pixels[7], 0);
                assert_eq!(pixels[11], 0);
                assert_eq!(&pixels[12..16], &[30, 20, 10, 200]);
            }
            _ => panic!("expected rgba"),
        }
    }

    #[test]
    fn zipped_resource_roundtrip() {
        let raw = make_cur_png();
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(&raw).unwrap();
        let compressed = enc.finish().unwrap();
        let b64 = STANDARD.encode(&compressed);
        assert_eq!(decode_cursor_bytes(&b64, true).as_deref(), Some(&raw[..]));
        assert_eq!(decode_cursor_bytes(&STANDARD.encode(&raw), false).as_deref(), Some(&raw[..]));

        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&raw).unwrap();
        let gz_b64 = STANDARD.encode(gz.finish().unwrap());
        assert_eq!(decode_cursor_bytes(&gz_b64, true).as_deref(), Some(&raw[..]));
    }
}
