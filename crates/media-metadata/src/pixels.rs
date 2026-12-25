//! Scales and turns pictures on the platforms whose own tools don't do that well enough.

use crate::Frame;
#[cfg(target_os = "linux")]
use crate::Orientation;

/// Scales a picture down to the given size, and makes it opaque.
///
/// `pixels` has 4 bytes per pixel: one for each color, and one that's ignored.
/// Each new pixel is the average of all that it covers, so that no detail gets lost or makes jagged edges.
pub(crate) fn shrink(pixels: &[u8], (width, height): (u32, u32), (new_width, new_height): (u32, u32)) -> Frame {
    let (columns, rows) = (coverage(width, new_width), coverage(height, new_height));
    let mut rgba = Vec::with_capacity(new_width as usize * new_height as usize * 4);
    for row in &rows {
        let mut sums = vec![[0.0; 3]; columns.len()];
        for &(y, row_share) in row {
            let line = &pixels[y * width as usize * 4..][..width as usize * 4];
            for (sum, column) in sums.iter_mut().zip(&columns) {
                for &(x, column_share) in column {
                    for (sum, &value) in sum.iter_mut().zip(&line[x * 4..]) {
                        *sum += f32::from(value) * row_share * column_share;
                    }
                }
            }
        }
        rgba.extend(sums.iter().flat_map(|sum| {
            let [red, green, blue] = sum.map(|value| value.round() as u8);
            [red, green, blue, 255]
        }));
    }
    Frame { width: new_width, height: new_height, rgba }
}

/// For each new pixel along one side of a picture, returns the old ones that it covers,
/// and which share of it each of them takes up.
fn coverage(length: u32, new_length: u32) -> Vec<Vec<(usize, f32)>> {
    let scale = f64::from(length) / f64::from(new_length);
    (0..new_length)
        .map(|index| {
            let (start, end) = (f64::from(index) * scale, (f64::from(index) + 1.0) * scale);
            let last = (end.ceil() as u32).min(length);
            (start as u32..last)
                .map(|old| {
                    let covered = end.min(f64::from(old) + 1.0) - start.max(f64::from(old));
                    (old as usize, (covered / scale) as f32)
                })
                .collect()
        })
        .collect()
}

/// Mirrors and turns a picture.
#[cfg(target_os = "linux")]
pub(crate) fn bring_upright(frame: Frame, (is_mirrored, quarter_turns): Orientation) -> Frame {
    let frame = if is_mirrored { mirror(&frame) } else { frame };
    (0..quarter_turns).fold(frame, |frame, _| turn_clockwise(&frame))
}

#[cfg(target_os = "linux")]
fn mirror(frame: &Frame) -> Frame {
    let rows = frame.rgba.chunks_exact(frame.width as usize * 4);
    let rgba = rows.flat_map(|row| row.rchunks_exact(4).flatten().copied()).collect();
    Frame { rgba, ..*frame }
}

#[cfg(target_os = "linux")]
fn turn_clockwise(frame: &Frame) -> Frame {
    let (width, height) = (frame.width as usize, frame.height as usize);
    let pixels = (0..width).flat_map(|x| (0..height).rev().map(move |y| (y * width + x) * 4));
    let rgba = pixels.flat_map(|at| frame.rgba[at..at + 4].iter().copied()).collect();
    Frame { width: frame.height, height: frame.width, rgba }
}
