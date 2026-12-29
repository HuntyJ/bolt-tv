//! Subtitles sent as a teletext page (ETSI EN 300 706 and EN 300 472).

use crate::subtitle::{Content, Cue, Span, Text};

const COLUMNS: usize = 40;
const ROWS: usize = 25;

/// Follows one page and turns each new version of it into a subtitle.
pub struct Page {
    /// Magazine and page number, such as 0x888.
    number: u16,
    /// When the version being received began, if one is.
    receiving: Option<i64>,
    rows: [Option<[u8; COLUMNS]>; ROWS],
    /// Characters outside the page's alphabet: row, column and replacement.
    extras: Vec<(usize, usize, String)>,
    alphabet: usize,
    last: Option<Text>,
}

impl Page {
    pub fn new(number: u16) -> Self {
        Self {
            number,
            receiving: None,
            rows: [None; ROWS],
            extras: Vec::new(),
            alphabet: 0,
            last: None,
        }
    }

    pub fn decode(&mut self, data: &[u8], time: i64, out: &mut Vec<Cue>) {
        // The first byte says that this is teletext.
        let mut rest = data.get(1..).unwrap_or_default();
        while let [kind, length, after @ ..] = rest {
            let Some((unit, after)) = after.split_at_checked(usize::from(*length)) else {
                return;
            };
            rest = after;
            // Line number and start code come before the 42 bytes that count.
            if matches!(kind, 2 | 3)
                && let Some(line) = unit.get(2..).and_then(|u| u.first_chunk::<42>())
            {
                // Bits arrive in the opposite order.
                self.line(&line.map(u8::reverse_bits), time, out);
            }
        }
    }

    fn line(&mut self, line: &[u8; 42], time: i64, out: &mut Vec<Cue>) {
        let (Some(a), Some(b)) = (hamming(line[0]), hamming(line[1])) else {
            return;
        };
        let same_magazine = u16::from(a & 7) == self.number >> 8 & 7;
        let row = usize::from(a >> 3 | b << 1);
        let body = &line[2..];
        if row == 0 {
            self.header(same_magazine, body, time, out);
        } else if same_magazine && self.receiving.is_some() {
            match row {
                1..=24 => {
                    let mut text = [0; COLUMNS];
                    for (to, from) in text.iter_mut().zip(body) {
                        // Characters have an odd number of bits set.
                        *to = if from.count_ones() % 2 == 1 {
                            from & 0x7f
                        } else {
                            b' '
                        };
                    }
                    self.rows[row] = Some(text);
                }
                26 => self.extra_characters(&body[1..]),
                _ => {}
            }
        }
    }

    fn header(&mut self, same_magazine: bool, body: &[u8], time: i64, out: &mut Vec<Cue>) {
        let mut d = [0; 8];
        for (to, from) in d.iter_mut().zip(body) {
            let Some(value) = hamming(*from) else {
                return;
            };
            *to = value;
        }
        // Pages of different magazines may be sent at the same time, unless the
        // channel says that they come one after the other.
        let one_by_one = d[7] & 1 != 0;
        if (same_magazine || one_by_one)
            && let Some(from) = self.receiving.take()
        {
            self.finish(from, out);
        }
        if same_magazine && u16::from(d[1] << 4 | d[0]) == self.number & 0xff {
            self.receiving = Some(time);
            let erase = d[3] & 8 != 0;
            if erase {
                self.rows = [None; ROWS];
                self.extras.clear();
            }
            self.alphabet = usize::from(d[7] >> 1 & 1) << 2
                | usize::from(d[7] >> 2 & 1) << 1
                | usize::from(d[7] >> 3 & 1);
        }
    }

    /// Reads replacements for characters that the page's alphabet lacks.
    fn extra_characters(&mut self, body: &[u8]) {
        let mut row = 0;
        for t in body.as_chunks::<3>().0 {
            if t.iter().map(|b| b.count_ones()).sum::<u32>() % 2 == 0 {
                continue; // Damaged.
            }
            let address = usize::from(t[0] >> 2 & 1 | t[0] >> 3 & 0x0e | (t[1] & 3) << 4);
            let mode = t[1] >> 2 & 0x1f;
            let data = t[2] & 0x7f;
            if address >= COLUMNS {
                match mode {
                    4 => row = if address == 40 { 24 } else { address - 40 },
                    0x1f => return,
                    _ => {}
                }
                continue;
            }
            let text = match mode {
                0x0f => symbol(data).to_string(),
                0x10 if data == 0x2a => "@".to_owned(),
                0x10..=0x1f if data >= 0x20 => {
                    let mut text = char::from(data).to_string();
                    text.extend(accent(mode & 15));
                    text
                }
                _ => continue,
            };
            self.extras.push((row, address, text));
        }
    }

    fn finish(&mut self, from: i64, out: &mut Vec<Cue>) {
        let text = self.text();
        if text != self.last {
            self.last.clone_from(&text);
            out.push(Cue {
                from,
                until: None,
                content: text.map(Content::Text),
            });
        }
    }

    fn text(&self) -> Option<Text> {
        let mut lines = Vec::new();
        let mut last_row = 0;
        let mut row = 1;
        while row < ROWS {
            let Some(codes) = &self.rows[row] else {
                row += 1;
                continue;
            };
            let spans = self.spans(row, codes);
            if !spans.is_empty() {
                lines.push(spans);
                last_row = row;
            }
            // Tall letters also cover the next row.
            row += if codes.contains(&0x0d) { 2 } else { 1 };
        }
        (!lines.is_empty()).then_some(Text {
            lines,
            top: last_row <= ROWS / 2,
        })
    }

    /// The parts of a row that are meant to be seen over the picture.
    fn spans(&self, row: usize, codes: &[u8; COLUMNS]) -> Vec<Span> {
        let mut spans: Vec<Span> = Vec::new();
        let (mut boxed, mut graphics, mut colour) = (false, false, 7);
        for (column, code) in codes.iter().enumerate() {
            let text = match code {
                0..0x20 => {
                    match code {
                        0..=7 => (colour, graphics) = (*code, false),
                        0x0a => boxed = false,
                        0x0b => boxed = true,
                        0x10..=0x17 => (colour, graphics) = (code & 7, true),
                        _ => {}
                    }
                    " ".to_owned()
                }
                _ if graphics => " ".to_owned(),
                _ => self
                    .extras
                    .iter()
                    .find(|(r, c, _)| (*r, *c) == (row, column))
                    .map_or_else(
                        || letter(*code, self.alphabet).to_string(),
                        |(.., text)| text.clone(),
                    ),
            };
            if !boxed {
                continue;
            }
            // Black letters would vanish, as the background is always black.
            let lit = if colour == 0 { 7 } else { colour };
            let rgb = [1, 2, 4].map(|bit| if lit & bit != 0 { 255 } else { 0 });
            match spans.last_mut() {
                Some(span) if span.rgb == rgb || text == " " => span.text += &text,
                _ => spans.push(Span { text, rgb }),
            }
        }
        // Spaces only place the text, which is centred instead.
        for span in &mut spans {
            while span.text.contains("  ") {
                span.text = span.text.replace("  ", " ");
            }
        }
        while let Some(first) = spans.first_mut() {
            first.text = first.text.trim_start().to_owned();
            if !first.text.is_empty() {
                break;
            }
            spans.remove(0);
        }
        while let Some(last) = spans.last_mut() {
            last.text.truncate(last.text.trim_end().len());
            if !last.text.is_empty() {
                break;
            }
            spans.pop();
        }
        spans
    }
}

/// Every value from 0 to 15 with its protection.
const HAMMING: [u8; 16] = [
    0x15, 0x02, 0x49, 0x5e, 0x64, 0x73, 0x38, 0x2f, 0xd0, 0xc7, 0x8c, 0x9b, 0xa1, 0xb6, 0xfd, 0xea,
];

/// Reads four bits that are protected by four more. One wrong bit is corrected.
fn hamming(byte: u8) -> Option<u8> {
    HAMMING
        .iter()
        .position(|code| (code ^ byte).count_ones() <= 1)
        .map(|value| value as u8)
}

/// Thirteen characters differ between the Latin alphabets.
fn letter(code: u8, alphabet: usize) -> char {
    const PLACES: &[u8; 13] = b"#$@[\\]^_`{|}~";
    const ALPHABETS: [&str; 7] = [
        "£$@←½→↑#—¼‖¾÷", // English
        "#$§ÄÖÜ^_°äöüß", // German
        "#¤ÉÄÖÅÜ_éäöåü", // Swedish, Finnish, Hungarian
        "£$é°ç→↑#ùàòèì", // Italian
        "éïàëêùî#èâôûç", // French
        "ç$¡áéíóú¿üñèà", // Portuguese, Spanish
        "#ůčťžýířéáěúš", // Czech, Slovak
    ];
    if code == 0x7f {
        return '■';
    }
    PLACES
        .iter()
        .position(|place| *place == code)
        .and_then(|i| ALPHABETS.get(alphabet)?.chars().nth(i))
        .unwrap_or(char::from(code))
}

/// The second character set, with symbols and rare letters.
fn symbol(code: u8) -> char {
    const SYMBOLS: &str = " ¡¢£$¥#§¤‘“«←↑→↓°±²³×µ¶·÷’”»¼½¾¿ `´ˆ˜¯˘˙¨.˚¸_˝˛ˇ\
        ―¹®©™♪₠‰α   ⅛⅜⅝⅞ΩÆĐªĦ ĲĿŁØŒºÞŦŊŉĸæđðħıĳŀłøœßþŧŋ■";
    SYMBOLS
        .chars()
        .nth(usize::from(code).wrapping_sub(0x20))
        .unwrap_or(' ')
}

/// The mark that goes on the letter before it.
fn accent(mark: u8) -> Option<char> {
    Some(match mark {
        1 => '\u{300}',
        2 => '\u{301}',
        3 => '\u{302}',
        4 => '\u{303}',
        5 => '\u{304}',
        6 => '\u{306}',
        7 => '\u{307}',
        8 => '\u{308}',
        9 => '\u{323}',
        10 => '\u{30a}',
        11 => '\u{327}',
        13 => '\u{30b}',
        14 => '\u{328}',
        15 => '\u{30c}',
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One line as broadcast.
    fn line(magazine: u8, row: u8, body: &[u8]) -> Vec<u8> {
        let mut line = vec![
            HAMMING[usize::from(magazine & 7 | (row & 1) << 3)],
            HAMMING[usize::from(row >> 1)],
        ];
        line.extend_from_slice(body);
        line.resize(42, 0x20);
        let mut out = vec![2, 44, 0xe7, 0xe4];
        out.extend(line.iter().map(|b| b.reverse_bits()));
        out
    }

    /// A page header. Everything is erased, and the alphabet is German.
    fn header(magazine: u8, page: u8) -> Vec<u8> {
        let values = [page & 15, page >> 4, 0, 8, 0, 8, 0, 8];
        line(magazine, 0, &values.map(|v| HAMMING[usize::from(v)]))
    }

    fn row(magazine: u8, row: u8, text: &[u8]) -> Vec<u8> {
        let parity = |b: &u8| {
            if b.count_ones() % 2 == 1 {
                *b
            } else {
                b | 0x80
            }
        };
        line(magazine, row, &text.iter().map(parity).collect::<Vec<_>>())
    }

    fn unit(lines: &[Vec<u8>]) -> Vec<u8> {
        [vec![0x10], lines.concat()].concat()
    }

    #[test]
    fn reads_coloured_text_and_clears_it() {
        let mut page = Page::new(0x150);
        let mut out = Vec::new();
        let first = unit(&[
            header(1, 0x50),
            row(1, 20, b"\x0d\x03\x0b\x0b Sch|n, \x07wei~! \x0a\x0ahidden"),
            row(1, 21, b"\x0b\x0bbelow tall letters"),
            row(2, 22, b"\x0b\x0bother magazine"),
        ]);
        page.decode(&first, 100, &mut out);
        assert!(out.is_empty());
        // The next header in the magazine ends the page.
        page.decode(&unit(&[header(1, 0x50)]), 200, &mut out);
        let span = |text: &str, rgb| Span {
            text: text.into(),
            rgb,
        };
        let text = Text {
            lines: vec![vec![
                span("Schön, ", [255, 255, 0]),
                span("weiß!", [255, 255, 255]),
            ]],
            top: false,
        };
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].from, 100);
        assert_eq!(out[0].content, Some(Content::Text(text)));
        page.decode(&unit(&[header(1, 0xff)]), 300, &mut out);
        assert_eq!((out[1].from, &out[1].content), (200, &None));
    }

    #[test]
    fn adds_characters_the_alphabet_lacks() {
        let mut page = Page::new(0x888);
        // Row 20, then column 2: a capital E with an acute accent.
        let triplet = |address: u8, mode: u8, data: u8| {
            let mut t = [
                (address & 1) << 2 | (address & 0x0e) << 3,
                address >> 4 | mode << 2,
                data,
            ];
            if t.iter().map(|b| b.count_ones()).sum::<u32>() % 2 == 0 {
                t[0] |= 1;
            }
            t
        };
        page.extra_characters(&[triplet(60, 4, 0), triplet(2, 0x12, b'E')].concat());
        let mut codes = [b' '; COLUMNS];
        codes[..6].copy_from_slice(b"\x0b\x0bEt\x0a ");
        page.rows[20] = Some(codes);
        assert_eq!(page.text().unwrap().lines[0][0].text, "E\u{301}t");
    }

    #[test]
    fn corrects_one_wrong_bit() {
        for (value, code) in HAMMING.iter().enumerate() {
            assert_eq!(hamming(*code), Some(value as u8));
            for bit in 0..8 {
                assert_eq!(hamming(code ^ 1 << bit), Some(value as u8));
            }
        }
        assert_eq!(hamming(0x01), None);
        assert_eq!(symbol(0x7f), '■');
        assert_eq!(symbol(0x55), '♪');
        assert_eq!(letter(b'#', 4), 'é');
    }
}
