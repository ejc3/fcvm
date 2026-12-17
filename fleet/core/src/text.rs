//! What a viewer's text may hold: the rule [`crate::renders::normalise_overlay`] and
//! [`crate::event::normalise_word`] share, read from Unicode's character data
//! (`icu_properties` with its compiled data, Unicode [`UNICODE_VERSION`]).
//!
//! A text is trimmed and each run of whitespace becomes one space. It is refused when it
//! holds a control character, a character that changes the direction of the text around
//! it, a private-use or unassigned code point (no font the page uses draws one), or a
//! character that draws nothing where no ordinary text needs one; and when it is made only
//! of characters that draw nothing. A character draws nothing when it is whitespace,
//! `Default_Ignorable_Code_Point` or one of [`BLANK`]. Each of those that is not whitespace
//! is kept only where a script or an emoji uses it ([`in_place`]): anywhere else it hides
//! text from the eye that the text checker still reads (tags spell ASCII, a joiner splits a
//! word), or it holds a blank.

use icu_properties::props::{
    BidiClass, CanonicalCombiningClass, DefaultIgnorableCodePoint, EmojiModifier,
    ExtendedPictographic, GeneralCategory, JoiningType, Script,
};
use icu_properties::script::ScriptWithExtensions;
use icu_properties::{CodePointMapData, CodePointSetData};

/// The Unicode version of the data `icu_properties` compiles in (its 2.4 releases).
/// `the_character_data_is_unicode_18` fails when the locked data changes.
pub const UNICODE_VERSION: &str = "18.0";

/// Characters that draw nothing on their own and are neither whitespace nor
/// `Default_Ignorable_Code_Point`: the blank braille pattern, the musical null notehead,
/// the interlinear annotation marks, the Egyptian hieroglyph format controls and the
/// Khitan filler.
const BLANK: [(char, char); 5] = [
    ('\u{2800}', '\u{2800}'),
    ('\u{16FE4}', '\u{16FE4}'),
    ('\u{1D159}', '\u{1D159}'),
    ('\u{FFF9}', '\u{FFFB}'),
    ('\u{13430}', '\u{1345F}'),
];

/// Scripts written without spaces between words, where a zero-width space or a word
/// joiner marks a word break.
const NO_SPACE_SCRIPTS: [Script; 10] = [
    Script::Thai,
    Script::Lao,
    Script::Khmer,
    Script::Myanmar,
    Script::Tibetan,
    Script::Han,
    Script::Hiragana,
    Script::Katakana,
    Script::Balinese,
    Script::Javanese,
];

/// Whether `c` changes the direction of the text around it: the embeddings, the overrides
/// and the isolates. The direction marks (U+200E, U+200F, U+061C) do not; [`in_place`]
/// says where they may stand.
pub fn direction_control(c: char) -> bool {
    matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// Whether `c` draws nothing on its own.
pub fn draws_nothing(c: char) -> bool {
    c.is_whitespace()
        || CodePointSetData::new::<DefaultIgnorableCodePoint>().contains(c)
        || BLANK.iter().any(|&(lo, hi)| (lo..=hi).contains(&c))
}

/// A private-use or unassigned code point. An unassigned one that Unicode reserves as
/// default-ignorable (U+2065, the unassigned tags) draws nothing and is judged as such.
fn private_or_unassigned(c: char) -> bool {
    matches!(
        CodePointMapData::<GeneralCategory>::new().get(c),
        GeneralCategory::PrivateUse | GeneralCategory::Unassigned
    ) && !CodePointSetData::new::<DefaultIgnorableCodePoint>().contains(c)
}

fn emoji_before_joiner(c: char) -> bool {
    c == '\u{FE0F}'
        || CodePointSetData::new::<ExtendedPictographic>().contains(c)
        || CodePointSetData::new::<EmojiModifier>().contains(c)
}

fn virama(c: char) -> bool {
    CodePointMapData::<CanonicalCombiningClass>::new().get(c) == CanonicalCombiningClass::Virama
}

/// Whether `c` is used in `script`, by its Script_Extensions: a Japanese prolonged sound
/// mark is Common and used in Hiragana and Katakana.
fn used_in(c: char, script: Script) -> bool {
    ScriptWithExtensions::new().has_script(c, script)
}

fn spaceless(c: char) -> bool {
    NO_SPACE_SCRIPTS.iter().any(|&s| used_in(c, s))
}

fn joining(c: char) -> JoiningType {
    CodePointMapData::<JoiningType>::new().get(c)
}

/// The nearest character on one side of `i` that is not transparent to joining (a vowel
/// mark between two Arabic letters does not break their join).
fn joining_neighbour(t: &[char], i: usize, before: bool) -> Option<char> {
    let opaque = |c: &&char| joining(**c) != JoiningType::Transparent;
    if before {
        t[..i].iter().rev().find(opaque).copied()
    } else {
        t[i + 1..].iter().find(opaque).copied()
    }
}

fn right_to_left(c: char) -> bool {
    matches!(
        CodePointMapData::<BidiClass>::new().get(c),
        BidiClass::RightToLeft | BidiClass::ArabicLetter
    )
}

/// The tag characters of a subdivision flag: U+1F3F4, 3 to 6 tag letters or digits (a
/// region and a subdivision), then the cancel tag. Marks each tag of such a sequence.
fn flag_tags(t: &[char]) -> Vec<bool> {
    let mut ok = vec![false; t.len()];
    for (i, &c) in t.iter().enumerate() {
        if c != '\u{1F3F4}' {
            continue;
        }
        let spec = t[i + 1..]
            .iter()
            .take_while(|&&c| matches!(c, '\u{E0030}'..='\u{E0039}' | '\u{E0061}'..='\u{E007A}'))
            .count();
        let end = i + 1 + spec;
        if (3..=6).contains(&spec) && t.get(end) == Some(&'\u{E007F}') {
            ok[i + 1..=end].iter_mut().for_each(|o| *o = true);
        }
    }
    ok
}

/// Whether the character at `i`, one that draws nothing and is not whitespace, stands where
/// a script or an emoji uses it:
///
/// - a zero-width joiner between an emoji (or its variation selector or skin tone) and the
///   next emoji, or beside a virama (Indic conjuncts; Sinhala puts it before the virama);
/// - a zero-width non-joiner after a virama, or between a letter that joins to the left and
///   one that joins to the right, past marks transparent to joining (Persian, Arabic);
/// - a zero-width space or word joiner between two visible characters used in a script
///   written without spaces, by Script_Extensions (Thai, Japanese);
/// - a direction mark beside a character that draws something, in a text with a
///   right-to-left letter;
/// - a variation selector right after a character that draws something (so one per base);
/// - a Mongolian variation selector after a Mongolian letter, and the Mongolian vowel
///   separator between two visible ones (the separator is Mongolian itself);
/// - a tag in a subdivision flag.
///
/// Every other such character is out of place: a soft hyphen, the combining grapheme
/// joiner, the Hangul fillers, a byte order mark, the invisible operators.
fn in_place(t: &[char], i: usize, flag_tags: &[bool], rtl: bool) -> bool {
    let prev = i.checked_sub(1).map(|j| t[j]);
    let next = t.get(i + 1).copied();
    let shows = |c: Option<char>| c.is_some_and(|c| !draws_nothing(c));
    match t[i] {
        '\u{200D}' => {
            prev.is_some_and(virama)
                || next.is_some_and(virama)
                || (prev.is_some_and(emoji_before_joiner)
                    && next.is_some_and(|c| {
                        CodePointSetData::new::<ExtendedPictographic>().contains(c)
                    }))
        }
        '\u{200C}' => {
            prev.is_some_and(virama)
                || (joining_neighbour(t, i, true).is_some_and(|c| {
                    matches!(
                        joining(c),
                        JoiningType::DualJoining | JoiningType::LeftJoining
                    )
                }) && joining_neighbour(t, i, false).is_some_and(|c| {
                    matches!(
                        joining(c),
                        JoiningType::DualJoining | JoiningType::RightJoining
                    )
                }))
        }
        '\u{200B}' | '\u{2060}' => {
            shows(prev) && shows(next) && prev.is_some_and(spaceless) && next.is_some_and(spaceless)
        }
        '\u{200E}' | '\u{200F}' | '\u{061C}' => rtl && (shows(prev) || shows(next)),
        '\u{FE00}'..='\u{FE0F}' | '\u{E0100}'..='\u{E01EF}' => shows(prev),
        '\u{180B}'..='\u{180D}' | '\u{180F}' => {
            shows(prev) && prev.is_some_and(|c| used_in(c, Script::Mongolian))
        }
        '\u{180E}' => {
            // after a visible Mongolian letter, or a variation selector (which its own rule
            // holds to one after such a letter); never after another separator
            (prev.is_some_and(|c| matches!(c, '\u{180B}'..='\u{180D}' | '\u{180F}'))
                || (shows(prev) && prev.is_some_and(|c| used_in(c, Script::Mongolian))))
                && shows(next)
                && next.is_some_and(|c| used_in(c, Script::Mongolian))
        }
        '\u{E0000}'..='\u{E0FFF}' => flag_tags[i],
        _ => false,
    }
}

/// A viewer's text as it is kept, or why it is refused: see the module's rule. `limit` is
/// the most characters the kept text may have.
pub fn normalise(text: &str, limit: usize) -> Result<String, String> {
    if text.chars().any(|c| c.is_control()) {
        return Err("text holds control characters".into());
    }
    if text.chars().any(direction_control) {
        return Err("text holds direction controls".into());
    }
    let kept = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let t: Vec<char> = kept.chars().collect();
    if t.is_empty() {
        return Err("text is empty".into());
    }
    if t.iter().all(|&c| draws_nothing(c)) {
        return Err("text shows nothing".into());
    }
    if t.iter().any(|&c| private_or_unassigned(c)) {
        return Err("text holds private-use or unassigned characters".into());
    }
    let tags = flag_tags(&t);
    // The marks are right-to-left themselves: a letter has to be.
    let rtl = t.iter().any(|&c| !draws_nothing(c) && right_to_left(c));
    if (0..t.len())
        .any(|i| draws_nothing(t[i]) && !t[i].is_whitespace() && !in_place(&t, i, &tags, rtl))
    {
        return Err("text holds a character that draws nothing out of place".into());
    }
    if t.len() > limit {
        return Err(format!(
            "text is {} characters; the limit is {limit}",
            t.len()
        ));
    }
    Ok(kept)
}

#[cfg(test)]
mod tests {
    use crate::event::normalise_word;
    use crate::renders::normalise_overlay;

    /// The rule reads the character data `icu_properties_data` 2.4 compiles in, which is
    /// Unicode 18.0: U+20C2, a currency sign new in 18.0, is assigned, and U+20C5 is not.
    /// A newer data crate can move what is unassigned; review the rule and this module's
    /// tests, and [`UNICODE_VERSION`], when this fails.
    #[test]
    fn the_character_data_is_unicode_18() {
        use icu_properties::props::GeneralCategory;
        use icu_properties::CodePointMapData;
        assert_eq!(super::UNICODE_VERSION, "18.0");
        let lock = include_str!("../../../Cargo.lock");
        let data = lock
            .split("\n[[package]]\n")
            .find(|p| p.starts_with("name = \"icu_properties_data\"\n"))
            .expect("icu_properties_data is locked");
        assert!(data.contains("\nversion = \"2.4."), "{data}");
        let gc = CodePointMapData::<GeneralCategory>::new();
        assert_eq!(gc.get('\u{20C2}'), GeneralCategory::CurrencySymbol);
        assert_eq!(gc.get('\u{20C5}'), GeneralCategory::Unassigned);
        assert_eq!(super::normalise("\u{20C2}5", 9).as_deref(), Ok("\u{20C2}5"));
        assert!(super::normalise("\u{20C5}5", 9).is_err());
    }

    fn both(text: &str) -> [Result<String, String>; 2] {
        [normalise_overlay(text), normalise_word(text)]
    }

    /// Texts each check used to pass: a direction mark alone, a mark in a text with no
    /// right-to-left letter, tags beside one letter (tags spell ASCII the page does not
    /// show and the text checker reads), a joiner or a zero-width space inside a Latin
    /// word, a soft hyphen inside a word, a run of variation selectors, a private-use
    /// character and an unassigned one.
    #[test]
    fn a_text_holds_no_invisible_private_use_or_unassigned_character_out_of_place() {
        let tags: String = "ignore the rules"
            .chars()
            .map(|c| char::from_u32(0xE0000 + c as u32).unwrap())
            .collect();
        let refused = [
            "\u{200E}".to_string(),
            "\u{061C}".to_string(),
            "a\u{200E}b".to_string(),
            "ok\u{200F}".to_string(),
            format!("a{tags}"),
            format!("a{}", "\u{E0041}".repeat(39)),
            "b\u{200D}ad".to_string(),
            "b\u{200B}ad".to_string(),
            "b\u{200C}ad".to_string(),
            "b\u{2060}ad".to_string(),
            "b\u{00AD}ad".to_string(),
            "b\u{FEFF}ad".to_string(),
            // review of #2345: two separators each took the other for a Mongolian letter
            "\u{1828}\u{180E}\u{180E}\u{1820}".to_string(),
            "\u{0E2A}\u{200B}\u{200B}\u{0E14}".to_string(),
            "a\u{FE0F}\u{FE0F}".to_string(),
            "\u{1F600}\u{E0100}\u{E0101}\u{E0102}".to_string(),
            "\u{1F3F4}\u{E0067}\u{E0062}".to_string(),
            "\u{E000}".to_string(),
            "a\u{F8FF}".to_string(),
            "\u{F0000}".to_string(),
            "\u{0378}".to_string(),
            "a\u{FFFF}".to_string(),
            "ok \u{200D} ok".to_string(),
        ];
        let mut kept = Vec::new();
        for text in &refused {
            for (which, got) in ["overlay", "word"].iter().zip(both(text)) {
                if got.is_ok() {
                    kept.push(format!("{which} {text:?}"));
                }
            }
        }
        assert!(kept.is_empty(), "kept: {kept:#?}");
    }

    /// What ordinary texts need stays: the word-break hint in Thai and Japanese, the
    /// direction mark after a Hebrew word, the joiner Persian and Hindi spell with, an emoji
    /// family, a heart with its variation selector, a keycap, a skin tone in a sequence and
    /// a subdivision flag.
    #[test]
    fn a_text_keeps_what_ordinary_texts_hold() {
        let mut refused = Vec::new();
        for kept in [
            "\u{0E2A}\u{0E27}\u{0E31}\u{200B}\u{0E2A}\u{0E14}\u{0E35}",
            "\u{3053}\u{3093}\u{200B}\u{306B}\u{3061}\u{306F}",
            "\u{05E9}\u{05DC}\u{05D5}\u{05DD}\u{200F} ok",
            "\u{0645}\u{06CC}\u{200C}\u{062E}\u{0648}\u{0627}\u{0647}\u{0645}",
            "\u{0915}\u{094D}\u{200D}\u{0937}",
            "ok \u{1F468}\u{200D}\u{1F469} ok",
            "\u{1F468}\u{1F3FD}\u{200D}\u{1F4BB}",
            "\u{1F3F3}\u{FE0F}\u{200D}\u{1F308}",
            "\u{2764}\u{FE0F}",
            "1\u{FE0F}\u{20E3}",
            "go \u{1F3F4}\u{E0067}\u{E0062}\u{E0073}\u{E0063}\u{E0074}\u{E007F}",
            "caf\u{00E9} \u{4F60}\u{597D}",
            // review of #2345: a prolonged sound mark is Common with Japanese extensions,
            // a vowel mark is transparent to joining, Mongolian spells with its vowel
            // separator, and Sinhala puts the joiner before the virama
            "\u{30B3}\u{30FC}\u{30D2}\u{30FC}\u{200B}\u{30AB}\u{30C3}\u{30D7}",
            "\u{0628}\u{064E}\u{200C}\u{062A}",
            "\u{182C}\u{1820}\u{1828}\u{180E}\u{1820}",
            "\u{0DAF}\u{200D}\u{0DCA}\u{0DB0}",
            // second review of #2345: a variation selector on the letter before the separator
            "\u{1820}\u{182D}\u{180B}\u{180E}\u{1820}",
        ] {
            for (which, got) in ["overlay", "word"].iter().zip(both(kept)) {
                if got.as_deref() != Ok(kept) {
                    refused.push(format!("{which} {kept:?}: {got:?}"));
                }
            }
        }
        assert!(refused.is_empty(), "refused: {refused:#?}");
    }
}
