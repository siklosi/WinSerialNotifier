// The product mark, drawn in code.
//
// WinSerialNotifier watches serial ports, so its mark is a **connector**: a
// rounded tile with a D-sub style slot cut through it. The same shape is used
// as the tray glyph (outlined, monochrome, theme aware) and here as the
// application icon (filled, coloured) for the window, the taskbar and the
// executable resource.
//
// This file has no dependencies on the rest of the crate: `build.rs` includes
// it to generate the `.ico` before the binary is linked, and `main.rs` uses it
// for the window icon. Everything is rasterised with 4×4 supersampling and
// returned as straight (non-premultiplied) RGBA.

/// Windows 11 accent blue for the tile.
const TILE: [u8; 3] = [0x0B, 0x6B, 0xCB];
/// The slot and pins, near-white so they read on the blue tile.
const INK: [u8; 3] = [0xF7, 0xFA, 0xFF];

/// Rasterise the application icon at `size` pixels, RGBA order.
pub fn render_app_icon_rgba(size: u32) -> Vec<u8> {
    const SAMPLES: u32 = 4;
    let mut pixels = vec![0u8; (size * size * 4) as usize];
    let side = size as f32;
    let step = 1.0 / SAMPLES as f32;

    for y in 0..size {
        for x in 0..size {
            let mut tile = 0.0f32;
            let mut slot = 0.0f32;
            let mut pins = 0.0f32;
            for sy in 0..SAMPLES {
                for sx in 0..SAMPLES {
                    let px = (x as f32 + (sx as f32 + 0.5) * step) / side;
                    let py = (y as f32 + (sy as f32 + 0.5) * step) / side;

                    if in_rounded_rect(px, py, 0.03, 0.03, 0.97, 0.97, 0.22) {
                        tile += 1.0;
                    }
                    // The connector slot: a horizontal bar with a notch either
                    // side, like the screws of a D-sub shell.
                    if in_rounded_rect(px, py, 0.24, 0.435, 0.76, 0.565, 0.06) {
                        slot += 1.0;
                    }
                    // Two pins above and below the slot.
                    if in_rounded_rect(px, py, 0.30, 0.30, 0.44, 0.40, 0.03)
                        || in_rounded_rect(px, py, 0.56, 0.30, 0.70, 0.40, 0.03)
                        || in_rounded_rect(px, py, 0.30, 0.62, 0.44, 0.72, 0.03)
                        || in_rounded_rect(px, py, 0.56, 0.62, 0.70, 0.72, 0.03)
                    {
                        pins += 1.0;
                    }
                }
            }
            let total = (SAMPLES * SAMPLES) as f32;
            let tile = tile / total;
            let ink = (slot.max(pins)) / total;
            if tile <= 0.0 {
                continue;
            }

            // Ink over tile; both are opaque, so the mix is a plain blend.
            let blend = |channel: usize| -> u8 {
                let base = f32::from(TILE[channel]);
                let over = base * (1.0 - ink) + f32::from(INK[channel]) * ink;
                over.round().clamp(0.0, 255.0) as u8
            };

            let index = ((y * size + x) * 4) as usize;
            pixels[index] = blend(0);
            pixels[index + 1] = blend(1);
            pixels[index + 2] = blend(2);
            pixels[index + 3] = (tile.clamp(0.0, 1.0) * 255.0).round() as u8;
        }
    }
    pixels
}

/// Signed test for a rounded rectangle in normalised coordinates.
fn in_rounded_rect(x: f32, y: f32, x0: f32, y0: f32, x1: f32, y1: f32, radius: f32) -> bool {
    let half_w = (x1 - x0) * 0.5;
    let half_h = (y1 - y0) * 0.5;
    let cx = x0 + half_w;
    let cy = y0 + half_h;
    let dx = (x - cx).abs() - (half_w - radius);
    let dy = (y - cy).abs() - (half_h - radius);
    let outside = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt();
    let inside = dx.max(dy).min(0.0);
    outside + inside - radius <= 0.0
}

/// Build a Windows `.ico` file containing one image per requested size.
///
/// Entries are 32-bit bottom-up DIBs with an AND mask, which every Windows
/// version understands; that is enough for Explorer, the taskbar and the
/// notification platform.
#[allow(dead_code)] // used by build.rs, which includes this file
pub fn render_ico(sizes: &[u32]) -> Vec<u8> {
    let mut images: Vec<(u32, Vec<u8>)> = sizes
        .iter()
        .map(|size| (*size, dib_for_icon(render_app_icon_rgba(*size), *size)))
        .collect();

    let count = images.len() as u16;
    let mut out: Vec<u8> = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // 1 = icon
    out.extend_from_slice(&count.to_le_bytes());

    let mut offset = 6 + 16 * images.len() as u32;
    for (size, data) in images.iter_mut() {
        // 256 is encoded as 0 in the directory.
        let dimension = if *size >= 256 { 0 } else { *size as u8 };
        out.push(dimension);
        out.push(dimension);
        out.push(0); // palette size
        out.push(0); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // colour planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += data.len() as u32;
    }

    for (_, data) in images {
        out.extend_from_slice(&data);
    }
    out
}

/// BITMAPINFOHEADER + XOR pixels + AND mask for one icon image.
#[allow(dead_code)] // used by build.rs, which includes this file
fn dib_for_icon(rgba: Vec<u8>, size: u32) -> Vec<u8> {
    let row_bytes = (size * 4) as usize;
    let mask_row_bytes = (size.div_ceil(32) * 4) as usize;
    let pixel_bytes = row_bytes * size as usize;
    let mask_bytes = mask_row_bytes * size as usize;
    let mut out = Vec::with_capacity(40 + pixel_bytes + mask_bytes);

    // BITMAPINFOHEADER: height is doubled because the mask follows the pixels.
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(size as i32).to_le_bytes());
    out.extend_from_slice(&((size as i32) * 2).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&((pixel_bytes + mask_bytes) as u32).to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());

    // XOR bitmap: BGRA, bottom-up.
    for y in (0..size).rev() {
        for x in 0..size {
            let index = ((y * size + x) * 4) as usize;
            out.push(rgba[index + 2]);
            out.push(rgba[index + 1]);
            out.push(rgba[index]);
            out.push(rgba[index + 3]);
        }
    }

    // AND mask: 1 marks a transparent pixel; alpha normally decides.
    for y in (0..size).rev() {
        let mut row = vec![0u8; mask_row_bytes];
        for x in 0..size {
            let alpha = rgba[((y * size + x) * 4 + 3) as usize];
            if alpha == 0 {
                let byte = (x / 8) as usize;
                let bit = 7 - (x % 8);
                row[byte] |= 1 << bit;
            }
        }
        out.extend_from_slice(&row);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_has_transparent_corners_and_solid_centre() {
        let pixels = render_app_icon_rgba(32);
        let alpha = |x: u32, y: u32| pixels[((y * 32 + x) * 4 + 3) as usize];
        assert_eq!(alpha(0, 0), 0);
        assert_eq!(alpha(31, 31), 0);
        assert!(alpha(16, 16) > 200);
    }

    #[test]
    fn ico_has_one_entry_per_size() {
        let ico = render_ico(&[16, 32, 48]);
        assert_eq!(&ico[0..4], &[0, 0, 1, 0]);
        assert_eq!(u16::from_le_bytes([ico[4], ico[5]]), 3);
        // Every entry points inside the file.
        for entry in 0..3 {
            let base = 6 + entry * 16;
            let bytes = u32::from_le_bytes([
                ico[base + 8],
                ico[base + 9],
                ico[base + 10],
                ico[base + 11],
            ]);
            let offset = u32::from_le_bytes([
                ico[base + 12],
                ico[base + 13],
                ico[base + 14],
                ico[base + 15],
            ]);
            assert!(bytes > 0);
            assert!((offset as usize) + bytes as usize <= ico.len());
        }
    }
}
