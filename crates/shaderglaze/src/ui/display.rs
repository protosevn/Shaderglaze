//! How the input is prepared and shown: pixel size, proportions, cropping.

use std::cell::Cell;
use std::rc::Rc;

use adw::prelude::*;
use glaze_render::{Aspect, Crop, DisplayOptions, Lattice, Size, Zoom};
use gtk::glib;

use crate::hdr::Hdr;
use crate::parts::Parts;
use crate::profile::{Profile, SNES};

/// Stands for measuring the size in the picture.
const AUTOMATIC: f32 = 0.0;

const PIXEL_SIZES: [(f32, &str); 16] = [
    (AUTOMATIC, "Automatic"),
    (1.0, "1×"),
    (2.0, "2×"),
    (2.25, "2.25× (480p on 1080p)"),
    (3.0, "3×"),
    (4.0, "4×"),
    (4.5, "4.5× (240p on 1080p)"),
    (5.0, "5×"),
    (5.4, "5.4× (200p on 1080p)"),
    (6.0, "6× (240p on 1440p)"),
    (7.0, "7×"),
    (7.2, "7.2× (200p on 1440p)"),
    (8.0, "8×"),
    (9.0, "9× (240p on 4K)"),
    (10.0, "10×"),
    (10.8, "10.8× (200p on 4K)"),
];

/// Stands for as many lines as the pixel size makes.
const NOT_SET: f32 = 0.0;

const LINES: [(f32, &str); 7] = [
    (NOT_SET, "Not set"),
    (200.0, "200 lines (DOS)"),
    (216.0, "216 lines"),
    (224.0, "224 lines (SNES)"),
    (240.0, "240 lines"),
    (288.0, "288 lines (PAL)"),
    (480.0, "480 lines"),
];

const ASPECTS: [(Aspect, &str); 8] = [
    (Aspect::PixelRatio(1.0), "Square pixels"),
    (Aspect::PixelRatio(1.2), "1.2 (DOS, NTSC)"),
    (Aspect::PixelRatio(0.9375), "0.94 (PAL)"),
    (Aspect::PixelRatio(0.8), "0.8 (NES)"),
    (Aspect::PixelRatio(SNES), "0.86 (SNES)"),
    (Aspect::PixelRatio(0.5), "0.5 (double wide)"),
    (Aspect::PixelRatio(2.0), "2.0 (double tall)"),
    (Aspect::Stretch, "Fill the window"),
];

const ZOOMS: [u32; 16] = [
    25, 50, 75, 100, 150, 200, 250, 300, 350, 400, 500, 600, 700, 800, 900, 1000,
];

const DIVISORS: [u32; 15] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 12, 14, 16, 18, 20];

/// The first stands for turning it off.
const PARTS: [u32; 11] = [1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 16];

/// A drop-down list whose last entry reveals a field for any other value.
struct Choice {
    combo: adw::ComboRow,
    custom: adw::SpinRow,
    values: Vec<f32>,
}

impl Choice {
    fn new(
        title: &str,
        subtitle: &str,
        custom_title: &str,
        options: &[(f32, &str)],
        range: (f64, f64, f64),
    ) -> Self {
        let mut names: Vec<&str> = options.iter().map(|o| o.1).collect();
        names.push("Custom");
        let combo = combo(title, subtitle, &names);
        let custom = adw::SpinRow::with_range(range.0, range.1, range.2);
        custom.set_title(custom_title);
        custom.set_digits(if range.2 < 1.0 { 3 } else { 0 });
        custom.set_visible(false);
        combo.connect_selected_notify(glib::clone!(
            #[weak]
            custom,
            move |combo| custom.set_visible(combo.selected() + 1 == combo_length(combo))
        ));
        Self {
            combo,
            custom,
            values: options.iter().map(|o| o.0).collect(),
        }
    }

    fn get(&self) -> f32 {
        self.values
            .get(self.combo.selected() as usize)
            .copied()
            .unwrap_or(self.custom.value() as f32)
    }

    fn set(&self, value: f32) {
        let known = self.values.iter().position(|v| (v - value).abs() < 1e-4);
        self.custom.set_value(value.into());
        self.combo
            .set_selected(known.unwrap_or(self.values.len()) as u32);
    }
}

fn combo(title: &str, subtitle: &str, names: &[&str]) -> adw::ComboRow {
    adw::ComboRow::builder()
        .title(title)
        .subtitle(subtitle)
        .model(&gtk::StringList::new(names))
        .build()
}

fn combo_length(combo: &adw::ComboRow) -> u32 {
    combo.model().map_or(0, |m| m.n_items())
}

const HDR_HINT: &str = "For games started from here";
const PARTS_HINT: &str = "For CRT beam shaders";

/// Stands for [`Aspect::Stretch`] in a list of pixel ratios.
const STRETCH: f32 = 0.0;

fn ratio_of(aspect: Aspect) -> f32 {
    match aspect {
        Aspect::PixelRatio(ratio) => ratio,
        Aspect::Stretch => STRETCH,
    }
}

pub struct DisplayPage {
    pub root: adw::PreferencesPage,
    pixel_size: Choice,
    /// The pixels in the picture, if the size is automatic.
    found: Cell<Option<Lattice>>,
    lines: Choice,
    aspect: Choice,
    zoom: adw::ComboRow,
    frame_rate: adw::ComboRow,
    parts: adw::ComboRow,
    hdr: adw::ComboRow,
    white: adw::SpinRow,
    flip_horizontal: adw::SwitchRow,
    flip_vertical: adw::SwitchRow,
    rotated: adw::SwitchRow,
    cursor: adw::SwitchRow,
    /// Left, top, right, bottom.
    crop: [adw::SpinRow; 4],
    /// Set while the controls are changed by the program.
    quiet: Rc<Cell<bool>>,
}

impl DisplayPage {
    /// `changed` is called after the user changed something.
    pub fn new(changed: impl Fn() + 'static) -> Self {
        let pixel_size = Choice::new(
            "Pixel size",
            "Screen pixels per original pixel",
            "Custom pixel size",
            &PIXEL_SIZES,
            (1.0, 32.0, 0.05),
        );
        let lines = Choice::new(
            "Original height",
            "If the pixel size does not fit it",
            "Custom number of lines",
            &LINES,
            (50.0, 2160.0, 1.0),
        );
        let aspects = ASPECTS.map(|(aspect, name)| (ratio_of(aspect), name));
        let aspect = Choice::new(
            "Pixel shape",
            "Height compared to width",
            "Custom ratio",
            &aspects,
            (0.1, 10.0, 0.01),
        );
        let zooms: Vec<String> = ZOOMS.iter().map(|z| format!("{z}%")).collect();
        let mut names = vec!["Fit window"];
        names.extend(zooms.iter().map(String::as_str));
        let zoom = combo("Zoom", "", &names);
        let rates: Vec<String> = DIVISORS
            .iter()
            .map(|&n| {
                if n == 1 {
                    "Every refresh".into()
                } else {
                    format!("1 in {n} refreshes")
                }
            })
            .collect();
        let rates: Vec<&str> = rates.iter().map(String::as_str).collect();
        let frame_rate = combo("Frame rate", "", &rates);

        let counts = PARTS.map(|n| match n {
            1 => "Off".to_owned(),
            n => format!("{n} per game frame"),
        });
        let mut names = vec!["Automatic"];
        names.extend(counts.iter().map(String::as_str));
        let parts = combo("In-between frames", PARTS_HINT, &names);

        let hdr = combo("HDR", HDR_HINT, &["Automatic", "Off", "On"]);
        let white = adw::SpinRow::with_range(50.0, 2000.0, 10.0);
        white.set_title("HDR brightness");
        white.set_subtitle("Of white, in nits");
        let switch = |title: &str, subtitle: &str| {
            adw::SwitchRow::builder()
                .title(title)
                .subtitle(subtitle)
                .build()
        };
        let flip_horizontal = switch("Flip horizontally", "");
        let flip_vertical = switch("Flip vertically", "");
        let rotated = switch("Vertical scanlines", "For games on a turned monitor");
        let cursor = switch("Show mouse pointer", "In captured screens and windows");
        let crop = ["Left", "Top", "Right", "Bottom"].map(|title| {
            let row = adw::SpinRow::with_range(0.0, 16384.0, 1.0);
            row.set_title(title);
            row
        });

        let root = adw::PreferencesPage::new();
        let group = |title: &str, rows: &[&gtk::Widget]| {
            let group = adw::PreferencesGroup::builder().title(title).build();
            for row in rows {
                group.add(*row);
            }
            root.add(&group);
        };
        group(
            "Picture",
            &[
                pixel_size.combo.upcast_ref(),
                pixel_size.custom.upcast_ref(),
                lines.combo.upcast_ref(),
                lines.custom.upcast_ref(),
                aspect.combo.upcast_ref(),
                aspect.custom.upcast_ref(),
                zoom.upcast_ref(),
                frame_rate.upcast_ref(),
                parts.upcast_ref(),
                hdr.upcast_ref(),
                white.upcast_ref(),
            ],
        );
        group(
            "Orientation",
            &[
                flip_horizontal.upcast_ref(),
                flip_vertical.upcast_ref(),
                rotated.upcast_ref(),
            ],
        );
        group("Capture", &[cursor.upcast_ref()]);
        group("Crop", &crop.each_ref().map(|row| row.upcast_ref()));

        let quiet = Rc::new(Cell::new(false));
        let notify: Rc<dyn Fn()> = Rc::new({
            let quiet = quiet.clone();
            move || {
                if !quiet.get() {
                    changed();
                }
            }
        });
        for combo in [
            &pixel_size.combo,
            &lines.combo,
            &aspect.combo,
            &zoom,
            &frame_rate,
            &parts,
            &hdr,
        ] {
            let notify = notify.clone();
            combo.connect_selected_notify(move |_| notify());
        }
        for spin in crop
            .iter()
            .chain([&pixel_size.custom, &lines.custom, &aspect.custom, &white])
        {
            let notify = notify.clone();
            spin.connect_value_notify(move |_| notify());
        }
        for switch in [&flip_horizontal, &flip_vertical, &rotated, &cursor] {
            let notify = notify.clone();
            switch.connect_active_notify(move |_| notify());
        }
        Self {
            root,
            pixel_size,
            found: Cell::new(None),
            lines,
            aspect,
            zoom,
            frame_rate,
            parts,
            hdr,
            white,
            flip_horizontal,
            flip_vertical,
            rotated,
            cursor,
            crop,
            quiet,
        }
    }

    /// Shows what the engine found out about the picture.
    pub fn set_found(&self, found: Option<Lattice>) {
        self.found.set(found);
        self.describe_pixel_size();
    }

    fn is_automatic(&self) -> bool {
        self.pixel_size.get() == AUTOMATIC
    }

    /// Keeps what depends on the way the pixel size is chosen up to date.
    pub fn describe_pixel_size(&self) {
        let automatic = self.is_automatic();
        self.pixel_size.combo.set_subtitle(&match self.found.get() {
            _ if !automatic => "Screen pixels per original pixel".into(),
            None => "Measured in the picture, unless it is smoothed".into(),
            Some(found) => format!("Measured in the picture: {}", describe(found)),
        });
        self.lines.combo.set_visible(!automatic);
        let custom = self.lines.combo.selected() + 1 == combo_length(&self.lines.combo);
        self.lines.custom.set_visible(!automatic && custom);
    }

    pub fn options(&self) -> DisplayOptions {
        let [left, top, right, bottom] = self.crop.each_ref().map(|row| row.value() as u32);
        let ratio = self.aspect.get();
        let automatic = self.is_automatic();
        DisplayOptions {
            automatic,
            pixel_size: if automatic {
                self.pixel_size.custom.value() as f32
            } else {
                self.pixel_size.get()
            },
            lines: Some(self.lines.get())
                .filter(|&lines| lines != NOT_SET)
                .map(|lines| lines.round() as u32),
            aspect: if ratio == STRETCH {
                Aspect::Stretch
            } else {
                Aspect::PixelRatio(ratio)
            },
            zoom: match self.zoom.selected() {
                0 => Zoom::Fit,
                n => Zoom::Fixed(ZOOMS.get(n as usize - 1).map_or(1.0, |&z| z as f32 / 100.0)),
            },
            flip_horizontal: self.flip_horizontal.is_active(),
            flip_vertical: self.flip_vertical.is_active(),
            rotated: self.rotated.is_active(),
            crop: Crop {
                left,
                top,
                right,
                bottom,
            },
            white: self.white.value() as f32,
        }
    }

    pub fn frame_divisor(&self) -> u32 {
        DIVISORS
            .get(self.frame_rate.selected() as usize)
            .copied()
            .unwrap_or(1)
    }

    pub fn parts(&self) -> Parts {
        match self.parts.selected() {
            0 => Parts::Automatic,
            n => Parts::Fixed(PARTS.get(n as usize - 1).copied().unwrap_or(1)),
        }
    }

    /// Shows in how many parts the frames are drawn now.
    pub fn set_parts_in_use(&self, count: u32) {
        self.parts.set_subtitle(&match count {
            0 | 1 => PARTS_HINT.to_owned(),
            count => format!("Now {count} pictures per game frame"),
        });
    }

    pub fn hdr(&self) -> Hdr {
        match self.hdr.selected() {
            1 => Hdr::Off,
            2 => Hdr::On,
            _ => Hdr::Automatic,
        }
    }

    /// Shows whether the picture is HDR now.
    pub fn set_hdr_in_use(&self, on: bool) {
        self.hdr
            .set_subtitle(if on { "In use now" } else { HDR_HINT });
    }

    pub fn cursor(&self) -> bool {
        self.cursor.is_active()
    }

    pub fn set_cursor(&self, visible: bool) {
        self.cursor.set_active(visible);
    }

    /// Shows a profile's settings without reporting them as changes.
    pub fn set(&self, profile: &Profile) {
        self.quiet.set(true);
        let display = &profile.display;
        self.pixel_size.set(display.pixel_size);
        if display.automatic {
            // The other one stays in the field, to go back to.
            self.pixel_size.combo.set_selected(0);
        }
        self.lines
            .set(display.lines.map_or(NOT_SET, |lines| lines as f32));
        if display.lines.is_none() {
            // Something sensible to start from.
            self.lines.custom.set_value(240.0);
        }
        self.aspect.set(ratio_of(display.aspect));
        self.zoom.set_selected(match display.zoom {
            Zoom::Fit => 0,
            Zoom::Fixed(zoom) => nearest(&ZOOMS, zoom * 100.0) + 1,
        });
        self.frame_rate
            .set_selected(nearest(&DIVISORS, profile.frame_divisor as f32));
        self.parts.set_selected(match profile.parts {
            Parts::Automatic => 0,
            Parts::Fixed(count) => nearest(&PARTS, count as f32) + 1,
        });
        self.hdr.set_selected(match profile.hdr {
            Hdr::Automatic => 0,
            Hdr::Off => 1,
            Hdr::On => 2,
        });
        self.white.set_value(display.white.into());
        self.flip_horizontal.set_active(display.flip_horizontal);
        self.flip_vertical.set_active(display.flip_vertical);
        self.rotated.set_active(display.rotated);
        self.cursor.set_active(profile.cursor);
        let crop = display.crop;
        for (row, value) in self
            .crop
            .iter()
            .zip([crop.left, crop.top, crop.right, crop.bottom])
        {
            row.set_value(value.into());
        }
        self.quiet.set(false);
        self.describe_pixel_size();
    }

    /// Limits cropping to the size of the input.
    pub fn set_input(&self, size: Size) {
        for (row, length) in
            self.crop
                .iter()
                .zip([size.width, size.height, size.width, size.height])
        {
            // A profile may already hold values for a larger input.
            let upper = f64::from(length.saturating_sub(1)).max(row.value());
            row.adjustment().set_upper(upper);
        }
    }

    /// Goes to the next larger or smaller pixel size and returns it.
    pub fn step_pixel_size(&self, larger: bool) -> f32 {
        let current = match self.pixel_size.get() {
            AUTOMATIC => self.found.get().map_or(1.0, |found| found.columns.size),
            size => size,
        };
        let mut sizes = PIXEL_SIZES.iter().map(|s| s.0).filter(|&s| s != AUTOMATIC);
        let next = if larger {
            sizes.find(|&s| s > current + 1e-4)
        } else {
            sizes.rev().find(|&s| s < current - 1e-4)
        };
        let next = next.unwrap_or(current);
        self.pixel_size.set(next);
        next
    }
}

/// Such as “6 × 6.67”.
fn describe(found: Lattice) -> String {
    let number = |size: f32| {
        let text = format!("{size:.2}");
        text.trim_end_matches('0').trim_end_matches('.').to_owned()
    };
    let (width, height) = (number(found.columns.size), number(found.rows.size));
    if width == height {
        format!("{width}×")
    } else {
        format!("{width} × {height}")
    }
}

/// Position of the value closest to `wanted`.
fn nearest(values: &[u32], wanted: f32) -> u32 {
    let distance = |v: u32| (v as f32 - wanted).abs();
    let best =
        (0..values.len()).min_by(|&a, &b| distance(values[a]).total_cmp(&distance(values[b])));
    best.unwrap_or(0) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_picks_the_closest() {
        assert_eq!(ZOOMS[nearest(&ZOOMS, 160.0) as usize], 150);
        assert_eq!(DIVISORS[nearest(&DIVISORS, 11.4) as usize], 12);
        assert_eq!(nearest(&ZOOMS, 0.0), 0);
    }

    #[test]
    fn found_sizes_are_short() {
        let steps = |size: f32| glaze_render::Steps { size, offset: 0.0 };
        let found = |columns: f32, rows: f32| {
            describe(Lattice {
                columns: steps(columns),
                rows: steps(rows),
            })
        };
        assert_eq!(found(6.0, 1440.0 / 216.0), "6 × 6.67");
        assert_eq!(found(4.5, 4.501), "4.5×");
        assert_eq!(found(10.0, 10.0), "10×");
    }
}
