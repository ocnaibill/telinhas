//! Drawing the mouse pointer into a picture, for the capture methods that
//! deliver the screen without it (DXGI desktop duplication hands the pointer
//! over separately, as a shape and a position).

/// How a pointer shape's bytes are laid out, as Windows describes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CursorKind {
    /// 1 bit per pixel, twice as tall as the pointer: an AND mask on top of
    /// an XOR mask.
    Monochrome,
    /// 32-bit BGRA, blended over the picture by its alpha.
    Color,
    /// 32-bit BGR where alpha says what to do with each pixel: 0 replaces the
    /// picture's pixel, 0xFF inverts it with the colour (XOR).
    MaskedColor,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CursorShape {
    pub kind: CursorKind,
    /// The pointer's size, in pixels (for `Monochrome`, `height` is the
    /// pointer's own height, half of the mask's).
    pub width: u32,
    pub height: u32,
    /// Bytes per row of `data`.
    pub pitch: u32,
    pub data: Vec<u8>,
}

/// Draws `shape` into a tightly packed BGRA picture of `width` x `height`,
/// with the shape's top-left corner at (`x`, `y`), which may lie outside.
pub(crate) fn draw(
    picture: &mut [u8],
    width: u32,
    height: u32,
    shape: &CursorShape,
    x: i32,
    y: i32,
) {
    let (width, height) = (width as i64, height as i64);
    let pitch = shape.pitch as usize;
    for row in 0..i64::from(shape.height) {
        let py = i64::from(y) + row;
        if py < 0 || py >= height {
            continue;
        }
        for col in 0..i64::from(shape.width) {
            let px = i64::from(x) + col;
            if px < 0 || px >= width {
                continue;
            }
            let at = ((py * width + px) * 4) as usize;
            let Some(dst) = picture.get_mut(at..at + 3) else {
                continue;
            };
            let (row, col) = (row as usize, col as usize);
            match shape.kind {
                CursorKind::Monochrome => {
                    let bit = |r: usize| {
                        shape
                            .data
                            .get(r * pitch + col / 8)
                            .is_some_and(|byte| byte & (0x80 >> (col % 8)) != 0)
                    };
                    let and = bit(row);
                    let xor = bit(row + shape.height as usize);
                    for c in dst.iter_mut() {
                        let kept = if and { *c } else { 0 };
                        *c = if xor { kept ^ 0xFF } else { kept };
                    }
                }
                CursorKind::Color | CursorKind::MaskedColor => {
                    let at = row * pitch + col * 4;
                    let Some(src) = shape.data.get(at..at + 4) else {
                        continue;
                    };
                    let alpha = u32::from(src[3]);
                    if shape.kind == CursorKind::Color {
                        for (c, s) in dst.iter_mut().zip(src) {
                            *c = ((u32::from(*s) * alpha + u32::from(*c) * (255 - alpha)) / 255)
                                as u8;
                        }
                    } else if alpha == 0 {
                        dst.copy_from_slice(&src[..3]);
                    } else {
                        for (c, s) in dst.iter_mut().zip(src) {
                            *c ^= *s;
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gray(width: u32, height: u32) -> Vec<u8> {
        [100u8, 100, 100, 255].repeat((width * height) as usize)
    }

    fn pixel(picture: &[u8], width: u32, x: u32, y: u32) -> [u8; 3] {
        let at = ((y * width + x) * 4) as usize;
        [picture[at], picture[at + 1], picture[at + 2]]
    }

    #[test]
    fn a_color_pointer_is_blended_by_its_alpha() {
        // 2x1: opaque white, then fully transparent.
        let shape = CursorShape {
            kind: CursorKind::Color,
            width: 2,
            height: 1,
            pitch: 8,
            data: vec![255, 255, 255, 255, 0, 0, 0, 0],
        };
        let mut picture = gray(4, 4);
        draw(&mut picture, 4, 4, &shape, 1, 1);
        assert_eq!(pixel(&picture, 4, 1, 1), [255, 255, 255]);
        assert_eq!(pixel(&picture, 4, 2, 1), [100, 100, 100]);
        assert_eq!(pixel(&picture, 4, 0, 0), [100, 100, 100]);
    }

    #[test]
    fn a_monochrome_pointer_follows_its_and_and_xor_masks() {
        // 4 pixels wide, 1 tall: AND 0b0011, XOR 0b0101 (MSB first).
        // and=0,xor=0: black; and=0,xor=1: white; and=1,xor=0: kept;
        // and=1,xor=1: inverted.
        let shape = CursorShape {
            kind: CursorKind::Monochrome,
            width: 4,
            height: 1,
            pitch: 1,
            data: vec![0b0011_0000, 0b0101_0000],
        };
        let mut picture = gray(4, 1);
        draw(&mut picture, 4, 1, &shape, 0, 0);
        assert_eq!(pixel(&picture, 4, 0, 0), [0, 0, 0]);
        assert_eq!(pixel(&picture, 4, 1, 0), [255, 255, 255]);
        assert_eq!(pixel(&picture, 4, 2, 0), [100, 100, 100]);
        assert_eq!(pixel(&picture, 4, 3, 0), [155, 155, 155]);
    }

    #[test]
    fn a_masked_pointer_replaces_or_inverts() {
        let shape = CursorShape {
            kind: CursorKind::MaskedColor,
            width: 2,
            height: 1,
            pitch: 8,
            data: vec![10, 20, 30, 0, 0xFF, 0xFF, 0xFF, 0xFF],
        };
        let mut picture = gray(2, 1);
        draw(&mut picture, 2, 1, &shape, 0, 0);
        assert_eq!(pixel(&picture, 2, 0, 0), [10, 20, 30]);
        assert_eq!(pixel(&picture, 2, 1, 0), [155, 155, 155]);
    }

    #[test]
    fn a_pointer_partly_outside_is_clipped() {
        let shape = CursorShape {
            kind: CursorKind::Color,
            width: 2,
            height: 2,
            pitch: 8,
            data: [0u8, 0, 0, 255].repeat(4),
        };
        let mut picture = gray(2, 2);
        draw(&mut picture, 2, 2, &shape, -1, 1);
        assert_eq!(pixel(&picture, 2, 0, 1), [0, 0, 0]);
        assert_eq!(pixel(&picture, 2, 1, 1), [100, 100, 100]);
        assert_eq!(pixel(&picture, 2, 0, 0), [100, 100, 100]);
    }
}
