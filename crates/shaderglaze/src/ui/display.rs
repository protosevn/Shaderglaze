//! How the input is prepared and shown: pixel size, proportions, cropping.

use std::cell::Cell;
use std::rc::Rc;

use adw::prelude::*;
use glaze_render::{Aspect, Crop, DisplayOptions, Size, Zoom};
use gtk::glib;

use crate::profile::{Profile, SNES};

const PIXEL_SIZES: [(f32, &str); 15] = [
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
        custom.set_digits(3);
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
    aspect: Choice,
    zoom: adw::ComboRow,
    frame_rate: adw::ComboRow,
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
                aspect.combo.upcast_ref(),
                aspect.custom.upcast_ref(),
                zoom.upcast_ref(),
                frame_rate.upcast_ref(),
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
        for combo in [&pixel_size.combo, &aspect.combo, &zoom, &frame_rate] {
            let notify = notify.clone();
            combo.connect_selected_notify(move |_| notify());
        }
        for spin in crop.iter().chain([&pixel_size.custom, &aspect.custom]) {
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
            aspect,
            zoom,
            frame_rate,
            flip_horizontal,
            flip_vertical,
            rotated,
            cursor,
            crop,
            quiet,
        }
    }

    pub fn options(&self) -> DisplayOptions {
        let [left, top, right, bottom] = self.crop.each_ref().map(|row| row.value() as u32);
        let ratio = self.aspect.get();
        DisplayOptions {
            pixel_size: self.pixel_size.get(),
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
        }
    }

    pub fn frame_divisor(&self) -> u32 {
        DIVISORS
            .get(self.frame_rate.selected() as usize)
            .copied()
            .unwrap_or(1)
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
        self.aspect.set(ratio_of(display.aspect));
        self.zoom.set_selected(match display.zoom {
            Zoom::Fit => 0,
            Zoom::Fixed(zoom) => nearest(&ZOOMS, zoom * 100.0) + 1,
        });
        self.frame_rate
            .set_selected(nearest(&DIVISORS, profile.frame_divisor as f32));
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
        let current = self.pixel_size.get();
        let mut sizes = PIXEL_SIZES.iter().map(|s| s.0);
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
}
