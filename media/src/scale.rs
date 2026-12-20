//! Shrinking a BGRA picture, so a broadcast can be sent smaller than the
//! screen it comes from. Never the other way: the limit of a broadcast is what
//! its broadcaster chose.

use crate::picture::Picture;

/// Averages `src` (`sw` x `sh`) down into `dst` (`dw` x `dh`), as tightly
/// packed BGRA. Every source pixel falls into exactly one destination pixel,
/// so it costs one pass over the source. The rows are split across the CPU's
/// cores: on one, copying and shrinking took about 37 ms a picture in a real
/// broadcast, which alone held 60 fps down to about 25.
pub(crate) fn downscale(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize, dst: &mut Vec<u8>) {
    debug_assert!(dw > 0 && dh > 0 && dw <= sw && dh <= sh);
    debug_assert_eq!(src.len(), sw * sh * 4);
    // Which destination column each source column feeds, and how many do.
    let xmap: Vec<usize> = (0..sw).map(|x| x * dw / sw).collect();
    let mut xcount = vec![0u32; dw];
    for &dx in &xmap {
        xcount[dx] += 1;
    }
    dst.clear();
    dst.resize(dw * dh * 4, 0);
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, 8)
        .min(dh);
    let rows_each = dh.div_ceil(threads);
    std::thread::scope(|scope| {
        for (part, out) in dst.chunks_mut(rows_each * dw * 4).enumerate() {
            let (xmap, xcount) = (&xmap, &xcount);
            scope.spawn(move || {
                let first = part * rows_each;
                rows(src, sw, sh, dw, dh, first, xmap, xcount, out);
            });
        }
    });
}

/// Fills `out` with the destination rows from `first` on, as many as it holds.
#[allow(clippy::too_many_arguments)]
fn rows(
    src: &[u8],
    sw: usize,
    sh: usize,
    dw: usize,
    dh: usize,
    first: usize,
    xmap: &[usize],
    xcount: &[u32],
    out: &mut [u8],
) {
    let mut sums = vec![0u32; dw * 4];
    for (i, line_out) in out.chunks_mut(dw * 4).enumerate() {
        let dy = first + i;
        // The source rows of destination row `dy`: from where row `dy - 1`
        // ended to where this one ends.
        let start = if dy == 0 {
            0
        } else {
            (dy * sh).div_ceil(dh).min(sh)
        };
        let end = ((dy + 1) * sh).div_ceil(dh).min(sh);
        sums.fill(0);
        for row in start..end {
            let line = &src[row * sw * 4..][..sw * 4];
            for (x, px) in line.as_chunks::<4>().0.iter().enumerate() {
                let at = xmap[x] * 4;
                sums[at] += u32::from(px[0]);
                sums[at + 1] += u32::from(px[1]);
                sums[at + 2] += u32::from(px[2]);
                sums[at + 3] += u32::from(px[3]);
            }
        }
        let count_rows = (end - start).max(1) as u32;
        for (dx, count) in xcount.iter().enumerate() {
            let n = (count * count_rows).max(1);
            for c in 0..4 {
                line_out[dx * 4 + c] = (sums[dx * 4 + c] / n) as u8;
            }
        }
    }
}

/// The size to send a `width` x `height` picture at when the broadcaster
/// wants at most `max_height` lines: the same proportions, even sides, and
/// never larger than the picture.
pub(crate) fn target_size(width: u32, height: u32, max_height: Option<u32>) -> (u32, u32) {
    match max_height {
        Some(limit) if limit >= 2 && limit < height => {
            let h = limit & !1;
            let w = ((u64::from(width) * u64::from(h) / u64::from(height.max(1))) as u32) & !1;
            (w.max(2), h)
        }
        _ => (width, height),
    }
}

/// A small I420 copy of a BGRA picture, at most `max_height` lines, for the
/// broadcaster to see what goes out. It picks the nearest pixel instead of
/// averaging: it runs over the small picture only, so it costs little even
/// for a 4K source, and a preview does not need to be smooth.
pub(crate) fn preview_i420(
    bgra: &[u8],
    width: u32,
    height: u32,
    max_height: u32,
    seq: u64,
) -> Option<Picture> {
    if width < 2 || height < 2 || bgra.len() < width as usize * height as usize * 4 {
        return None;
    }
    let (w, h) = target_size(width, height, Some(max_height));
    let (w, h, sw, sh) = (w as usize, h as usize, width as usize, height as usize);
    let at = |x: usize, y: usize| {
        let i = ((y * sh / h) * sw + x * sw / w) * 4;
        // BGRA in, BT.601 limited range out: what the viewer's shader expects.
        let (b, g, r) = (
            i32::from(bgra[i]),
            i32::from(bgra[i + 1]),
            i32::from(bgra[i + 2]),
        );
        (r, g, b)
    };
    let mut y_plane = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            let (r, g, b) = at(x, y);
            y_plane.push((16 + ((66 * r + 129 * g + 25 * b + 128) >> 8)) as u8);
        }
    }
    let (cw, ch) = (w / 2, h / 2);
    let (mut u_plane, mut v_plane) = (Vec::with_capacity(cw * ch), Vec::with_capacity(cw * ch));
    for y in 0..ch {
        for x in 0..cw {
            let (r, g, b) = at(x * 2, y * 2);
            u_plane.push((128 + ((-38 * r - 74 * g + 112 * b + 128) >> 8)) as u8);
            v_plane.push((128 + ((112 * r - 94 * g - 18 * b + 128) >> 8)) as u8);
        }
    }
    Some(Picture {
        seq,
        width: w as u32,
        height: h as u32,
        y: y_plane,
        u: u_plane,
        v: v_plane,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_preview_is_small_and_keeps_the_colors() {
        // 1920x1080 of pure red, as BGRA.
        let src = [0u8, 0, 255, 255].repeat(1920 * 1080);
        let p = preview_i420(&src, 1920, 1080, 360, 7).unwrap();
        assert_eq!((p.width, p.height, p.seq), (640, 360, 7));
        assert_eq!(p.y.len(), 640 * 360);
        assert_eq!(p.u.len(), 320 * 180);
        assert_eq!(p.v.len(), 320 * 180);
        // BT.601 limited range red: Y 82, U 90, V 240.
        assert!(p.y.iter().all(|&v| v == 82));
        assert!(p.u.iter().all(|&v| v == 90));
        assert!(p.v.iter().all(|&v| v == 240));
    }

    #[test]
    fn a_small_picture_is_not_enlarged_and_a_short_buffer_is_refused() {
        let src = [255u8; 4].repeat(320 * 180);
        let p = preview_i420(&src, 320, 180, 360, 0).unwrap();
        assert_eq!((p.width, p.height), (320, 180));
        assert!(p.y.iter().all(|&v| v == 235));
        assert!(preview_i420(&src[..100], 320, 180, 360, 0).is_none());
    }

    #[test]
    fn a_flat_picture_stays_flat() {
        let src = vec![200u8; 8 * 6 * 4];
        let mut dst = Vec::new();
        downscale(&src, 8, 6, 4, 3, &mut dst);
        assert_eq!(dst.len(), 4 * 3 * 4);
        assert!(dst.iter().all(|&v| v == 200));
    }

    #[test]
    fn blocks_are_averaged() {
        // 2x2 into 1x1: the mean of four pixels.
        let mut src = Vec::new();
        for v in [0u8, 100, 200, 100] {
            src.extend_from_slice(&[v, v, v, 255]);
        }
        let mut dst = Vec::new();
        downscale(&src, 2, 2, 1, 1, &mut dst);
        assert_eq!(dst, vec![100, 100, 100, 255]);
    }

    #[test]
    fn odd_ratios_cover_the_whole_picture() {
        let src = vec![7u8; 1920 * 1080 * 4];
        let mut dst = Vec::new();
        downscale(&src, 1920, 1080, 1280, 720, &mut dst);
        assert_eq!(dst.len(), 1280 * 720 * 4);
        assert!(dst.iter().all(|&v| v == 7));
    }

    #[test]
    fn a_gradient_comes_out_the_same_whatever_the_rows_per_thread() {
        // Each destination pixel must be the mean of its own block, however
        // the rows were split: compare with a single-threaded reference.
        let (sw, sh, dw, dh) = (97usize, 61usize, 40usize, 23usize);
        let src: Vec<u8> = (0..sw * sh * 4).map(|i| (i * 7 % 251) as u8).collect();
        let mut dst = Vec::new();
        downscale(&src, sw, sh, dw, dh, &mut dst);
        let xmap: Vec<usize> = (0..sw).map(|x| x * dw / sw).collect();
        let mut xcount = vec![0u32; dw];
        for &dx in &xmap {
            xcount[dx] += 1;
        }
        let mut reference = vec![0u8; dw * dh * 4];
        rows(&src, sw, sh, dw, dh, 0, &xmap, &xcount, &mut reference);
        assert_eq!(dst, reference);
    }

    #[test]
    fn the_size_never_grows() {
        assert_eq!(target_size(1920, 1080, Some(720)), (1280, 720));
        assert_eq!(target_size(1280, 720, Some(1080)), (1280, 720));
        assert_eq!(target_size(1920, 1080, None), (1920, 1080));
        assert_eq!(target_size(2560, 1440, Some(1080)), (1920, 1080));
        assert_eq!(target_size(1000, 563, Some(360)).1, 360);
    }
}
