//! Shows each frame of a game in several parts, on screens that are fast
//! enough. Some shaders use this to follow the beam of a CRT down the screen.

use std::time::Duration;

use glaze_render::{Moment, PartUse};

/// Frames per second that games and shaders are made for.
const GAME_RATE: f64 = 60.0;

/// In how many parts each frame is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Parts {
    /// As many as the screen has time for, if the shader does nothing without.
    #[default]
    Automatic,
    /// Just one turns it off.
    Fixed(u32),
}

impl Parts {
    /// How many to use for a shader, at this many pictures per second.
    pub fn count(self, shader: PartUse, rate: f64) -> u32 {
        match (self, shader) {
            (_, PartUse::Ignores) | (Self::Automatic, PartUse::Reads) => 1,
            (Self::Automatic, PartUse::Needs) => fitting(rate),
            (Self::Fixed(count), _) => count.max(1),
        }
    }
}

/// The parts that a frame can have at this many pictures per second.
fn fitting(rate: f64) -> u32 {
    let count = (rate / GAME_RATE).round().max(1.0);
    // Rather too fast than too slow, which flickers.
    let count = if rate / count < 54.0 {
        count - 1.0
    } else {
        count
    };
    count.max(1.0) as u32
}

/// The part to show at the n-th picture.
pub fn moment(picture: u64, parts: u32) -> Moment {
    let count = u64::from(parts.max(1));
    // Shaders calculate with these numbers as 32-bit floats, which lose
    // precision when they grow for hours. The beam simulator makes even counts
    // of parts longer by a thousandth, so that LCDs wear evenly, and with this
    // period it does not notice either.
    let period = 2 * (1000 * count + 1);
    Moment {
        frame: (picture / count % period) as u32,
        part: (picture % count) as u32 + 1,
        parts: parts.max(1),
    }
}

/// How many of the captured frames that wait to go on by, given how long ago
/// each arrived, oldest first.
pub fn frames_to_take(ages: &[Duration]) -> usize {
    match ages {
        // It came just in time, and the next may come just too late. Staying
        // one behind is better than to show some twice and skip others.
        [.., _, newest] if *newest < Duration::from_millis(6) => ages.len() - 1,
        _ => ages.len(),
    }
}

/// Watches whether the parts arrive on time. If not, the beam would visibly
/// crawl down the screen, or make it flash.
#[derive(Debug, Default)]
pub struct Watch {
    pictures: u32,
    drawing: Duration,
    showing: Duration,
    /// How often in a row it was too slow.
    strikes: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Fine,
    /// Drawing takes this many refreshes.
    SlowShader(u32),
    /// The desktop does not show as many pictures as the screen could.
    SlowScreen,
}

impl Watch {
    /// Notes that a new picture took `drawing`, and `showing` since the last.
    /// `refresh` is the time between two pictures of the screen.
    pub fn note(&mut self, drawing: Duration, showing: Duration, refresh: Duration) -> Verdict {
        if showing > Duration::from_millis(100) {
            // There was a break, not a slow picture.
            self.restart();
            return Verdict::Fine;
        }
        self.pictures += 1;
        self.drawing += drawing;
        self.showing += showing;
        // Long enough to look past a single hiccup, short enough to spare the
        // eyes.
        if self.showing < Duration::from_millis(400) || self.pictures < 8 {
            return Verdict::Fine;
        }
        let (drawing, showing) = (self.drawing / self.pictures, self.showing / self.pictures);
        self.restart();
        let refreshes = |time: Duration| time.as_secs_f64() / refresh.as_secs_f64();
        let verdict = if refreshes(drawing) > 0.95 {
            Verdict::SlowShader((refreshes(drawing) * 1.1).ceil().max(2.0) as u32)
        } else if refreshes(showing) > 1.25 {
            Verdict::SlowScreen
        } else {
            Verdict::Fine
        };
        self.strikes = match verdict {
            Verdict::Fine => 0,
            _ => self.strikes + 1,
        };
        // Something that loads can slow everything down for a moment.
        if self.strikes < 3 {
            return Verdict::Fine;
        }
        self.strikes = 0;
        verdict
    }

    /// Starts to measure anew, after the picture was hidden for a while.
    pub fn restart(&mut self) {
        *self = Self {
            strikes: self.strikes,
            ..Self::default()
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn as_many_parts_as_fit() {
        let count = |rate| Parts::Automatic.count(PartUse::Needs, rate);
        for (rate, parts) in [
            (59.94, 1),
            (75.0, 1),
            (100.0, 1),
            (119.88, 2),
            (144.0, 2),
            (165.0, 3),
            (239.76, 4),
            (359.999, 6),
            (480.0, 8),
        ] {
            assert_eq!(count(rate), parts, "{rate} Hz");
        }
        assert_eq!(Parts::Automatic.count(PartUse::Reads, 360.0), 1);
        assert_eq!(Parts::Fixed(4).count(PartUse::Reads, 360.0), 4);
        assert_eq!(Parts::Fixed(4).count(PartUse::Ignores, 360.0), 1);
        assert_eq!(Parts::Fixed(0).count(PartUse::Needs, 360.0), 1);
    }

    #[test]
    fn parts_follow_each_other() {
        let seen: Vec<_> = (0..7)
            .map(|n| moment(n, 3))
            .map(|m| (m.frame, m.part))
            .collect();
        assert_eq!(
            seen,
            [(0, 1), (0, 2), (0, 3), (1, 1), (1, 2), (1, 3), (2, 1)]
        );
        assert_eq!(moment(5, 1), Moment::whole(5));
    }

    /// Where the beam simulator thinks the beam is, by its own formula.
    fn beam(picture: u64, parts: u32) -> f64 {
        let m = moment(picture, parts);
        let length = f64::from(parts) + if parts.is_multiple_of(2) { 0.001 } else { 0.0 };
        f64::from(m.frame * m.parts + m.part) % length
    }

    #[test]
    fn the_beam_does_not_jump_when_the_count_starts_over() {
        for parts in [2, 3, 4, 6, 8] {
            let last = 2 * (1000 * u64::from(parts) + 1) * u64::from(parts) - 1;
            assert_eq!(moment(last + 1, parts).frame, 0);
            let length = f64::from(parts) + if parts.is_multiple_of(2) { 0.001 } else { 0.0 };
            for picture in [last - 1, last, last + 1] {
                let step = (beam(picture + 1, parts) - beam(picture, parts)).rem_euclid(length);
                assert!((step - 1.0).abs() < 1e-6, "{parts} parts: {step}");
            }
        }
    }

    #[test]
    fn frames_that_come_just_in_time_do_not_stutter() {
        // Frames of a game that is slightly slower or faster than the screen,
        // each up to 3 ms late.
        for pace in [0.998, 1.002] {
            let (mut arrived, mut shown, mut slips) = (0_u32, 0, 0);
            let mut waiting: Vec<f64> = Vec::new();
            let at = |n: u32| {
                f64::from(n) * 16.667 * pace
                    + f64::from(n.wrapping_mul(2_654_435_761) % 300) / 100.0
            };
            for frame in 0..6000 {
                let now = f64::from(frame) * 16.667;
                while at(arrived) <= now {
                    waiting.push(at(arrived));
                    arrived += 1;
                }
                let ages: Vec<_> = waiting
                    .iter()
                    .map(|at| Duration::from_secs_f64((now - at) / 1000.0))
                    .collect();
                let count = frames_to_take(&ages);
                waiting.drain(..count);
                shown += count;
                slips += u32::from(count != 1);
            }
            // 0.2 % of 6000 frames have to be skipped or shown twice.
            assert!((11..=15).contains(&slips), "{slips} slips at {pace}");
            assert!((5980..=6015).contains(&shown));
        }
    }

    #[test]
    fn notices_what_cannot_keep_up() {
        let ms = |ms: f64| Duration::from_secs_f64(ms / 1000.0);
        let run = |drawing: f64, showing: f64| {
            let mut watch = Watch::default();
            let mut verdicts = (0..1000).map(|_| watch.note(ms(drawing), ms(showing), ms(2.78)));
            verdicts.find(|v| *v != Verdict::Fine)
        };
        assert_eq!(run(1.5, 2.78), None);
        assert_eq!(run(4.0, 4.1), Some(Verdict::SlowShader(2)));
        assert_eq!(run(6.0, 6.1), Some(Verdict::SlowShader(3)));
        assert_eq!(run(0.5, 16.7), Some(Verdict::SlowScreen));
        assert_eq!(run(0.5, 500.0), None);
    }

    #[test]
    fn a_moment_of_trouble_changes_nothing() {
        let ms = |ms: f64| Duration::from_secs_f64(ms / 1000.0);
        let mut watch = Watch::default();
        for _ in 0..20 {
            // 0.6 seconds of trouble, then 0.8 without.
            let slow = std::iter::repeat_n((5.0, 10.0), 60);
            let fine = std::iter::repeat_n((1.0, 2.78), 290);
            for (drawing, showing) in slow.chain(fine) {
                let verdict = watch.note(ms(drawing), ms(showing), ms(2.78));
                assert_eq!(verdict, Verdict::Fine);
            }
        }
    }
}
