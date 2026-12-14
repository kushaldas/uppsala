//! Built-in type validation helpers for XSD datatypes.
//!
//! Provides validation of values against XSD built-in types (string, boolean,
//! decimal, float, double, integer variants, date/time types, binary types,
//! name types, etc.), whitespace normalization, and facet enforcement.

use std::borrow::Cow;
use std::cmp::Ordering;

use crate::dom::{Document, NodeId};
use crate::error::ValidationError;
use crate::namespace::build_resolver_for_node;
use crate::xsd_regex::XsdRegex;

use super::datetime::{
    days_before_date, durations_equal, is_valid_date, is_valid_datetime, is_valid_duration,
    is_valid_gday, is_valid_gmonth, is_valid_gmonthday, is_valid_gyear, is_valid_gyearmonth,
    is_valid_time, parse_date_body, parse_time_body, split_timezone,
};
use super::decimal::compare_values;
use super::types::{BuiltInType, Facet, ValueConstraint, WhiteSpaceHandling};

/// Check if a string is a valid NCName (non-colonized name).
pub(crate) fn is_valid_ncname(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    let first = s.chars().next().unwrap();
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// Check if a string is a valid XML Name (allows colons, unlike NCName).
/// NameStartChar = letter | '_' | ':'
/// NameChar = NameStartChar | digit | '.' | '-'
/// Covers MS tests: Name001/004/005/006/014/017/018
fn is_valid_xml_name(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    let first = s.chars().next().unwrap();
    if !(first.is_ascii_alphabetic() || first == '_' || first == ':') {
        return false;
    }
    s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'))
}

/// Whether a type carries an XSD timezone/fractional-second lexical form whose
/// enumeration values must be normalized before comparison (e.g. `...+00:00`
/// vs `...Z`). All XSD date/time types are timezone-bearing; non-temporal types
/// (string, etc.) must keep their lexical value so a string that merely looks
/// like a timestamp is not silently normalized.
fn is_temporal_type(base_type: &BuiltInType) -> bool {
    matches!(
        base_type,
        BuiltInType::DateTime
            | BuiltInType::Time
            | BuiltInType::Date
            | BuiltInType::GYear
            | BuiltInType::GYearMonth
            | BuiltInType::GMonth
            | BuiltInType::GMonthDay
            | BuiltInType::GDay
    )
}

/// A normalized year and whole seconds within that year. The year stays
/// decimal because yearFrag has no upper digit limit. The timezone flag
/// distinguishes local times from UTC instants even when the fields agree.
#[derive(Debug, PartialEq, Eq, Hash)]
pub(super) struct TemporalInstant {
    year: String,
    seconds: i64,
    fraction: String,
    has_tz: bool,
}

const DAY: i64 = 86_400;
const MAX_TZ_OFFSET_SECONDS: i64 = 14 * 3_600;
const G_TYPE_REFERENCE_YEAR: &str = "1972";

fn compare_facet_values(
    value: &str,
    facet_value: &str,
    base_type: &BuiltInType,
) -> Option<Ordering> {
    if is_temporal_type(base_type) {
        let left = temporal_key(value, base_type)?;
        let right = temporal_key(facet_value, base_type)?;
        compare_temporal_instants(&left, &right)
    } else {
        Some(compare_values(value, facet_value))
    }
}

/// Map validated values to the same timeline for ordering, equality and
/// identity keys. An invalid bound has no position on the timeline.
pub(super) fn temporal_key(value: &str, ty: &BuiltInType) -> Option<TemporalInstant> {
    let (body, offset) = split_timezone(value)?;
    let mut seconds = -i64::from(offset.unwrap_or(0)) * 60;
    let mut fraction = String::new();
    let (year, month, day) = match ty {
        BuiltInType::DateTime | BuiltInType::Time => {
            let (date, time) = if *ty == BuiltInType::DateTime {
                let (date, time) = body.split_once('T')?;
                (parse_date_body(date)?, time)
            } else {
                ((G_TYPE_REFERENCE_YEAR, 1, 1), body)
            };
            let (clock, frac) = parse_time_body(time)?;
            // Datatypes §3.3.8 maps 24:00 to 00:00 for time. In a
            // dateTime the same spelling advances to the following day.
            let clock = i64::from(clock);
            seconds += if *ty == BuiltInType::Time {
                clock % DAY
            } else {
                clock
            };
            fraction = frac.to_owned();
            date
        }
        BuiltInType::Date => parse_date_body(body)?,
        BuiltInType::GYear if is_valid_gyear(value) => (body, 1, 1),
        BuiltInType::GYearMonth if is_valid_gyearmonth(value) => {
            let (year, month) = body.rsplit_once('-')?;
            (year, month.parse().ok()?, 1)
        }
        BuiltInType::GMonth if is_valid_gmonth(value) => {
            let month = body.strip_prefix("--")?.trim_end_matches("--");
            (G_TYPE_REFERENCE_YEAR, month.parse().ok()?, 1)
        }
        BuiltInType::GMonthDay if is_valid_gmonthday(value) => {
            let (month, day) = body.strip_prefix("--")?.split_once('-')?;
            (
                G_TYPE_REFERENCE_YEAR,
                month.parse().ok()?,
                day.parse().ok()?,
            )
        }
        BuiltInType::GDay if is_valid_gday(value) => (
            G_TYPE_REFERENCE_YEAR,
            1,
            body.strip_prefix("---")?.parse().ok()?,
        ),
        _ => return None,
    };
    seconds += DAY * i64::from(days_before_date(year, month, day));
    let year = if year == "-0000" { "0000" } else { year };
    let (year, seconds) = normalize_year(year, seconds);
    Some(TemporalInstant {
        year: year.into_owned(),
        seconds,
        fraction,
        has_tz: offset.is_some(),
    })
}

/// Move a validated year by one, keeping its canonical width and sign.
fn adjacent_year(year: &str, forward: bool) -> String {
    let negative = year.starts_with('-');
    let magnitude = year.strip_prefix('-').unwrap_or(year);
    if magnitude == "0000" {
        return if forward { "0001" } else { "-0001" }.to_owned();
    }
    let mut digits = magnitude.as_bytes().to_vec();
    let increase = forward != negative;
    let limit = if increase { b'9' } else { b'0' };
    let mut carry = true;
    for digit in digits.iter_mut().rev() {
        if *digit != limit {
            *digit = if increase { *digit + 1 } else { *digit - 1 };
            carry = false;
            break;
        }
        *digit = if increase { b'0' } else { b'9' };
    }
    if carry {
        digits.insert(0, b'1');
    } else if digits.len() > 4 && digits[0] == b'0' {
        digits.remove(0);
    }
    if negative && digits != b"0000" {
        digits.insert(0, b'-');
    }
    String::from_utf8(digits).expect("year digits are ASCII")
}

/// Midnight and the ±14 hour timezone interval cross at most one year
/// boundary. Only the boundary case needs decimal carry or borrow.
fn normalize_year(year: &str, seconds: i64) -> (Cow<'_, str>, i64) {
    let length = |year: &str| DAY * i64::from(days_before_date(year, 12, 31) + 1);
    if seconds < 0 {
        let previous = adjacent_year(year, false);
        let seconds = seconds + length(&previous);
        (Cow::Owned(previous), seconds)
    } else if seconds >= length(year) {
        (
            Cow::Owned(adjacent_year(year, true)),
            seconds - length(year),
        )
    } else {
        (Cow::Borrowed(year), seconds)
    }
}

/// A timezone-less value is ordered relative to a timezoned one only
/// if its entire possible UTC interval is strictly on one side.
fn compare_temporal_instants(left: &TemporalInstant, right: &TemporalInstant) -> Option<Ordering> {
    let compare = |offset| {
        let (year, seconds) = normalize_year(&left.year, left.seconds + offset);
        compare_values(&year, &right.year)
            .then_with(|| seconds.cmp(&right.seconds))
            // Fractions have no trailing zeros, so lexical order is exact.
            .then_with(|| left.fraction.cmp(&right.fraction))
    };
    match (left.has_tz, right.has_tz) {
        (true, true) | (false, false) => Some(compare(0)),
        (false, true) if compare(MAX_TZ_OFFSET_SECONDS) == Ordering::Less => Some(Ordering::Less),
        (false, true) if compare(-MAX_TZ_OFFSET_SECONDS) == Ordering::Greater => {
            Some(Ordering::Greater)
        }
        (false, true) => None,
        (true, false) => compare_temporal_instants(right, left).map(Ordering::reverse),
    }
}

fn push_facet_compare_error(
    facet_name: &str,
    value: &str,
    facet_value: &str,
    doc: &Document,
    node: NodeId,
    errors: &mut Vec<ValidationError>,
) {
    errors.push(ValidationError {
        message: format!(
            "Cannot compare value '{}' with {} {} for this datatype",
            value, facet_name, facet_value
        ),
        line: Some(doc.node_line(node)),
        column: Some(doc.node_column(node)),
    });
}

/// Whether two whitespace-normalized lexical forms denote the same value of
/// built-in type `bt` (or of a type derived from it by restriction).
pub(crate) fn builtin_values_equal(a: &str, b: &str, bt: &BuiltInType) -> bool {
    use BuiltInType::*;
    if a == b {
        return true;
    }
    fn float<T: std::str::FromStr>(s: &str) -> Option<T> {
        match s {
            "INF" => "inf".parse().ok(),
            "-INF" => "-inf".parse().ok(),
            _ => s.parse().ok(),
        }
    }
    match bt {
        Boolean => {
            matches!(a, "true" | "1") == matches!(b, "true" | "1")
                && matches!(a, "true" | "1" | "false" | "0")
                && matches!(b, "true" | "1" | "false" | "0")
        }
        Decimal | Integer | Long | Int | Short | Byte | NonNegativeInteger | PositiveInteger
        | NonPositiveInteger | NegativeInteger | UnsignedLong | UnsignedInt | UnsignedShort
        | UnsignedByte => compare_values(a, b) == Ordering::Equal,
        // Distinct lexical NaNs were caught by the string comparison above.
        Float => matches!((float::<f32>(a), float::<f32>(b)), (Some(x), Some(y)) if x == y),
        Double => matches!((float::<f64>(a), float::<f64>(b)), (Some(x), Some(y)) if x == y),
        Duration => durations_equal(a, b),
        HexBinary => a.eq_ignore_ascii_case(b),
        Base64Binary => a
            .bytes()
            .filter(|c| *c != b' ')
            .eq(b.bytes().filter(|c| *c != b' ')),
        _ if is_temporal_type(bt) => compare_facet_values(a, b, bt) == Some(Ordering::Equal),
        _ => false,
    }
}

/// Determine the whiteSpace normalization mode for a built-in type.
/// Per XSD Part 2: string→preserve, normalizedString→replace,
/// token and all types derived from token→collapse.
pub(crate) fn whitespace_for_type(bt: &BuiltInType) -> WhiteSpaceHandling {
    match bt {
        BuiltInType::String | BuiltInType::AnyType | BuiltInType::AnySimpleType => {
            WhiteSpaceHandling::Preserve
        }
        BuiltInType::NormalizedString => WhiteSpaceHandling::Replace,
        // Token and everything derived from it use collapse
        _ => WhiteSpaceHandling::Collapse,
    }
}

/// Validate and count decoded octets in one pass. Only XML whitespace
/// may separate base64 characters, including the padding characters.
#[inline]
fn base64_binary_length(text: &str) -> Option<usize> {
    let mut non_ws = 0usize;
    let mut padding = 0u8;
    let mut last = 0;
    for b in text.bytes() {
        match b {
            b' ' | b'\t' | b'\n' | b'\r' => continue,
            b'=' if padding < 2 => padding += 1,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' if padding == 0 => last = b,
            _ => return None,
        }
        non_ws += 1;
    }
    valid_base64_tail(non_ws, padding, last).then(|| non_ws / 4 * 3 - usize::from(padding))
}

/// The final sextet must have zeroes in all unused bits. The two
/// alphabets below are the multiples of four and sixteen, respectively.
fn valid_base64_tail(len: usize, padding: u8, last: u8) -> bool {
    len.is_multiple_of(4)
        && match padding {
            0 => true,
            1 => b"AEIMQUYcgkosw048".contains(&last),
            2 => b"AQgw".contains(&last),
            _ => false,
        }
}

/// Whitespace collapse can remove surrounding whitespace, but any
/// separator left between hex digits makes the lexical form invalid.
#[inline]
fn hex_binary_length(text: &str) -> Option<usize> {
    let digits = text.trim_matches(crate::parser::is_xml_whitespace);
    (digits.len().is_multiple_of(2) && digits.bytes().all(|b| b.is_ascii_hexdigit()))
        .then_some(digits.len() / 2)
}

/// Apply XSD whiteSpace normalization to a string value.
/// - Preserve: return as-is (zero allocation)
/// - Replace: replace CR, LF, TAB with space (zero allocation when clean)
/// - Collapse: replace CR/LF/TAB with space, collapse runs of spaces, strip
///   leading/trailing (zero allocation when already collapsed)
pub(crate) fn apply_whitespace_normalization<'a>(
    text: &'a str,
    mode: &WhiteSpaceHandling,
) -> Cow<'a, str> {
    match mode {
        WhiteSpaceHandling::Preserve => Cow::Borrowed(text),
        WhiteSpaceHandling::Replace => {
            if !text
                .as_bytes()
                .iter()
                .any(|&b| b == b'\r' || b == b'\n' || b == b'\t')
            {
                return Cow::Borrowed(text);
            }
            let mut out = String::with_capacity(text.len());
            for c in text.chars() {
                out.push(if c == '\r' || c == '\n' || c == '\t' {
                    ' '
                } else {
                    c
                });
            }
            Cow::Owned(out)
        }
        WhiteSpaceHandling::Collapse => {
            let bytes = text.as_bytes();
            if bytes.is_empty() {
                return Cow::Borrowed(text);
            }
            let mut already_collapsed = bytes[0] != b' ' && bytes[bytes.len() - 1] != b' ';
            if already_collapsed {
                let mut prev_space = false;
                for &b in bytes {
                    if b == b'\r' || b == b'\n' || b == b'\t' {
                        already_collapsed = false;
                        break;
                    }
                    if b == b' ' {
                        if prev_space {
                            already_collapsed = false;
                            break;
                        }
                        prev_space = true;
                    } else {
                        prev_space = false;
                    }
                }
            }
            if already_collapsed {
                return Cow::Borrowed(text);
            }
            let mut result = String::with_capacity(text.len());
            let mut prev_space = true; // true to strip leading spaces
            for c in text.chars() {
                if c == ' ' || c == '\r' || c == '\n' || c == '\t' {
                    if !prev_space {
                        result.push(' ');
                    }
                    prev_space = true;
                } else {
                    result.push(c);
                    prev_space = false;
                }
            }
            // Strip trailing space
            if result.ends_with(' ') {
                result.pop();
            }
            Cow::Owned(result)
        }
    }
}

/// Diagnostics always refer to the instance node. Supplied fixed values
/// use the schema declaration's namespace bindings, including for list items.
#[derive(Clone, Copy)]
pub(super) struct ValueContext<'a> {
    pub(super) node: NodeId,
    pub(super) fixed: Option<&'a ValueConstraint>,
    pub(super) item: usize,
}

impl ValueContext<'_> {
    /// Resolve a prefix for lexical validation and QName length facets.
    /// A failed schema lookup must never fall back to instance bindings.
    fn namespace_length(self, doc: &Document, prefix: &str) -> Option<usize> {
        if let Some(fixed) = self.fixed {
            let (ns, _) = fixed.qnames.get(self.item)?.as_ref()?;
            return Some(ns.as_ref().map_or(0, |uri| uri.chars().count()));
        }
        let resolver = build_resolver_for_node(doc, self.node);
        if prefix.is_empty() {
            Some(
                resolver
                    .resolve_default()
                    .map_or(0, |uri| uri.chars().count()),
            )
        } else {
            resolver.resolve(prefix).map(|uri| uri.chars().count())
        }
    }
}

/// Validate a built-in value in its original namespace context.
pub(super) fn validate_builtin_value(
    text: &str,
    bt: &BuiltInType,
    doc: &Document,
    context: ValueContext<'_>,
    errors: &mut Vec<ValidationError>,
    lenient: bool,
) {
    let node = context.node;
    // Fast paths that never allocate or mutate `text`:
    match bt {
        BuiltInType::String
        | BuiltInType::AnyType
        | BuiltInType::AnySimpleType
        | BuiltInType::NormalizedString
        | BuiltInType::Token => return,
        BuiltInType::AnyURI if lenient => return,
        BuiltInType::Base64Binary => {
            if base64_binary_length(text).is_none() {
                let normalized =
                    apply_whitespace_normalization(text, &WhiteSpaceHandling::Collapse);
                errors.push(ValidationError {
                    message: format!("'{}' is not valid base64Binary", normalized),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
            return;
        }
        BuiltInType::HexBinary => {
            if hex_binary_length(text).is_none() {
                let normalized =
                    apply_whitespace_normalization(text, &WhiteSpaceHandling::Collapse);
                errors.push(ValidationError {
                    message: format!("'{}' is not valid hexBinary", normalized),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
            return;
        }
        _ => {}
    }

    // Apply XSD whiteSpace normalization before any validation.
    // Per XSD Part 2, whiteSpace is a pre-processing step applied to the
    // ·lexical representation· before all other facet checks and type validation.
    let ws_mode = whitespace_for_type(bt);
    let normalized = apply_whitespace_normalization(text, &ws_mode);
    let text: &str = normalized.as_ref();

    match bt {
        BuiltInType::String
        | BuiltInType::AnyType
        | BuiltInType::AnySimpleType
        | BuiltInType::NormalizedString
        | BuiltInType::Token => {}
        BuiltInType::Boolean => {
            let v = text.trim();
            if !matches!(v, "true" | "false" | "1" | "0") {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid boolean", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        // MS tests: decimal019-022/025 — reject scientific notation, INF, NaN
        BuiltInType::Decimal => {
            let v = text.trim();
            // XSD decimal lexical space: [+-]?digit+(.digit+)?
            // Must NOT accept scientific notation (E/e), INF, NaN
            let valid = {
                let s = if v.starts_with('+') || v.starts_with('-') {
                    &v[1..]
                } else {
                    v
                };
                if s.is_empty() {
                    false
                } else if let Some(dot_pos) = s.find('.') {
                    let integer_part = &s[..dot_pos];
                    let frac_part = &s[dot_pos + 1..];
                    // Integer part can be empty if there's a fractional part (e.g., ".5")
                    // but at least one of integer or fractional must be non-empty
                    (integer_part.is_empty() || integer_part.chars().all(|c| c.is_ascii_digit()))
                        && !frac_part.is_empty()
                        && frac_part.chars().all(|c| c.is_ascii_digit())
                } else {
                    s.chars().all(|c| c.is_ascii_digit())
                }
            };
            if !valid {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid decimal", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        // MS tests: float018/022-026, double018/022-026 — case-sensitive special values
        BuiltInType::Float | BuiltInType::Double => {
            let v = text.trim();
            let valid = if v == "INF" || v == "-INF" || v == "NaN" {
                true
            } else if v.eq_ignore_ascii_case("inf")
                || v.eq_ignore_ascii_case("nan")
                || v.eq_ignore_ascii_case("-nan")
                || v.eq_ignore_ascii_case("+nan")
                || v == "+INF"
                || v == "+inf"
                || v == "infinity"
                || v == "+infinity"
                || v == "-infinity"
                || v.eq_ignore_ascii_case("infinity")
            {
                false
            } else {
                v.parse::<f64>().is_ok()
            };
            if !valid {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid float/double", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::Integer => {
            let v = text.trim();
            if v.parse::<i128>().is_err() {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid integer", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::Long => {
            let v = text.trim();
            if v.parse::<i64>().is_err() {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid long", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::Int => {
            let v = text.trim();
            if v.parse::<i32>().is_err() {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid int", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::Short => {
            let v = text.trim();
            if v.parse::<i16>().is_err() {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid short", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::Byte => {
            let v = text.trim();
            if v.parse::<i8>().is_err() {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid byte", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::NonNegativeInteger => {
            let v = text.trim();
            match v.parse::<i128>() {
                Ok(n) if n >= 0 => {}
                _ => {
                    errors.push(ValidationError {
                        message: format!("'{}' is not a valid nonNegativeInteger", text),
                        line: Some(doc.node_line(node)),
                        column: Some(doc.node_column(node)),
                    });
                }
            }
        }
        BuiltInType::PositiveInteger => {
            let v = text.trim();
            match v.parse::<i128>() {
                Ok(n) if n > 0 => {}
                _ => {
                    errors.push(ValidationError {
                        message: format!("'{}' is not a valid positiveInteger", text),
                        line: Some(doc.node_line(node)),
                        column: Some(doc.node_column(node)),
                    });
                }
            }
        }
        BuiltInType::NonPositiveInteger => {
            let v = text.trim();
            match v.parse::<i128>() {
                Ok(n) if n <= 0 => {}
                _ => {
                    errors.push(ValidationError {
                        message: format!("'{}' is not a valid nonPositiveInteger", text),
                        line: Some(doc.node_line(node)),
                        column: Some(doc.node_column(node)),
                    });
                }
            }
        }
        BuiltInType::NegativeInteger => {
            let v = text.trim();
            match v.parse::<i128>() {
                Ok(n) if n < 0 => {}
                _ => {
                    errors.push(ValidationError {
                        message: format!("'{}' is not a valid negativeInteger", text),
                        line: Some(doc.node_line(node)),
                        column: Some(doc.node_column(node)),
                    });
                }
            }
        }
        BuiltInType::UnsignedLong => {
            let v = text.trim();
            if v.parse::<u64>().is_err() {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid unsignedLong", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::UnsignedInt => {
            let v = text.trim();
            if v.parse::<u32>().is_err() {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid unsignedInt", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::UnsignedShort => {
            let v = text.trim();
            if v.parse::<u16>().is_err() {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid unsignedShort", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::UnsignedByte => {
            let v = text.trim();
            if v.parse::<u8>().is_err() {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid unsignedByte", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::DateTime => {
            let v = text.trim();
            if !is_valid_datetime(v) {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid dateTime", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::Date => {
            let v = text.trim();
            if !is_valid_date(v) {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid date", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::Time => {
            let v = text.trim();
            if !is_valid_time(v) {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid time", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::HexBinary | BuiltInType::Base64Binary => unreachable!(),
        BuiltInType::AnyURI => {
            // `anyURI` validation here is intentionally minimal: after XSD whitespace normalization,
            // strict mode rejects values containing a space (and thus any collapsed whitespace).
            // libxml2 is more permissive and accepts spaces too; in lenient mode we match it
            // (this also allows whitespace-separated tokens that reach here as a single anyURI
            // value to validate). Strict mode
            // keeps the space check.
            let v = text.trim();
            if !lenient && v.contains(' ') {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid anyURI", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::NCName | BuiltInType::ID | BuiltInType::IDREF => {
            let v = text.trim();
            if !is_valid_ncname(v) {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid NCName/ID/IDREF", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        // MS tests: language008/010 — enforce [a-zA-Z]{1,8}(-[a-zA-Z0-9]{1,8})* pattern
        BuiltInType::Language => {
            let v = text.trim();
            let valid = if v.is_empty() {
                false
            } else {
                let subtags: Vec<&str> = v.split('-').collect();
                if subtags[0].is_empty()
                    || subtags[0].len() > 8
                    || !subtags[0].chars().all(|c| c.is_ascii_alphabetic())
                {
                    false
                } else {
                    subtags[1..].iter().all(|sub| {
                        !sub.is_empty()
                            && sub.len() <= 8
                            && sub.chars().all(|c| c.is_ascii_alphanumeric())
                    })
                }
            };
            if !valid {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid language tag", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::NMTOKEN => {
            let v = text.trim();
            if v.is_empty()
                || !v
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'))
            {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid NMTOKEN", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::NMTOKENS => {
            let v = text.trim();
            if v.is_empty() {
                errors.push(ValidationError {
                    message: "NMTOKENS must contain at least one token".to_string(),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            } else {
                for token in v.split_whitespace() {
                    if token.is_empty()
                        || !token.chars().all(|c| {
                            c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':')
                        })
                    {
                        errors.push(ValidationError {
                            message: format!("'{}' is not a valid NMTOKEN in NMTOKENS", token),
                            line: Some(doc.node_line(node)),
                            column: Some(doc.node_column(node)),
                        });
                    }
                }
            }
        }
        BuiltInType::IDREFS => {
            let v = text.trim();
            if v.is_empty() {
                errors.push(ValidationError {
                    message: "IDREFS must contain at least one IDREF".to_string(),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            } else {
                for token in v.split_whitespace() {
                    if !is_valid_ncname(token) {
                        errors.push(ValidationError {
                            message: format!("'{}' is not a valid IDREF in IDREFS", token),
                            line: Some(doc.node_line(node)),
                            column: Some(doc.node_column(node)),
                        });
                    }
                }
            }
        }
        BuiltInType::NOTATION => {
            let v = text.trim();
            if !is_valid_ncname(v) {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid NOTATION value", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::ENTITY => {
            let v = text.trim();
            if !is_valid_ncname(v) {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid ENTITY value", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::ENTITIES => {
            let v = text.trim();
            if v.is_empty() {
                errors.push(ValidationError {
                    message: "ENTITIES must contain at least one ENTITY".to_string(),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            } else {
                for token in v.split_whitespace() {
                    if !is_valid_ncname(token) {
                        errors.push(ValidationError {
                            message: format!("'{}' is not a valid ENTITY in ENTITIES", token),
                            line: Some(doc.node_line(node)),
                            column: Some(doc.node_column(node)),
                        });
                    }
                }
            }
        }
        BuiltInType::Duration => {
            let v = text.trim();
            if !is_valid_duration(v) {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid duration", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::GYear => {
            let v = text.trim();
            if !is_valid_gyear(v) {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid gYear", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::GYearMonth => {
            let v = text.trim();
            if !is_valid_gyearmonth(v) {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid gYearMonth", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::GMonth => {
            let v = text.trim();
            if !is_valid_gmonth(v) {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid gMonth", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::GMonthDay => {
            let v = text.trim();
            if !is_valid_gmonthday(v) {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid gMonthDay", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::GDay => {
            let v = text.trim();
            if !is_valid_gday(v) {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid gDay", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        // MS tests: Name001/004/005/006/014/017/018
        BuiltInType::Name => {
            let v = text.trim();
            if !is_valid_xml_name(v) {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid Name", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        // MS tests: QName001/004/005/007/008/010/011
        // Note: NOTATION is handled above (validates as NCName, not full QName).
        BuiltInType::QName => {
            let v = text.trim();
            if !crate::writer::is_valid_xml_qname(v) {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid QName", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            } else if let Some(colon_pos) = v.find(':') {
                let prefix = &v[..colon_pos];
                if context.namespace_length(doc, prefix).is_none() {
                    errors.push(ValidationError {
                        message: format!("QName prefix '{}' is not bound", prefix),
                        line: Some(doc.node_line(node)),
                        column: Some(doc.node_column(node)),
                    });
                }
            }
        }
    }
}

/// Validate a facet for a list type. Length facets count items, not characters.
pub(crate) fn validate_list_facet(
    items: &[&str],
    facet: &Facet,
    text: &str,
    doc: &Document,
    node: NodeId,
    errors: &mut Vec<ValidationError>,
) {
    let item_count = items.len();
    match facet {
        Facet::MinLength(min) => {
            if item_count < *min {
                errors.push(ValidationError {
                    message: format!("List has {} items, less than minLength {}", item_count, min),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        Facet::MaxLength(max) => {
            if item_count > *max {
                errors.push(ValidationError {
                    message: format!("List has {} items, exceeds maxLength {}", item_count, max),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        Facet::Length(len) => {
            if item_count != *len {
                errors.push(ValidationError {
                    message: format!("List has {} items, expected length {}", item_count, len),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        Facet::Enumeration(_) => unreachable!("enumerations need the schema's typed value context"),
        Facet::Pattern(patterns) => validate_patterns(text, patterns, doc, node, errors),
        Facet::WhiteSpace(_) => {}
        _ => {
            // Other facets (min/max inclusive/exclusive, digits) don't apply to lists
        }
    }
}

/// Compute the "length" of a value for Length/MinLength/MaxLength facets,
/// taking into account type-specific semantics per XSD 1.1 spec:
/// - hexBinary: number of octets (string length / 2)
/// - base64Binary: number of decoded octets
/// - QName/NOTATION: number of URI-qualified characters (URI + local-name length)
/// - All others: number of characters
pub(super) fn type_aware_length(
    text: &str,
    base_type: &BuiltInType,
    doc: &Document,
    context: ValueContext<'_>,
) -> Option<usize> {
    // Invalid binary values already have a lexical error and no decoded length.
    Some(match base_type {
        BuiltInType::HexBinary => return hex_binary_length(text),
        BuiltInType::Base64Binary => return base64_binary_length(text),
        BuiltInType::QName => {
            let trimmed = text.trim();
            let (prefix, local) = trimmed.split_once(':').unwrap_or(("", trimmed));
            context.namespace_length(doc, prefix)? + local.chars().count()
        }
        _ => text.chars().count(),
    })
}

pub(super) fn validate_facet(
    text: &str,
    facet: &Facet,
    base_type: &BuiltInType,
    doc: &Document,
    context: ValueContext<'_>,
    errors: &mut Vec<ValidationError>,
    enforce_qname_length_facets: bool,
) {
    let node = context.node;
    // When enforce_qname_length_facets is false, skip length/minLength/maxLength
    // for QName and NOTATION types (NIST test suite interpretation of W3C Bug #4009).
    let skip_length = !enforce_qname_length_facets
        && matches!(base_type, BuiltInType::QName | BuiltInType::NOTATION);

    match facet {
        Facet::MinLength(min) => {
            if !skip_length {
                let Some(len) = type_aware_length(text, base_type, doc, context) else {
                    return;
                };
                if len < *min {
                    errors.push(ValidationError {
                        message: format!("Value length {} is less than minLength {}", len, min),
                        line: Some(doc.node_line(node)),
                        column: Some(doc.node_column(node)),
                    });
                }
            }
        }
        Facet::MaxLength(max) => {
            if !skip_length {
                let Some(len) = type_aware_length(text, base_type, doc, context) else {
                    return;
                };
                if len > *max {
                    errors.push(ValidationError {
                        message: format!("Value length {} exceeds maxLength {}", len, max),
                        line: Some(doc.node_line(node)),
                        column: Some(doc.node_column(node)),
                    });
                }
            }
        }
        Facet::Length(expected) => {
            if !skip_length {
                let Some(len) = type_aware_length(text, base_type, doc, context) else {
                    return;
                };
                if len != *expected {
                    errors.push(ValidationError {
                        message: format!("Value length {} does not match length {}", len, expected),
                        line: Some(doc.node_line(node)),
                        column: Some(doc.node_column(node)),
                    });
                }
            }
        }
        Facet::Enumeration(_) => unreachable!("enumerations need the schema's typed value context"),
        Facet::MinInclusive(min) => match compare_facet_values(text.trim(), min, base_type) {
            Some(Ordering::Less) => {
                errors.push(ValidationError {
                    message: format!("Value '{}' is less than minInclusive {}", text.trim(), min),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
            Some(_) => {}
            None => push_facet_compare_error("minInclusive", text.trim(), min, doc, node, errors),
        },
        Facet::MaxInclusive(max) => match compare_facet_values(text.trim(), max, base_type) {
            Some(Ordering::Greater) => {
                errors.push(ValidationError {
                    message: format!("Value '{}' exceeds maxInclusive {}", text.trim(), max),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
            Some(_) => {}
            None => push_facet_compare_error("maxInclusive", text.trim(), max, doc, node, errors),
        },
        Facet::MinExclusive(min) => match compare_facet_values(text.trim(), min, base_type) {
            Some(Ordering::Less | Ordering::Equal) => {
                errors.push(ValidationError {
                    message: format!(
                        "Value '{}' is not greater than minExclusive {}",
                        text.trim(),
                        min
                    ),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
            Some(_) => {}
            None => push_facet_compare_error("minExclusive", text.trim(), min, doc, node, errors),
        },
        Facet::MaxExclusive(max) => match compare_facet_values(text.trim(), max, base_type) {
            Some(Ordering::Greater | Ordering::Equal) => {
                errors.push(ValidationError {
                    message: format!(
                        "Value '{}' is not less than maxExclusive {}",
                        text.trim(),
                        max
                    ),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
            Some(_) => {}
            None => push_facet_compare_error("maxExclusive", text.trim(), max, doc, node, errors),
        },
        Facet::TotalDigits(max_digits) => {
            // Datatypes §4.3.11 bounds both the integer coefficient and
            // the scale. In 0.01 the first fractional zero counts.
            let value = text.trim().trim_start_matches(['+', '-']);
            let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
            let digits = whole.trim_start_matches('0').len() + fraction.trim_end_matches('0').len();
            if digits > *max_digits {
                errors.push(ValidationError {
                    message: format!("Total digits {} exceeds totalDigits {}", digits, max_digits),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        Facet::FractionDigits(max_frac) => {
            if let Some(dot_pos) = text.find('.') {
                let frac = &text[dot_pos + 1..];
                let frac_len = frac.trim_end_matches('0').len();
                if frac_len > *max_frac {
                    errors.push(ValidationError {
                        message: format!(
                            "Fraction digits {} exceeds fractionDigits {}",
                            frac_len, max_frac
                        ),
                        line: Some(doc.node_line(node)),
                        column: Some(doc.node_column(node)),
                    });
                }
            }
        }
        Facet::Pattern(patterns) => validate_patterns(text, patterns, doc, node, errors),
        Facet::WhiteSpace(_) => {
            // White space normalization is applied during parsing
        }
    }
}

/// Siblings are alternatives. Each inherited restriction retains its own
/// pattern set and must independently succeed.
fn validate_patterns(
    text: &str,
    patterns: &[(String, XsdRegex)],
    doc: &Document,
    node: NodeId,
    errors: &mut Vec<ValidationError>,
) {
    if !patterns.iter().any(|(_, re)| re.is_match(text)) {
        errors.push(ValidationError {
            message: format!(
                "Value '{text}' does not match pattern '{}'",
                patterns
                    .iter()
                    .map(|(p, _)| p.as_str())
                    .collect::<Vec<_>>()
                    .join(" | ")
            ),
            line: Some(doc.node_line(node)),
            column: Some(doc.node_column(node)),
        });
    }
}
