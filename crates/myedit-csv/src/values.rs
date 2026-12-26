//! Cell values read as numbers and dates (sort keys, statistics, pivot
//! aggregates).

/// A number written in a cell: optional sign, digits with `.` (or `,` when
/// `decimal_comma`) as the decimal separator, an optional exponent;
/// spaces, a leading currency sign and a trailing `%` are ignored. Thousand
/// separators are accepted when unambiguous (`1.234.567,8` with decimal
/// comma, `1,234,567.8` without).
pub fn parse_number(s: &str, decimal_comma: bool) -> Option<f64> {
    let t = s.trim();
    let t = t.strip_suffix('%').unwrap_or(t).trim_end();
    let t = t
        .strip_prefix(['€', '$', '£'])
        .or_else(|| t.strip_suffix(['€', '$', '£']))
        .unwrap_or(t)
        .trim();
    if t.is_empty() {
        return None;
    }
    let (dec, thou) = if decimal_comma {
        (',', '.')
    } else {
        ('.', ',')
    };
    let mut out = String::with_capacity(t.len());
    let mut seen_dec = false;
    for (i, c) in t.char_indices() {
        match c {
            '0'..='9' => out.push(c),
            '+' | '-' if i == 0 => out.push(c),
            c if c == dec && !seen_dec => {
                seen_dec = true;
                out.push('.');
            }
            c if c == thou && !seen_dec => {
                // Thousands: exactly three digits must follow.
                let rest = &t[i + 1..];
                let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
                if digits != 3 {
                    return None;
                }
            }
            'e' | 'E' => {
                let rest = &t[i + 1..];
                let rest = rest.strip_prefix(['+', '-']).unwrap_or(rest);
                if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                out.push_str(&t[i..]);
                break;
            }
            _ => return None,
        }
    }
    if !out.bytes().any(|b| b.is_ascii_digit()) {
        return None;
    }
    out.parse::<f64>().ok().filter(|x| x.is_finite())
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn num(s: &str) -> Option<i64> {
    if s.is_empty() || s.len() > 4 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// A date or date-time as seconds since 1970-01-01: `yyyy-mm-dd`,
/// `yyyy/mm/dd`, `dd/mm/yyyy`, `dd-mm-yyyy`, `dd.mm.yyyy` (day first, as
/// written in Spain), optionally followed by ` hh:mm[:ss]` or `Thh:mm:ss`
/// (a trailing `Z` or fraction is ignored).
pub fn parse_date(s: &str) -> Option<f64> {
    let t = s.trim();
    let (date, time) = match t.find([' ', 'T']) {
        Some(i) => (&t[..i], Some(t[i + 1..].trim())),
        None => (t, None),
    };
    let parts: Vec<&str> = date.split(['-', '/', '.']).collect();
    if parts.len() != 3 {
        return None;
    }
    let (y, m, d) = if parts[0].len() == 4 {
        (num(parts[0])?, num(parts[1])?, num(parts[2])?)
    } else if parts[2].len() == 4 || parts[2].len() == 2 {
        let y = num(parts[2])?;
        let y = if parts[2].len() == 2 { 2000 + y } else { y };
        (y, num(parts[1])?, num(parts[0])?)
    } else {
        return None;
    };
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let mut secs = days_from_civil(y, m, d) * 86_400;
    if let Some(tm) = time.filter(|x| !x.is_empty()) {
        let tm = tm.trim_end_matches('Z');
        let tm = tm.split(['.', '+']).next().unwrap_or(tm);
        let p: Vec<&str> = tm.split(':').collect();
        if p.len() < 2 || p.len() > 3 {
            return None;
        }
        let h = num(p[0])?;
        let mi = num(p[1])?;
        let se = if p.len() == 3 { num(p[2])? } else { 0 };
        if h > 23 || mi > 59 || se > 60 {
            return None;
        }
        secs += h * 3600 + mi * 60 + se;
    }
    Some(secs as f64)
}

/// A number for display: integers without decimals, others with up to 6
/// significant decimals; `decimal_comma` writes `12,5`.
pub fn format_number(x: f64, decimal_comma: bool) -> String {
    let s = if x.fract() == 0.0 && x.abs() < 1e15 {
        format!("{}", x as i64)
    } else {
        let s = format!("{x:.6}");
        let s = s.trim_end_matches('0').trim_end_matches('.');
        s.to_string()
    };
    if decimal_comma {
        s.replace('.', ",")
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        assert_eq!(parse_number("12.5", false), Some(12.5));
        assert_eq!(parse_number(" -3 ", false), Some(-3.0));
        assert_eq!(parse_number("1,234.5", false), Some(1234.5));
        assert_eq!(parse_number("1.234,5", true), Some(1234.5));
        assert_eq!(parse_number("12,5", true), Some(12.5));
        assert_eq!(parse_number("12,5", false), None);
        assert_eq!(parse_number("10%", false), Some(10.0));
        assert_eq!(parse_number("€ 7", false), Some(7.0));
        assert_eq!(parse_number("1e3", false), Some(1000.0));
        assert_eq!(parse_number("abc", false), None);
        assert_eq!(parse_number("", false), None);
        assert_eq!(parse_number("-", false), None);
    }

    #[test]
    fn dates() {
        let a = parse_date("2024-01-31").unwrap();
        let b = parse_date("31/01/2024").unwrap();
        assert_eq!(a, b);
        assert_eq!(parse_date("1970-01-01"), Some(0.0));
        assert_eq!(parse_date("1970-01-01 01:00"), Some(3600.0));
        assert_eq!(parse_date("1970-01-01T00:00:10Z"), Some(10.0));
        assert!(parse_date("2024-02-01").unwrap() > a);
        assert!(parse_date("13/13/2024").is_none());
        assert!(parse_date("hola").is_none());
    }

    #[test]
    fn number_text() {
        assert_eq!(format_number(3.0, false), "3");
        assert_eq!(format_number(2.5, true), "2,5");
        assert_eq!(format_number(1.0 / 3.0, false), "0.333333");
    }
}
