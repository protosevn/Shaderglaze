//! Works out how big everything is. Pure arithmetic, no Vulkan.

use crate::measure::{Lattice, Steps};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

impl Size {
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }

    pub const fn transposed(self) -> Self {
        Self::new(self.height, self.width)
    }

    /// `(w, h, 1/w, 1/h)`, the form slang shaders receive sizes in.
    pub fn as_vec4(self) -> [f32; 4] {
        let (w, h) = (self.width.max(1) as f32, self.height.max(1) as f32);
        [w, h, 1.0 / w, 1.0 / h]
    }

    pub fn clamped(self, max: u32) -> Self {
        Self::new(self.width.clamp(1, max), self.height.clamp(1, max))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub size: Size,
}

/// Pixels to drop from each edge of the captured image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Crop {
    pub left: u32,
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
}

impl Crop {
    /// The part of the image that is left; always at least one pixel.
    fn apply(self, image: Size) -> Rect {
        let axis = |start: u32, end: u32, length: u32| {
            let start = start.min(length.saturating_sub(1));
            (
                start as i32,
                length.saturating_sub(start).saturating_sub(end).max(1),
            )
        };
        let (x, width) = axis(self.left, self.right, image.width);
        let (y, height) = axis(self.top, self.bottom, image.height);
        Rect {
            x,
            y,
            size: Size::new(width, height),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Aspect {
    /// How much taller than wide each source pixel is shown. DOS and NTSC
    /// content wants 1.2.
    PixelRatio(f32),
    /// Ignore proportions and fill the window.
    Stretch,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Zoom {
    /// As large as the window allows.
    Fit,
    /// A multiple of the captured size.
    Fixed(f32),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayOptions {
    /// Use the pixels that were found in the picture, instead of the next two.
    pub automatic: bool,
    /// Captured pixels per emulated pixel. A 1080p window showing 240p content
    /// has a pixel size of 4.5.
    pub pixel_size: f32,
    /// Rows of the emulated picture, if they do not have the height that
    /// `pixel_size` gives them. A 1440p window showing 320×216 as 4:3 has
    /// pixels 6 wide and 6.67 tall.
    pub lines: Option<u32>,
    pub aspect: Aspect,
    pub zoom: Zoom,
    pub flip_horizontal: bool,
    pub flip_vertical: bool,
    /// Run the chain on the image turned by 90°, so scanlines are vertical.
    pub rotated: bool,
    pub crop: Crop,
    /// How bright white is on HDR screens, in candela per square metre.
    pub white: f32,
}

impl Default for DisplayOptions {
    fn default() -> Self {
        Self {
            automatic: false,
            pixel_size: 1.0,
            lines: None,
            aspect: Aspect::PixelRatio(1.0),
            zoom: Zoom::Fit,
            flip_horizontal: false,
            flip_vertical: false,
            rotated: false,
            crop: Crop::default(),
            white: 200.0,
        }
    }
}

impl DisplayOptions {
    /// Size the image would have at 100% zoom with the aspect ratio applied.
    pub fn natural_size(&self, input: Size) -> (f32, f32) {
        let content = self.crop.apply(input).size;
        let (w, h) = (content.width as f32, content.height as f32);
        match self.aspect {
            Aspect::PixelRatio(r) if r > 0.0 && r.is_finite() => {
                // Turning the picture also turns its pixels.
                if self.rotated { (w, h * r) } else { (w / r, h) }
            }
            _ => (w, h),
        }
    }

    /// The part of the captured image in use.
    pub(crate) fn content(&self, input: Size) -> Rect {
        self.crop.apply(input)
    }
}

/// How emulated pixels lie along one side of the captured image.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Grid {
    pub count: u32,
    /// Where the first one starts and the last one ends, in captured pixels.
    pub start: f32,
    pub end: f32,
}

impl Grid {
    /// Exactly this many, which fill the whole length.
    fn filling(length: u32, count: u32) -> Self {
        Self {
            count: count.max(1),
            start: 0.0,
            end: length as f32,
        }
    }

    /// Those with their middle inside a part of the captured image.
    fn within(steps: Steps, start: i32, length: u32, max: u32) -> Self {
        // Unlike the offset, this is never far from 0.
        let offset = steps.offset - start as f32;
        let first = (-offset / steps.size - 0.5).ceil();
        let end = ((length as f32 - offset) / steps.size - 0.5).ceil();
        let count = (end - first).clamp(1.0, max as f32);
        Self {
            count: count as u32,
            start: offset + first * steps.size,
            end: offset + (first + count) * steps.size,
        }
    }

    /// As many of this size as fit.
    fn of_size(length: u32, pixel: f32, max: u32) -> Self {
        let exact = length as f32 / pixel;
        // Rounding matters: 1080 / 5.4 is just under 200 in floating point.
        let count = exact.round();
        let even = (exact / 2.0).round() * 2.0;
        if (count * pixel - length as f32).abs() < 1.0 || !(1.0..=max as f32).contains(&even) {
            return Self::filling(length, (count as u32).min(max));
        }
        // The game does not fill this side either, so it has bars, and its
        // middle is between two pixels. Stretching the grid instead would
        // repeat or skip a pixel somewhere.
        let start = (length as f32 - even * pixel) / 2.0;
        Self {
            count: even as u32,
            start,
            end: length as f32 - start,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Geometry {
    /// Part of the captured image in use.
    pub content: Rect,
    /// The emulated pixels in it.
    pub columns: Grid,
    pub rows: Grid,
    /// Size of the chain's `Original`, in the chain's orientation.
    pub original: Size,
    /// Size of the chain's `FinalViewport`, in the chain's orientation.
    pub chain_viewport: Size,
    /// Where the finished picture goes in the window. In fixed zoom it can be
    /// larger than the window.
    pub placement: Rect,
}

impl Geometry {
    /// `found` is what the picture itself says about its pixels.
    pub fn compute(
        input: Size,
        window: Size,
        options: &DisplayOptions,
        found: Option<Lattice>,
        max: u32,
    ) -> Self {
        let content = options.content(input);
        let Size { width, height } = content.size;
        let (columns, rows) = match (options.automatic, found) {
            (true, Some(found)) => (
                Grid::within(found.columns, content.x, width, max),
                Grid::within(found.rows, content.y, height, max),
            ),
            (true, None) => (
                Grid::filling(width, width.min(max)),
                Grid::filling(height, height.min(max)),
            ),
            (false, _) => {
                let pixel = if options.pixel_size.is_finite() {
                    options.pixel_size.max(0.01)
                } else {
                    1.0
                };
                let rows = match options.lines {
                    Some(lines) => Grid::filling(height, lines.min(max)),
                    None => Grid::of_size(height, pixel, max),
                };
                (Grid::of_size(width, pixel, max), rows)
            }
        };
        let original = Size::new(columns.count, rows.count);

        let (natural_w, natural_h) = options.natural_size(input);
        let (window_w, window_h) = (window.width as f32, window.height as f32);
        let picture = match (options.zoom, options.aspect) {
            (Zoom::Fit, Aspect::Stretch) => window,
            (zoom, _) => {
                let scale = match zoom {
                    Zoom::Fit => (window_w / natural_w).min(window_h / natural_h),
                    Zoom::Fixed(z) => z,
                };
                Size::new(
                    (natural_w * scale).round() as u32,
                    (natural_h * scale).round() as u32,
                )
            }
        }
        .clamped(max);

        let centre = |outer: u32, inner: u32| (outer as i32 - inner as i32) / 2;
        let turn = |s: Size| if options.rotated { s.transposed() } else { s };
        Self {
            content,
            columns,
            rows,
            original: turn(original),
            chain_viewport: turn(picture),
            placement: Rect {
                x: centre(window.width, picture.width),
                y: centre(window.height, picture.height),
                size: picture,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAX: u32 = 16384;

    fn options() -> DisplayOptions {
        DisplayOptions::default()
    }

    #[test]
    fn fit_letterboxes_and_centres() {
        let g = Geometry::compute(
            Size::new(320, 240),
            Size::new(1920, 1080),
            &options(),
            None,
            MAX,
        );
        assert_eq!(g.placement.size, Size::new(1440, 1080));
        assert_eq!((g.placement.x, g.placement.y), (240, 0));
        assert_eq!(g.original, Size::new(320, 240));
    }

    #[test]
    fn pixel_size_recovers_the_native_resolution() {
        for (pixel, height) in [(5.4, 200), (4.5, 240), (2.25, 480), (3.0, 360)] {
            let o = DisplayOptions {
                pixel_size: pixel,
                ..options()
            };
            let g = Geometry::compute(Size::new(1920, 1080), Size::new(800, 600), &o, None, MAX);
            assert_eq!(g.original.height, height, "x{pixel}");
        }
    }

    /// The game pixel that each emulated one is read from, for a game that
    /// fills `shown` captured pixels in the middle.
    fn read(grid: Grid, length: u32, shown: u32, pixels: u32) -> Vec<i64> {
        let step = (grid.end - grid.start) / grid.count as f32;
        let bar = (length - shown) as f32 / 2.0;
        (0..grid.count)
            .map(|i| (grid.start + (i as f32 + 0.5) * step - 0.01).floor())
            .map(|at| ((at - bar) * pixels as f32 / shown as f32).floor() as i64)
            .filter(|p| (0..i64::from(pixels)).contains(p))
            .collect()
    }

    #[test]
    fn every_pixel_of_a_playstation_game_is_read_once() {
        let o = DisplayOptions {
            pixel_size: 6.0,
            lines: Some(216),
            ..options()
        };
        let g = Geometry::compute(Size::new(2560, 1440), Size::new(2560, 1440), &o, None, MAX);
        assert_eq!(g.original.height, 216);
        assert!(read(g.rows, 1440, 1440, 216).into_iter().eq(0..216));
        assert!(read(g.columns, 2560, 1920, 320).into_iter().eq(0..320));
    }

    #[test]
    fn games_with_bars_do_not_repeat_columns() {
        for (screen, shown, pixels) in [
            (1920, 1440, 320),
            (2560, 1920, 320),
            (3840, 2880, 320),
            (2560, 1792, 256),
            (1366, 1024, 256),
        ] {
            let grid = Grid::of_size(screen, shown as f32 / pixels as f32, MAX);
            let columns = read(grid, screen, shown, pixels);
            assert!(columns.into_iter().eq(0..pixels.into()), "{screen}");
        }
    }

    #[test]
    fn found_pixels_are_read_once_each() {
        let steps = |size: f32, offset: f32| Steps { size, offset };
        let found = Some(Lattice {
            columns: steps(6.0, 2.0),
            rows: steps(1440.0 / 216.0, 0.0),
        });
        let screen = Size::new(2560, 1440);
        let mut o = DisplayOptions {
            automatic: true,
            // These do not count.
            pixel_size: 3.0,
            lines: Some(100),
            ..options()
        };
        let g = Geometry::compute(screen, screen, &o, found, MAX);
        assert_eq!(g.original, Size::new(426, 216));
        assert!(read(g.rows, 1440, 1440, 216).into_iter().eq(0..216));
        assert!(read(g.columns, 2560, 1920, 320).into_iter().eq(0..320));
        // Without its bars and part of a row, and turned.
        o.crop = Crop {
            left: 320,
            right: 320,
            top: 11,
            bottom: 0,
        };
        let g = Geometry::compute(screen, screen, &o, found, MAX);
        assert_eq!(g.original, Size::new(320, 214));
        assert_eq!((g.columns.start, g.columns.end), (0.0, 1920.0));
        assert!((g.rows.start - 7.0 / 3.0).abs() < 0.01);
        assert!((g.rows.end - 1429.0).abs() < 0.01);
        o.rotated = true;
        let g = Geometry::compute(screen, screen, &o, found, MAX);
        assert_eq!(g.original, Size::new(214, 320));
        // Nothing found: as it is.
        let g = Geometry::compute(screen, screen, &o, None, MAX);
        assert_eq!(g.original, Size::new(1429, 1920));
        o.automatic = false;
        o.lines = None;
        let g = Geometry::compute(screen, screen, &o, found, MAX);
        assert_eq!(g.original.height, 640);
    }

    #[test]
    fn tall_pixels_turn_320x200_into_4_by_3() {
        let o = DisplayOptions {
            aspect: Aspect::PixelRatio(1.2),
            ..options()
        };
        let g = Geometry::compute(Size::new(320, 200), Size::new(4000, 1200), &o, None, MAX);
        assert_eq!(g.placement.size, Size::new(1600, 1200));
    }

    #[test]
    fn stretch_fills_the_window() {
        let o = DisplayOptions {
            aspect: Aspect::Stretch,
            ..options()
        };
        let g = Geometry::compute(Size::new(320, 200), Size::new(777, 333), &o, None, MAX);
        assert_eq!(g.placement.size, Size::new(777, 333));
    }

    #[test]
    fn fixed_zoom_may_overflow_the_window() {
        let o = DisplayOptions {
            zoom: Zoom::Fixed(2.0),
            ..options()
        };
        let g = Geometry::compute(Size::new(400, 300), Size::new(600, 700), &o, None, MAX);
        assert_eq!(g.placement.size, Size::new(800, 600));
        assert_eq!((g.placement.x, g.placement.y), (-100, 50));
    }

    #[test]
    fn rotation_transposes_the_chain_but_not_the_window() {
        let o = DisplayOptions {
            rotated: true,
            ..options()
        };
        let g = Geometry::compute(Size::new(240, 320), Size::new(480, 640), &o, None, MAX);
        assert_eq!(g.original, Size::new(320, 240));
        assert_eq!(g.chain_viewport, Size::new(640, 480));
        assert_eq!(g.placement.size, Size::new(480, 640));
    }

    #[test]
    fn excessive_crops_still_leave_a_pixel() {
        let o = DisplayOptions {
            crop: Crop {
                left: 500,
                top: 90,
                right: 500,
                bottom: 90,
            },
            ..options()
        };
        let g = Geometry::compute(Size::new(100, 100), Size::new(100, 100), &o, None, MAX);
        assert_eq!(g.content.size, Size::new(1, 1));
        assert_eq!(g.content.x, 99);
        assert!(!g.original.is_empty());
    }

    #[test]
    fn nonsense_options_do_not_produce_empty_sizes() {
        for pixel_size in [0.0, -1.0, f32::NAN, f32::INFINITY, 1e9] {
            let o = DisplayOptions {
                pixel_size,
                aspect: Aspect::PixelRatio(f32::NAN),
                zoom: Zoom::Fixed(0.0),
                ..options()
            };
            let g = Geometry::compute(Size::new(64, 64), Size::new(64, 64), &o, None, MAX);
            assert!(!g.original.is_empty() && !g.placement.size.is_empty());
            assert!(g.original.width <= MAX);
        }
        for lines in [0, u32::MAX] {
            let o = DisplayOptions {
                lines: Some(lines),
                ..options()
            };
            let g = Geometry::compute(Size::new(64, 64), Size::new(64, 64), &o, None, MAX);
            assert!((1..=MAX).contains(&g.original.height));
        }
    }
}
