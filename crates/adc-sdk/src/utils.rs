use std::time::Duration;

use sha1::{Digest, Sha1};

/// Deterministic resource id: the sha1 (not sha256) hex digest of `name`.
/// SHA-1 is used only to derive a stable identifier from a name — not for
/// integrity checks, signatures, or password handling, where its known
/// collision weaknesses would matter. It's fixed at sha1 specifically to
/// keep generated ids identical to the reference ADC implementation's.
pub fn generate_id(name: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(name.as_bytes());
    // Manual hex encoding rather than `format!("{:x}", ...)`: sha1 0.11's
    // `finalize()` output type (`hybrid_array::Array`) doesn't implement
    // `LowerHex`, unlike the `generic_array::GenericArray` it replaced.
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Parses a duration such as `30s`, `1h10m`, `1m 30s`, `500ms` or `1.5h`.
///
/// Terms are a number followed by a unit, written from the largest unit to the
/// smallest, and a fraction is allowed on the last term only. Days count as 24
/// hours and weeks as 7 days. Months and years are rejected because their length
/// is not fixed.
pub fn parse_duration(raw: &str) -> Result<Duration, String> {
    let invalid = |reason: &dyn std::fmt::Display| format!("invalid duration {raw:?}: {reason}");
    let span: jiff::Span = raw.parse().map_err(|e| invalid(&e))?;
    let duration = span
        .to_duration(jiff::SpanRelativeTo::days_are_24_hours())
        .map_err(|e| invalid(&e))?;
    Duration::try_from(duration).map_err(|e| invalid(&e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_node_sha1_hex() {
        // echo -n "hello" | sha1sum -> aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d
        assert_eq!(
            generate_id("hello"),
            "aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d"
        );
    }

    #[test]
    fn parse_duration_accepts_terms_from_largest_to_smallest() {
        let secs = Duration::from_secs;
        let cases = [
            ("30s", secs(30)),
            ("10m", secs(600)),
            ("1h10m", secs(4200)),
            ("1h 10m", secs(4200)),
            ("1m 30s", secs(90)),
            ("500ms", Duration::from_millis(500)),
            ("15us", Duration::from_micros(15)),
            ("7ns", Duration::from_nanos(7)),
            ("1s1ms", Duration::from_millis(1001)),
            ("1d", secs(86_400)),
            ("2w", secs(1_209_600)),
            ("2days 3hours", secs(183_600)),
            ("5 minutes", secs(300)),
            ("10 secs", secs(10)),
            ("0s", Duration::ZERO),
            ("1.5s", Duration::from_millis(1500)),
            ("1.5h", secs(5400)),
        ];
        for (raw, expected) in cases {
            assert_eq!(parse_duration(raw), Ok(expected), "input: {raw}");
        }
    }

    #[test]
    fn parse_duration_rejects_malformed_negative_and_calendar_input() {
        let cases = [
            "", "10", "abc", "10x", "-5s", "1month", "1y", "30s 1m", "1h 1h", "1.5d",
        ];
        for raw in cases {
            assert!(parse_duration(raw).is_err(), "input: {raw}");
        }
    }

    #[test]
    fn parse_duration_error_names_the_input() {
        let err = parse_duration("10x").unwrap_err();
        assert!(err.contains("10x"), "unexpected error: {err}");
    }
}
