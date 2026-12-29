//! Sound and subtitle languages offered in the settings.

use bolt_media::player::language_code;

/// Codes as broadcast, with the name to show.
const LANGUAGES: [(&str, &str); 29] = [
    ("ara", "Arabic"),
    ("bul", "Bulgarian"),
    ("zho", "Chinese"),
    ("hrv", "Croatian"),
    ("ces", "Czech"),
    ("dan", "Danish"),
    ("nld", "Dutch"),
    ("eng", "English"),
    ("fin", "Finnish"),
    ("fra", "French"),
    ("deu", "German"),
    ("ell", "Greek"),
    ("hun", "Hungarian"),
    ("ita", "Italian"),
    ("nor", "Norwegian"),
    ("qaa", "Original version"),
    ("pol", "Polish"),
    ("por", "Portuguese"),
    ("ron", "Romanian"),
    ("rus", "Russian"),
    ("srp", "Serbian"),
    ("slk", "Slovak"),
    ("slv", "Slovenian"),
    ("spa", "Spanish"),
    ("swe", "Swedish"),
    ("tur", "Turkish"),
    ("ukr", "Ukrainian"),
    // Private codes whose meaning is up to the broadcaster.
    ("qae", "qae (Sky)"),
    ("qaf", "qaf (Sky)"),
];

/// Names for a list in which the first entry, `none`, stands for no language.
pub fn choices(none: &'static str) -> Vec<slint::SharedString> {
    std::iter::once(none)
        .chain(LANGUAGES.iter().map(|(_, name)| *name))
        .map(Into::into)
        .collect()
}

/// Position of a language in [`choices`].
pub fn index_of(code: Option<&String>) -> i32 {
    code.and_then(|code| {
        let code = language_code(code);
        LANGUAGES.iter().position(|(c, _)| *c == code)
    })
    .map_or(0, |i| i as i32 + 1)
}

/// The code at a position in [`choices`], if it names a language.
pub fn code_at(index: i32) -> Option<String> {
    let index = usize::try_from(index).ok()?.checked_sub(1)?;
    LANGUAGES.get(index).map(|(code, _)| (*code).to_owned())
}

/// A readable name for a broadcast code.
pub fn name(code: &str) -> &str {
    let known = language_code(code);
    LANGUAGES
        .iter()
        .find(|(c, _)| *c == known)
        .map_or(code, |(_, name)| name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choices_and_codes_agree() {
        assert_eq!(choices("Off").len(), LANGUAGES.len() + 1);
        assert_eq!(code_at(0), None);
        assert_eq!(code_at(99), None);
        for i in 1..=LANGUAGES.len() as i32 {
            assert_eq!(index_of(code_at(i).as_ref()), i);
        }
        assert_eq!(index_of(None), 0);
        assert_eq!(name("ger"), "German");
        assert_eq!(name("mis"), "mis");
    }
}
