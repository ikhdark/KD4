// Adapted from https://github.com/Alexhuszagh/rust-lexical.

//! Utilities to calculate exponents.

/// Clamp the combined exponent and digit offset, after any cancellation.
#[inline]
fn clamp_exponent(exponent: i128) -> i32 {
    exponent.clamp(i128::from(i32::MIN), i128::from(i32::MAX)) as i32
}

// EXPONENT CALCULATION

// Calculate the scientific notation exponent without overflow.
//
// For example, 0.1 would be -1, and 10 would be 1 in base 10.
#[inline]
pub(crate) fn scientific_exponent(
    exponent: i32,
    integer_digits: usize,
    fraction_start: usize,
) -> i32 {
    let shift = if integer_digits == 0 {
        -(fraction_start as i128) - 1
    } else {
        integer_digits as i128 - 1
    };
    clamp_exponent(i128::from(exponent) + shift)
}

// Calculate the mantissa exponent without overflow.
//
// Remove the number of digits that contributed to the mantissa past
// the dot, and add the number of truncated digits from the mantissa,
// to calculate the scaling factor for the mantissa from a raw exponent.
#[inline]
pub(crate) fn mantissa_exponent(exponent: i32, fraction_digits: usize, truncated: usize) -> i32 {
    clamp_exponent(i128::from(exponent) + truncated as i128 - fraction_digits as i128)
}

#[cfg(test)]
mod tests {
    use super::{mantissa_exponent, scientific_exponent};

    #[test]
    fn exponent_offsets_cancel_before_clamping() {
        let max = i32::MAX as usize;
        assert_eq!(mantissa_exponent(i32::MAX, max + 1, 0), -1);
        assert_eq!(mantissa_exponent(i32::MIN, 0, max + 1), 0);
        assert_eq!(scientific_exponent(-i32::MAX, max + 2, 0), 1);
        assert_eq!(scientific_exponent(i32::MAX, 0, max + 1), -2);

        assert_eq!(mantissa_exponent(i32::MAX, 0, usize::MAX), i32::MAX);
        assert_eq!(mantissa_exponent(i32::MIN, usize::MAX, 0), i32::MIN);
        assert_eq!(mantissa_exponent(17, usize::MAX, usize::MAX), 17);
        assert_eq!(scientific_exponent(i32::MAX, usize::MAX, 0), i32::MAX);
        assert_eq!(scientific_exponent(i32::MIN, 0, usize::MAX), i32::MIN);
    }
}
