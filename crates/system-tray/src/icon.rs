use std::fmt;

use crate::{Error, Result};

/// A picture for the tray.
///
/// Trays show icons at 16 to 64 pixels, depending on the desktop and the display's scale. Each
/// platform's size is made from this one picture, so give it a big one, e.g., 256 x 256 pixels.
#[derive(Clone, PartialEq, Eq)]
pub struct Icon {
    width: usize,
    height: usize,
    /// Red, green, blue, and opacity of each pixel, row by row.
    rgba: Vec<u8>,
    pub(crate) badge: Option<Box<Icon>>,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) is_template: bool,
}

impl Icon {
    /// An icon from its pixels, row by row from the top left. Each one has 4 bytes: red, green,
    /// blue, and opacity, where the colors aren't multiplied by the opacity (as in a PNG file).
    pub fn from_rgba(width: u32, height: u32, rgba: impl Into<Vec<u8>>) -> Result<Self> {
        let (width, height) = (width as usize, height as usize);
        let rgba = rgba.into();
        let len = width
            .checked_mul(height)
            .and_then(|count| count.checked_mul(4));
        if len != Some(rgba.len()) || rgba.is_empty() {
            return Err(Error::InvalidIcon);
        }
        Ok(Self {
            width,
            height,
            rgba,
            badge: None,
            is_template: false,
        })
    }

    /// Draws another picture over this one, at the same size, e.g., one that only has a dot in a
    /// corner. It keeps its colors on macOS even if this one is a [template](Self::as_template).
    pub fn with_badge(mut self, badge: Icon) -> Self {
        self.badge = Some(Box::new(badge));
        self
    }

    /// On macOS, draws the icon's shape in the menu bar's own color, black or white, like the
    /// system's icons there. Only its opacity counts then. Other platforms ignore this.
    pub fn as_template(mut self) -> Self {
        self.is_template = true;
        self
    }

    /// Whether [`as_template`](Self::as_template) makes a difference on this platform, e.g., for an
    /// app that lets the user choose between the two.
    pub fn is_template_supported() -> bool {
        cfg!(target_os = "macos")
    }

    /// Like [`scaled`](Self::scaled), with the badge drawn over it.
    #[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
    pub(crate) fn scaled_with_badge(&self, size: usize) -> Vec<u8> {
        let mut pixels = self.scaled(size);
        if let Some(badge) = &self.badge {
            let badge = badge.scaled(size);
            for (below, above) in pixels.chunks_exact_mut(4).zip(badge.chunks_exact(4)) {
                draw_over(below, above);
            }
        }
        pixels
    }

    /// Its pixels scaled to `size` x `size`, in the middle if it isn't square, where each new
    /// pixel is the average of the area it covers.
    #[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
    pub(crate) fn scaled(&self, size: usize) -> Vec<u8> {
        let longest = self.width.max(self.height);
        let scale = longest as f64 / size as f64;
        // The empty space before the picture, in its own pixels.
        let left = (longest - self.width) as f64 / 2.0;
        let top = (longest - self.height) as f64 / 2.0;
        let columns: Vec<_> = (0..size)
            .map(|x| covered(x, scale, left, self.width))
            .collect();
        let mut pixels = Vec::with_capacity(size * size * 4);
        for y in 0..size {
            let rows = covered(y, scale, top, self.height);
            for columns in &columns {
                // Colors count by their opacity, so transparent pixels don't darken the edges.
                let mut sum = [0.0; 4];
                for &(row, height) in &rows {
                    for &(column, width) in columns {
                        let at = (row * self.width + column) * 4;
                        let opacity = f64::from(self.rgba[at + 3]) * height * width;
                        for (sum, color) in sum.iter_mut().zip(&self.rgba[at..at + 3]) {
                            *sum += f64::from(*color) * opacity;
                        }
                        sum[3] += opacity;
                    }
                }
                let opacity = sum[3];
                pixels.extend(sum[..3].iter().map(|sum| match opacity > 0.0 {
                    true => (sum / opacity).round() as u8,
                    false => 0,
                }));
                pixels.push((opacity / (scale * scale)).round() as u8);
            }
        }
        pixels
    }
}

/// The source pixels that the new pixel at `position` covers along one axis, with how much of
/// each. `offset` is the empty space before the `len` source pixels.
fn covered(position: usize, scale: f64, offset: f64, len: usize) -> Vec<(usize, f64)> {
    let start = (position as f64 * scale - offset).max(0.0);
    let end = ((position + 1) as f64 * scale - offset).min(len as f64);
    (start as usize..len)
        .take_while(|&pixel| (pixel as f64) < end)
        .map(|pixel| (pixel, end.min((pixel + 1) as f64) - start.max(pixel as f64)))
        .collect()
}

/// Draws the pixel `above` over the one `below`.
#[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
fn draw_over(below: &mut [u8], above: &[u8]) {
    let opacity = f64::from(above[3]) / 255.0;
    let rest = f64::from(below[3]) / 255.0 * (1.0 - opacity);
    if opacity > 0.0 {
        for (below, above) in below[..3].iter_mut().zip(above) {
            let color = f64::from(*above) * opacity + f64::from(*below) * rest;
            *below = (color / (opacity + rest)).round() as u8;
        }
        below[3] = ((opacity + rest) * 255.0).round() as u8;
    }
}

impl fmt::Debug for Icon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Icon({} x {})", self.width, self.height)
    }
}
