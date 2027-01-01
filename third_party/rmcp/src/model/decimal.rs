//! Exact decisions on wire numbers. Never expand an exponent or infer an
//! integer or an inclusive endpoint from a rounded float.
use std::cmp::Ordering;

use serde::{Deserialize, Deserializer};

pub(super) struct Decimal<'a> {
    sign: i8,
    point: i128,
    significant: &'a str,
}

impl<'a> Decimal<'a> {
    pub(super) fn parse(text: &'a str) -> Option<Self> {
        let (negative, text) = match text.strip_prefix('-') {
            Some(unsigned) => (true, unsigned),
            None => (false, text.strip_prefix('+').unwrap_or(text)),
        };
        let (mantissa, exponent) = match text.split_once(['e', 'E']) {
            None => (text, 0_i128),
            Some((mantissa, exponent)) => (mantissa, exponent.parse().ok()?),
        };
        let (integer, fraction) = match mantissa.split_once('.') {
            Some((integer, fraction)) if !fraction.is_empty() => (integer, fraction),
            Some(_) => return None,
            None => (mantissa, ""),
        };
        if integer.is_empty() {
            return None;
        }
        if !integer.bytes().chain(fraction.bytes()).all(|b| b.is_ascii_digit()) {
            return None;
        }
        let Some(first) = mantissa.find(|c| matches!(c, '1'..='9')) else {
            return Some(Self { sign: 0, point: 0, significant: "" });
        };
        let shift = integer.len() as i128 - first as i128 + i128::from(first > integer.len());
        Some(Self {
            sign: if negative { -1 } else { 1 },
            point: exponent.checked_add(shift)?,
            significant: mantissa[first..].trim_end_matches(['0', '.']),
        })
    }

    fn digits(&self) -> impl Iterator<Item = u8> + '_ {
        self.significant.bytes().filter(|&digit| digit != b'.')
    }

    pub(super) fn cmp(&self, other: &Self) -> Ordering {
        self.sign.cmp(&other.sign).then_with(|| {
            let magnitude = self.point.cmp(&other.point)
                .then_with(|| self.digits().cmp(other.digits()));
            if self.sign < 0 { magnitude.reverse() } else { magnitude }
        })
    }

    pub(super) fn truncated_u64(&self) -> Option<u64> {
        if self.sign < 0 {
            return None;
        }
        self.truncated_magnitude()
    }

    fn truncated_magnitude(&self) -> Option<u64> {
        if self.point > 20 {
            return None;
        }
        self.digits().chain(std::iter::repeat(b'0'))
            .take(self.point.max(0) as usize)
            .try_fold(0_u64, |n, digit| {
                n.checked_mul(10)?.checked_add(u64::from(digit - b'0'))
            })
    }
}

/// Header integer mirrors and decimal-form JSON-RPC ids share the safe
/// integer range. Plain integer ids have their own full i64 wire path.
pub(crate) fn safe_integer(text: &str) -> Option<i64> {
    const MAX: u64 = (1_u64 << 53) - 1;
    let value = Decimal::parse(text)?;
    if value.point < value.digits().count() as i128 {
        return None;
    }
    let magnitude = value.truncated_magnitude()?;
    (magnitude <= MAX).then(|| i64::from(value.sign) * magnitude as i64)
}

/// JSON has one number type, so a peer may write an integer as `1.0` or `1e2`.
pub(super) fn deserialize_integer<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: TryFrom<u64> + TryFrom<i64>,
{
    integer(&serde_json::Number::deserialize(deserializer)?)
}

pub(super) fn deserialize_optional_integer<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: TryFrom<u64> + TryFrom<i64>,
{
    Option::<serde_json::Number>::deserialize(deserializer)?.as_ref().map(integer).transpose()
}

fn integer<T, E>(number: &serde_json::Number) -> Result<T, E>
where
    T: TryFrom<u64> + TryFrom<i64>,
    E: serde::de::Error,
{
    match number.as_u64() {
        Some(value) => T::try_from(value).ok(),
        None => number
            .as_i64()
            .or_else(|| safe_integer(&number.to_string()))
            .and_then(|value| T::try_from(value).ok()),
    }
    .ok_or_else(|| E::custom(format_args!("expected an integer in range, found {number}")))
}

pub(super) fn in_unit_interval(number: &serde_json::Number) -> bool {
    Decimal::parse(&number.to_string()).is_some_and(|n| {
        n.sign == 0 || (n.sign > 0 && (n.point < 1 || (n.point == 1 && n.significant == "1")))
    })
}
