use std::cmp::Ordering;
use std::time::Duration;

use crate::error::ImageResult;
use crate::RgbaImage;

/// An implementation dependent iterator, reading the frames as requested
pub struct Frames<'a> {
    iterator: Box<dyn Iterator<Item = ImageResult<Frame>> + 'a>,
}

impl<'a> Frames<'a> {
    /// Creates a new `Frames` from an implementation specific iterator.
    #[must_use]
    pub fn new(iterator: Box<dyn Iterator<Item = ImageResult<Frame>> + 'a>) -> Self {
        Frames { iterator }
    }

    /// Steps through the iterator from the current frame until the end and pushes each frame into
    /// a `Vec`.
    /// If en error is encountered that error is returned instead.
    ///
    /// Note: This is equivalent to `Frames::collect::<ImageResult<Vec<Frame>>>()`
    pub fn collect_frames(self) -> ImageResult<Vec<Frame>> {
        self.collect()
    }
}

impl Iterator for Frames<'_> {
    type Item = ImageResult<Frame>;

    fn next(&mut self) -> Option<ImageResult<Frame>> {
        self.iterator.next()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.iterator.size_hint()
    }
}

/// A single animation frame
pub struct Frame {
    /// Delay between the frames in milliseconds
    delay: Delay,
    /// x offset
    left: u32,
    /// y offset
    top: u32,
    buffer: RgbaImage,
}

impl Clone for Frame {
    fn clone(&self) -> Self {
        Self {
            delay: self.delay,
            left: self.left,
            top: self.top,
            buffer: self.buffer.clone(),
        }
    }

    fn clone_from(&mut self, source: &Self) {
        self.delay = source.delay;
        self.left = source.left;
        self.top = source.top;
        self.buffer.clone_from(&source.buffer);
    }
}

/// The delay of a frame relative to the previous one.
///
/// The ratio is reduced on construction which means equality comparisons is reliable even when
/// mixing different bases. Note however that there is an upper limit to the delays that can be
/// represented exactly when using [`Self::from_saturating_duration`] which depends on the
/// granularity of the interval.
///
/// ```
/// use image::Delay;
/// let delay_10ms = Delay::from_numer_denom_ms(10, 1);
/// let delay_10000us = Delay::from_numer_denom_ms(10_000, 1_000);
///
/// assert_eq!(delay_10ms, delay_10000us);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd)]
pub struct Delay {
    ratio: Ratio,
}

impl Frame {
    /// Constructs a new frame without any delay.
    #[must_use]
    pub fn new(buffer: RgbaImage) -> Frame {
        Frame {
            delay: Delay::from_ratio(Ratio { numer: 0, denom: 1 }),
            left: 0,
            top: 0,
            buffer,
        }
    }

    /// Constructs a new frame
    #[must_use]
    pub fn from_parts(buffer: RgbaImage, left: u32, top: u32, delay: Delay) -> Frame {
        Frame {
            delay,
            left,
            top,
            buffer,
        }
    }

    /// Delay of this frame
    #[must_use]
    pub fn delay(&self) -> Delay {
        self.delay
    }

    /// Returns the image buffer
    #[must_use]
    pub fn buffer(&self) -> &RgbaImage {
        &self.buffer
    }

    /// Returns a mutable image buffer
    pub fn buffer_mut(&mut self) -> &mut RgbaImage {
        &mut self.buffer
    }

    /// Returns the image buffer
    #[must_use]
    pub fn into_buffer(self) -> RgbaImage {
        self.buffer
    }

    /// Returns the x offset
    #[must_use]
    pub fn left(&self) -> u32 {
        self.left
    }

    /// Returns the y offset
    #[must_use]
    pub fn top(&self) -> u32 {
        self.top
    }
}

impl Delay {
    /// Create a delay from a ratio of milliseconds.
    ///
    /// # Examples
    ///
    /// ```
    /// use image::Delay;
    /// let delay_10ms = Delay::from_numer_denom_ms(10, 1);
    /// ```
    #[must_use]
    pub fn from_numer_denom_ms(numerator: u32, denominator: u32) -> Self {
        Delay {
            ratio: Ratio::new(numerator, denominator),
        }
    }

    /// Convert from a duration, clamped between 0 and an implemented defined maximum.
    ///
    /// The maximum is *at least* `i32::MAX` milliseconds. It should be noted that the accuracy of
    /// the result may be relative and very large delays have a coarse resolution.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::time::Duration;
    /// use image::Delay;
    ///
    /// let duration = Duration::from_millis(20);
    /// let delay = Delay::from_saturating_duration(duration);
    /// ```
    #[must_use]
    pub fn from_saturating_duration(duration: Duration) -> Self {
        // A few notes: The largest number we can represent as a ratio is u32::MAX but we can
        // sometimes represent much smaller numbers.
        //
        // We can represent duration as `millis+a/b` (where a < b, b > 0).
        // We must thus bound b with `b·millis + (b-1) <= u32::MAX` or
        // > `0 < b <= (u32::MAX + 1)/(millis + 1)`
        // Corollary: millis <= u32::MAX

        const MILLIS_BOUND: u128 = u32::MAX as u128;

        let millis = duration.as_millis();
        if millis >= MILLIS_BOUND {
            return Self::from_numer_denom_ms(u32::MAX, 1);
        }
        let submillis = duration.subsec_nanos() % 1_000_000;

        let max_b = if millis > 0 {
            ((MILLIS_BOUND + 1) / (millis + 1)) as u32
        } else {
            MILLIS_BOUND as u32
        };
        let millis = millis as u32;

        let (a, b) = Self::closest_bounded_fraction(max_b, submillis, 1_000_000);
        Self::from_numer_denom_ms(a + b * millis, b)
    }

    /// The numerator and denominator of the delay in milliseconds.
    ///
    /// This is guaranteed to be an exact conversion if the `Delay` was previously created with the
    /// `from_numer_denom_ms` constructor.
    #[must_use]
    pub fn numer_denom_ms(self) -> (u32, u32) {
        (self.ratio.numer, self.ratio.denom)
    }

    pub(crate) fn from_ratio(ratio: Ratio) -> Self {
        Delay { ratio }
    }

    pub(crate) fn into_ratio(self) -> Ratio {
        self.ratio
    }

    /// Find the nearest fraction with a bounded denominator. Prefer the
    /// smaller denominator on ties, and prefer zero to one exactly halfway.
    fn closest_bounded_fraction(denom_bound: u32, nom: u32, denom: u32) -> (u32, u32) {
        assert!(denom_bound > 0 && nom < denom);
        if nom == 0 {
            return (0, 1);
        }

        let bound = u64::from(denom_bound);
        let (nom, denom) = (u64::from(nom), u64::from(denom));
        let (mut lower, mut upper) = ((0u64, 1u64), (1u64, 1u64));

        // The two bounds are Farey neighbors. Any fraction between them has
        // denominator at least lower.1 + upper.1. A run of mediants on one
        // side can be consumed in one step, limited by the target or bound.
        let (mut below, mut above) = (nom, denom - nom);
        while below != 0 && above != 0 && lower.1 + upper.1 <= bound {
            if below >= above {
                let steps = (below / above).min((bound - lower.1) / upper.1);
                lower = (lower.0 + steps * upper.0, lower.1 + steps * upper.1);
                below -= steps * above;
            } else {
                let steps = (above / below).min((bound - upper.1) / lower.1);
                upper = (upper.0 + steps * lower.0, upper.1 + steps * lower.1);
                above -= steps * below;
            }
        }

        let lower_error = u128::from(below) * u128::from(upper.1);
        let upper_error = u128::from(above) * u128::from(lower.1);
        let best =
            if lower_error < upper_error || (lower_error == upper_error && lower.1 <= upper.1) {
                lower
            } else {
                upper
            };
        (best.0 as u32, best.1 as u32)
    }
}

impl From<Delay> for Duration {
    fn from(delay: Delay) -> Self {
        let ratio = delay.into_ratio();
        let ms = ratio.to_integer();
        let rest = ratio.numer % ratio.denom;
        let nanos = (u64::from(rest) * 1_000_000) / u64::from(ratio.denom);
        Duration::from_millis(ms.into()) + Duration::from_nanos(nanos)
    }
}

#[inline]
const fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        (a, b) = (b, a.rem_euclid(b));
    }
    a
}

#[derive(Copy, Clone, Debug)]
pub(crate) struct Ratio {
    numer: u32,
    denom: u32,
}

impl Ratio {
    #[inline]
    pub(crate) fn new(numerator: u32, denominator: u32) -> Self {
        assert_ne!(denominator, 0);
        let divisor = gcd(numerator, denominator);
        Self {
            numer: numerator / divisor,
            denom: denominator / divisor,
        }
    }

    #[inline]
    pub(crate) fn to_integer(self) -> u32 {
        self.numer / self.denom
    }
}

impl PartialEq for Ratio {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Ratio {}

impl PartialOrd for Ratio {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Ratio {
    fn cmp(&self, other: &Self) -> Ordering {
        // The following comparison can be simplified:
        // a / b <cmp> c / d
        // We multiply both sides by `b`:
        // a <cmp> c * b / d
        // We multiply both sides by `d`:
        // a * d <cmp> c * b

        let a: u32 = self.numer;
        let b: u32 = self.denom;
        let c: u32 = other.numer;
        let d: u32 = other.denom;

        // We cast the types from `u32` to `u64` in order
        // to not overflow the multiplications.

        (u64::from(a) * u64::from(d)).cmp(&(u64::from(c) * u64::from(b)))
    }
}

#[cfg(test)]
mod tests {
    use super::{Delay, Duration, Frame, Frames, Ratio};

    #[test]
    fn frames_propagate_remaining_size_hint() {
        let mut frames = Frames::new(Box::new(
            vec![Ok(Frame::new(crate::RgbaImage::new(1, 1)))].into_iter(),
        ));
        assert_eq!(frames.size_hint(), (1, Some(1)));
        assert!(frames.next().unwrap().is_ok());
        assert_eq!(frames.size_hint(), (0, Some(0)));
    }

    #[test]
    fn duration_rounds_near_saturation_or_clamps() {
        let max = u64::from(u32::MAX);
        let below = Duration::from_millis(max - 1);
        for (nanos, expected) in [(499_999, max - 1), (500_000, max - 1), (500_001, max)] {
            assert_eq!(
                Delay::from_saturating_duration(below + Duration::from_nanos(nanos))
                    .numer_denom_ms(),
                (expected as u32, 1)
            );
        }
        for base in [max, max + 1] {
            for nanos in [0, 499_999, 500_000, 500_001, 999_999] {
                let duration = Duration::from_millis(base) + Duration::from_nanos(nanos);
                assert_eq!(
                    Delay::from_saturating_duration(duration).numer_denom_ms(),
                    (u32::MAX, 1)
                );
            }
        }
    }

    #[test]
    fn bounded_fraction_matches_exhaustive_search() {
        for target_den in 1..=30u32 {
            for target_num in 0..target_den {
                for bound in 1..=20u32 {
                    let (mut best_num, mut best_den) = (0, 1);
                    let mut best_error = target_num;
                    for den in 1..=bound {
                        for num in 0..=den {
                            let error = (num * target_den).abs_diff(target_num * den);
                            if error * best_den < best_error * den {
                                (best_num, best_den, best_error) = (num, den, error);
                            }
                        }
                    }
                    assert_eq!(
                        Delay::closest_bounded_fraction(bound, target_num, target_den),
                        (best_num, best_den),
                        "fraction {target_num}/{target_den} with denominator <= {bound}"
                    );
                }
            }
        }
    }

    #[test]
    fn duration_precision_and_bounded_approximation() {
        for nanos in [1, 16_666_667, 33_333_333] {
            let duration = Duration::from_nanos(nanos);
            assert_eq!(
                Duration::from(Delay::from_saturating_duration(duration)),
                duration
            );
        }

        assert_eq!(
            Delay::from_saturating_duration(Duration::from_secs(10) + Duration::from_nanos(1))
                .numer_denom_ms(),
            (10_000, 1)
        );
    }

    #[test]
    fn simple() {
        let second = Delay::from_numer_denom_ms(1000, 1);
        assert_eq!(Duration::from(second), Duration::from_secs(1));
    }

    #[test]
    fn fps_30() {
        let thirtieth = Delay::from_numer_denom_ms(1000, 30);
        let duration = Duration::from(thirtieth);
        assert_eq!(duration.as_secs(), 0);
        assert_eq!(duration.subsec_millis(), 33);
        assert_eq!(duration.subsec_nanos(), 33_333_333);
    }

    #[test]
    fn duration_outlier() {
        let oob = Duration::from_secs(0xFFFF_FFFF);
        let delay = Delay::from_saturating_duration(oob);
        assert_eq!(delay.numer_denom_ms(), (0xFFFF_FFFF, 1));
    }

    #[test]
    fn duration_approx() {
        let oob = Duration::from_millis(0xFFFF_FFFF) + Duration::from_micros(1);
        let delay = Delay::from_saturating_duration(oob);
        assert_eq!(delay.numer_denom_ms(), (0xFFFF_FFFF, 1));

        let inbounds = Duration::from_millis(0xFFFF_FFFF) - Duration::from_micros(1);
        let delay = Delay::from_saturating_duration(inbounds);
        assert_eq!(delay.numer_denom_ms(), (0xFFFF_FFFF, 1));

        let fine =
            Duration::from_millis(0xFFFF_FFFF / 1000) + Duration::from_micros(0xFFFF_FFFF % 1000);
        let delay = Delay::from_saturating_duration(fine);
        // Funnily, 0xFFFF_FFFF is divisble by 5, thus we compare with a `Ratio`.
        assert_eq!(delay.into_ratio(), Ratio::new(0xFFFF_FFFF, 1000));
    }

    #[test]
    fn precise() {
        // The ratio has only 32 bits in the numerator, too imprecise to get more than 11 digits
        // correct. But it may be expressed as 1_000_000/3 instead.
        let exceed = Duration::from_secs(333) + Duration::from_nanos(333_333_333);
        let delay = Delay::from_saturating_duration(exceed);
        assert_eq!(Duration::from(delay), exceed);
    }

    #[test]
    fn small() {
        // Not quite a delay of `1 ms`.
        let delay = Delay::from_numer_denom_ms(1 << 16, (1 << 16) + 1);
        let duration = Duration::from(delay);
        assert_eq!(duration.as_millis(), 0);
        // Not precisely the original but should be smaller than 0.
        let delay = Delay::from_saturating_duration(duration);
        assert_eq!(delay.into_ratio().to_integer(), 0);
    }
}
