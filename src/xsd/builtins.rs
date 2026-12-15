//! Built-in type validation helpers for XSD datatypes.
//!
//! Provides validation of values against XSD built-in types (string, boolean,
//! decimal, float, double, integer variants, date/time types, binary types,
//! name types, etc.), whitespace normalization, and facet enforcement.

use std::borrow::Cow;
use std::cmp::Ordering;

use crate::dom::{Document, NodeId};
use crate::error::ValidationError;
use crate::namespace::{build_resolver_for_node, NamespaceResolver};
use crate::xsd_regex::XsdRegex;

use super::datetime::{
    days_before_date, durations_equal, is_valid_date, is_valid_datetime, is_valid_duration,
    is_valid_gday, is_valid_gmonth, is_valid_gmonthday, is_valid_gyear, is_valid_gyearmonth,
    is_valid_time, parse_date_body, parse_time_body, split_timezone,
};
use super::decimal::compare_values;
use super::types::{BuiltInType, Facet, ValueConstraint, WhiteSpaceHandling};

pub(crate) use crate::writer::is_valid_xml_ncname as is_valid_ncname;

// XML 1.0 productions [4], [4a], [5] and [7]. A token has no special
// first character, and both Name and Nmtoken allow colons.
fn is_valid_xml_name(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(crate::parser::is_name_start_char)
        && chars.all(crate::parser::is_name_char)
}

fn is_nmtoken(s: &str) -> bool {
    !s.is_empty() && s.chars().all(crate::parser::is_name_char)
}

// Datatypes §§3.4.21–24 permit a minus sign only on zero.
pub(super) fn unsigned_lexical(text: &str) -> &str {
    text.strip_prefix('-')
        .filter(|digits| !digits.is_empty() && digits.bytes().all(|b| b == b'0'))
        .unwrap_or(text)
}

/// Datatypes §§3.4.13–25. The same inclusive limits constrain both
/// instance values and the opposite endpoint of a derived restriction.
pub(super) fn integer_bounds(bt: &BuiltInType) -> (Option<&'static str>, Option<&'static str>) {
    use BuiltInType::*;
    match bt {
        Long => (Some("-9223372036854775808"), Some("9223372036854775807")),
        Int => (Some("-2147483648"), Some("2147483647")),
        Short => (Some("-32768"), Some("32767")),
        Byte => (Some("-128"), Some("127")),
        UnsignedLong => (Some("0"), Some("18446744073709551615")),
        UnsignedInt => (Some("0"), Some("4294967295")),
        UnsignedShort => (Some("0"), Some("65535")),
        UnsignedByte => (Some("0"), Some("255")),
        NonNegativeInteger => (Some("0"), None),
        PositiveInteger => (Some("1"), None),
        NonPositiveInteger => (None, Some("0")),
        NegativeInteger => (None, Some("-1")),
        _ => (None, None),
    }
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

pub(super) fn compare_facet_values(
    value: &str,
    facet_value: &str,
    base_type: &BuiltInType,
) -> Option<Ordering> {
    if is_temporal_type(base_type) {
        let left = temporal_key(value, base_type)?;
        let right = temporal_key(facet_value, base_type)?;
        compare_temporal_instants(&left, &right)
    } else {
        match base_type {
            BuiltInType::Float => value
                .parse::<f32>()
                .ok()?
                .partial_cmp(&facet_value.parse().ok()?),
            BuiltInType::Double => value
                .parse::<f64>()
                .ok()?
                .partial_cmp(&facet_value.parse().ok()?),
            BuiltInType::Duration => super::datetime::compare_durations(value, facet_value),
            _ => super::decimal::compare_decimal_strings(value, facet_value),
        }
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
pub(super) fn compare_temporal_instants(
    left: &TemporalInstant,
    right: &TemporalInstant,
) -> Option<Ordering> {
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

/// Bit-disjoint byte classes for single-pass `xs:base64Binary` validation.
/// Because every class has a distinct bit set (none is 0), ORing eight entries
/// equals `B64_DATA` if and only if all eight bytes are base64 alphabet chars.
const B64_DATA: u8 = 0x01;
const B64_WS: u8 = 0x02;
const B64_PAD: u8 = 0x04;
const B64_BAD: u8 = 0x80;

const BASE64_LUT: [u8; 256] = {
    let mut t = [B64_BAD; 256];
    let mut i = 0usize;
    while i < 256 {
        t[i] = match i as u8 {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' => B64_DATA,
            b' ' | b'\t' | b'\n' | b'\r' => B64_WS,
            b'=' => B64_PAD,
            _ => B64_BAD,
        };
        i += 1;
    }
    t
};

/// Validate and count decoded octets in one pass. Only XML whitespace
/// may separate base64 characters, including the padding characters.
#[inline]
fn base64_binary_length(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut non_ws = 0usize;
    let mut padding = 0u8;
    let mut last = 0u8;
    while i < bytes.len() {
        if padding == 0 {
            while i + 8 <= bytes.len() {
                let m = BASE64_LUT[bytes[i] as usize]
                    | BASE64_LUT[bytes[i + 1] as usize]
                    | BASE64_LUT[bytes[i + 2] as usize]
                    | BASE64_LUT[bytes[i + 3] as usize]
                    | BASE64_LUT[bytes[i + 4] as usize]
                    | BASE64_LUT[bytes[i + 5] as usize]
                    | BASE64_LUT[bytes[i + 6] as usize]
                    | BASE64_LUT[bytes[i + 7] as usize];
                if m != B64_DATA {
                    break;
                }
                last = bytes[i + 7];
                non_ws += 8;
                i += 8;
            }
            if i >= bytes.len() {
                break;
            }
        }
        let b = bytes[i];
        i += 1;
        match BASE64_LUT[b as usize] {
            B64_DATA => {
                if padding != 0 {
                    return None;
                }
                last = b;
                non_ws += 1;
            }
            B64_WS => {}
            B64_PAD => {
                if padding >= 2 {
                    return None;
                }
                padding += 1;
                non_ws += 1;
            }
            _ => return None,
        }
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

/// Expose a value-local lazy resolver without tying the context to the
/// lifetime of the source document or the particular initializer closure.
pub(super) trait ValueResolver {
    fn get(&self) -> &NamespaceResolver<'_>;
}

impl<'a, F: FnOnce() -> NamespaceResolver<'a>> ValueResolver
    for std::cell::LazyCell<NamespaceResolver<'a>, F>
{
    fn get(&self) -> &NamespaceResolver<'_> {
        self
    }
}

/// Diagnostics always refer to the instance node. Supplied fixed values
/// use the schema declaration's namespace bindings, including for list items.
#[derive(Clone, Copy)]
pub(super) struct ValueContext<'a> {
    pub(super) node: NodeId,
    pub(super) fixed: Option<&'a ValueConstraint>,
    // A list lends its lazy namespace environment to item facets, union
    // trials and recursive atomization. No cache outlives the value.
    pub(super) resolver: Option<&'a dyn ValueResolver>,
}

impl<'a> ValueContext<'a> {
    pub(super) fn new(node: NodeId, fixed: Option<&'a ValueConstraint>) -> Self {
        Self {
            node,
            fixed,
            resolver: None,
        }
    }

    pub(super) fn with_resolver(self, resolver: &'a dyn ValueResolver) -> Self {
        Self {
            resolver: self.resolver.or(Some(resolver)),
            ..self
        }
    }

    /// Borrow the binding from the declaration or the value-local resolver.
    /// A failed schema lookup must never fall back to instance bindings.
    fn namespace(self, prefix: &str) -> Option<&'a str> {
        if let Some(value) = self.fixed {
            return value.namespace(prefix);
        }
        let resolver = self.resolver?.get();
        if prefix.is_empty() {
            Some(resolver.resolve_default().map_or("", |uri| uri.as_ref()))
        } else {
            resolver.resolve(prefix).map(|uri| uri.as_ref())
        }
    }

    pub(super) fn expanded_name(self, token: &str) -> Option<(Option<&'a str>, &str)> {
        let (prefix, local) = token.split_once(':').unwrap_or(("", token));
        let uri = self.namespace(prefix)?;
        Some(((!uri.is_empty()).then_some(uri), local))
    }

    fn namespace_length(self, doc: &Document, prefix: &str) -> Option<usize> {
        let local = std::cell::LazyCell::new(|| build_resolver_for_node(doc, self.node));
        Some(
            self.with_resolver(&local)
                .namespace(prefix)?
                .chars()
                .count(),
        )
    }
}

/// XSD 1.1 double lexical mapping, also used to cast untyped XPath operands.
pub(super) fn parse_double(text: &str) -> Option<f64> {
    if matches!(text, "INF" | "+INF" | "-INF" | "NaN")
        || text
            .bytes()
            .all(|c| matches!(c, b'0'..=b'9' | b'.' | b'-' | b'+' | b'e' | b'E'))
    {
        text.parse().ok()
    } else {
        None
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
    // Collapse removes only XML whitespace. A further str::trim would
    // silently accept non-XML separators such as U+00A0 around numbers.
    let text: &str = normalized.as_ref();

    match bt {
        BuiltInType::String
        | BuiltInType::AnyType
        | BuiltInType::AnySimpleType
        | BuiltInType::NormalizedString
        | BuiltInType::Token => {}
        BuiltInType::Boolean => {
            if !matches!(text, "true" | "false" | "1" | "0") {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid boolean", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        // MS tests: decimal019-022/025 — reject scientific notation, INF, NaN
        BuiltInType::Decimal => {
            let valid = super::decimal::is_decimal_string(text);
            if !valid {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid decimal", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        // Datatypes §§3.3.4.2 and 3.3.5.2. Rust accepts additional
        // spellings of infinity and NaN. Only delegate ordinary numerals.
        BuiltInType::Float | BuiltInType::Double => {
            if parse_double(text).is_none() {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid float/double", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::Integer
        | BuiltInType::Long
        | BuiltInType::Int
        | BuiltInType::Short
        | BuiltInType::Byte
        | BuiltInType::NonNegativeInteger
        | BuiltInType::PositiveInteger
        | BuiltInType::NonPositiveInteger
        | BuiltInType::NegativeInteger
        | BuiltInType::UnsignedLong
        | BuiltInType::UnsignedInt
        | BuiltInType::UnsignedShort
        | BuiltInType::UnsignedByte => {
            let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
            let valid = if digits.is_empty() {
                false
            } else if digits.len() <= 18 {
                let mut acc: i64 = 0;
                let mut ok = true;
                for &b in digits.as_bytes() {
                    let d = b.wrapping_sub(b'0');
                    if d > 9 {
                        ok = false;
                        break;
                    }
                    acc = acc * 10 + i64::from(d);
                }
                if ok {
                    let val = if text.starts_with('-') { -acc } else { acc };
                    match bt {
                        BuiltInType::Integer | BuiltInType::Long => true,
                        BuiltInType::Int => {
                            val >= i64::from(i32::MIN) && val <= i64::from(i32::MAX)
                        }
                        BuiltInType::Short => {
                            val >= i64::from(i16::MIN) && val <= i64::from(i16::MAX)
                        }
                        BuiltInType::Byte => val >= i64::from(i8::MIN) && val <= i64::from(i8::MAX),
                        BuiltInType::NonNegativeInteger | BuiltInType::UnsignedLong => val >= 0,
                        BuiltInType::PositiveInteger => val >= 1,
                        BuiltInType::NonPositiveInteger => val <= 0,
                        BuiltInType::NegativeInteger => val <= -1,
                        BuiltInType::UnsignedInt => val >= 0 && val <= i64::from(u32::MAX),
                        BuiltInType::UnsignedShort => val >= 0 && val <= i64::from(u16::MAX),
                        BuiltInType::UnsignedByte => val >= 0 && val <= i64::from(u8::MAX),
                        _ => unreachable!(),
                    }
                } else {
                    false
                }
            } else {
                let (min, max) = integer_bounds(bt);
                digits.bytes().all(|b| b.is_ascii_digit())
                    && !min.is_some_and(|lo| compare_values(text, lo).is_lt())
                    && !max.is_some_and(|hi| compare_values(text, hi).is_gt())
            };
            if !valid {
                let name = super::XsdValidator::builtin_type_name(bt).trim_start_matches("xs:");
                errors.push(ValidationError {
                    message: format!("'{text}' is not a valid {name}"),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::DateTime => {
            if !is_valid_datetime(text) {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid dateTime", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::Date => {
            if !is_valid_date(text) {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid date", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::Time => {
            if !is_valid_time(text) {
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
            if !lenient && text.contains(' ') {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid anyURI", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::NCName | BuiltInType::ID | BuiltInType::IDREF => {
            if !is_valid_ncname(text) {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid NCName/ID/IDREF", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        // MS tests: language008/010 — enforce [a-zA-Z]{1,8}(-[a-zA-Z0-9]{1,8})* pattern
        BuiltInType::Language => {
            let mut parts = text.split('-');
            let valid = parts.next().is_some_and(|first| {
                !first.is_empty()
                    && first.len() <= 8
                    && first.bytes().all(|b| b.is_ascii_alphabetic())
            }) && parts.all(|sub| {
                !sub.is_empty() && sub.len() <= 8 && sub.bytes().all(|b| b.is_ascii_alphanumeric())
            });
            if !valid {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid language tag", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::NMTOKEN => {
            if !is_nmtoken(text) {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid NMTOKEN", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::NMTOKENS => {
            if text.is_empty() {
                errors.push(ValidationError {
                    message: "NMTOKENS must contain at least one token".to_string(),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            } else {
                for token in text.split(' ') {
                    if !is_nmtoken(token) {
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
            if text.is_empty() {
                errors.push(ValidationError {
                    message: "IDREFS must contain at least one IDREF".to_string(),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            } else {
                for token in text.split(' ') {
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
        // Datatypes §3.3.19. Only enumerated restrictions can validate
        // values. Their lexical mapping is checked as QName.
        BuiltInType::NOTATION => errors.push(ValidationError {
            message: "NOTATION requires an enumeration".into(),
            line: Some(doc.node_line(node)),
            column: Some(doc.node_column(node)),
        }),
        BuiltInType::ENTITY => {
            if !is_valid_ncname(text) {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid ENTITY value", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::ENTITIES => {
            if text.is_empty() {
                errors.push(ValidationError {
                    message: "ENTITIES must contain at least one ENTITY".to_string(),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            } else {
                for token in text.split(' ') {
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
            if !is_valid_duration(text) {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid duration", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::GYear => {
            if !is_valid_gyear(text) {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid gYear", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::GYearMonth => {
            if !is_valid_gyearmonth(text) {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid gYearMonth", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::GMonth => {
            if !is_valid_gmonth(text) {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid gMonth", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::GMonthDay => {
            if !is_valid_gmonthday(text) {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid gMonthDay", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        BuiltInType::GDay => {
            if !is_valid_gday(text) {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid gDay", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        // MS tests: Name001/004/005/006/014/017/018
        BuiltInType::Name => {
            if !is_valid_xml_name(text) {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid Name", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        }
        // MS tests: QName001/004/005/007/008/010/011
        BuiltInType::QName => {
            if !crate::writer::is_valid_xml_qname(text) {
                errors.push(ValidationError {
                    message: format!("'{}' is not a valid QName", text),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            } else if let Some(colon_pos) = text.find(':') {
                let prefix = &text[..colon_pos];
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
        BuiltInType::QName | BuiltInType::NOTATION => {
            let trimmed = text.trim_matches(crate::parser::is_xml_whitespace);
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
        Facet::MinInclusive(min) => match compare_facet_values(text, min, base_type) {
            Some(Ordering::Less) => {
                errors.push(ValidationError {
                    message: format!("Value '{}' is less than minInclusive {}", text, min),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
            Some(_) => {}
            None => push_facet_compare_error("minInclusive", text, min, doc, node, errors),
        },
        Facet::MaxInclusive(max) => match compare_facet_values(text, max, base_type) {
            Some(Ordering::Greater) => {
                errors.push(ValidationError {
                    message: format!("Value '{}' exceeds maxInclusive {}", text, max),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
            Some(_) => {}
            None => push_facet_compare_error("maxInclusive", text, max, doc, node, errors),
        },
        Facet::MinExclusive(min) => match compare_facet_values(text, min, base_type) {
            Some(Ordering::Less | Ordering::Equal) => {
                errors.push(ValidationError {
                    message: format!("Value '{}' is not greater than minExclusive {}", text, min),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
            Some(_) => {}
            None => push_facet_compare_error("minExclusive", text, min, doc, node, errors),
        },
        Facet::MaxExclusive(max) => match compare_facet_values(text, max, base_type) {
            Some(Ordering::Greater | Ordering::Equal) => {
                errors.push(ValidationError {
                    message: format!("Value '{}' is not less than maxExclusive {}", text, max),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
            Some(_) => {}
            None => push_facet_compare_error("maxExclusive", text, max, doc, node, errors),
        },
        Facet::TotalDigits(max_digits) => {
            // Datatypes §4.3.11 bounds both the integer coefficient and
            // the scale. In 0.01 the first fractional zero counts.
            let value = text.trim_start_matches(['+', '-']);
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
