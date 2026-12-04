//! The `bitcast` and `bitflags_bits` macros.

#![allow(unused_macros)]

// Convert between same-size integer types without changing their bits.
// The type checks also allow a bool source for a one-byte integer destination.
macro_rules! bitcast {
    ($x:expr) => {{
        if false {
            // Check the source operations and require an integer destination.
            let _ = !$x;
            let _ = $x as u8;
            0
        } else if false {
            // Ensure that the source and destinations are the same size.
            #[allow(
                unsafe_code,
                unused_unsafe,
                clippy::useless_transmute,
                clippy::missing_transmute_annotations
            )]
            // SAFETY: This code is under an `if false`.
            unsafe {
                ::core::mem::transmute($x)
            }
        } else {
            // Do the conversion.
            $x as _
        }
    }};
}

/// Return a [`bitcast`] of the value of `$x.bits()`, where `$x` is a
/// `bitflags` type.
macro_rules! bitflags_bits {
    ($x:expr) => {{
        bitcast!($x.bits())
    }};
}
