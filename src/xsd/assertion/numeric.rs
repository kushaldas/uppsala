//! Numeric promotion for XPath 2.0 tests. Preserve decimal digits until
//! an operation actually involves a float or double.
use super::{Atom, XmlError, XmlResult};
use crate::xpath::{xpath_round, EvalBudget};
use crate::xsd::builtins::parse_double;

pub(super) enum Number {
    Decimal(String),
    Float(f32),
    Double(f64),
}

#[derive(Clone, Copy)]
pub(super) enum Op {
    Add,
    Sub,
    Mul,
}

impl Number {
    pub(super) fn from_atom(atom: Atom<'_>) -> XmlResult<Self> {
        match atom {
            Atom::Decimal(n) => Ok(Self::Decimal(n.to_owned())),
            Atom::Float(n) => Ok(Self::Float(n)),
            Atom::Double(n) => Ok(Self::Double(n)),
            Atom::Untyped(s) => parse_double(s.trim_matches(crate::parser::is_xml_whitespace))
                .map(Self::Double)
                .ok_or_else(|| XmlError::xpath("FORG0001: invalid double")),
            _ => Err(XmlError::xpath("XPTY0004: expected numeric operand")),
        }
    }

    pub(super) fn atom(&self) -> Atom<'_> {
        match self {
            Self::Decimal(n) => Atom::Decimal(n),
            Self::Float(n) => Atom::Float(*n),
            Self::Double(n) => Atom::Double(*n),
        }
    }

    pub(super) fn boolean(&self) -> bool {
        match self {
            Self::Decimal(s) => s.bytes().any(|b| matches!(b, b'1'..=b'9')),
            Self::Float(n) => !n.is_nan() && *n != 0.0,
            Self::Double(n) => !n.is_nan() && *n != 0.0,
        }
    }

    pub(super) fn string(&self) -> String {
        match self {
            Self::Decimal(n) => Digits::parse(n).render(),
            Self::Float(n) => n.to_string().replace("inf", "INF"),
            Self::Double(n) => n.to_string().replace("inf", "INF"),
        }
    }

    pub(super) fn double(&self) -> f64 {
        match self {
            Self::Decimal(n) => n.parse().unwrap_or(f64::NAN),
            Self::Float(n) => f64::from(*n),
            Self::Double(n) => *n,
        }
    }

    fn float(&self) -> f32 {
        match self {
            Self::Decimal(n) => n.parse().unwrap_or(f32::NAN),
            Self::Float(n) => *n,
            Self::Double(_) => unreachable!("double promotion takes precedence"),
        }
    }

    pub(super) fn negate(self) -> Self {
        match self {
            Self::Decimal(s) => Self::Decimal(match s.strip_prefix('-') {
                Some(abs) => abs.to_string(),
                None => format!("-{}", s.trim_start_matches('+')),
            }),
            Self::Float(n) => Self::Float(-n),
            Self::Double(n) => Self::Double(-n),
        }
    }

    pub(super) fn binary(self, op: Op, rhs: Self, budget: &EvalBudget) -> XmlResult<Self> {
        use Number::*;
        match (&self, &rhs) {
            (Double(_), _) | (_, Double(_)) => {
                let (a, b) = (self.double(), rhs.double());
                Ok(Double(match op {
                    Op::Add => a + b,
                    Op::Sub => a - b,
                    Op::Mul => a * b,
                }))
            }
            (Float(_), _) | (_, Float(_)) => {
                let (a, b) = (self.float(), rhs.float());
                Ok(Float(match op {
                    Op::Add => a + b,
                    Op::Sub => a - b,
                    Op::Mul => a * b,
                }))
            }
            (Decimal(a), Decimal(b)) => {
                // Charge before allocating working digits. Each inner product
                // costs one unit, including products in predicates and sum().
                let work = match op {
                    Op::Mul => a.len().saturating_mul(b.len()),
                    _ => a.len().saturating_add(b.len()),
                };
                budget.charge(work)?;
                let (a, b) = (Digits::parse(a), Digits::parse(b));
                Ok(Decimal(
                    match op {
                        Op::Mul => a.multiply(b),
                        _ => a.add(b, matches!(op, Op::Sub)),
                    }
                    .render(),
                ))
            }
        }
    }

    pub(super) fn round(self, function: &str) -> Self {
        let round = |v: f64| match function {
            "floor" => v.floor(),
            "ceiling" => v.ceil(),
            _ => xpath_round(v),
        };
        match self {
            Self::Float(n) => Self::Float(round(n.into()) as f32),
            Self::Double(n) => Self::Double(round(n)),
            Self::Decimal(n) => {
                let mut d = Digits::parse(&n);
                if d.scale == 0 {
                    return Self::Decimal(n);
                }
                let fraction = &d.digits[..d.scale];
                let nonzero = fraction.iter().any(|&v| v != 0);
                let up = match function {
                    "floor" => d.negative && nonzero,
                    "ceiling" => !d.negative && nonzero,
                    _ => {
                        let (&tenths, rest) = fraction.split_last().unwrap();
                        tenths > 5 || (tenths == 5 && (!d.negative || rest.iter().any(|&v| v != 0)))
                    }
                };
                d.digits.drain(..d.scale);
                d.scale = 0;
                if up {
                    let mut one = Digits::parse("1");
                    one.negative = d.negative;
                    d = d.add(one, false);
                }
                Self::Decimal(d.render())
            }
        }
    }
}

/// Little-endian base-ten magnitude, with a separate sign and scale.
/// Input is a validated literal or a canonical decimal identity key.
struct Digits {
    digits: Vec<u8>,
    negative: bool,
    scale: usize,
}

impl Digits {
    fn parse(s: &str) -> Self {
        let scale = s.split_once('.').map_or(0, |(_, f)| f.len());
        let mut digits: Vec<_> = s
            .bytes()
            .rev()
            .filter(u8::is_ascii_digit)
            .map(|d| d - b'0')
            .collect();
        digits.resize(digits.len().max(scale + 1), 0);
        Self {
            digits,
            negative: s.starts_with('-'),
            scale,
        }
    }

    fn render(self) -> String {
        let mut s = String::with_capacity(self.digits.len() + 2);
        for (i, &digit) in self.digits.iter().enumerate().rev() {
            if i > self.scale && digit == 0 && s.is_empty() {
                continue;
            }
            if i + 1 == self.scale {
                s.push('.');
            }
            s.push(char::from(b'0' + digit));
        }
        if self.scale > 0 {
            s.truncate(s.trim_end_matches('0').trim_end_matches('.').len());
        }
        if self.negative && s != "0" {
            s.insert(0, '-');
        }
        s
    }

    fn multiply(self, rhs: Self) -> Self {
        let mut digits = vec![0; self.digits.len() + rhs.digits.len()];
        for (i, a) in self.digits.iter().enumerate() {
            let mut carry = 0;
            for (j, b) in rhs.digits.iter().enumerate() {
                let v = digits[i + j] + a * b + carry;
                digits[i + j] = v % 10;
                carry = v / 10;
            }
            digits[i + rhs.digits.len()] = carry;
        }
        Self {
            digits,
            negative: self.negative != rhs.negative,
            scale: self.scale + rhs.scale,
        }
    }

    fn add(mut self, mut rhs: Self, subtract: bool) -> Self {
        rhs.negative ^= subtract;
        let scale = self.scale.max(rhs.scale);
        let width = scale + (self.digits.len() - self.scale).max(rhs.digits.len() - rhs.scale);
        for v in [&mut self, &mut rhs] {
            v.digits.resize(width, 0);
            v.digits.rotate_right(scale - v.scale);
            v.scale = scale;
        }
        if self
            .digits
            .iter()
            .rev()
            .cmp(rhs.digits.iter().rev())
            .is_lt()
        {
            std::mem::swap(&mut self, &mut rhs);
        }
        let sign = if self.negative == rhs.negative { 1 } else { -1 };
        let mut carry = 0i16;
        for (a, b) in self.digits.iter_mut().zip(rhs.digits) {
            let v = i16::from(*a) + sign * i16::from(b) + carry;
            *a = v.rem_euclid(10) as u8;
            carry = v.div_euclid(10);
        }
        if carry > 0 {
            self.digits.push(1);
        }
        self
    }
}
