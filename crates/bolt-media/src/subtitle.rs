//! Subtitles: which there are, which to show, and what to draw when.

use std::collections::VecDeque;
use std::sync::Arc;

use crate::dvb_subtitle::Pictures;
use crate::player::language_code;
use crate::teletext::Page;
use crate::ts::{Codec, Track};

const SECOND: i64 = 90_000;

/// Something to draw over the picture.
#[derive(Debug, Clone, PartialEq)]
pub enum Content {
    Picture(Bitmap),
    Text(Text),
}

/// A drawn subtitle. Its place is given as parts of the picture's width and
/// height.
#[derive(Debug, Clone, PartialEq)]
pub struct Bitmap {
    pub width: u32,
    pub height: u32,
    /// Red, green, blue and opacity.
    pub rgba: Vec<u8>,
    pub left: f32,
    pub top: f32,
    pub across: f32,
    pub down: f32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Text {
    pub lines: Vec<Vec<Span>>,
    /// Belongs at the top of the picture instead of the bottom.
    pub top: bool,
}

/// Text in one colour.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub text: String,
    pub rgb: [u8; 3],
}

/// What to show from a certain time. No content means that the last one ends.
#[derive(Debug, Clone, PartialEq)]
pub struct Cue {
    pub from: i64,
    pub until: Option<i64>,
    pub content: Option<Content>,
}

/// One of the subtitles a channel offers. A track can carry several.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    pub language: String,
    /// Also describes sounds, for people who cannot hear them.
    pub hard_of_hearing: bool,
    /// Teletext page such as 0x888, or the page number inside a DVB track.
    pub page: u16,
    /// A second DVB page with shared parts, often the same one.
    pub shared_page: u16,
}

/// Names one subtitle on a channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Id {
    pub pid: u16,
    pub page: u16,
    pub language: String,
}

/// Which subtitle to show.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Choice {
    #[default]
    Off,
    /// Any in this language.
    Language(String),
    One(Id),
}

/// Every subtitle in the tracks, in the order broadcast.
pub fn list(tracks: &[Track]) -> Vec<(Id, Codec, &Service)> {
    let mut all: Vec<(Id, Codec, &Service)> = Vec::new();
    for track in tracks {
        for service in &track.services {
            let id = Id {
                pid: track.pid,
                page: service.page,
                language: service.language.clone(),
            };
            // Some channels list the same one twice.
            if all.iter().all(|(known, ..)| *known != id) {
                all.push((id, track.codec, service));
            }
        }
    }
    all
}

/// The subtitles to follow, of which the first that has something to show is
/// shown. Channels often list one that is empty for most programmes, next to
/// one for the hard of hearing that is not. They also sometimes renumber their
/// tracks, so a chosen one also matches by language.
pub fn pick(tracks: &[Track], choice: &Choice) -> Vec<Id> {
    let mut all = list(tracks);
    let language = match choice {
        Choice::Off => return Vec::new(),
        Choice::Language(language) => language,
        Choice::One(chosen) if all.iter().any(|(id, ..)| id == chosen) => {
            return vec![chosen.clone()];
        }
        Choice::One(chosen) => &chosen.language,
    };
    let wanted = language_code(language);
    all.retain(|(id, ..)| language_code(&id.language) == wanted);
    all.sort_by_key(|(.., service)| service.hard_of_hearing);
    all.into_iter().map(|(id, ..)| id).collect()
}

pub enum Decoder {
    Dvb(Pictures),
    Teletext(Box<Page>),
}

impl Decoder {
    pub fn new(tracks: &[Track], id: &Id) -> Option<Self> {
        let (_, codec, service) = list(tracks).into_iter().find(|(i, ..)| i == id)?;
        match codec {
            Codec::DvbSubtitle => Some(Self::Dvb(Pictures::new(service.page, service.shared_page))),
            Codec::Teletext => Some(Self::Teletext(Box::new(Page::new(service.page)))),
            _ => None,
        }
    }

    /// Reads one unit, which takes effect at `time`.
    pub fn decode(&mut self, data: &[u8], time: i64, out: &mut Vec<Cue>) {
        match self {
            Self::Dvb(pictures) => out.extend(pictures.decode(data, time)),
            Self::Teletext(page) => page.decode(data, time, out),
        }
    }
}

/// Cues of one subtitle: those waiting for their time, and the current one.
#[derive(Default)]
struct Queue {
    waiting: VecDeque<Cue>,
    until: Option<i64>,
    shown: Option<Arc<Content>>,
}

impl Queue {
    fn push(&mut self, cue: Cue) {
        // A newer one replaces those planned for later.
        while self.waiting.back().is_some_and(|w| w.from >= cue.from) {
            self.waiting.pop_back();
        }
        self.waiting.push_back(cue);
    }

    fn at(&mut self, clock: i64) -> Option<&Arc<Content>> {
        while let Some(cue) = self.waiting.pop_front_if(|cue| {
            // Far in the future means that the timestamps jumped.
            cue.from <= clock || cue.from - clock > 30 * SECOND
        }) {
            // Repeats keep the old one, so that they do not count as a change.
            if cue.content.as_ref() != self.shown.as_deref() {
                self.shown = cue.content.map(Arc::new);
            }
            self.until = cue.until;
        }
        if self.until.is_some_and(|until| until <= clock) {
            (self.until, self.shown) = (None, None);
        }
        self.shown.as_ref()
    }
}

/// What the subtitles being followed put on screen.
#[derive(Default)]
pub struct Screen {
    queues: Vec<Queue>,
    /// What the interface knows to be shown, once it has asked.
    told: Option<Option<Arc<Content>>>,
}

impl Screen {
    /// Starts afresh, following this many subtitles.
    pub fn follow(&mut self, count: usize) {
        self.queues.clear();
        self.queues.resize_with(count, Queue::default);
    }

    pub fn push(&mut self, subtitle: usize, cue: Cue) {
        if let Some(queue) = self.queues.get_mut(subtitle) {
            queue.push(cue);
        }
    }

    /// What is to be shown at `clock`, if that changed since the last call.
    pub fn change(&mut self, clock: i64) -> Option<Option<Arc<Content>>> {
        // All of them have to keep up, even if an earlier one is shown.
        let current = self
            .queues
            .iter_mut()
            .map(|queue| queue.at(clock).cloned())
            .fold(None, Option::or);
        let same = match (&self.told, &current) {
            (Some(Some(a)), Some(b)) => Arc::ptr_eq(a, b),
            (Some(None), None) => true,
            _ => false,
        };
        if same {
            return None;
        }
        self.told = Some(current.clone());
        Some(current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(text: &str) -> Content {
        Content::Text(Text {
            lines: vec![vec![Span {
                text: text.into(),
                rgb: [255; 3],
            }]],
            top: false,
        })
    }

    fn cue(from: i64, until: Option<i64>, words: Option<&str>) -> Cue {
        Cue {
            from,
            until,
            content: words.map(text),
        }
    }

    #[test]
    fn shows_and_hides_on_time() {
        let mut s = Screen::default();
        s.follow(1);
        let shown = |words: &str| Some(Some(Arc::new(text(words))));
        // The interface may still show something from the last channel.
        assert_eq!(s.change(0), Some(None));
        s.push(0, cue(100, Some(500), Some("one")));
        s.push(0, cue(200, None, Some("two")));
        s.push(0, cue(300, None, None));
        assert_eq!(s.change(50), None);
        assert_eq!(s.change(100), shown("one"));
        assert_eq!(s.change(150), None);
        assert_eq!(s.change(250), shown("two"));
        assert_eq!(s.change(300), Some(None));
        s.push(0, cue(400, Some(500), Some("three")));
        assert_eq!(s.change(450), shown("three"));
        s.push(0, cue(460, Some(600), Some("three")));
        assert_eq!(s.change(500), None);
        assert_eq!(s.change(600), Some(None));
        assert_eq!(s.change(700), None);
        s.push(0, cue(700, None, Some("four")));
        assert_eq!(s.change(700), shown("four"));
        // Turned off.
        s.follow(0);
        assert_eq!(s.change(700), Some(None));
    }

    #[test]
    fn shows_the_first_that_has_something() {
        let mut s = Screen::default();
        s.follow(2);
        s.push(1, cue(0, None, Some("hard of hearing")));
        s.push(0, cue(100, None, Some("plain")));
        s.push(0, cue(200, None, None));
        let shown = |words: &str| Some(Some(Arc::new(text(words))));
        assert_eq!(s.change(0), shown("hard of hearing"));
        assert_eq!(s.change(100), shown("plain"));
        assert_eq!(s.change(200), shown("hard of hearing"));
    }

    #[test]
    fn picks_by_language() {
        let service = |language: &str, hard_of_hearing, page| Service {
            language: language.into(),
            hard_of_hearing,
            page,
            shared_page: page,
        };
        let track = |pid, services| Track {
            pid,
            codec: Codec::Teletext,
            language: None,
            services,
        };
        let tracks = [
            track(1, vec![]),
            track(
                2,
                vec![service("ger", true, 0x150), service("ger", false, 0x149)],
            ),
            track(
                3,
                vec![service("fre", true, 0x888), service("fre", true, 0x888)],
            ),
        ];
        let page =
            |choice| -> Vec<u16> { pick(&tracks, &choice).iter().map(|id| id.page).collect() };
        let one = |pid, page, language: &str| {
            Choice::One(Id {
                pid,
                page,
                language: language.into(),
            })
        };
        assert!(page(Choice::Off).is_empty());
        assert_eq!(page(Choice::Language("deu".into())), [0x149, 0x150]);
        assert_eq!(page(Choice::Language("fra".into())), [0x888]);
        assert!(page(Choice::Language("eng".into())).is_empty());
        assert_eq!(page(one(2, 0x150, "ger")), [0x150]);
        assert_eq!(page(one(9, 0x777, "fra")), [0x888]); // Renumbered.
    }
}
