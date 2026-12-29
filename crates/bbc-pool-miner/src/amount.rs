//! BBC amount parsing with 18 decimal places.

use bbc_types::BASE_UNITS_PER_BBC;

/// Parse a decimal BBC amount (`1`, `0.25`, `1.000000000000000001`) into base units.
pub fn parse_bbc(s: &str) -> Result<u128, String> {
    let bad = || format!("'{s}' is not an amount (use digits, like 1.5)");
    let (whole, frac) = match s.split_once('.') {
        Some((w, f)) => (w, f),
        None => (s, ""),
    };
    let digits = |x: &str| x.bytes().all(|b| b.is_ascii_digit());
    if (whole.is_empty() && frac.is_empty()) || !digits(whole) || !digits(frac) {
        return Err(bad());
    }
    if s.contains('.') && frac.is_empty() {
        return Err(bad());
    }
    if frac.len() > 18 {
        return Err("an amount has at most 18 decimal places".into());
    }
    let w: u128 = if whole.is_empty() {
        0
    } else {
        whole
            .parse()
            .map_err(|_| "that amount is too large".to_string())?
    };
    let mut f: u128 = if frac.is_empty() {
        0
    } else {
        frac.parse().map_err(|_| bad())?
    };
    for _ in frac.len()..18 {
        f = f.checked_mul(10).ok_or_else(bad)?;
    }
    w.checked_mul(BASE_UNITS_PER_BBC)
        .and_then(|x| x.checked_add(f))
        .ok_or_else(|| "that amount is too large".to_string())
}

/// Exact decimal BBC text.
pub fn fmt_bbc(units: u128) -> String {
    let whole = units / BASE_UNITS_PER_BBC;
    let frac = units % BASE_UNITS_PER_BBC;
    if frac == 0 {
        return whole.to_string();
    }
    let f = format!("{frac:018}");
    format!("{whole}.{}", f.trim_end_matches('0'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_eighteen_decimals() {
        assert_eq!(parse_bbc("1").unwrap(), BASE_UNITS_PER_BBC);
        assert_eq!(parse_bbc("0.25").unwrap(), BASE_UNITS_PER_BBC / 4);
        assert_eq!(
            parse_bbc("1.5").unwrap(),
            BASE_UNITS_PER_BBC + BASE_UNITS_PER_BBC / 2
        );
        assert_eq!(parse_bbc("0.000000000000000001").unwrap(), 1);
        assert!(parse_bbc("1.0000000000000000001").is_err());
        assert!(parse_bbc("-1").is_err());
        assert!(parse_bbc("1.").is_err());
        assert!(parse_bbc("").is_err());
        assert!(parse_bbc("1e2").is_err());
    }

    #[test]
    fn formats_without_trailing_zeros() {
        assert_eq!(fmt_bbc(BASE_UNITS_PER_BBC), "1");
        assert_eq!(fmt_bbc(1), "0.000000000000000001");
        assert_eq!(fmt_bbc(BASE_UNITS_PER_BBC / 4), "0.25");
    }
}
