//! A real-interval endpoint over the `number` domain.
use jsonschema_value::numeric_check::{check_bound, compile_bound, BoundOp};
use serde_json::Number;

use std::cmp::Ordering;

use super::normalized_number;

/// One end of a number interval: a limit and whether the limit itself is admitted. Membership goes
/// through the runtime's own numeric checks, so the canonical form and the validator agree on every
/// value by construction. The limit is stored in canonical text, so equality is value equality.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct BoundNumber {
    limit: Number,
    inclusive: bool,
}

impl BoundNumber {
    /// The limit is stored in the one text its value has, so two bounds are equal exactly when
    /// they admit the same values.
    pub(crate) fn new(limit: &Number, inclusive: bool) -> Self {
        Self {
            limit: normalized_number(limit),
            inclusive,
        }
    }

    /// The same limit with the limit itself no longer admitted.
    pub(crate) fn excluded(self) -> Self {
        Self {
            inclusive: false,
            ..self
        }
    }

    pub(crate) fn to_number(&self) -> Number {
        self.limit.clone()
    }

    pub(crate) fn is_inclusive(&self) -> bool {
        self.inclusive
    }

    /// Whether `value` lies on the admitted side of this bound.
    pub(crate) fn admits(&self, value: &Number, side: Side) -> bool {
        check_bound(&compile_bound(self.op(side), &self.limit), value)
    }

    /// Whether `other` admits every value this bound does, i.e. this one is at least as tight.
    pub(crate) fn is_tighter_than(&self, other: &Self, side: Side) -> bool {
        if self.limit == other.limit {
            // An excluded limit is tighter than the same limit included.
            return self.inclusive <= other.inclusive;
        }
        // With different limits, the tighter bound is the one the other still admits.
        other.admits(&self.limit, side) && !self.admits(&other.limit, side)
    }

    fn op(&self, side: Side) -> BoundOp {
        match (side, self.inclusive) {
            (Side::Lower, true) => BoundOp::Gte,
            (Side::Lower, false) => BoundOp::Gt,
            (Side::Upper, true) => BoundOp::Lte,
            (Side::Upper, false) => BoundOp::Lt,
        }
    }
}

impl PartialOrd for BoundNumber {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for BoundNumber {
    fn cmp(&self, other: &Self) -> Ordering {
        if self.limit == other.limit {
            return self.inclusive.cmp(&other.inclusive);
        }
        // Sorting needs a single numeric order. Runtime predicates remain the authority
        // for membership and subsumption, where their arithmetic can differ by operand shape.
        compare_limits(&self.limit, &other.limit)
    }
}

#[cfg(not(feature = "arbitrary-precision"))]
fn compare_limits(left: &Number, right: &Number) -> Ordering {
    use jsonschema_value::JsonNumber;
    use num_cmp::NumCmp;

    fn compare<T>(left: T, right: &Number) -> Option<Ordering>
    where
        T: NumCmp<i64> + NumCmp<u64> + NumCmp<f64>,
    {
        if let Some(right) = right.as_i64() {
            left.num_cmp(right)
        } else if let Some(right) = right.as_u64() {
            left.num_cmp(right)
        } else {
            left.num_cmp(right.as_f64()?)
        }
    }

    let ordering = if let Some(value) = left.as_i64() {
        compare(value, right)
    } else if let Some(value) = left.as_u64() {
        compare(value, right)
    } else {
        left.as_f64().and_then(|value| compare(value, right))
    };
    // Another crate can enable serde_json/arbitrary_precision without enabling the
    // validator's exact arithmetic. Keep out-of-range limits in signed infinity classes.
    let rank = |number: &Number| {
        if number.as_f64().is_some() {
            0_i8
        } else if JsonNumber::as_str(number).starts_with('-') {
            -1
        } else {
            1
        }
    };
    ordering
        .unwrap_or_else(|| rank(left).cmp(&rank(right)))
        .then_with(|| JsonNumber::as_str(left).cmp(&JsonNumber::as_str(right)))
}

#[cfg(feature = "arbitrary-precision")]
fn compare_limits(left: &Number, right: &Number) -> Ordering {
    use jsonschema_value::numeric::bignum::Decimal;

    let left = left.as_str();
    let right = right.as_str();
    if left.contains(['e', 'E']) || right.contains(['e', 'E']) {
        // Normalization writes magnitudes past its expansion cap in scientific
        // form. Decimal also orders plain numbers by sign and magnitude; if its
        // exponent saturates, the canonical spelling still breaks ties.
        return Decimal::parse(left)
            .cmp(&Decimal::parse(right))
            .then_with(|| left.cmp(right));
    }

    // Canonical plain numbers have no leading integer zeros and no trailing
    // fractional zeros. For the same sign and integer width, byte order is
    // magnitude order. No BigInt or BigFraction construction is necessary.
    let left_abs = left.strip_prefix('-').unwrap_or(left);
    let right_abs = right.strip_prefix('-').unwrap_or(right);
    match (left_abs.len() != left.len(), right_abs.len() != right.len()) {
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (left_negative, _) => {
            let integer_width = |text: &str| text.find('.').unwrap_or(text.len());
            let magnitude = integer_width(left_abs)
                .cmp(&integer_width(right_abs))
                .then_with(|| left_abs.cmp(right_abs));
            if left_negative {
                magnitude.reverse()
            } else {
                magnitude
            }
        }
    }
}

/// Which end of an interval a bound sits at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Side {
    Lower,
    Upper,
}

#[cfg(test)]
mod tests {
    use super::*;

    // A total order needs exactly one of a < b, a > b, a == b for every pair.
    #[test]
    fn ordering_is_antisymmetric() {
        let bounds: Vec<BoundNumber> = ["2", "2.5", "-3", "0", "1e100"]
            .iter()
            .flat_map(|text| {
                let number: Number = text.parse().expect("number");
                [
                    BoundNumber::new(&number, true),
                    BoundNumber::new(&number, false),
                ]
            })
            .collect();
        for left in &bounds {
            for right in &bounds {
                assert_eq!(
                    left.cmp(right),
                    right.cmp(left).reverse(),
                    "{left:?} vs {right:?}"
                );
            }
        }
    }

    fn assert_numeric_order(texts: &[&str]) {
        let bounds: Vec<_> = texts
            .iter()
            .flat_map(|text| {
                let number: Number = text.parse().expect("number");
                [
                    BoundNumber::new(&number, false),
                    BoundNumber::new(&number, true),
                ]
            })
            .collect();
        for (i, left) in bounds.iter().enumerate() {
            for (j, right) in bounds.iter().enumerate() {
                assert_eq!(left.cmp(right), i.cmp(&j), "{left:?} vs {right:?}");
                assert_eq!(left == right, i == j);
            }
        }
    }

    #[test]
    fn ordering_interleaves_primitive_shapes_without_rounding_integers() {
        assert_numeric_order(&[
            "-9223372036854775808",
            "-9.9",
            "-0.5",
            "0",
            "5e-324",
            "0.5",
            "9007199254740991",
            "9007199254740992",
            "9007199254740993",
            "9223372036854775808",
            "18446744073709551615",
            "1e20",
        ]);
    }

    #[cfg(feature = "arbitrary-precision")]
    #[test]
    fn ordering_interleaves_large_integer_decimal_and_scientific_shapes() {
        let wide_fraction = format!("{}.1", "9".repeat(10_001));
        assert_numeric_order(&[
            "-1e2000000",
            "-10000000000000000000000000.1",
            "-10000000000000000000000000",
            "-9999999999999999999999999.9",
            "-1e-2000000",
            "0",
            "1e-2000000",
            "9999999999999999999999999.9",
            "10000000000000000000000000",
            "10000000000000000000000000.1",
            &wide_fraction,
            "1e2000000",
        ]);
        let from = |text: &str| BoundNumber::new(&text.parse().expect("number"), true);
        let left = from("1e2000000");
        let right = from("10e1999999");
        assert_eq!(left, right);
        assert_eq!(left.cmp(&right), Ordering::Equal);
    }
}
