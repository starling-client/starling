//! Whether frame generation shows more frames than the game does without it. Making frames takes
//! GPU time the real ones need: where they are fast already, or the GPU slow, that costs more
//! frames than it makes. Both are timed for a second, the better one runs for `HOLD`, then both
//! are timed again, as the view and the settings change.

use std::time::{Duration, Instant};

/// Not timed after a change: the frames under way and the present thread's start.
const SETTLE: Duration = Duration::from_millis(500);
const TIMED: Duration = Duration::from_secs(1);
const HOLD: Duration = Duration::from_secs(60);
/// The frames shown with it for each one without it that make it worth its delay.
const GAIN: f32 = 1.2;

pub struct Worth {
    /// Frame generation runs, to be timed or because it won.
    pub on: bool,
    /// The last timing's choice, which runs through menus and until the next timing.
    won: bool,
    /// When the running choice started, `None` before the first frame.
    since: Option<Instant>,
    /// Real frames since `SETTLE` ended.
    frames: u32,
    /// The choice timed first, and its real frames per second, while the other one is timed.
    first: Option<f32>,
    holding: bool,
}

impl Worth {
    pub fn new() -> Self {
        Self {
            on: true,
            won: true,
            since: None,
            frames: 0,
            first: None,
            holding: false,
        }
    }

    /// Frame generation can't run now (a menu): what was being timed starts over after it.
    pub fn interrupted(&mut self) {
        if !self.holding {
            (self.on, self.first, self.since) = (self.won, None, None);
        }
    }

    /// A real frame starts.
    pub fn frame(&mut self, now: Instant) {
        let since = *self.since.get_or_insert(now);
        let ran = now - since;
        if self.holding {
            if ran >= HOLD {
                (self.holding, self.since, self.frames) = (false, Some(now), 0);
            }
            return;
        }
        if ran < SETTLE {
            return;
        }
        self.frames += 1;
        if ran < SETTLE + TIMED {
            return;
        }
        let rate = self.frames as f32 / (ran - SETTLE).as_secs_f32();
        (self.since, self.frames) = (Some(now), 0);
        let Some(first) = self.first.take() else {
            self.first = Some(rate);
            self.on = !self.on;
            return;
        };
        let (with, without) = if self.on {
            (rate, first)
        } else {
            (first, rate)
        };
        // One made frame for each real one.
        self.won = 2.0 * with >= GAIN * without;
        (self.on, self.holding) = (self.won, true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs for `seconds` at these real frame rates; how long it was on.
    fn run(worth: &mut Worth, now: &mut Instant, seconds: f32, with: f32, without: f32) -> f32 {
        let (mut left, mut on) = (seconds, 0.0);
        while left > 0.0 {
            worth.frame(*now);
            let dt = 1.0 / if worth.on { with } else { without };
            on += if worth.on { dt } else { 0.0 };
            *now += Duration::from_secs_f32(dt);
            left -= dt;
        }
        on
    }

    /// A frame limit's 60 become 120: it stays. 30 real frames made 60 where 59 ran without it:
    /// it goes. Once the game is slow enough to gain from it, the next timing brings it back.
    #[test]
    fn it_runs_where_it_shows_more_frames() {
        let mut now = Instant::now();
        let mut worth = Worth::new();
        run(&mut worth, &mut now, 4.0, 60.0, 60.0);
        assert!(worth.on && worth.holding);

        let mut worth = Worth::new();
        run(&mut worth, &mut now, 4.0, 30.0, 59.0);
        assert!(!worth.on && worth.holding);
        assert_eq!(run(&mut worth, &mut now, 50.0, 30.0, 59.0), 0.0);
        run(&mut worth, &mut now, 15.0, 25.0, 30.0);
        assert!(worth.on && worth.holding);
    }

    /// A menu during a timing neither ends it nor counts in it.
    #[test]
    fn a_menu_starts_the_timing_over() {
        let mut now = Instant::now();
        let mut worth = Worth::new();
        run(&mut worth, &mut now, 2.0, 60.0, 60.0);
        assert!(!worth.on);
        worth.interrupted();
        assert!(worth.on);
        now += Duration::from_secs(30);
        run(&mut worth, &mut now, 4.0, 60.0, 60.0);
        assert!(worth.on && worth.holding);
    }
}
