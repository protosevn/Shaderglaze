//! Works out how big everything is. Pure arithmetic, no Vulkan.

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
    /// Captured pixels per emulated pixel. A 1080p window showing 240p content
    /// has a pixel size of 4.5.
    pub pixel_size: f32,
    pub aspect: Aspect,
    pub zoom: Zoom,
    pub flip_horizontal: bool,
    pub flip_vertical: bool,
    /// Run the chain on the image turned by 90°, so scanlines are vertical.
    pub rotated: bool,
    pub crop: Crop,
}

impl Default for DisplayOptions {
    fn default() -> Self {
        Self {
            pixel_size: 1.0,
            aspect: Aspect::PixelRatio(1.0),
            zoom: Zoom::Fit,
            flip_horizontal: false,
            flip_vertical: false,
            rotated: false,
            crop: Crop::default(),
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
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Geometry {
    /// Part of the captured image in use.
    pub content: Rect,
    /// Size of the chain's `Original`, in the chain's orientation.
    pub original: Size,
    /// Size of the chain's `FinalViewport`, in the chain's orientation.
    pub chain_viewport: Size,
    /// Where the finished picture goes in the window. In fixed zoom it can be
    /// larger than the window.
    pub placement: Rect,
}

impl Geometry {
    pub fn compute(input: Size, window: Size, options: &DisplayOptions, max: u32) -> Self {
        let content = options.crop.apply(input);
        let pixel = if options.pixel_size.is_finite() {
            options.pixel_size.max(0.01)
        } else {
            1.0
        };
        // Rounding matters: 1080 / 5.4 is just under 200 in floating point.
        let shrink = |v: u32| (v as f32 / pixel).round() as u32;
        let original =
            Size::new(shrink(content.size.width), shrink(content.size.height)).clamped(max);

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
        let g = Geometry::compute(Size::new(320, 240), Size::new(1920, 1080), &options(), MAX);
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
            let g = Geometry::compute(Size::new(1920, 1080), Size::new(800, 600), &o, MAX);
            assert_eq!(g.original.height, height, "x{pixel}");
        }
    }

    #[test]
    fn tall_pixels_turn_320x200_into_4_by_3() {
        let o = DisplayOptions {
            aspect: Aspect::PixelRatio(1.2),
            ..options()
        };
        let g = Geometry::compute(Size::new(320, 200), Size::new(4000, 1200), &o, MAX);
        assert_eq!(g.placement.size, Size::new(1600, 1200));
    }

    #[test]
    fn stretch_fills_the_window() {
        let o = DisplayOptions {
            aspect: Aspect::Stretch,
            ..options()
        };
        let g = Geometry::compute(Size::new(320, 200), Size::new(777, 333), &o, MAX);
        assert_eq!(g.placement.size, Size::new(777, 333));
    }

    #[test]
    fn fixed_zoom_may_overflow_the_window() {
        let o = DisplayOptions {
            zoom: Zoom::Fixed(2.0),
            ..options()
        };
        let g = Geometry::compute(Size::new(400, 300), Size::new(600, 700), &o, MAX);
        assert_eq!(g.placement.size, Size::new(800, 600));
        assert_eq!((g.placement.x, g.placement.y), (-100, 50));
    }

    #[test]
    fn rotation_transposes_the_chain_but_not_the_window() {
        let o = DisplayOptions {
            rotated: true,
            ..options()
        };
        let g = Geometry::compute(Size::new(240, 320), Size::new(480, 640), &o, MAX);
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
        let g = Geometry::compute(Size::new(100, 100), Size::new(100, 100), &o, MAX);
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
            let g = Geometry::compute(Size::new(64, 64), Size::new(64, 64), &o, MAX);
            assert!(!g.original.is_empty() && !g.placement.size.is_empty());
            assert!(g.original.width <= MAX);
        }
    }
}
