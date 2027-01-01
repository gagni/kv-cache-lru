//! Sizes and durations as people write them in the settings: `32GiB`, `500MB`, `90s`, `7d`.

use serde::Deserialize;

/// A number of bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct Size(pub u64);

/// A duration in milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct Span(pub u64);

const SIZES: &[(&str, u64)] = &[
    ("KiB", 1 << 10),
    ("MiB", 1 << 20),
    ("GiB", 1 << 30),
    ("TiB", 1 << 40),
    ("KB", 1_000),
    ("MB", 1_000_000),
    ("GB", 1_000_000_000),
    ("TB", 1_000_000_000_000),
    ("B", 1),
];
const SPANS: &[(&str, u64)] =
    &[("ms", 1), ("s", 1_000), ("m", 60_000), ("h", 3_600_000), ("d", 86_400_000)];

impl TryFrom<String> for Size {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        parse(&text, SIZES).map(Size)
    }
}

impl TryFrom<String> for Span {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        parse(&text, SPANS).map(Span)
    }
}

fn parse(text: &str, units: &[(&str, u64)]) -> Result<u64, String> {
    for (unit, factor) in units {
        let number = text.trim().strip_suffix(unit).and_then(|number| number.trim().parse::<f64>().ok());
        if let Some(number) = number.filter(|number| number.is_finite() && *number >= 0.0) {
            return Ok((number * *factor as f64) as u64);
        }
    }
    let names: Vec<&str> = units.iter().map(|(unit, _)| *unit).collect();
    Err(format!("{text:?} is not a number followed by one of {}", names.join(", ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_every_unit() {
        let size = |text: &str| Size::try_from(text.to_string()).map(|size| size.0);
        assert_eq!(size("32GiB"), Ok(32 << 30));
        assert_eq!(size("1.5 MB"), Ok(1_500_000));
        assert_eq!(size("0B"), Ok(0));
        let span = |text: &str| Span::try_from(text.to_string()).map(|span| span.0);
        assert_eq!(span("250ms"), Ok(250));
        assert_eq!(span("90s"), Ok(90_000));
        assert_eq!(span("30m"), Ok(1_800_000));
        assert_eq!(span("7d"), Ok(604_800_000));
    }

    #[test]
    fn refuses_what_has_no_unit_or_no_number() {
        for text in ["32", "GiB", "-1GiB", "lots", "1 week", "infs"] {
            assert!(Size::try_from(text.to_string()).is_err(), "{text}");
            assert!(Span::try_from(text.to_string()).is_err(), "{text}");
        }
    }
}
