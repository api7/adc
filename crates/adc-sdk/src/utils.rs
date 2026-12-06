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
/// A duration is one or more terms, each a number followed by a unit, and the terms
/// are summed in any order. Days count as 24 hours and weeks as 7 days. Months and
/// years are rejected because their length is not fixed.
pub fn parse_duration(raw: &str) -> Result<Duration, String> {
    let invalid = |reason: &str| format!("invalid duration {raw:?}: {reason}");
    let mut rest = raw.trim();
    if rest.is_empty() {
        return Err(invalid("value was empty"));
    }
    let mut total = Duration::ZERO;
    while !rest.is_empty() {
        let number_len = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        let (number, after_number) = rest.split_at(number_len);
        if !number.chars().any(|c| c.is_ascii_digit()) {
            return Err(invalid("expected a number"));
        }
        let after_number = after_number.trim_start();
        let unit_len = after_number
            .find(|c: char| !c.is_alphabetic())
            .unwrap_or(after_number.len());
        let (unit, next) = after_number.split_at(unit_len);
        if unit.is_empty() {
            return Err(invalid("time unit needed, for example 10s"));
        }
        let term = scale_unit(number, unit).map_err(|reason| invalid(&reason))?;
        total = total
            .checked_add(term)
            .ok_or_else(|| invalid("value is too large"))?;
        rest = next.trim_start();
    }
    Ok(total)
}

/// `number` units of `unit`, where `number` is digits with an optional fraction.
fn scale_unit(number: &str, unit: &str) -> Result<Duration, String> {
    let one_unit = format!("1{unit}")
        .parse::<jiff::Span>()
        .map_err(|_| format!("unknown time unit {unit:?}"))?
        .to_duration(jiff::SpanRelativeTo::days_are_24_hours())
        .map_err(|_| format!("unsupported time unit {unit:?}"))?;
    let unit_nanos = Duration::try_from(one_unit)
        .map_err(|_| format!("unsupported time unit {unit:?}"))?
        .as_nanos();

    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    let whole: u128 = if whole.is_empty() {
        0
    } else {
        whole.parse().map_err(|_| format!("invalid number {number:?}"))?
    };
    let fraction_nanos = if fraction.is_empty() {
        0
    } else {
        let fraction: f64 = format!("0.{fraction}")
            .parse()
            .map_err(|_| format!("invalid number {number:?}"))?;
        (fraction * unit_nanos as f64).round() as u128
    };
    let nanos = whole
        .checked_mul(unit_nanos)
        .and_then(|whole_nanos| whole_nanos.checked_add(fraction_nanos))
        .ok_or_else(|| "value is too large".to_string())?;
    let seconds = u64::try_from(nanos / 1_000_000_000).map_err(|_| "value is too large".to_string())?;
    Ok(Duration::new(seconds, (nanos % 1_000_000_000) as u32))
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
    fn parse_duration_accepts_single_and_compound_terms() {
        let secs = Duration::from_secs;
        let cases = [
            ("30s", secs(30)),
            ("10m", secs(600)),
            ("1h10m", secs(4200)),
            ("1h 10m", secs(4200)),
            ("1m 30s", secs(90)),
            ("30s 1m", secs(90)),
            ("1h 1h", secs(7200)),
            ("  30s  ", secs(30)),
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
        ];
        for (raw, expected) in cases {
            assert_eq!(parse_duration(raw), Ok(expected), "input: {raw}");
        }
    }

    #[test]
    fn parse_duration_accepts_fractions_on_every_unit() {
        let secs = Duration::from_secs;
        assert_eq!(parse_duration("1.5s"), Ok(Duration::from_millis(1500)));
        assert_eq!(parse_duration("0.5s"), Ok(Duration::from_millis(500)));
        assert_eq!(parse_duration("1.5h"), Ok(secs(5400)));
        assert_eq!(parse_duration("1.5d"), Ok(secs(129_600)));
        assert_eq!(parse_duration("1.5w"), Ok(secs(907_200)));
        assert_eq!(parse_duration("1.5m 30s"), Ok(secs(120)));
    }

    #[test]
    fn parse_duration_rejects_malformed_negative_and_calendar_input() {
        let cases = [
            "", "   ", "10", "abc", "10x", "-5s", "s", ".s", "1.2.3s", "1month", "1y", "1M",
            "18446744073709551615w",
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
