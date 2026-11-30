//! RGBA ↔ I420 pixel format conversion (BT.601, full range).
//!
//! Shared by the H.264 (openh264) and AV1 (rav1e/rav1d) codecs so both
//! sides of every codec use the exact same fixed-point math — a lossless
//! round trip is ±1 per channel.

/// Convert RGBA8 (4 bytes/px) into planar I420 (Y full-res; U, V quarter).
pub fn rgba_to_i420(rgba: &[u8], width: u32, height: u32) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let w = width as usize;
    let h = height as usize;
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let mut y = vec![0u8; w * h];
    let mut u = vec![128u8; cw * ch];
    let mut v = vec![128u8; cw * ch];

    for row in 0..h {
        for col in 0..w {
            let i = (row * w + col) * 4;
            let (r, g, b) = (rgba[i] as i32, rgba[i + 1] as i32, rgba[i + 2] as i32);
            // BT.601 full range, fixed-point, rounded (symmetric with
            // `i420_to_rgba` below so a lossless round trip is ±1).
            let yy = ((19_595 * r + 38_470 * g + 7_471 * b + 32_768) >> 16).clamp(0, 255);
            y[row * w + col] = yy as u8;
            if row.is_multiple_of(2) && col.is_multiple_of(2) {
                // Average the 2×2 block before subsampling chroma.
                let (mut rs, mut gs, mut bs, mut n) = (0i64, 0i64, 0i64, 0i64);
                for dy in [0, 1] {
                    for dx in [0, 1] {
                        let (r2, c2) = (row + dy, col + dx);
                        if r2 < h && c2 < w {
                            let j = (r2 * w + c2) * 4;
                            rs += rgba[j] as i64;
                            gs += rgba[j + 1] as i64;
                            bs += rgba[j + 2] as i64;
                            n += 1;
                        }
                    }
                }
                let (r, g, b) = ((rs / n) as i32, (gs / n) as i32, (bs / n) as i32);
                let uu = ((-11_059 * r - 21_709 * g + 32_768 * b + (128 << 16) + 32_768) >> 16)
                    .clamp(0, 255);
                let vv = ((32_768 * r - 27_440 * g - 5_329 * b + (128 << 16) + 32_768) >> 16)
                    .clamp(0, 255);
                let ci = (row / 2) * cw + col / 2;
                u[ci] = uu as u8;
                v[ci] = vv as u8;
            }
        }
    }
    (y, u, v)
}

/// Convert planar I420 (with strides) into RGBA8. `u`/`v` are sampled at
/// (x/2, y/2) — the standard 4:2:0 layout openh264 and dav1d produce.
pub fn i420_to_rgba(
    y: &[u8],
    u: &[u8],
    v: &[u8],
    y_stride: usize,
    uv_stride: usize,
    width: u32,
    height: u32,
) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let mut rgba = vec![0u8; w * h * 4];
    for row in 0..h {
        for col in 0..w {
            let yp = row * y_stride + col;
            let cp = (row / 2) * uv_stride + col / 2;
            let (yy, uu, vv) = (y[yp] as i32, u[cp] as i32, v[cp] as i32);
            // BT.601 full-range reconstruction (symmetric with the forward
            // conversion above).
            let d = uu - 128;
            let e = vv - 128;
            let r = ((65_536 * yy + 91_881 * e + 32_768) >> 16).clamp(0, 255);
            let g = ((65_536 * yy - 22_554 * d - 46_802 * e + 32_768) >> 16).clamp(0, 255);
            let b = ((65_536 * yy + 116_130 * d + 32_768) >> 16).clamp(0, 255);
            let i = (row * w + col) * 4;
            rgba[i] = r as u8;
            rgba[i + 1] = g as u8;
            rgba[i + 2] = b as u8;
            rgba[i + 3] = 255;
        }
    }
    rgba
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gradient(w: u32, h: u32) -> Vec<u8> {
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                rgba.extend_from_slice(&[x as u8, y as u8, ((x + y) % 256) as u8, 255]);
            }
        }
        rgba
    }

    #[test]
    fn i420_round_trip_is_close() {
        let f = gradient(64, 64);
        let (y, u, v) = rgba_to_i420(&f, 64, 64);
        let back = i420_to_rgba(&y, &u, &v, 64, 32, 64, 64);
        // Chroma subsampling alone should keep average error small.
        let sum: usize = f
            .iter()
            .zip(back.iter())
            .map(|(a, b)| a.abs_diff(*b) as usize)
            .sum();
        assert!(sum / f.len() < 10, "pure conversion error too high");
    }

    #[test]
    fn odd_dimensions_survive() {
        let f = gradient(33, 17);
        let (y, u, v) = rgba_to_i420(&f, 33, 17);
        assert_eq!(y.len(), 33 * 17);
        assert_eq!(u.len(), 17 * 9);
        assert_eq!(v.len(), 17 * 9);
        let back = i420_to_rgba(&y, &u, &v, 33, 17, 33, 17);
        assert_eq!(back.len(), f.len());
    }
}
