//! Pictures that do not move.

use std::path::Path;

use anyhow::{Context as _, Result};
use glaze_render::{PixelFormat, PixelFrame, Size};

pub fn load_image(path: &Path) -> Result<PixelFrame> {
    let image = image::ImageReader::open(path)
        .and_then(|r| r.with_guessed_format())
        .with_context(|| format!("could not open {}", path.display()))?
        .decode()
        .with_context(|| format!("could not read {} as an image", path.display()))?
        .into_rgba8();
    let size = Size::new(image.width(), image.height());
    Ok(PixelFrame {
        size,
        format: PixelFormat::Rgbx,
        stride: size.width as usize * 4,
        data: image.into_raw(),
    })
}

/// A 320×240 picture with the features shaders are judged by: colour bars, a
/// grey ramp, single-pixel lines, a circle and a dithered area.
pub fn test_pattern() -> PixelFrame {
    const WIDTH: i32 = 320;
    const HEIGHT: i32 = 240;
    const BARS: [[u8; 3]; 8] = [
        [235, 235, 235],
        [230, 210, 40],
        [40, 200, 220],
        [50, 190, 70],
        [210, 60, 190],
        [215, 50, 50],
        [50, 70, 215],
        [20, 20, 24],
    ];
    let color = |x: i32, y: i32| -> [u8; 3] {
        let (dx, dy) = (x - WIDTH / 2, y - 84);
        let distance = dx * dx + dy * dy;
        if (58 * 58..=61 * 61).contains(&distance) {
            return [250, 250, 250];
        }
        match y {
            0..168 => {
                let bar = BARS[(x * 8 / WIDTH) as usize];
                // Fades towards the bottom, to show banding and gamma.
                let light = 256 - y;
                bar.map(|c| (i32::from(c) * light / 256) as u8)
            }
            168..192 => [(x * 255 / (WIDTH - 1)) as u8; 3],
            _ => {
                let on = match x {
                    0..80 => x % 2 == 0,
                    80..160 => y % 2 == 0,
                    160..240 => (x + y) % 2 == 0,
                    _ => x % 8 == 0 || y % 8 == 0,
                };
                if on { [225, 225, 215] } else { [24, 26, 40] }
            }
        }
    };
    let data = (0..HEIGHT)
        .flat_map(|y| (0..WIDTH).map(move |x| (x, y)))
        .flat_map(|(x, y)| {
            let [r, g, b] = color(x, y);
            [r, g, b, 255]
        })
        .collect();
    PixelFrame {
        size: Size::new(WIDTH as u32, HEIGHT as u32),
        format: PixelFormat::Rgbx,
        stride: WIDTH as usize * 4,
        data,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pattern_is_well_formed() {
        let frame = test_pattern();
        assert_eq!(frame.data.len(), frame.packed_len());
    }

    #[test]
    fn unreadable_images_name_the_file() {
        let error = load_image(Path::new("/nonexistent/a.png")).err().unwrap();
        assert!(error.to_string().contains("a.png"));
    }
}
