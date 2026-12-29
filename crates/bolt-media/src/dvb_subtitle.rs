//! DVB subtitles (ETSI EN 300 743), which are sent as small pictures.

use std::collections::HashMap;

use crate::subtitle::{Bitmap, Content, Cue};

/// Larger regions than this cannot be right.
const MAX_SIZE: usize = 4096;

type Palette = [[u8; 4]; 256];

struct Region {
    width: usize,
    height: usize,
    /// Bits per pixel: 2, 4 or 8.
    depth: u8,
    palette: u8,
    pixels: Vec<u8>,
    /// Objects drawn in this region, with their place in it.
    objects: Vec<(u16, usize, usize)>,
}

/// Rebuilds the subtitle pictures of one service.
pub struct Pictures {
    pages: [u16; 2],
    /// Size of the screen that positions refer to.
    screen: (usize, usize),
    regions: HashMap<u8, Region>,
    palettes: HashMap<u8, Palette>,
    /// Regions on screen, with their place.
    layout: Vec<(u8, usize, usize)>,
    timeout: i64,
}

impl Pictures {
    pub fn new(page: u16, shared_page: u16) -> Self {
        Self {
            pages: [page, shared_page],
            screen: (720, 576),
            regions: HashMap::new(),
            palettes: HashMap::new(),
            layout: Vec::new(),
            timeout: 0,
        }
    }

    /// Reads one unit, which holds everything that changes at `time`.
    pub fn decode(&mut self, data: &[u8], time: i64) -> Option<Cue> {
        // Identifies subtitles, then the stream number.
        let mut rest = data.strip_prefix(&[0x20, 0x00])?;
        let mut composed = false;
        while let [0x0f, kind, p0, p1, l0, l1, after @ ..] = rest {
            let page = u16::from_be_bytes([*p0, *p1]);
            let length = usize::from(u16::from_be_bytes([*l0, *l1]));
            let Some((body, after)) = after.split_at_checked(length) else {
                break;
            };
            rest = after;
            if !self.pages.contains(&page) {
                continue;
            }
            // Damaged parts are left out; the rest can still be shown.
            let _ = match kind {
                0x10 if page == self.pages[0] => {
                    composed = true;
                    self.page(body)
                }
                0x11 => self.region(body),
                0x12 => self.palette(body),
                0x13 => self.object(body),
                0x14 => self.display(body),
                _ => Some(()),
            };
        }
        composed.then(|| Cue {
            from: time,
            until: Some(time + self.timeout),
            content: self.compose().map(Content::Picture),
        })
    }

    fn page(&mut self, d: &[u8]) -> Option<()> {
        let (head, regions) = d.split_at_checked(2)?;
        self.timeout = i64::from(head[0]) * 90_000;
        // Anything but a normal change starts afresh.
        if head[1] >> 2 & 3 != 0 {
            self.regions.clear();
            self.palettes.clear();
        }
        self.layout = regions
            .as_chunks::<6>()
            .0
            .iter()
            .map(|r| (r[0], word(&r[2..]), word(&r[4..])))
            .collect();
        Some(())
    }

    fn region(&mut self, d: &[u8]) -> Option<()> {
        let (head, objects) = d.split_at_checked(10)?;
        let (width, height) = (word(&head[2..]), word(&head[4..]));
        if width == 0 || height == 0 || width > MAX_SIZE || height > MAX_SIZE {
            return None;
        }
        let depth = match head[6] >> 2 & 7 {
            1 => 2,
            2 => 4,
            3 => 8,
            _ => return None,
        };
        let background = match depth {
            2 => head[9] >> 2 & 3,
            4 => head[9] >> 4,
            _ => head[8],
        };
        let region = self.regions.entry(head[0]).or_insert(Region {
            width,
            height,
            depth,
            palette: 0,
            pixels: Vec::new(),
            objects: Vec::new(),
        });
        region.palette = head[7];
        let fill = head[1] & 8 != 0;
        let resized = (region.width, region.height) != (width, height) || region.pixels.is_empty();
        if fill || resized {
            (region.width, region.height, region.depth) = (width, height, depth);
            region.pixels = vec![if fill { background } else { 0 }; width * height];
        }
        region.objects.clear();
        let mut rest = objects;
        while let [a, b, c, d, e, f, after @ ..] = rest {
            let x = usize::from(c & 15) << 8 | usize::from(*d);
            let y = usize::from(e & 15) << 8 | usize::from(*f);
            region.objects.push((u16::from_be_bytes([*a, *b]), x, y));
            // Characters bring two colours along.
            rest = after.get(if matches!(c >> 6, 1 | 2) { 2 } else { 0 }..)?;
        }
        Some(())
    }

    fn palette(&mut self, d: &[u8]) -> Option<()> {
        let (head, mut rest) = d.split_at_checked(2)?;
        let palette = self.palettes.entry(head[0]).or_insert([[0; 4]; 256]);
        while let [index, flags, after @ ..] = rest {
            let ([y, cr, cb, t], after) = if flags & 1 != 0 {
                let (entry, after) = after.split_first_chunk::<4>()?;
                (*entry, after)
            } else {
                // Two bytes hold 6, 4, 4 and 2 bits.
                let ([a, b], after) = after.split_first_chunk::<2>()?;
                let cr = (a & 3) << 6 | (b & 0xc0) >> 2;
                ([a & 0xfc, cr, (b & 0x3c) << 2, (b & 3) * 0x55], after)
            };
            rest = after;
            palette[usize::from(*index)] = colour(y, cr, cb, t);
        }
        Some(())
    }

    fn display(&mut self, d: &[u8]) -> Option<()> {
        let size = d.get(1..5)?;
        self.screen = (word(size) + 1, word(&size[2..]) + 1);
        Some(())
    }

    fn object(&mut self, d: &[u8]) -> Option<()> {
        let (head, rest) = d.split_at_checked(7)?;
        if head[2] >> 2 & 3 != 0 {
            return None; // Characters without a picture.
        }
        let id = u16::from_be_bytes([head[0], head[1]]);
        let (upper, lower) = (word(&head[3..]), word(&head[5..]));
        let upper_lines = rest.get(..upper)?;
        let lower_lines = rest.get(upper..upper + lower)?;
        // Without lines of its own, the lower field repeats the upper one.
        let lower_lines = if lower == 0 { upper_lines } else { lower_lines };
        for region in self.regions.values_mut() {
            for (object, x, y) in region.objects.clone() {
                if object == id {
                    // Lines that end early keep what was drawn so far.
                    let _ = region.draw(upper_lines, x, y);
                    let _ = region.draw(lower_lines, x, y + 1);
                }
            }
        }
        Some(())
    }

    /// Draws the visible regions into one picture.
    fn compose(&self) -> Option<Bitmap> {
        let placed: Vec<(&Region, usize, usize)> = self
            .layout
            .iter()
            .filter_map(|(id, x, y)| Some((self.regions.get(id)?, *x, *y)))
            .collect();
        let left = placed.iter().map(|(_, x, _)| *x).min()?;
        let top = placed.iter().map(|(_, _, y)| *y).min()?;
        let right = placed.iter().map(|(r, x, _)| x + r.width).max()?;
        let bottom = placed.iter().map(|(r, _, y)| y + r.height).max()?;
        let width = right.min(self.screen.0).checked_sub(left)?;
        let height = bottom.min(self.screen.1).checked_sub(top)?;
        if width == 0 || height == 0 {
            return None;
        }
        let mut rgba = vec![0; width * height * 4];
        for (region, x, y) in placed {
            let palette = self
                .palettes
                .get(&region.palette)
                .copied()
                .unwrap_or_else(|| usual_palette(region.depth));
            let lines = region.pixels.chunks(region.width);
            for (line, row) in lines.zip(rgba.chunks_mut(width * 4).skip(y - top)) {
                let (pixels, _) = row[(x - left).min(width) * 4..].as_chunks_mut::<4>();
                for (index, pixel) in line.iter().zip(pixels) {
                    *pixel = palette[usize::from(*index)];
                }
            }
        }
        // Some channels end a subtitle with an empty picture.
        rgba.as_chunks::<4>().0.iter().find(|p| p[3] != 0)?;
        let part = |a: usize, b: usize| a as f32 / b as f32;
        Some(Bitmap {
            width: width as u32,
            height: height as u32,
            rgba,
            left: part(left, self.screen.0),
            top: part(top, self.screen.1),
            across: part(width, self.screen.0),
            down: part(height, self.screen.1),
        })
    }
}

impl Region {
    /// Draws every second line, starting at `top`.
    fn draw(&mut self, data: &[u8], left: usize, top: usize) -> Option<()> {
        // How pixels with fewer bits translate to the region's.
        let mut two: [u8; 4] = match self.depth {
            4 => [0, 7, 8, 15],
            8 => [0, 0x77, 0x88, 0xff],
            _ => [0, 1, 2, 3],
        };
        let step = if self.depth == 8 { 0x11 } else { 1 };
        let mut four: [u8; 16] = std::array::from_fn(|i| i as u8 * step);
        let (mut x, mut y) = (left, top);
        let mut bits = Bits { data, at: 0 };
        while let Some(kind) = bits.get(8) {
            match kind {
                0x10..=0x12 => {
                    while let Some((count, value)) = match kind {
                        0x10 => bits.run2()?,
                        0x11 => bits.run4()?,
                        _ => bits.run8()?,
                    } {
                        let value = match kind {
                            0x10 => two[usize::from(value & 3)],
                            0x11 => four[usize::from(value & 15)],
                            _ => value,
                        };
                        let end = (x + count).min(self.width);
                        if y < self.height && x < end {
                            self.pixels[y * self.width..][x..end].fill(value);
                        }
                        x += count;
                    }
                    bits.at = bits.at.next_multiple_of(8);
                }
                0x20 => {
                    for to in &mut two {
                        *to = bits.get(4)?;
                    }
                }
                0x21 => {
                    for to in &mut two {
                        *to = bits.get(8)?;
                    }
                }
                0x22 => {
                    for to in &mut four {
                        *to = bits.get(8)?;
                    }
                }
                0xf0 => (x, y) = (left, y + 2),
                _ => return None,
            }
        }
        Some(())
    }
}

struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

/// A number of equal pixels, or the end of the line.
type Run = Option<(usize, u8)>;

impl Bits<'_> {
    fn get(&mut self, count: usize) -> Option<u8> {
        let mut value = 0;
        for _ in 0..count {
            let byte = self.data.get(self.at / 8)?;
            value = value << 1 | byte >> (7 - self.at % 8) & 1;
            self.at += 1;
        }
        Some(value)
    }

    fn run2(&mut self) -> Option<Run> {
        let value = self.get(2)?;
        if value != 0 {
            return Some(Some((1, value)));
        }
        if self.get(1)? == 1 {
            let count = 3 + usize::from(self.get(3)?);
            return Some(Some((count, self.get(2)?)));
        }
        if self.get(1)? == 1 {
            return Some(Some((1, 0)));
        }
        Some(match self.get(2)? {
            0 => None,
            1 => Some((2, 0)),
            2 => Some((12 + usize::from(self.get(4)?), self.get(2)?)),
            _ => Some((29 + usize::from(self.get(8)?), self.get(2)?)),
        })
    }

    fn run4(&mut self) -> Option<Run> {
        let value = self.get(4)?;
        if value != 0 {
            return Some(Some((1, value)));
        }
        if self.get(1)? == 0 {
            return Some(match self.get(3)? {
                0 => None,
                count => Some((2 + usize::from(count), 0)),
            });
        }
        if self.get(1)? == 0 {
            let count = 4 + usize::from(self.get(2)?);
            return Some(Some((count, self.get(4)?)));
        }
        Some(Some(match self.get(2)? {
            0 => (1, 0),
            1 => (2, 0),
            2 => (9 + usize::from(self.get(4)?), self.get(4)?),
            _ => (25 + usize::from(self.get(8)?), self.get(4)?),
        }))
    }

    fn run8(&mut self) -> Option<Run> {
        let value = self.get(8)?;
        if value != 0 {
            return Some(Some((1, value)));
        }
        let coloured = self.get(1)? == 1;
        let count = usize::from(self.get(7)?);
        Some(match (coloured, count) {
            (false, 0) => None,
            (false, count) => Some((count, 0)),
            (true, count) => Some((count, self.get(8)?)),
        })
    }
}

fn word(d: &[u8]) -> usize {
    usize::from(u16::from_be_bytes([d[0], d[1]]))
}

/// Converts a palette entry to red, green, blue and opacity.
fn colour(y: u8, cr: u8, cb: u8, t: u8) -> [u8; 4] {
    if y == 0 {
        return [0; 4];
    }
    let y = (f32::from(y) - 16.0) * 255.0 / 219.0;
    let (cr, cb) = (f32::from(cr) - 128.0, f32::from(cb) - 128.0);
    // Conversion to a byte also limits the value.
    [
        (y + 1.596 * cr).round() as u8,
        (y - 0.392 * cb - 0.813 * cr).round() as u8,
        (y + 2.017 * cb).round() as u8,
        255 - t,
    ]
}

/// Colours for channels that send none.
fn usual_palette(depth: u8) -> Palette {
    std::array::from_fn(|i| {
        let on = |bit: usize, level: u8| if i & bit != 0 { level } else { 0 };
        match (depth, i) {
            (_, 0) => [0; 4],
            (2, 1) => [255; 4],
            (2, 2) => [0, 0, 0, 255],
            (2, _) => [128, 128, 128, 255],
            (4, _) => {
                let level = if i < 8 { 255 } else { 128 };
                [on(1, level), on(2, level), on(4, level), 255]
            }
            _ => [i as u8, i as u8, i as u8, 255],
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segment(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![0x0f, kind, 0, 1, 0, body.len() as u8];
        out.extend_from_slice(body);
        out
    }

    /// A region of 4 by 2 pixels at 72, 288, holding one object.
    fn unit(lines: &[u8]) -> Vec<u8> {
        let mut object = vec![0, 7, 0, 0, lines.len() as u8, 0, 0];
        object.extend_from_slice(lines);
        let region = [1, 0x08, 0, 4, 0, 2, 0x08, 3, 0, 0, 0, 7, 0, 0, 0, 0];
        // Entry 1 is opaque white, and entry 2 half transparent black.
        let palette = [3, 0, 1, 0x41, 235, 128, 128, 0, 2, 0x41, 16, 128, 128, 128];
        [
            vec![0x20, 0x00],
            segment(0x10, &[5, 0x04, 1, 0, 0, 72, 1, 32]),
            segment(0x11, &region),
            segment(0x12, &palette),
            segment(0x13, &object),
            segment(0x80, &[]),
            vec![0xff],
        ]
        .concat()
    }

    #[test]
    fn draws_a_subtitle_and_clears_it() {
        let mut p = Pictures::new(1, 1);
        // Pixels 1, 2, then two of 1, then the end of the line.
        let cue = p
            .decode(&unit(&[0x11, 0x12, 0x11, 0x00, 0xf0]), 900)
            .unwrap();
        assert_eq!((cue.from, cue.until), (900, Some(900 + 5 * 90_000)));
        let Some(Content::Picture(b)) = cue.content else {
            panic!("no picture");
        };
        assert_eq!((b.width, b.height), (4, 2));
        assert_eq!((b.left, b.top), (0.1, 0.5));
        let (white, black) = ([255, 255, 255, 255], [0, 0, 0, 127]);
        let line = [white, black, white, white].concat();
        assert_eq!(b.rgba, [line.clone(), line].concat());

        let clear = [vec![0x20, 0x00], segment(0x10, &[5, 0]), vec![0xff]].concat();
        let cue = p.decode(&clear, 1800).unwrap();
        assert_eq!((cue.from, cue.content), (1800, None));
    }

    #[test]
    fn ignores_other_pages_and_damage() {
        let whole = unit(&[0x11, 0x12, 0x11, 0x00, 0xf0]);
        assert!(Pictures::new(2, 2).decode(&whole, 0).is_none());
        for end in 0..whole.len() {
            let _ = Pictures::new(1, 1).decode(&whole[..end], 0);
        }
        for at in 2..whole.len() {
            for value in [0, 0x55, 0xff] {
                let mut damaged = whole.clone();
                damaged[at] = value;
                let _ = Pictures::new(1, 1).decode(&damaged, 0);
            }
        }
    }

    #[test]
    fn reads_runs_of_each_depth() {
        let read = |data: &[u8], depth| {
            let mut bits = Bits { data, at: 0 };
            match depth {
                2 => bits.run2(),
                4 => bits.run4(),
                _ => bits.run8(),
            }
            .unwrap()
        };
        assert_eq!(read(&[0b0010_1011], 2), Some((5, 3)));
        assert_eq!(read(&[0b0000_1000, 0b0110_0000], 2), Some((13, 2)));
        assert_eq!(read(&[0x00], 2), None);
        assert_eq!(read(&[0x0b, 0x50], 4), Some((7, 5)));
        assert_eq!(read(&[0x0e, 0x25], 4), Some((11, 5)));
        assert_eq!(read(&[0x05], 4), Some((7, 0)));
        assert_eq!(read(&[0x00], 4), None);
        assert_eq!(read(&[0x00, 0x83, 0x09], 8), Some((3, 9)));
        assert_eq!(read(&[0x00, 0x00], 8), None);
    }
}
