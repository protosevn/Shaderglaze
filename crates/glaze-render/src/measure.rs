//! Finds out how large the pixels of an enlarged picture are.
//!
//! Inside an enlarged pixel nothing changes, so all changes from one row to
//! the next lie at the edges of enlarged rows, at regular distances. The same
//! goes for columns. Smoothly scaled pictures change everywhere, and have no
//! such distance.

/// Where the emulated pixels lie along one side of the captured image: there
/// is an edge at `offset` and at every multiple of `size` from it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Steps {
    pub size: f32,
    pub offset: f32,
}

/// The emulated pixels in a captured image.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Lattice {
    pub columns: Steps,
    pub rows: Steps,
}

/// In how many places each row and column differs from the one before it.
#[derive(Debug, Clone, Default)]
pub struct Changes {
    pub columns: Side,
    pub rows: Side,
}

#[derive(Debug, Clone, Default)]
pub struct Side {
    /// The row or column of the captured image that comes first.
    pub start: u32,
    pub counts: Vec<u8>,
}

/// Smaller pixels cannot be told from smooth pictures, and matter less.
const SMALLEST: f64 = 2.0;
/// No side of a game's picture has fewer pixels than this.
const FEWEST: f64 = 90.0;
/// Edges fall on whole captured pixels, so they may be this far apart.
const TOLERANCE: f64 = 1.25;
/// The share of the changes that has to be at the edges. The rest may be a
/// title bar, a pointer or a message in front of the game.
const ENOUGH: f64 = 0.8;
/// A share that rules the steps out. By chance it is about a half at most.
const TOO_FEW: f64 = 0.7;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Finding {
    /// The picture is too empty to tell.
    Unclear,
    /// Its pixels are not enlarged, or not sharply.
    Nothing,
    Found(Steps, Evidence),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Evidence {
    /// Most steps are used, all over the side.
    Plenty,
    /// Few are, as with a logo on black, but it cannot be chance either.
    /// Larger pixels than the true ones may explain it as well.
    Sparse,
}

struct Edge {
    /// From the middle of the side, which keeps errors small.
    at: f64,
    weight: f64,
}

/// One side, prepared for comparing it with many step sizes.
struct Edges {
    list: Vec<Edge>,
    weight: f64,
    middle: f64,
    length: f64,
}

/// How well steps explain the edges.
struct Fit {
    size: f64,
    /// Of an edge, from the middle.
    offset: f64,
    /// Share of the changes that are at the steps.
    share: f64,
    /// Share of the steps, between the first and last used, with a change.
    used: f64,
    /// Share of the side between those two.
    span: f64,
    /// Steps with a change, and places with a change at a step.
    steps: f64,
    places: f64,
}

impl Fit {
    fn evidence(&self) -> Option<Evidence> {
        // The chance that so many unrelated places all fit some size, given
        // how many sizes and offsets there are to try.
        let unlikely = self.places * (self.size / TOLERANCE).ln() > 16.0;
        if self.share >= ENOUGH && self.used >= 0.5 && self.span >= 0.4 {
            Some(Evidence::Plenty)
        } else if self.share >= 0.97 && self.steps >= 0.97 * self.places && unlikely {
            // Thin lines, as in tables, have two edges next to each other.
            Some(Evidence::Sparse)
        } else {
            None
        }
    }
}

impl Edges {
    fn new(counts: &[u8]) -> Self {
        let middle = counts.len() as f64 / 2.0;
        let list: Vec<_> = counts
            .iter()
            .enumerate()
            // A single place may be a stray pixel.
            .filter(|&(_, &count)| count >= 2)
            .map(|(at, &count)| Edge {
                at: at as f64 - middle,
                weight: count.into(),
            })
            .collect();
        Self {
            weight: list.iter().map(|e| e.weight).sum(),
            list,
            middle,
            length: counts.len() as f64,
        }
    }

    /// A smaller set that stands for all, for trying many sizes quickly.
    fn sample(&self) -> Vec<(f64, f64)> {
        let every = self.list.len().div_ceil(192).max(1);
        self.list
            .chunks(every)
            .filter_map(|c| c.iter().max_by(|a, b| a.weight.total_cmp(&b.weight)))
            .map(|e| (e.at, e.weight))
            .collect()
    }

    /// The best offset for steps of this size, and the share it explains.
    fn align(edges: impl Iterator<Item = (f64, f64)>, size: f64) -> (f64, f64) {
        const PER_PIXEL: f64 = 4.0;
        let bins = ((size * PER_PIXEL).round() as usize).clamp(1, 512);
        let mut histogram = [0.0; 512];
        let (mut total, scale) = (0.0, bins as f64 / size);
        for (at, weight) in edges {
            let phase = at - (at / size).floor() * size;
            histogram[((phase * scale) as usize).min(bins - 1)] += weight;
            total += weight;
        }
        let width = ((TOLERANCE * scale).round() as usize).clamp(1, bins);
        let mut sum: f64 = histogram[..width].iter().sum();
        let mut best = (sum, 0);
        for first in 1..bins {
            sum += histogram[(first + width - 1) % bins] - histogram[first - 1];
            if sum > best.0 {
                best = (sum, first);
            }
        }
        let centre = (best.1 as f64 + width as f64 / 2.0) / scale;
        (centre, if total > 0.0 { best.0 / total } else { 0.0 })
    }

    /// Compares all edges with steps, after moving those to fit best.
    fn fit(&self, mut size: f64, mut offset: f64) -> Fit {
        let index = |at: f64, size: f64, offset: f64| ((at - offset) / size).round();
        for _ in 0..3 {
            // The line through all edges that belong to a step.
            let (mut n, mut k, mut y, mut kk, mut ky) = (0.0, 0.0, 0.0, 0.0, 0.0);
            for edge in &self.list {
                let i = index(edge.at, size, offset);
                if (edge.at - offset - i * size).abs() <= TOLERANCE / 2.0 {
                    n += 1.0;
                    k += i;
                    y += edge.at;
                    kk += i * i;
                    ky += i * edge.at;
                }
            }
            let spread = n * kk - k * k;
            if spread > 0.0 {
                size = (n * ky - k * y) / spread;
                offset = (y - size * k) / n;
            }
        }
        self.compare(size, offset)
    }

    fn compare(&self, size: f64, offset: f64) -> Fit {
        let (mut explained, mut steps) = (0.0, Vec::with_capacity(self.list.len()));
        for edge in &self.list {
            let i = ((edge.at - offset) / size).round();
            if (edge.at - offset - i * size).abs() <= TOLERANCE / 2.0 {
                explained += edge.weight;
                steps.push(i as i64);
            }
        }
        let places = steps.len() as f64;
        steps.dedup();
        let across = match (steps.first(), steps.last()) {
            (Some(first), Some(last)) => (last - first + 1) as f64,
            _ => 1.0,
        };
        Fit {
            size,
            offset,
            share: explained / self.weight.max(1.0),
            used: steps.len() as f64 / across,
            span: across * size / self.length.max(1.0),
            steps: steps.len() as f64,
            places,
        }
    }

    fn check(&self, steps: Steps, start: u32) -> Fit {
        self.compare(
            steps.size.into(),
            f64::from(steps.offset) - f64::from(start) - self.middle,
        )
    }

    /// The largest pixels that explain what changes where. Smaller ones, such
    /// as halves, always do as well.
    fn search(&self, start: u32) -> Finding {
        if self.list.len() < 16 {
            return Finding::Unclear;
        }
        if self.list.len() as f64 > self.length * 0.75 {
            return Finding::Nothing;
        }
        let sample = self.sample();
        let mut size = self.length / FEWEST;
        while size >= SMALLEST {
            let (offset, share) = Self::align(sample.iter().copied(), size);
            // The sample is rough, so be generous.
            if share >= TOO_FEW {
                let fit = self.fit(size, offset);
                if fit.size >= SMALLEST - 0.01
                    && let Some(evidence) = fit.evidence()
                {
                    return Finding::Found(self.tidy(&fit, start), evidence);
                }
            }
            // Moves the outermost edges by a quarter of a pixel.
            size -= size / (2.0 * self.length);
        }
        Finding::Nothing
    }

    /// Prefers numbers that make sense, if they are as good.
    fn tidy(&self, fit: &Fit, start: u32) -> Steps {
        let far = self.length / 2.0 / fit.size;
        let near = |size: f64| (size - fit.size).abs() * far < 0.15;
        let offset = fit.offset + self.middle;
        // They often fill the side exactly.
        let filling = self.length / (self.length / fit.size).round();
        let from_edge = offset - (offset / fit.size).round() * fit.size;
        let size = if near(filling) && from_edge.abs() < 0.6 {
            filling
        } else if near(fit.size.round()) {
            fit.size.round()
        } else {
            fit.size
        };
        // Where it starts depends on how the picture was enlarged, so only
        // small errors may be removed.
        let edge = f64::from(start) + offset;
        let edge = edge - (edge / size).round() * size;
        let offset = if (edge - edge.round()).abs() < 0.1 {
            edge.round()
        } else {
            edge
        }
        .rem_euclid(size);
        Steps {
            size: size as f32,
            offset: offset as f32,
        }
    }
}

/// Follows one side of the picture from frame to frame.
#[derive(Debug, Default)]
struct Follower {
    steps: Option<Steps>,
    /// They come from a small part of the picture, so they may be slightly off
    /// elsewhere.
    rough: bool,
    /// How often in a row there was something larger, or nothing at all.
    larger: u32,
    nothing: u32,
}

impl Follower {
    fn update(&mut self, side: &Side) {
        let edges = Edges::new(&side.counts);
        let now = self.steps.map(|steps| edges.check(steps, side.start));
        if let Some(fit) = &now
            && fit.evidence() == Some(Evidence::Plenty)
        {
            (self.larger, self.nothing) = (0, 0);
            if self.rough {
                let fit = edges.fit(fit.size, fit.offset);
                self.steps = Some(edges.tidy(&fit, side.start));
                self.rough = false;
            }
            return;
        }
        // Whatever it is now, it is not that any more.
        let wrong = now.is_none_or(|fit| fit.share < TOO_FEW);
        match edges.search(side.start) {
            Finding::Unclear => {}
            Finding::Nothing => {
                self.larger = 0;
                self.nothing += u32::from(wrong);
                // Fades and loading screens pass.
                if self.nothing >= 10 {
                    self.steps = None;
                }
            }
            // What is known explains it, too, and rests on more.
            Finding::Found(_, Evidence::Sparse) if !wrong => {
                (self.larger, self.nothing) = (0, 0);
            }
            Finding::Found(steps, evidence) => {
                self.nothing = 0;
                self.larger += 1;
                // A coarse picture may just happen not to use every row.
                if wrong || self.larger >= 6 {
                    self.steps = Some(steps);
                    self.rough = evidence == Evidence::Sparse;
                    self.larger = 0;
                }
            }
        }
    }
}

impl Follower {
    /// Whether the last pictures did not fit what is still believed.
    fn is_unsure(&self) -> bool {
        self.steps.is_some() && self.larger + self.nothing > 0
    }
}

/// Keeps track of the pixels of a picture that changes.
#[derive(Debug, Default)]
pub struct Tracker {
    columns: Follower,
    rows: Follower,
}

impl Tracker {
    /// Takes a new picture into account.
    pub fn update(&mut self, changes: &Changes) -> Option<Lattice> {
        self.columns.update(&changes.columns);
        self.rows.update(&changes.rows);
        // One side alone would give pixels of a shape that nothing has.
        Some(Lattice {
            columns: self.columns.steps?,
            rows: self.rows.steps?,
        })
    }

    /// Whether looking at the same picture again may change the answer.
    pub fn is_unsure(&self) -> bool {
        self.columns.is_unsure() || self.rows.is_unsure()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Small and repeatable.
    struct Dice(u64);

    impl Dice {
        fn roll(&mut self, sides: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % sides
        }
    }

    /// A side of `length` with `pixels` in the middle `shown` of it, of which
    /// `busy` in ten differ from the one before.
    fn side(length: u32, shown: u32, pixels: u32, busy: u64, round: f64) -> Side {
        let mut dice = Dice(u64::from(length * 31 + pixels) | 1);
        let mut counts = vec![0; length as usize];
        let (bar, scale) = ((length - shown) / 2, f64::from(shown) / f64::from(pixels));
        for i in 0..=pixels {
            let at = bar + (f64::from(i) * scale - round).ceil().max(0.0) as u32;
            if at > 0 && at < length && dice.roll(10) < busy {
                counts[at as usize] = 20 + dice.roll(200) as u8;
            }
        }
        Side { start: 0, counts }
    }

    fn found(side: &Side) -> Option<Steps> {
        let mut follower = Follower::default();
        follower.update(side);
        follower.steps
    }

    /// The emulated pixel that the middle of each step shows.
    fn shows(steps: Steps, length: u32, shown: u32, pixels: u32) -> Vec<i64> {
        let bar = f64::from(length - shown) / 2.0;
        let first = (-steps.offset / steps.size).floor() as i32;
        (first..)
            .map(|i| f64::from(steps.offset + (i as f32 + 0.5) * steps.size))
            .skip_while(|&at| at < 0.0)
            .take_while(|&at| at < length.into())
            .map(|at| ((at - 0.01).floor() + 0.5 - bar) * f64::from(pixels) / f64::from(shown))
            .map(|pixel| pixel.floor() as i64)
            .filter(|pixel| (0..pixels.into()).contains(pixel))
            .collect()
    }

    #[test]
    fn finds_the_pixels_of_many_games_on_many_screens() {
        for (length, shown, pixels) in [
            (1440, 1440, 216),
            (1440, 1440, 224),
            (1440, 1440, 239),
            (1440, 1440, 240),
            (1440, 1440, 480),
            (1440, 1440, 200),
            (1440, 1296, 144),
            (1080, 1080, 216),
            (1080, 1080, 224),
            (1080, 1080, 240),
            (1080, 1080, 480),
            (1920, 1440, 640),
            (2160, 2160, 240),
            (2160, 2160, 144),
            (2560, 1920, 320),
            (2560, 1920, 256),
            (2560, 1920, 368),
            (2560, 1920, 512),
            (2560, 1920, 640),
            (2560, 1792, 256),
            (2560, 1600, 160),
            (1920, 1440, 320),
            (1920, 1440, 256),
            (3840, 2880, 320),
        ] {
            for busy in [6, 10] {
                for round in [0.0, 0.5] {
                    let name = format!("{pixels} in {shown} of {length}, {busy}/10, {round}");
                    let side = side(length, shown, pixels, busy, round);
                    let steps = found(&side).unwrap_or_else(|| panic!("nothing: {name}"));
                    // What was found has to fit the picture it was found in.
                    let edges = Edges::new(&side.counts);
                    let share = edges.check(steps, side.start).share;
                    assert!(share > 0.99, "{share} of {name}: {steps:?}");
                    let shows = shows(steps, length, shown, pixels);
                    assert!(shows.into_iter().eq(0..pixels.into()), "{name}: {steps:?}");
                }
            }
        }
    }

    #[test]
    fn finds_nothing_in_smooth_or_detailed_pictures() {
        let mut dice = Dice(7);
        let smooth = (0..1440).map(|_| 30 + dice.roll(200) as u8).collect();
        let detailed = (0..1440)
            .map(|_| if dice.roll(10) < 6 { 90 } else { 0 })
            .collect();
        let sparse = (0..1440)
            .map(|_| if dice.roll(10) < 2 { 90 } else { 0 })
            .collect();
        for counts in [smooth, detailed, sparse] {
            assert_eq!(found(&Side { start: 0, counts }), None);
        }
        // Lines of text have a regular distance, but fill it.
        let text = (0..1440)
            .map(|y| if y % 20 < 13 { 60 } else { 0 })
            .collect();
        let text = Side {
            start: 0,
            counts: text,
        };
        assert_eq!(found(&text), None);
    }

    #[test]
    fn ignores_a_title_bar_and_starts_after_a_crop() {
        let mut side = side(1440, 1440, 240, 9, 0.0);
        for count in &mut side.counts[..50] {
            *count = 15;
        }
        assert_eq!(found(&side).unwrap().size, 6.0);
        side.start = 100;
        let steps = found(&side).unwrap();
        assert_eq!((steps.size, steps.offset % 6.0), (6.0, 100.0 % 6.0));
    }

    #[test]
    fn a_logo_on_black_is_enough() {
        // Only what is in the middle, as rows of text would be.
        let mut logo = side(1440, 1440, 240, 10, 0.0);
        let around = |from: usize, to: usize, side: &mut Side| {
            side.counts[..from].fill(0);
            side.counts[to..].fill(0);
        };
        around(650, 800, &mut logo);
        assert_eq!(found(&logo).unwrap().size, 6.0);
        // It says less than what was there before, but can contradict it.
        let mut follower = Follower::default();
        follower.update(&side(1440, 1440, 480, 9, 0.0));
        for _ in 0..20 {
            follower.update(&logo);
        }
        assert_eq!(follower.steps.unwrap().size, 3.0);
        let mut other = side(1440, 1440, 216, 10, 0.0);
        around(600, 900, &mut other);
        follower.update(&other);
        assert!((follower.steps.unwrap().size - 6.667).abs() < 0.02);
        follower.update(&side(1440, 1440, 216, 9, 0.5));
        let exact = Steps {
            size: 1440.0 / 216.0,
            offset: 0.0,
        };
        assert_eq!(follower.steps, Some(exact), "all of it says more");
        // A message at the size of the screen says nothing.
        let mut message = side(1440, 1440, 1440, 10, 0.0);
        around(700, 740, &mut message);
        assert_eq!(found(&message), None);
        // Nor does a table with thin lines.
        let counts = (0..1440).map(|y| if y % 40 < 2 { 200 } else { 0 });
        let table = Side {
            start: 0,
            counts: counts.collect(),
        };
        assert_eq!(found(&table), None);
    }

    #[test]
    fn follows_a_game_that_changes_its_resolution() {
        let mut follower = Follower::default();
        let black = side(1440, 1440, 216, 0, 0.0);
        let size = |follower: &Follower| follower.steps.map(|s| (1440.0 / s.size).round() as u32);
        follower.update(&black);
        assert_eq!(size(&follower), None);
        follower.update(&side(1440, 1440, 240, 9, 0.0));
        assert_eq!(size(&follower), Some(240));
        for _ in 0..50 {
            follower.update(&black);
        }
        assert_eq!(size(&follower), Some(240), "black says nothing");
        follower.update(&side(1440, 1440, 216, 9, 0.0));
        assert_eq!(size(&follower), Some(216));
        let video = Side {
            start: 0,
            counts: vec![99; 1440],
        };
        for _ in 0..9 {
            follower.update(&video);
        }
        assert_eq!(size(&follower), Some(216), "it may be a short fade");
        follower.update(&video);
        assert_eq!(size(&follower), None);
    }

    #[test]
    fn does_not_mistake_a_coarse_scene_for_larger_pixels() {
        let mut follower = Follower::default();
        let (fine, coarse) = (side(1440, 1440, 240, 9, 0.0), side(1440, 1440, 120, 9, 0.0));
        follower.update(&fine);
        for _ in 0..5 {
            follower.update(&coarse);
        }
        assert_eq!(follower.steps.unwrap().size, 6.0);
        follower.update(&coarse);
        assert_eq!(follower.steps.unwrap().size, 12.0);
        follower.update(&fine);
        assert_eq!(follower.steps.unwrap().size, 6.0);
    }
}
