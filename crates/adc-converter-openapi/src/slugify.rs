//! Turns a name into an identifier-safe slug: characters are mapped through
//! a replacement table, anything outside the allowed set is dropped, and
//! each run of whitespace becomes a single hyphen. Not a general-purpose
//! slug function: casing is preserved (not lowercased), and the allowed
//! character set is wider than the `[a-z0-9-]` most "slug" crates assume.

use std::collections::HashMap;
use std::sync::LazyLock;

use unicode_normalization::UnicodeNormalization;

/// Maps characters to their slug replacements, for example accented letters to
/// their ASCII forms. Locale specific overrides are omitted because adc never
/// passes a locale.
static CHAR_MAP: LazyLock<HashMap<char, String>> = LazyLock::new(|| {
    let raw: HashMap<String, String> =
        serde_json::from_str(include_str!("slugify_charmap.json")).expect("bundled charmap is valid JSON");
    raw.into_iter().map(|(k, v)| (k.chars().next().expect("charmap keys are single characters"), v)).collect()
});

/// Characters the default `remove` regex (`/[^\w\s$*_+~.()'"!\-:@]+/g`) lets
/// through beyond `\w` (ASCII alphanumeric + `_`) and `\s`.
const EXTRA_ALLOWED: &str = "$*+~.()'\"!-:@";

/// The whitespace class used while slugifying, which isn't quite Rust's
/// Unicode `White_Space` property: this matches U+FEFF (BOM) which
/// `White_Space` doesn't, and `White_Space` matches U+0085 (NEL) which
/// this doesn't.
fn is_slug_whitespace(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
}

fn is_allowed(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || is_slug_whitespace(c) || EXTRA_ALLOWED.contains(c)
}

pub fn slugify(input: &str) -> String {
    let mut mapped = String::new();
    for c in input.nfc() {
        let owned;
        let chunk: &str = match CHAR_MAP.get(&c) {
            Some(replacement) => replacement.as_str(),
            None => {
                owned = c.to_string();
                &owned
            }
        };
        // A mapped (or literal) chunk equal to the replacement char is
        // folded into whitespace instead of inserted directly, so it goes
        // through the same trim+collapse pass below rather than surviving
        // as a literal char at the very start/end of the result.
        let chunk = if chunk == "-" { " " } else { chunk };
        mapped.extend(chunk.chars().filter(|&rc| is_allowed(rc)));
    }

    let trimmed = mapped.trim_matches(is_slug_whitespace);
    let mut result = String::with_capacity(trimmed.len());
    let mut prev_was_space = false;
    for c in trimmed.chars() {
        if is_slug_whitespace(c) {
            if !prev_was_space {
                result.push('-');
            }
            prev_was_space = true;
        } else {
            result.push(c);
            prev_was_space = false;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::spaces_become_a_single_hyphen("some name", "some-name")]
    #[case::casing_is_preserved("Some Name", "Some-Name")]
    #[case::diacritics_are_transliterated("café", "cafe")]
    #[case::multiple_consecutive_spaces_collapse_to_one_hyphen("a   b", "a-b")]
    #[case::a_leading_en_dash_is_trimmed_away_like_whitespace("\u{2013}leading", "leading")]
    #[case::allowed_punctuation_survives("get_user(v1)!", "get_user(v1)!")]
    #[case::disallowed_punctuation_is_stripped("a/b?c=d", "abcd")]
    // `slug_join` joins pieces with "_" regardless of whether any of them
    // slugified to nothing, so this is worth pinning down on its own
    // rather than only ever seeing it mixed with survivors.
    #[case::an_input_of_only_disallowed_characters_slugifies_to_empty("/?", "")]
    // U+FEFF (BOM) counts as whitespace here even though it isn't Unicode
    // `White_Space` — see `is_slug_whitespace`'s doc comment.
    #[case::a_leading_bom_is_trimmed_away_like_whitespace("\u{feff}leading", "leading")]
    #[case::a_bom_in_the_middle_becomes_a_hyphen("a\u{feff}b", "a-b")]
    // U+0085 (NEL) is Unicode `White_Space` but doesn't count as whitespace
    // here — must be filtered out like any other disallowed character, not
    // collapsed into a hyphen.
    #[case::next_line_is_not_whitespace_here_and_gets_filtered("a\u{85}b", "ab")]
    fn slugify_cases(#[case] input: &str, #[case] expected: &str) {
        assert_eq!(slugify(input), expected);
    }
}
