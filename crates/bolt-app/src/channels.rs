//! Finds channels by name, and keeps the list of favourites.

use std::collections::HashSet;

use bolt_enigma2::{Bouquet, Channel};

/// The favourites take the place of a bouquet, always before the receiver's.
pub const FAVOURITES: usize = 0;

/// A bouquet and a channel in it, by position.
pub type Place = (usize, usize);

pub fn favourites(bouquets: &[Bouquet], references: &[String]) -> Bouquet {
    let channels = references
        .iter()
        // The receiver may no longer have a channel; it stays in the settings
        // in case that is temporary.
        .filter_map(|r| {
            let mut all = bouquets.iter().flat_map(|b| &b.channels);
            all.find(|c| c.reference == *r).cloned()
        })
        .collect();
    Bouquet {
        reference: String::new(),
        name: "Favourites".into(),
        channels,
    }
}

/// Where a channel is listed, looking in the bouquet `first` before the others.
pub fn locate(bouquets: &[Bouquet], reference: &str, first: usize) -> Option<Place> {
    let within = |b: usize| {
        let channels = &bouquets.get(b)?.channels;
        Some((b, channels.iter().position(|c| c.reference == reference)?))
    };
    within(first).or_else(|| (0..bouquets.len()).find_map(within))
}

/// The receiver's bouquets that together hold every channel of this one. The
/// receiver only lists programmes by bouquet, and does not know the favourites.
pub fn sources(bouquets: &[Bouquet], bouquet: usize) -> Vec<String> {
    let Some(shown) = bouquets.get(bouquet) else {
        return Vec::new();
    };
    if bouquet != FAVOURITES {
        return vec![shown.reference.clone()];
    }
    let mut found: Vec<usize> = Vec::new();
    for channel in &shown.channels {
        let holds = |b: &usize| bouquets[*b].channels.contains(channel);
        if !found.iter().any(holds) {
            found.extend((FAVOURITES + 1..bouquets.len()).find(holds));
        }
    }
    let reference = |b: usize| bouquets[b].reference.clone();
    found.into_iter().map(reference).collect()
}

/// Channels whose name matches, best first. Each channel is listed once, where
/// the receiver lists it first.
pub fn search(bouquets: &[Bouquet], query: &str) -> Vec<Place> {
    let query = Name::new(query);
    if query.joined.is_empty() {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    let mut found: Vec<(u8, Place)> = Vec::new();
    for (b, bouquet) in bouquets.iter().enumerate().skip(FAVOURITES + 1) {
        for (c, channel) in bouquet.channels.iter().enumerate() {
            if let Some(rank) = rank(channel, &query)
                && seen.insert(channel.reference.as_str())
            {
                found.push((rank, (b, c)));
            }
        }
    }
    found.sort_by_key(|(rank, _)| *rank); // Keeps the receiver's order.
    found.into_iter().map(|(_, place)| place).collect()
}

/// How well a channel matches; lower is better.
fn rank(channel: &Channel, query: &Name) -> Option<u8> {
    let name = Name::new(&channel.name);
    let all = |test: &dyn Fn(&str, &str) -> bool| {
        let mut wanted = query.words.iter();
        wanted.all(|q| name.words.iter().any(|w| test(w, q)))
    };
    if name.joined == query.joined {
        Some(0)
    } else if name.joined.starts_with(&query.joined) {
        Some(1)
    } else if all(&|word, wanted| word.starts_with(wanted)) {
        Some(2)
    } else if all(&|word, wanted| word.contains(wanted)) || name.joined.contains(&query.joined) {
        Some(3)
    } else {
        None
    }
}

/// A name reduced to what matters when typing it: no accents, capitals,
/// punctuation or spacing.
struct Name {
    words: Vec<String>,
    joined: String,
}

impl Name {
    fn new(text: &str) -> Self {
        let plain: String = text.to_lowercase().chars().flat_map(plain).collect();
        let words: Vec<String> = plain
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_owned)
            .collect();
        let joined = words.concat();
        Self { words, joined }
    }
}

/// The letters to type for a lower-case letter with an accent.
fn plain(c: char) -> impl Iterator<Item = char> {
    let same = c.to_string();
    let letters = match c {
        'à'..='å' | 'ā' | 'ă' | 'ą' => "a",
        'æ' => "ae",
        'ç' | 'ć' | 'č' => "c",
        'ď' | 'đ' => "d",
        'è'..='ë' | 'ē' | 'ė' | 'ę' | 'ě' => "e",
        'ğ' => "g",
        'ì'..='ï' | 'ī' | 'ı' => "i",
        'ł' => "l",
        'ñ' | 'ń' | 'ň' => "n",
        'ò'..='ö' | 'ø' | 'ő' => "o",
        'œ' => "oe",
        'ř' => "r",
        'ś' | 'ş' | 'š' | 'ș' => "s",
        'ß' => "ss",
        'ť' | 'ţ' | 'ț' => "t",
        'ù'..='ü' | 'ū' | 'ů' | 'ű' => "u",
        'ý' | 'ÿ' => "y",
        'ź' | 'ż' | 'ž' => "z",
        // Left by lower-casing some capitals, such as İ.
        '\u{300}'..='\u{36f}' | '\'' | '’' => "",
        _ => &same,
    };
    letters.chars().collect::<Vec<_>>().into_iter()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bouquet(name: &str, channels: &[&str]) -> Bouquet {
        let channel = |name: &&str| Channel {
            reference: name.to_lowercase(),
            name: (*name).into(),
        };
        Bouquet {
            reference: format!("ref {name}"),
            name: name.into(),
            channels: channels.iter().map(channel).collect(),
        }
    }

    fn receiver(favourite: &[&str]) -> Vec<Bouquet> {
        let mut all = vec![
            bouquet("German", &["RTL Television", "RTL2", "Super RTL", "ZDF HD"]),
            bouquet("Sky", &["Sky Cinema Family HD", "ZDF HD", "Höhenrausch"]),
            bouquet("Spain", &["M+ CLÁSICOS", "LA 1", "F3 COTE D'AZUR", "RTL"]),
        ];
        let references: Vec<String> = favourite.iter().map(|f| f.to_lowercase()).collect();
        all.insert(FAVOURITES, favourites(&all, &references));
        all
    }

    fn found(query: &str) -> Vec<String> {
        let all = receiver(&["ZDF HD"]);
        let name = |(b, c): Place| all[b].channels[c].name.clone();
        search(&all, query).into_iter().map(name).collect()
    }

    #[test]
    fn best_matches_come_first() {
        assert_eq!(found("rtl"), ["RTL", "RTL Television", "RTL2", "Super RTL"]);
        assert_eq!(found("family sky"), ["Sky Cinema Family HD"]);
        assert_eq!(found("inema"), ["Sky Cinema Family HD"]);
    }

    #[test]
    fn spacing_accents_and_punctuation_do_not_matter() {
        assert_eq!(found("RTL 2"), ["RTL2"]);
        assert_eq!(found("la1"), ["LA 1"]);
        assert_eq!(found("hohen"), ["Höhenrausch"]);
        assert_eq!(found("HÖHEN"), ["Höhenrausch"]);
        assert_eq!(found("clasicos"), ["M+ CLÁSICOS"]);
        assert_eq!(found("dazur"), ["F3 COTE D'AZUR"]);
    }

    #[test]
    fn lists_each_channel_once_and_nothing_without_a_name() {
        assert_eq!(found("zdf"), ["ZDF HD"]);
        assert_eq!(found(""), [""; 0]);
        assert_eq!(found(" + "), [""; 0]);
        assert_eq!(found("bbc"), [""; 0]);
    }

    #[test]
    fn favourites_keep_their_order_and_skip_missing_channels() {
        let all = receiver(&["LA 1", "Gone", "RTL2"]);
        let names: Vec<&str> = all[0].channels.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["LA 1", "RTL2"]);
    }

    #[test]
    fn programmes_come_from_as_few_bouquets_as_needed() {
        let all = receiver(&["RTL2", "ZDF HD", "LA 1"]);
        assert_eq!(sources(&all, FAVOURITES), ["ref German", "ref Spain"]);
        assert_eq!(sources(&all, 2), ["ref Sky"]);
        assert_eq!(sources(&receiver(&[]), FAVOURITES), [""; 0]);
        assert_eq!(sources(&all, 9), [""; 0]);
    }

    #[test]
    fn locates_a_channel_in_the_preferred_bouquet_first() {
        let all = receiver(&["RTL2"]);
        assert_eq!(locate(&all, "zdf hd", 2), Some((2, 1)));
        assert_eq!(locate(&all, "rtl2", 2), Some((FAVOURITES, 0)));
        assert_eq!(locate(&all, "gone", 1), None);
    }
}
