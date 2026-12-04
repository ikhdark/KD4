//! `Timespec` and related types, which are used by multiple public API
//! modules.

#![allow(dead_code)]

use core::num::TryFromIntError;
use core::ops::{Add, AddAssign, Neg, Sub, SubAssign};
use core::time::Duration;

use crate::backend::c;
#[allow(unused)]
use crate::ffi;
#[cfg(not(fix_y2038))]
use core::ptr::null;

/// `struct timespec`—A quantity of time in seconds plus nanoseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
#[repr(C)]
pub struct Timespec {
    /// Seconds.
    pub tv_sec: Secs,

    /// Nanoseconds. A normalized value is in `0..1_000_000_000`.
    ///
    /// When passed to [`rustix::fs::utimensat`], this field may instead be
    /// assigned the values [`UTIME_NOW`] or [`UTIME_OMIT`].
    ///
    /// [`UTIME_NOW`]: crate::fs::UTIME_NOW
    /// [`UTIME_OMIT`]: crate::fs::UTIME_OMIT
    /// [`rustix::fs::utimensat`]: crate::fs::utimensat
    pub tv_nsec: Nsecs,
}

/// A type for the `tv_sec` field of [`Timespec`].
pub type Secs = i64;

/// A type for the `tv_nsec` field of [`Timespec`].
#[cfg(any(
    fix_y2038,
    linux_raw,
    all(libc, target_arch = "x86_64", target_pointer_width = "32")
))]
pub type Nsecs = i64;

/// A type for the `tv_nsec` field of [`Timespec`].
#[cfg(all(
    not(fix_y2038),
    libc,
    not(all(target_arch = "x86_64", target_pointer_width = "32"))
))]
pub type Nsecs = ffi::c_long;

impl Timespec {
    /// Checked `Timespec` addition. Returns `None` if overflow occurred.
    ///
    /// # Panics
    ///
    /// If `0 <= .tv_nsec < 1_000_000_000` doesn't hold, this function may
    /// panic or return unexpected results.
    ///
    /// # Example
    ///
    /// ```
    /// use rustix::event::Timespec;
    ///
    /// assert_eq!(
    ///     Timespec {
    ///         tv_sec: 1,
    ///         tv_nsec: 2
    ///     }
    ///     .checked_add(Timespec {
    ///         tv_sec: 30,
    ///         tv_nsec: 40
    ///     }),
    ///     Some(Timespec {
    ///         tv_sec: 31,
    ///         tv_nsec: 42
    ///     })
    /// );
    /// assert_eq!(
    ///     Timespec {
    ///         tv_sec: 0,
    ///         tv_nsec: 999_999_999
    ///     }
    ///     .checked_add(Timespec {
    ///         tv_sec: 0,
    ///         tv_nsec: 2
    ///     }),
    ///     Some(Timespec {
    ///         tv_sec: 1,
    ///         tv_nsec: 1
    ///     })
    /// );
    /// assert_eq!(
    ///     Timespec {
    ///         tv_sec: i64::MAX,
    ///         tv_nsec: 999_999_999
    ///     }
    ///     .checked_add(Timespec {
    ///         tv_sec: 0,
    ///         tv_nsec: 1
    ///     }),
    ///     None
    /// );
    /// ```
    pub const fn checked_add(self, rhs: Self) -> Option<Self> {
        let mut tv_nsec = self.tv_nsec + rhs.tv_nsec;
        let mut tv_sec = self.tv_sec as i128 + rhs.tv_sec as i128;
        if tv_nsec >= 1_000_000_000 {
            tv_nsec -= 1_000_000_000;
            tv_sec += 1;
        }
        Self::from_wide_seconds(tv_sec, tv_nsec)
    }

    /// Checked `Timespec` subtraction. Returns `None` if overflow occurred.
    ///
    /// # Panics
    ///
    /// If `0 <= .tv_nsec < 1_000_000_000` doesn't hold, this function may
    /// panic or return unexpected results.
    ///
    /// # Example
    ///
    /// ```
    /// use rustix::event::Timespec;
    ///
    /// assert_eq!(
    ///     Timespec {
    ///         tv_sec: 31,
    ///         tv_nsec: 42
    ///     }
    ///     .checked_sub(Timespec {
    ///         tv_sec: 30,
    ///         tv_nsec: 40
    ///     }),
    ///     Some(Timespec {
    ///         tv_sec: 1,
    ///         tv_nsec: 2
    ///     })
    /// );
    /// assert_eq!(
    ///     Timespec {
    ///         tv_sec: 1,
    ///         tv_nsec: 1
    ///     }
    ///     .checked_sub(Timespec {
    ///         tv_sec: 0,
    ///         tv_nsec: 2
    ///     }),
    ///     Some(Timespec {
    ///         tv_sec: 0,
    ///         tv_nsec: 999_999_999
    ///     })
    /// );
    /// assert_eq!(
    ///     Timespec {
    ///         tv_sec: i64::MIN,
    ///         tv_nsec: 0
    ///     }
    ///     .checked_sub(Timespec {
    ///         tv_sec: 0,
    ///         tv_nsec: 1
    ///     }),
    ///     None
    /// );
    /// ```
    pub const fn checked_sub(self, rhs: Self) -> Option<Self> {
        let mut tv_nsec = self.tv_nsec - rhs.tv_nsec;
        let mut tv_sec = self.tv_sec as i128 - rhs.tv_sec as i128;
        if tv_nsec < 0 {
            tv_nsec += 1_000_000_000;
            tv_sec -= 1;
        }
        Self::from_wide_seconds(tv_sec, tv_nsec)
    }

    // The carry or borrow can bring a seconds sum or difference back into range.
    const fn from_wide_seconds(tv_sec: i128, tv_nsec: Nsecs) -> Option<Self> {
        if tv_sec < Secs::MIN as i128 || tv_sec > Secs::MAX as i128 {
            None
        } else {
            Some(Self {
                tv_sec: tv_sec as Secs,
                tv_nsec,
            })
        }
    }

    /// Convert from `Timespec` to `c::c_int` milliseconds, rounded up.
    pub(crate) fn as_c_int_millis(&self) -> Option<c::c_int> {
        let secs = self.tv_sec;
        if secs < 0 {
            return None;
        }
        secs.checked_mul(1000)
            .and_then(|millis| {
                // Add the nanoseconds, converted to milliseconds, rounding up.
                // With Rust 1.73.0 this can use `div_ceil`.
                millis.checked_add((i64::from(self.tv_nsec) + 999_999) / 1_000_000)
            })
            .and_then(|millis| c::c_int::try_from(millis).ok())
    }

    /// Convert `Timespec` to seconds and microseconds, rounding up fractional
    /// microseconds and carrying any overflow into seconds.
    #[inline]
    pub(crate) fn to_sec_usec(&self) -> Option<(Secs, u32)> {
        let mut sec = self.tv_sec;
        let mut usec = (self.tv_nsec + 999) / 1000;
        if usec >= 1_000_000 {
            sec = sec.checked_add(1)?;
            usec -= 1_000_000;
        }
        Some((sec, usec as u32))
    }

    /// Convert from `Timespec` to `c::timeval`, rounding up fractional
    /// microseconds and carrying any overflow into seconds.
    #[cfg(all(any(libc, target_os = "wasi"), not(windows)))]
    pub(crate) fn to_timeval(&self) -> crate::io::Result<c::timeval> {
        let (sec, usec) = self.to_sec_usec().ok_or(crate::io::Errno::INVAL)?;
        Ok(c::timeval {
            tv_sec: sec.try_into().map_err(|_| crate::io::Errno::INVAL)?,
            tv_usec: usec as _,
        })
    }

    /// Convert from `Timespec` to `c::TIMEVAL`, rounding up fractional
    /// microseconds and carrying any overflow into seconds.
    #[cfg(windows)]
    pub(crate) fn to_timeval(&self) -> crate::io::Result<c::TIMEVAL> {
        let (sec, usec) = self.to_sec_usec().ok_or(crate::io::Errno::OPNOTSUPP)?;
        Ok(c::TIMEVAL {
            tv_sec: sec.try_into().map_err(|_| crate::io::Errno::OPNOTSUPP)?,
            tv_usec: usec as _,
        })
    }
}

/// Converts a normalized, nonnegative timestamp to a duration. Filesystem
/// timestamp sentinels are not normalized values and must not be passed here.
impl TryFrom<Timespec> for Duration {
    type Error = TryFromIntError;

    fn try_from(ts: Timespec) -> Result<Self, Self::Error> {
        Ok(Self::new(ts.tv_sec.try_into()?, ts.tv_nsec as _))
    }
}

impl TryFrom<Duration> for Timespec {
    type Error = TryFromIntError;

    fn try_from(dur: Duration) -> Result<Self, Self::Error> {
        Ok(Self {
            tv_sec: dur.as_secs().try_into()?,
            tv_nsec: dur.subsec_nanos() as _,
        })
    }
}

impl Add for Timespec {
    type Output = Self;

    fn add(self, rhs: Self) -> Self {
        self.checked_add(rhs)
            .expect("overflow when adding timespecs")
    }
}

impl AddAssign for Timespec {
    fn add_assign(&mut self, rhs: Self) {
        *self = *self + rhs;
    }
}

impl Sub for Timespec {
    type Output = Self;

    fn sub(self, rhs: Self) -> Self {
        self.checked_sub(rhs)
            .expect("overflow when subtracting timespecs")
    }
}

impl SubAssign for Timespec {
    fn sub_assign(&mut self, rhs: Self) {
        *self = *self - rhs;
    }
}

impl Neg for Timespec {
    type Output = Self;

    fn neg(self) -> Self {
        Self::default() - self
    }
}

/// On 32-bit glibc platforms, `timespec` has anonymous padding fields, which
/// Rust doesn't support yet (see `unnamed_fields`), so we define our own
/// struct with explicit padding, with bidirectional `From` impls.
#[cfg(fix_y2038)]
#[repr(C)]
#[derive(Debug, Clone)]
pub(crate) struct LibcTimespec {
    pub(crate) tv_sec: Secs,

    #[cfg(target_endian = "big")]
    padding: core::mem::MaybeUninit<u32>,

    pub(crate) tv_nsec: i32,

    #[cfg(target_endian = "little")]
    padding: core::mem::MaybeUninit<u32>,
}

#[cfg(fix_y2038)]
impl From<LibcTimespec> for Timespec {
    #[inline]
    fn from(t: LibcTimespec) -> Self {
        Self {
            tv_sec: t.tv_sec,
            tv_nsec: t.tv_nsec as _,
        }
    }
}

#[cfg(fix_y2038)]
impl From<Timespec> for LibcTimespec {
    #[inline]
    fn from(t: Timespec) -> Self {
        Self {
            tv_sec: t.tv_sec,
            // Keep unrepresentable values invalid for the receiving syscall.
            // The ordinary nanosecond range and both UTIME_* sentinels fit in i32.
            tv_nsec: i32::try_from(t.tv_nsec).unwrap_or(-1),
            padding: core::mem::MaybeUninit::uninit(),
        }
    }
}
#[cfg(all(test, fix_y2038))]
#[test]
fn time64_narrowing_keeps_out_of_range_nanoseconds_invalid() {
    for nsec in [0, 999_999_999, 1_073_741_822, 1_073_741_823] {
        assert_eq!(LibcTimespec::from(Timespec { tv_sec: 1, tv_nsec: nsec }).tv_nsec, nsec as i32);
    }
    for nsec in [4_294_967_296, -4_294_967_296, 5_368_709_118, 5_368_709_119] {
        assert_eq!(LibcTimespec::from(Timespec { tv_sec: 1, tv_nsec: nsec }).tv_nsec, -1);
    }
}


#[cfg(not(fix_y2038))]
pub(crate) fn as_libc_timespec_ptr(timespec: &Timespec) -> *const c::timespec {
    #[cfg(test)]
    {
        static_assertions::assert_eq_size!(Timespec, c::timespec);
    }
    crate::utils::as_ptr(timespec).cast::<c::timespec>()
}

#[cfg(not(fix_y2038))]
pub(crate) fn as_libc_timespec_mut_ptr(
    timespec: &mut core::mem::MaybeUninit<Timespec>,
) -> *mut c::timespec {
    #[cfg(test)]
    {
        static_assertions::assert_eq_size!(Timespec, c::timespec);
    }
    timespec.as_mut_ptr().cast::<c::timespec>()
}

#[cfg(not(fix_y2038))]
pub(crate) fn option_as_libc_timespec_ptr(timespec: Option<&Timespec>) -> *const c::timespec {
    match timespec {
        None => null(),
        Some(timespec) => as_libc_timespec_ptr(timespec),
    }
}

/// As described [here], Apple platforms may return a negative nanoseconds
/// value in some cases; adjust it so that nanoseconds is always in
/// `0..1_000_000_000`.
///
/// [here]: https://github.com/rust-lang/rust/issues/108277#issuecomment-1787057158
#[cfg(apple)]
#[inline]
pub(crate) fn fix_negative_nsecs(
    mut secs: c::time_t,
    mut nsecs: c::c_long,
) -> (c::time_t, c::c_long) {
    #[cold]
    fn adjust(secs: &mut c::time_t, nsecs: c::c_long) -> c::c_long {
        assert!(nsecs >= -1_000_000_000);
        assert!(*secs <= 0);
        assert!(*secs > c::time_t::MIN);
        *secs -= 1;
        nsecs + 1_000_000_000
    }

    if nsecs < 0 {
        nsecs = adjust(&mut secs, nsecs);
    }
    (secs, nsecs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(apple)]
    #[test]
    fn test_negative_timestamps() {
        for ((secs, nsecs), expected) in [
            ((0, -1), (-1, 999_999_999)),
            ((0, -999_999_999), (-1, 1)),
            ((-59, -900_000_000), (-60, 100_000_000)),
            ((-1, 999_999_999), (-1, 999_999_999)),
            ((c::time_t::MIN + 1, -1), (c::time_t::MIN, 999_999_999)),
        ] {
            let normalized = fix_negative_nsecs(secs, nsecs);
            assert_eq!(normalized, expected);
            assert_eq!(fix_negative_nsecs(normalized.0, normalized.1), expected);
        }
    }

    #[cfg(apple)]
    #[test]
    #[should_panic]
    fn test_negative_timestamp_underflow() {
        fix_negative_nsecs(c::time_t::MIN, -1);
    }

    const fn ts(tv_sec: Secs, tv_nsec: Nsecs) -> Timespec {
        Timespec { tv_sec, tv_nsec }
    }

    #[test]
    fn checked_arithmetic_at_extremes() {
        const N: i128 = 1_000_000_000;
        let seconds = [
            Secs::MIN,
            Secs::MIN + 1,
            -2,
            -1,
            0,
            1,
            2,
            Secs::MAX - 1,
            Secs::MAX,
        ];
        let nanos = [0, 1, 499_999_999, 500_000_000, 999_999_998, 999_999_999];

        let total = |t: Timespec| t.tv_sec as i128 * N + t.tv_nsec as i128;
        let normalized = |value: i128| {
            let sec = value.div_euclid(N);
            Secs::try_from(sec)
                .ok()
                .map(|sec| ts(sec, value.rem_euclid(N) as Nsecs))
        };

        for a_s in seconds {
            for a_ns in nanos {
                let a = ts(a_s, a_ns);
                for b_s in seconds {
                    for b_ns in nanos {
                        let b = ts(b_s, b_ns);
                        assert_eq!(
                            a.checked_add(b),
                            normalized(total(a) + total(b)),
                            "{a:?} + {b:?}"
                        );
                        assert_eq!(
                            a.checked_sub(b),
                            normalized(total(a) - total(b)),
                            "{a:?} - {b:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn overflow_boundary_add_operators() {
        const ADD: Option<Timespec> = ts(Secs::MIN, 999_999_999).checked_add(ts(-1, 1));
        assert_eq!(ADD, Some(ts(Secs::MIN, 0)));

        let mut a = ts(Secs::MIN, 999_999_999);
        assert_eq!(a + ts(-1, 1), ts(Secs::MIN, 0));
        a += ts(-1, 1);
        assert_eq!(a, ts(Secs::MIN, 0));
    }

    #[test]
    fn overflow_boundary_sub_operators() {
        const SUB: Option<Timespec> = ts(Secs::MAX, 0).checked_sub(ts(-1, 1));
        assert_eq!(SUB, Some(ts(Secs::MAX, 999_999_999)));

        let mut b = ts(Secs::MAX, 0);
        assert_eq!(b - ts(-1, 1), ts(Secs::MAX, 999_999_999));
        b -= ts(-1, 1);
        assert_eq!(b, ts(Secs::MAX, 999_999_999));
        assert_eq!(-ts(Secs::MIN, 1), ts(Secs::MAX, 999_999_999));
    }

    #[test]
    #[should_panic]
    fn negation_overflows_at_exact_minimum() {
        let _ = -ts(Secs::MIN, 0);
    }

    #[test]
    fn test_sizes() {
        static_assertions::assert_eq_size!(Secs, u64);
        static_assertions::const_assert!(
            core::mem::size_of::<Timespec>() >= core::mem::size_of::<(u64, u32)>()
        );
        static_assertions::const_assert!(core::mem::size_of::<Nsecs>() >= 4);

        let mut t = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };

        // `tv_nsec` needs to be able to hold nanoseconds up to a second.
        t.tv_nsec = 999_999_999_u32 as _;
        assert_eq!(t.tv_nsec as u64, 999_999_999_u64);

        // `tv_sec` needs to be able to hold more than 32-bits of seconds.
        t.tv_sec = 0x1_0000_0000_u64 as _;
        assert_eq!(t.tv_sec as u64, 0x1_0000_0000_u64);
    }

    #[cfg(any(libc, target_os = "wasi", windows))]
    #[test]
    fn test_to_timeval() {
        let ts = Timespec {
            tv_sec: 4,
            tv_nsec: 999_999_500,
        };
        let tv = ts.to_timeval().unwrap();
        assert_eq!(tv.tv_sec, 5);
        assert_eq!(tv.tv_usec, 0);

        let ts2 = Timespec {
            tv_sec: 2,
            tv_nsec: 500_000_000,
        };
        let tv2 = ts2.to_timeval().unwrap();
        assert_eq!(tv2.tv_sec, 2);
        assert_eq!(tv2.tv_usec, 500_000);
    }

    // Test that our workarounds are needed.
    #[cfg(fix_y2038)]
    #[test]
    #[allow(deprecated)]
    fn test_fix_y2038() {
        static_assertions::assert_eq_size!(libc::time_t, u32);
    }

    // Test that our workarounds are not needed.
    #[cfg(not(fix_y2038))]
    #[test]
    fn timespec_layouts() {
        use crate::backend::c;
        check_renamed_struct!(Timespec, timespec, tv_sec, tv_nsec);
    }

    // Test that `Timespec` matches Linux's `__kernel_timespec`.
    #[cfg(linux_raw_dep)]
    #[test]
    fn test_against_kernel_timespec() {
        static_assertions::assert_eq_size!(Timespec, linux_raw_sys::general::__kernel_timespec);
        static_assertions::assert_eq_align!(Timespec, linux_raw_sys::general::__kernel_timespec);
        assert_eq!(
            memoffset::span_of!(Timespec, tv_sec),
            memoffset::span_of!(linux_raw_sys::general::__kernel_timespec, tv_sec)
        );
        assert_eq!(
            memoffset::span_of!(Timespec, tv_nsec),
            memoffset::span_of!(linux_raw_sys::general::__kernel_timespec, tv_nsec)
        );
    }
}
