//! Dirty-rectangle detection for the H.264 incremental/region encode
//! (proto v11).
//!
//! [`dirty_rect`] compares two same-size frames on a [`DIRTY_BLOCK`]
//! square grid and returns the bounding box of every block that changed —
//! `None` when the frames are pixel-identical. The bounding box is
//! block-aligned (H.264 macroblock friendly); where the picture edge
//! clips a block, the span is forced even (I420 chroma needs even
//! dimensions) by growing one pixel into a neighbour, and when even that
//! is impossible — an odd-width/height picture whose dirty area spans the
//! full axis — the caller receives the *whole picture* as the dirty
//! rectangle, which routes the frame through the full-encode path instead
//! of a region patch.
//!
//! Comparison is exact (memcmp-speed row slices, no noise threshold):
//! capture pipelines are deterministic, and the one input that "changes"
//! without content changing — a composited hardware cursor — is excluded
//! from every backend's frames (pointer shapes ride the separate
//! `CursorShape`/`CursorPos` messages).

use opacusr_capture::Frame;
use opacusr_proto::message::FrameRect;

/// Dirty-detection block size (pixels). Also the alignment of every
/// emitted region: `x`/`y` are multiples of it and `w`/`h` are even.
pub const DIRTY_BLOCK: u32 = 32;

/// Bounding box of everything that changed between `prev` and `cur`.
///
/// * frames with different geometry (or buffer sizes) → the whole
///   `cur` picture (the caller falls back to a full-frame encode);
/// * pixel-identical frames → `None` (the caller skips the tick);
/// * otherwise → the block-aligned, even-sized changed rectangle.
pub fn dirty_rect(prev: &Frame, cur: &Frame) -> Option<FrameRect> {
    let whole = FrameRect {
        x: 0,
        y: 0,
        w: cur.width,
        h: cur.height,
    };
    if prev.width != cur.width || prev.height != cur.height || prev.rgba.len() != cur.rgba.len() {
        return Some(whole);
    }

    let cols = cur.width.div_ceil(DIRTY_BLOCK) as usize;
    let rows = cur.height.div_ceil(DIRTY_BLOCK) as usize;
    let stride = cur.width as usize * 4;
    let (mut min_col, mut min_row) = (cols, rows);
    let (mut max_col, mut max_row) = (0usize, 0usize);
    let mut any_dirty = false;

    for row in 0..rows {
        let y0 = row as u32 * DIRTY_BLOCK;
        let y1 = (y0 + DIRTY_BLOCK).min(cur.height);
        for col in 0..cols {
            let x0 = col as u32 * DIRTY_BLOCK;
            let x1 = (x0 + DIRTY_BLOCK).min(cur.width);
            let span = (x1 - x0) as usize * 4;
            let mut dirty = false;
            for y in y0..y1 {
                let off = y as usize * stride + x0 as usize * 4;
                if prev.rgba[off..off + span] != cur.rgba[off..off + span] {
                    dirty = true;
                    break;
                }
            }
            if dirty {
                any_dirty = true;
                min_col = min_col.min(col);
                min_row = min_row.min(row);
                max_col = max_col.max(col);
                max_row = max_row.max(row);
            }
        }
    }
    if !any_dirty {
        return None;
    }

    let x = even_span(
        min_col as u32 * DIRTY_BLOCK,
        ((max_col - min_col + 1) as u32 * DIRTY_BLOCK)
            .min(cur.width - min_col as u32 * DIRTY_BLOCK),
        cur.width,
    );
    let y = even_span(
        min_row as u32 * DIRTY_BLOCK,
        ((max_row - min_row + 1) as u32 * DIRTY_BLOCK)
            .min(cur.height - min_row as u32 * DIRTY_BLOCK),
        cur.height,
    );
    let (Some((x, w)), Some((y, h))) = (x, y) else {
        // An odd picture dimension spanned edge-to-edge: no even region
        // can cover it, so the whole picture goes out as a full frame.
        return Some(whole);
    };
    Some(FrameRect { x, y, w, h })
}

/// Align a `[start, start + len)` span to an even length inside
/// `0..limit`, preferring growth (one extra pixel of a patch is harmless —
/// it re-sends unchanged content). Returns `None` when the span already
/// touches both edges and is odd: it cannot be covered evenly.
fn even_span(start: u32, len: u32, limit: u32) -> Option<(u32, u32)> {
    if len.is_multiple_of(2) {
        return Some((start, len));
    }
    if start + len < limit {
        Some((start, len + 1))
    } else if start > 0 {
        Some((start - 1, len + 1))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Solid frame (every byte 16) with one colored rectangle painted over
    /// it — two calls with different rect/color make exactly the painted
    /// rectangles differ.
    fn frame_with_rect(
        w: u32,
        h: u32,
        rect: Option<(u32, u32, u32, u32)>,
        color: [u8; 4],
    ) -> Frame {
        let mut rgba = vec![16u8; (w * h * 4) as usize];
        if let Some((rx, ry, rw, rh)) = rect {
            for y in ry..(ry + rh).min(h) {
                for x in rx..(rx + rw).min(w) {
                    let off = ((y * w + x) * 4) as usize;
                    rgba[off..off + 4].copy_from_slice(&color);
                }
            }
        }
        Frame::new(w, h, rgba)
    }

    #[test]
    fn identical_frames_are_not_dirty() {
        let f = frame_with_rect(320, 200, None, [0, 0, 0, 0]);
        assert_eq!(dirty_rect(&f, &f), None);
    }

    #[test]
    fn geometry_change_is_whole_picture() {
        let small = frame_with_rect(320, 200, None, [0, 0, 0, 0]);
        let big = frame_with_rect(640, 400, None, [0, 0, 0, 0]);
        assert_eq!(
            dirty_rect(&small, &big),
            Some(FrameRect {
                x: 0,
                y: 0,
                w: 640,
                h: 400
            })
        );
    }

    #[test]
    fn single_block_change_has_exact_block_bbox() {
        let base = frame_with_rect(320, 200, None, [0, 0, 0, 0]);
        // One block at col 2, row 3 → (64, 96), 32×32.
        let next = frame_with_rect(320, 200, Some((70, 100, 4, 4)), [255, 0, 0, 255]);
        assert_eq!(
            dirty_rect(&base, &next),
            Some(FrameRect {
                x: 64,
                y: 96,
                w: 32,
                h: 32
            })
        );
    }

    #[test]
    fn multi_block_change_bounding_box_unions_blocks() {
        let base = frame_with_rect(320, 200, None, [0, 0, 0, 0]);
        // Dirty pixels at (10,10) (block 0,0) and (200,150) (block 6,4):
        // bbox = (0,0) .. (7*32, 5*32) = 224×160, clamped to the picture.
        let next = frame_with_rect(320, 200, None, [0, 0, 0, 0]);
        let mut next = next;
        for (x, y) in [(10u32, 10u32), (200, 150)] {
            let off = ((y * 320 + x) * 4) as usize;
            next.rgba[off] = 255;
        }
        assert_eq!(
            dirty_rect(&base, &next),
            Some(FrameRect {
                x: 0,
                y: 0,
                w: 224,
                h: 160
            })
        );
    }

    #[test]
    fn edge_block_is_clamped_and_stays_even() {
        let base = frame_with_rect(320, 200, None, [0, 0, 0, 0]);
        // Change the last row of pixels: rows 192..200 live in block row 6
        // → y = 192, h = 200-192 = 8 (even, no grow needed).
        let mut next = base.clone();
        for y in 196..200 {
            for x in 0..320 {
                let off = ((y * 320 + x) * 4) as usize;
                next.rgba[off] = 255;
            }
        }
        assert_eq!(
            dirty_rect(&base, &next),
            Some(FrameRect {
                x: 0,
                y: 192,
                w: 320,
                h: 8
            })
        );
    }

    #[test]
    fn odd_edge_span_grows_a_neighbour_pixel() {
        // 33-wide picture: a change in the last column spans block col 1
        // → x = 32, w = 33-32 = 1 (odd) → grows to 2 (x + w = 34 > 33?
        // no: 32 + 2 = 34 > 33 — actually the grow branch requires
        // start + len < limit, 32 + 1 = 33 is NOT < 33, so it grows
        // leftwards: x = 31, w = 2.
        let base = frame_with_rect(33, 40, None, [0, 0, 0, 0]);
        let mut next = base.clone();
        for y in 0..40 {
            let off = ((y * 33 + 32) * 4) as usize;
            next.rgba[off] = 255;
        }
        assert_eq!(
            dirty_rect(&base, &next),
            Some(FrameRect {
                x: 31,
                y: 0,
                w: 2,
                h: 40
            })
        );
    }

    #[test]
    fn odd_full_span_falls_back_to_whole_picture() {
        // 33-wide picture with every pixel changed: the span is 0..33
        // (odd, touches both edges) → whole-picture fallback.
        let base = Frame::new(33, 40, vec![0u8; 33 * 40 * 4]);
        let next = Frame::new(33, 40, vec![9u8; 33 * 40 * 4]);
        assert_eq!(
            dirty_rect(&base, &next),
            Some(FrameRect {
                x: 0,
                y: 0,
                w: 33,
                h: 40
            })
        );
    }

    #[test]
    fn even_span_prefers_right_growth() {
        assert_eq!(even_span(0, 32, 320), Some((0, 32)));
        assert_eq!(even_span(0, 31, 320), Some((0, 32)));
        // 288 + 31 = 319 < 320: still grows rightwards (one extra pixel
        // column of unchanged content is harmless).
        assert_eq!(even_span(288, 31, 320), Some((288, 32)));
        assert_eq!(even_span(0, 33, 33), None); // full odd axis
        assert_eq!(even_span(10, 30, 320), Some((10, 30)));
    }
}
