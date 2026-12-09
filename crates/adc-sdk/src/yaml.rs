//! YAML reading and writing shared by every crate that handles configuration.
//!
//! Scalars follow the YAML 1.2 core schema for both reading and writing: only
//! `true` and `false` (in the usual letter cases) are booleans, `1_000` and
//! `0X1F` are strings, and output never quotes a string just because a YAML 1.1
//! reader would misread it. A type tag needs the `!!` form: `!!str 1` is a
//! string, while `!str 1` is a local tag that does not change the type.
//!
//! Reading stays lenient where documents written earlier may rely on it: a
//! repeated mapping key keeps its last value, non-finite floats such as `.inf`
//! are accepted, an empty or `null` scalar read into a string field yields its
//! text, a number with redundant leading zeros such as `014` stays a string, and
//! one anchor may be referenced any number of times. Parse errors carry the
//! location but never an excerpt of the input, which may hold credentials. All
//! other parser options keep the library defaults.

use serde::{Deserialize, Serialize};
use serde_saphyr::{DuplicateKeyPolicy, NonFiniteFloatPolicy};

pub use serde_saphyr::{Error, SerializeError};

fn parse_options() -> serde_saphyr::Options {
    let mut options = serde_saphyr::Options::default();
    options.strict_booleans = true;
    options.allow_numeric_underscores = false;
    options.lowercase_radix_prefixes_only = true;
    options.duplicate_keys = DuplicateKeyPolicy::LastWins;
    options.non_finite_float_policy = NonFiniteFloatPolicy::PassThrough;
    options.null_as_string = true;
    options.leading_zero_numbers_as_strings = true;
    options.with_snippet = false;
    let mut budget = serde_saphyr::Budget::default();
    budget.enforce_alias_anchor_ratio = false;
    options.budget = Some(budget);
    options
}

fn write_options() -> serde_saphyr::SerializerOptions {
    let mut options = serde_saphyr::SerializerOptions::default();
    options.yaml_12 = true;
    options.no_lang_directive = true;
    options
}

/// Parses a single YAML document.
pub fn from_str<'de, T: Deserialize<'de>>(input: &'de str) -> Result<T, Error> {
    serde_saphyr::from_str_with_options(input, parse_options())
}

/// Renders `value` as a YAML document.
pub fn to_string<T: Serialize>(value: &T) -> Result<String, SerializeError> {
    serde_saphyr::to_string_with_options(value, write_options())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    #[derive(Debug, Deserialize, PartialEq)]
    struct Named {
        name: String,
    }

    fn parse(input: &str) -> Result<Value, Error> {
        from_str(input)
    }

    #[test]
    fn only_the_core_schema_spellings_are_booleans() {
        let value = parse("a: [true, True, TRUE, false, False, FALSE]").unwrap();
        assert_eq!(value, json!({"a": [true, true, true, false, false, false]}));

        let value = parse("a: [yes, no, on, off, y, n, Yes, NO, tRUE]").unwrap();
        assert_eq!(
            value,
            json!({"a": ["yes", "no", "on", "off", "y", "n", "Yes", "NO", "tRUE"]})
        );
    }

    #[test]
    fn a_yaml_1_1_directive_does_not_bring_back_legacy_booleans() {
        assert_eq!(parse("%YAML 1.1\n---\na: yes").unwrap(), json!({"a": "yes"}));
    }

    #[test]
    fn digit_separators_do_not_make_a_number() {
        assert_eq!(parse("a: 1_000").unwrap(), json!({"a": "1_000"}));
    }

    #[test]
    fn integers_use_the_core_schema_radix_prefixes() {
        assert_eq!(parse("a: [0o14, 0x1F, 12, 0, 0.5]").unwrap(), json!({"a": [12, 31, 12, 0, 0.5]}));
    }

    #[test]
    fn uppercase_radix_prefixes_do_not_make_a_number() {
        let value = parse("a: [0X1F, 0O14, 0B11]").unwrap();
        assert_eq!(value, json!({"a": ["0X1F", "0O14", "0B11"]}));
    }

    #[test]
    fn numbers_with_redundant_leading_zeros_stay_strings() {
        assert_eq!(
            parse("a: [014, 0755, -007]").unwrap(),
            json!({"a": ["014", "0755", "-007"]})
        );
        let name = from_str::<Named>("name: 014").unwrap().name;
        assert_eq!(name, "014");
    }

    #[test]
    fn quoted_scalars_stay_strings() {
        let value = parse("a: 'yes'\nb: \"123\"\nc: '~'").unwrap();
        assert_eq!(value, json!({"a": "yes", "b": "123", "c": "~"}));
    }

    #[test]
    fn a_repeated_key_keeps_its_last_value() {
        assert_eq!(parse("a: 1\na: 2").unwrap(), json!({"a": 2}));
        assert_eq!(parse("a:\n  b: 1\n  b: 2").unwrap(), json!({"a": {"b": 2}}));
    }

    #[test]
    fn non_finite_floats_are_accepted() {
        assert_eq!(parse("a: [.inf, -.inf, .nan]").unwrap(), json!({"a": [null, null, null]}));
    }

    #[test]
    fn null_like_scalars_read_into_a_string_field_as_their_text() {
        let read = |input| from_str::<Named>(input).unwrap().name;
        assert_eq!(read("name:"), "");
        assert_eq!(read("name: null"), "null");
        assert_eq!(read("name: ~"), "~");
    }

    #[test]
    fn null_like_scalars_still_read_as_null_in_untyped_and_optional_values() {
        assert_eq!(parse("a: null").unwrap(), json!({"a": null}));
        let value: Option<String> = from_str("~").unwrap();
        assert_eq!(value, None);
    }

    #[test]
    fn null_like_scalars_are_usable_as_keys() {
        assert_eq!(parse("null: c").unwrap(), json!({"null": "c"}));
        assert_eq!(parse("~: d").unwrap(), json!({"~": "d"}));
    }

    #[test]
    fn one_anchor_can_be_referenced_many_times() {
        let mut input = String::from("base: &u {name: up}\nservices:\n");
        for i in 0..300 {
            input.push_str(&format!("  - {{name: s{i}, upstream: *u}}\n"));
        }
        let value = parse(&input).unwrap();
        assert_eq!(value["services"].as_array().unwrap().len(), 300);
    }

    #[test]
    fn parse_errors_report_the_location_without_the_input() {
        let err = parse("password: s3cr3t-token\nkey: [unterminated\nother: x\n").unwrap_err();
        let text = err.to_string();
        assert!(text.contains("line 3"), "unexpected error: {text}");
        assert!(!text.contains("s3cr3t"), "error leaks the input: {text}");
    }

    #[test]
    fn merge_keys_are_expanded() {
        let value = parse("base: &b {x: 1, y: 2}\nd:\n  <<: *b\n  y: 3").unwrap();
        assert_eq!(value["d"], json!({"x": 1, "y": 3}));
    }

    #[test]
    fn a_second_document_is_an_error() {
        assert!(parse("a: 1\n---\nb: 2").is_err());
    }

    #[test]
    fn output_is_plain_where_yaml_1_2_allows_it_and_has_no_directive() {
        let yaml = to_string(&json!({"a": "yes", "n": 1})).unwrap();
        assert_eq!(yaml, "a: yes\nn: 1\n");
    }

    #[test]
    fn output_quotes_strings_that_would_change_type_in_yaml_1_2() {
        let value = json!({"a": "true", "b": "123", "c": "null", "d": "1.5", "e": "~", "f": ""});
        let yaml = to_string(&value).unwrap();
        assert_eq!(parse(&yaml).unwrap(), value, "output was:\n{yaml}");
    }

    #[test]
    fn output_reads_back_to_the_same_value() {
        let value = json!({
            "services": [{"name": "svc", "flag": "yes", "key": "n", "list": ["y", "off"], "n": 1}]
        });
        let yaml = to_string(&value).unwrap();
        assert_eq!(parse(&yaml).unwrap(), value, "output was:\n{yaml}");
    }
}
