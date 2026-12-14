//! Date/time validation helpers for XSD built-in date and time types.
//!
//! Implements format validation for all XSD date/time types:
//! - `xs:dateTime` (`YYYY-MM-DDThh:mm:ss[.sss][timezone]`)
//! - `xs:date` (`YYYY-MM-DD[timezone]`)
//! - `xs:time` (`hh:mm:ss[.sss][timezone]`)
//! - `xs:duration` (`PnYnMnDTnHnMnS`)
//! - `xs:gYear` (`[-]CCYY[timezone]`)
//! - `xs:gYearMonth` (`[-]CCYY-MM[timezone]`)
//! - `xs:gMonth` (`--MM[timezone]`)
//! - `xs:gMonthDay` (`--MM-DD[timezone]`)
//! - `xs:gDay` (`---DD[timezone]`)
//!
//! Timezone is always optional and can be `Z`, `+hh:mm`, or `-hh:mm`.

/// Borrow the integer components so neither validation nor comparison
/// imposes a machine-integer limit on the size of a duration.
struct Duration<'a> {
    negative: bool,
    months: [&'a str; 2],  // years, months
    seconds: [&'a str; 4], // days, hours, minutes, seconds
    fraction: &'a str,
}

impl Duration<'_> {
    fn month_digits(&self) -> impl Iterator<Item = u32> + '_ {
        total_digits(self.months, [12, 1])
    }

    fn second_digits(&self) -> impl Iterator<Item = u32> + '_ {
        total_digits(self.seconds, [86400, 3600, 60, 1])
    }
}

/// Parse PnYnMnDTnHnMnS in order. Only seconds may have a fractional part.
fn parse_duration(s: &str) -> Option<Duration<'_>> {
    fn digits(s: &str) -> bool {
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
    }

    let negative = s.starts_with('-');
    let body = s.strip_prefix('-').unwrap_or(s).strip_prefix('P')?;
    let (date, time) = match body.split_once('T') {
        Some((_, "")) => return None,
        Some(parts) => parts,
        None if body.is_empty() => return None,
        None => (body, ""),
    };
    let mut parts = [""; 6];
    let mut fraction = "";
    for (mut rest, units, offset) in [(date, "YMD", 0), (time, "HMS", 3)] {
        for (i, unit) in units.chars().enumerate() {
            if let Some((mut number, tail)) = rest.split_once(unit) {
                if unit == 'S' {
                    if let Some((whole, decimal)) = number.split_once('.') {
                        // XSD 1.1 Datatypes §3.3.6.2 permits .5 and 1.
                        // At least one digit must occur across the two parts.
                        if (whole.is_empty() && decimal.is_empty())
                            || !decimal.bytes().all(|b| b.is_ascii_digit())
                        {
                            return None;
                        }
                        fraction = decimal.trim_end_matches('0');
                        number = if whole.is_empty() { "0" } else { whole };
                    }
                }
                if !digits(number) {
                    return None;
                }
                parts[offset + i] = number.trim_start_matches('0');
                rest = tail;
            }
        }
        if !rest.is_empty() {
            return None;
        }
    }
    let [years, months, days, hours, minutes, seconds] = parts;
    Some(Duration {
        // Both signs of zero denote the same duration.
        negative: negative && (!fraction.is_empty() || parts.iter().any(|s| !s.is_empty())),
        months: [years, months],
        seconds: [days, hours, minutes, seconds],
        fraction,
    })
}

const START: [u32; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];

const REFERENCE_MONTHS: [u32; 4] = [1696 * 12 + 8, 1697 * 12 + 1, 1903 * 12 + 2, 1903 * 12 + 6];

/// XSD 1.1 Datatypes §3.3.6. Compare the endpoints at all four
/// reference dates. A tie at just one date also makes the order partial.
pub(super) fn compare_durations(a: &str, b: &str) -> Option<std::cmp::Ordering> {
    let a = parse_duration(a)?;
    let b = parse_duration(b)?;
    if a.negative != b.negative {
        return Some(b.negative.cmp(&a.negative));
    }
    let compare = |month| {
        let x = a.elapsed_seconds(month);
        let y = b.elapsed_seconds(month);
        let order = x
            .len()
            .cmp(&y.len())
            .then_with(|| x.iter().rev().cmp(y.iter().rev()))
            .then_with(|| a.fraction.cmp(b.fraction));
        if a.negative {
            order.reverse()
        } else {
            order
        }
    };
    let [first, rest @ ..] = REFERENCE_MONTHS;
    let order = compare(first);
    rest.into_iter()
        .all(|m| compare(m) == order)
        .then_some(order)
}

impl Duration<'_> {
    /// Absolute elapsed whole seconds, least significant digit first.
    /// Each reference is day one, so month addition never clips the day.
    /// Split off full Gregorian cycles to keep the residual date in range
    /// even for arbitrarily many digits of years or months.
    fn elapsed_seconds(&self, start: u32) -> Vec<u32> {
        fn day(index: u32) -> u32 {
            let prev = index / 12 - 1;
            let month = index % 12;
            prev * 365 + prev / 4 - prev / 100
                + prev / 400
                + START[month as usize]
                + u32::from(month >= 2 && is_leap_year(prev + 1))
        }
        let mut cycles: Vec<_> = self.month_digits().collect();
        let mut rest = 0;
        for digit in cycles.iter_mut().rev() {
            let n = rest * 10 + *digit;
            *digit = n / 4800;
            rest = n % 4800;
        }
        let end = if self.negative {
            start - rest
        } else {
            start + rest
        };
        let mut carry = u64::from(day(end).abs_diff(day(start))) * 86400;
        let mut seconds = self.second_digits();
        let mut result = Vec::new();
        for digit in cycles {
            carry +=
                u64::from(digit) * 146097 * 86400 + u64::from(seconds.next().unwrap_or_default());
            result.push((carry % 10) as u32);
            carry /= 10;
        }
        for digit in seconds {
            carry += u64::from(digit);
            result.push((carry % 10) as u32);
            carry /= 10;
        }
        while carry > 0 {
            result.push((carry % 10) as u32);
            carry /= 10;
        }
        while result.last() == Some(&0) {
            result.pop();
        }
        result
    }
}

pub(crate) fn is_valid_duration(s: &str) -> bool {
    parse_duration(s).is_some()
}

/// Use the same four-date relation for equality and bounds (§3.3.6.1).
pub(super) fn durations_equal(a: &str, b: &str) -> bool {
    compare_durations(a, b) == Some(std::cmp::Ordering::Equal)
}

/// Encode the four displacements with one common sign and exact fraction.
/// Calendar components alone would distinguish P400Y from P146097D.
pub(super) fn duration_key(text: &str) -> Option<String> {
    let d = parse_duration(text)?;
    let mut key = String::new();
    if d.negative {
        key.push('-');
    }
    let digit = |n: u32| char::from(b'0' + n as u8);
    for month in REFERENCE_MONTHS {
        key.extend(d.elapsed_seconds(month).into_iter().map(digit));
        key.push('/');
    }
    key.push('.');
    key.push_str(d.fraction);
    Some(key)
}

/// Yield the weighted sum from the units digit up, keeping only the carry.
/// Even with arbitrarily long inputs each column is bounded by the fixed
/// conversion factors (at most 86,400 seconds per day).
fn total_digits<const N: usize>(
    parts: [&str; N],
    factors: [u32; N],
) -> impl Iterator<Item = u32> + '_ {
    let mut digits = parts.map(|part| part.bytes().rev());
    let mut carry = 0;
    std::iter::from_fn(move || {
        let mut column = carry;
        let mut done = carry == 0;
        for (part, factor) in digits.iter_mut().zip(factors) {
            if let Some(digit) = part.next() {
                column += u32::from(digit - b'0') * factor;
                done = false;
            }
        }
        carry = column / 10;
        (!done).then_some(column % 10)
    })
}

/// Datatypes Appendix D, yearFrag. XSD 1.1 permits year zero.
/// Years wider than four digits have no leading zeros.
fn year_fragment(s: &str) -> bool {
    let digits = s.strip_prefix('-').unwrap_or(s);
    digits.len() >= 4
        && (digits.len() == 4 || !digits.starts_with('0'))
        && digits.bytes().all(|b| b.is_ascii_digit())
}

fn two_digits(s: &str) -> Option<u32> {
    let &[a, b] = s.as_bytes() else { return None };
    two_digit_value(a, b)
}

pub(crate) fn is_valid_gyear(s: &str) -> bool {
    strip_timezone(s).is_some_and(year_fragment)
}

fn year_month(s: &str) -> Option<(&str, u32)> {
    let (year, month) = s.rsplit_once('-')?;
    let month = two_digits(month)?;
    (year_fragment(year) && (1..=12).contains(&month)).then_some((year, month))
}

pub(crate) fn is_valid_gyearmonth(s: &str) -> bool {
    strip_timezone(s).and_then(year_month).is_some()
}

/// Validate gMonth format: --MM[Z|(+|-)hh:mm]
///
/// Note: XSD 1.0 also allowed --MM-- (with trailing --), so we accept both
/// for backwards compatibility.
pub(crate) fn is_valid_gmonth(s: &str) -> bool {
    let Some(s) = strip_timezone(s) else {
        return false;
    };
    // gMonth is an all-ASCII lexical form. Reject any non-ASCII byte up front so
    // the fixed byte-index slices below cannot land inside a multibyte UTF-8
    // sequence and panic on a non-char-boundary.
    if !s.is_ascii() || !s.starts_with("--") || s.len() < 4 {
        return false;
    }
    let month_str = &s[2..4];
    if !month_str.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    // Accept --MM or --MM-- (XSD 1.0 legacy)
    let rest = &s[4..];
    if !rest.is_empty() && rest != "--" {
        return false;
    }
    if let Ok(m) = month_str.parse::<u32>() {
        (1..=12).contains(&m)
    } else {
        false
    }
}

/// Maximum days in a month (gMonthDay does not specify a year, so Feb allows 29).
fn max_days_for_month(month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => 29,
        _ => 0,
    }
}

/// Maximum days in a month for a specific year (handles leap years).
///
/// February has 29 days in leap years, 28 otherwise.
fn max_days_for_month_year(month: u32, year: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Check if a year is a leap year.
///
/// A year is a leap year if divisible by 4, except centuries unless also divisible by 400.
fn is_leap_year(year: u32) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

/// Validate gMonthDay format: --MM-DD[Z|(+|-)hh:mm]
///
/// Month must be 01-12, day must be valid for that month (Feb allows up to 29
/// since no year is specified).
pub(crate) fn is_valid_gmonthday(s: &str) -> bool {
    let Some(s) = strip_timezone(s) else {
        return false;
    };
    // All-ASCII lexical form; reject non-ASCII so the byte slices below stay on
    // char boundaries.
    if !s.is_ascii() || !s.starts_with("--") || s.len() < 7 {
        return false;
    }
    let month_str = &s[2..4];
    if s.as_bytes()[4] != b'-' {
        return false;
    }
    let day_str = &s[5..7];
    if !month_str.chars().all(|c| c.is_ascii_digit())
        || !day_str.chars().all(|c| c.is_ascii_digit())
    {
        return false;
    }
    // Must be exactly 7 chars (after timezone stripping)
    if s.len() != 7 {
        return false;
    }
    let month = match month_str.parse::<u32>() {
        Ok(m) if (1..=12).contains(&m) => m,
        _ => return false,
    };
    let day = match day_str.parse::<u32>() {
        Ok(d) if d >= 1 => d,
        _ => return false,
    };
    day <= max_days_for_month(month)
}

/// Validate gDay format: ---DD[Z|(+|-)hh:mm]
///
/// Day must be 01-31.
pub(crate) fn is_valid_gday(s: &str) -> bool {
    let Some(s) = strip_timezone(s) else {
        return false;
    };
    // All-ASCII lexical form; reject non-ASCII so the byte slices below stay on
    // char boundaries.
    if !s.is_ascii() || !s.starts_with("---") || s.len() < 5 {
        return false;
    }
    let day_str = &s[3..5];
    if day_str.len() != 2 || !day_str.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    // Must be exactly 5 chars after timezone stripping
    if s.len() != 5 {
        return false;
    }
    if let Ok(d) = day_str.parse::<u32>() {
        (1..=31).contains(&d)
    } else {
        false
    }
}

/// Gregorian leap years repeat every 400 years. The last four digits
/// suffice for any validated year, including negative years.
fn calendar_year(year: &str) -> u32 {
    year[year.len() - 4..].parse().expect("validated yearFrag")
}

/// Number of days preceding a validated date in its year.
pub(super) fn days_before_date(year: &str, month: u32, day: u32) -> u32 {
    START[month as usize - 1] + day - 1 + u32::from(month > 2 && is_leap_year(calendar_year(year)))
}

/// A timezone may occur only at the end of the complete lexical form.
pub(super) fn parse_date_body(s: &str) -> Option<(&str, u32, u32)> {
    let (ym, day) = s.rsplit_once('-')?;
    let (year, month) = year_month(ym)?;
    let day = two_digits(day)?;
    (1..=max_days_for_month_year(month, calendar_year(year)))
        .contains(&day)
        .then_some((year, month, day))
}

pub(crate) fn is_valid_datetime(s: &str) -> bool {
    s.split_once('T')
        .is_some_and(|(date, time)| parse_date_body(date).is_some() && is_valid_time(time))
}

pub(crate) fn is_valid_date(s: &str) -> bool {
    strip_timezone(s).and_then(parse_date_body).is_some()
}

pub(crate) fn is_valid_time(s: &str) -> bool {
    strip_timezone(s).and_then(parse_time_body).is_some()
}

/// Return whole seconds and significant fractional digits. Keep 24:00
/// distinct here so dateTime can advance the date before normalization.
pub(super) fn parse_time_body(s: &str) -> Option<(u32, &str)> {
    let (hour, rest) = s.split_once(':')?;
    let (minute, rest) = rest.split_once(':')?;
    let (second, fraction) = match rest.split_once('.') {
        Some((second, digits))
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) =>
        {
            (second, digits.trim_end_matches('0'))
        }
        Some(_) => return None,
        None => (rest, ""),
    };
    let (h, m, s) = (two_digits(hour)?, two_digits(minute)?, two_digits(second)?);
    let midnight = h == 24 && m == 0 && s == 0 && fraction.is_empty();
    (midnight || h < 24 && m < 60 && s < 60).then_some((h * 3600 + m * 60 + s, fraction))
}

fn strip_timezone(s: &str) -> Option<&str> {
    split_timezone(s).map(|(body, _)| body)
}

/// Share the suffix grammar between lexical validation and key creation.
/// An absent timezone remains distinct from an explicit UTC offset.
pub(super) fn split_timezone(s: &str) -> Option<(&str, Option<i32>)> {
    if let Some(body) = s.strip_suffix('Z') {
        return Some((body, Some(0)));
    }
    let bytes = s.as_bytes();
    if let &[sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] = &bytes[bytes.len().saturating_sub(6)..] {
        let hour = two_digit_value(h1, h2)?;
        let minute = two_digit_value(m1, m2)?;
        if hour > 14 || minute > 59 || (hour == 14 && minute != 0) {
            return None;
        }
        let minutes = (hour * 60 + minute) as i32;
        return Some((
            &s[..s.len() - 6],
            Some(if sign == b'-' { -minutes } else { minutes }),
        ));
    }
    Some((s, None))
}

fn two_digit_value(tens: u8, ones: u8) -> Option<u32> {
    if !tens.is_ascii_digit() || !ones.is_ascii_digit() {
        return None;
    }
    Some(((tens - b'0') as u32) * 10 + (ones - b'0') as u32)
}
