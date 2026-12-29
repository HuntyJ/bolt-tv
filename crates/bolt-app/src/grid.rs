//! The programme guide as a grid: channels down the side, time across the top.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;

use bolt_enigma2::Event;

pub const HALF_HOUR: i64 = 1800;
/// The guide is loaded in pieces of this length.
pub const PIECE: i64 = 6 * 3600;
/// Receivers rarely know programmes further ahead.
const FURTHEST: i64 = 7 * 24 * 3600;

/// Programmes of every channel seen so far.
#[derive(Default)]
pub struct Programmes {
    /// By channel, then by start.
    events: HashMap<String, BTreeMap<i64, Event>>,
    /// Bouquets and pieces of time that are loaded or on their way.
    asked: HashSet<(usize, i64)>,
}

impl Programmes {
    pub fn add(&mut self, events: impl IntoIterator<Item = Event>) {
        for event in events.into_iter().filter(|e| e.duration > 0) {
            self.events
                .entry(event.channel.clone())
                .or_default()
                .insert(event.start, event);
        }
    }

    /// The starts of pieces needed to show `time` that were not asked for yet.
    /// From now on they count as asked for.
    pub fn ask(&mut self, bouquet: usize, time: Range<i64>) -> Vec<i64> {
        (time.start.div_euclid(PIECE)..=(time.end - 1).div_euclid(PIECE))
            .map(|n| n * PIECE)
            .filter(|piece| self.asked.insert((bouquet, *piece)))
            .collect()
    }

    /// Lets a piece that could not be loaded be asked for again.
    pub fn failed(&mut self, bouquet: usize, piece: i64) {
        self.asked.remove(&(bouquet, piece));
    }

    /// Lets everything about a bouquet be asked for again.
    pub fn changed(&mut self, bouquet: usize) {
        self.asked.retain(|(b, _)| *b != bouquet);
    }

    /// What fills a channel's row during `time`, without holes. Gaps in the
    /// guide become cells without a programme.
    pub fn row(&self, channel: &str, time: Range<i64>) -> Vec<Cell<'_>> {
        let mut cells = Vec::new();
        let mut at = time.start;
        let gap = |start, end| Cell {
            start,
            end,
            event: None,
        };
        if let Some(events) = self.events.get(channel) {
            // The programme running at the start may have begun long before.
            let first = events
                .range(..=time.start)
                .next_back()
                .map_or(time.start, |(start, _)| *start);
            let mut shown = events.range(first..time.end).peekable();
            while let Some((start, event)) = shown.next() {
                // A changed schedule can leave overlaps. The later one counts.
                let end = match shown.peek() {
                    Some((next, _)) => event.end().min(**next),
                    None => event.end(),
                };
                if end <= time.start {
                    continue;
                }
                if *start > at {
                    cells.push(gap(at, *start));
                }
                cells.push(Cell {
                    start: *start,
                    end,
                    event: Some(event),
                });
                at = end;
            }
        }
        if at < time.end {
            cells.push(gap(at, time.end));
        }
        cells
    }
}

/// One programme in a row, or a gap. Programmes can reach beyond the time shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell<'a> {
    pub start: i64,
    pub end: i64,
    pub event: Option<&'a Event>,
}

/// Which part of the guide is on screen, and what is selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct View {
    pub row: usize,
    /// The time at the left edge.
    pub from: i64,
    /// Seconds from the left edge to the right.
    pub span: i64,
    /// The selected programme is the one on at this time.
    pub at: i64,
}

impl View {
    pub fn new(row: usize, span: i64, now: i64) -> Self {
        Self {
            row,
            from: half_hour(now),
            span,
            at: now,
        }
    }

    pub fn time(&self) -> Range<i64> {
        self.from..self.from + self.span
    }

    /// The position of the selected cell in its row.
    pub fn selected(&self, cells: &[Cell]) -> usize {
        cells
            .iter()
            .position(|c| c.start <= self.at && self.at < c.end)
            .unwrap_or(0)
    }

    /// Selects the next programme of the same channel.
    pub fn later(&mut self, cells: &[Cell], now: i64) {
        let Some(cell) = cells.get(self.selected(cells)) else {
            return;
        };
        if cell.end >= half_hour(now) + FURTHEST {
            return;
        }
        self.at = cell.end;
        if self.at >= self.from + self.span - HALF_HOUR {
            self.from = half_hour(self.at) - HALF_HOUR;
        }
    }

    /// Selects the previous programme of the same channel, back to the one
    /// that is on now.
    pub fn earlier(&mut self, cells: &[Cell], now: i64) {
        let Some(cell) = cells.get(self.selected(cells)) else {
            return;
        };
        let first = half_hour(now);
        if cell.start <= first {
            return;
        }
        if cell.start > self.from {
            // The start of the previous one, as far as it is on screen.
            let index = self.selected(cells);
            self.at = match index.checked_sub(1).and_then(|i| cells.get(i)) {
                Some(previous) => previous.start.max(self.from),
                None => self.from,
            };
        } else {
            self.at = cell.start - 1;
            self.from = (half_hour(self.at) + 2 * HALF_HOUR - self.span).max(first);
        }
    }

    /// Moves through time by whole screens or days.
    pub fn skip(&mut self, seconds: i64, now: i64) {
        let first = half_hour(now);
        let last = first + FURTHEST - self.span;
        let from = (self.from + seconds).clamp(first, last);
        self.at = (self.at + from - self.from).max(now);
        self.from = from;
    }

    /// Goes back to the programmes that are on now.
    pub fn go_to(&mut self, now: i64) {
        self.from = half_hour(now);
        self.at = now;
    }

    /// Where a moment is, from 0 at the left edge to 1 at the right.
    pub fn place(&self, time: i64) -> f32 {
        ((time - self.from) as f32 / self.span as f32).clamp(0.0, 1.0)
    }
}

/// The last full or half hour, which holds for nearly every time zone.
fn half_hour(time: i64) -> i64 {
    time - time.rem_euclid(HALF_HOUR)
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: i64 = 3600;

    fn event(start: i64, end: i64) -> Event {
        Event {
            channel: "a".into(),
            title: format!("{start}"),
            start,
            duration: end - start,
            summary: String::new(),
            description: String::new(),
        }
    }

    fn programmes(times: &[(i64, i64)]) -> Programmes {
        let mut p = Programmes::default();
        p.add(times.iter().map(|(start, end)| event(*start, *end)));
        p
    }

    fn times(cells: &[Cell]) -> Vec<(i64, i64, bool)> {
        cells
            .iter()
            .map(|c| (c.start, c.end, c.event.is_some()))
            .collect()
    }

    #[test]
    fn fills_the_row_without_holes() {
        let p = programmes(&[(0, 2 * H), (3 * H, 4 * H), (4 * H, 9 * H), (9 * H, 10 * H)]);
        assert_eq!(
            times(&p.row("a", H..6 * H)),
            [
                (0, 2 * H, true),
                (2 * H, 3 * H, false),
                (3 * H, 4 * H, true),
                (4 * H, 9 * H, true)
            ]
        );
        assert_eq!(times(&p.row("b", H..6 * H)), [(H, 6 * H, false)]);
        // The last programme before the time shown is over already.
        assert_eq!(
            times(&p.row("a", 11 * H..12 * H)),
            [(11 * H, 12 * H, false)]
        );
    }

    #[test]
    fn cuts_programmes_that_overlap() {
        let p = programmes(&[(0, 3 * H), (2 * H, 4 * H)]);
        assert_eq!(
            times(&p.row("a", 0..4 * H)),
            [(0, 2 * H, true), (2 * H, 4 * H, true)]
        );
    }

    #[test]
    fn moves_between_programmes_and_back() {
        let p = programmes(&[(0, H), (H, 2 * H), (2 * H, 5 * H), (5 * H, 6 * H)]);
        let now = 10;
        let mut view = View::new(0, 3 * H, now);
        let mut seen = vec![view];
        for _ in 0..3 {
            view.later(&p.row("a", view.time()), now);
            assert!(view.time().contains(&view.at), "{view:?}");
            seen.push(view);
        }
        let starts = |view: &View| {
            let cells = p.row("a", view.time());
            cells[view.selected(&cells)].start
        };
        let forward: Vec<i64> = seen.iter().map(starts).collect();
        assert_eq!(forward, [0, H, 2 * H, 5 * H]);
        for expected in [2 * H, H, 0, 0] {
            view.earlier(&p.row("a", view.time()), now);
            assert!(view.time().contains(&view.at), "{view:?}");
            assert_eq!(starts(&view), expected);
        }
        assert_eq!(view.from, 0);
    }

    #[test]
    fn never_shows_the_past_or_more_than_a_week() {
        let now = 100 * H + 700;
        let mut view = View::new(0, 3 * H, now);
        view.skip(-24 * H, now);
        assert_eq!((view.from, view.at), (100 * H, now));
        view.skip(24 * H, now);
        assert_eq!((view.from, view.at), (124 * H, now + 24 * H));
        view.skip(30 * 24 * H, now);
        assert_eq!(view.time().end, 100 * H + FURTHEST);
        assert!(view.time().contains(&view.at));
        view.go_to(now);
        assert_eq!((view.from, view.at), (100 * H, now));
    }

    #[test]
    fn asks_for_each_piece_once_unless_it_failed() {
        let mut p = Programmes::default();
        assert_eq!(p.ask(1, 5 * H..8 * H), [0, PIECE]);
        assert_eq!(p.ask(1, 5 * H..13 * H), [2 * PIECE]);
        assert_eq!(p.ask(2, 0..PIECE), [0]);
        p.failed(1, PIECE);
        assert_eq!(p.ask(1, 5 * H..8 * H), [PIECE]);
        p.changed(2);
        assert_eq!(p.ask(2, 0..PIECE), [0]);
        assert!(p.ask(1, 0..PIECE).is_empty());
    }
}
