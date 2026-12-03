//! What a viewer's text may hold: the rule [`crate::renders::normalise_overlay`] and
//! [`crate::event::normalise_word`] share.

#[cfg(test)]
mod tests {
    use crate::event::normalise_word;
    use crate::renders::normalise_overlay;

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
        ] {
            for (which, got) in ["overlay", "word"].iter().zip(both(kept)) {
                assert_eq!(got.as_deref(), Ok(kept), "{which} {kept:?}");
            }
        }
    }
}
