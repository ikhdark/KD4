use core::hash::Hash;
cfg_if::cfg_if! {
    if #[cfg(any(
        all(any(target_arch = "x86", target_arch = "x86_64"), target_feature = "aes", not(miri)),
        all(target_arch = "aarch64", target_feature = "aes", not(miri)),
        all(feature = "nightly-arm-aes", target_arch = "arm", target_feature = "aes", not(miri)),
    ))] {
        use crate::aes_hash::*;
    } else {
        use crate::fallback_hash::*;
    }
}
cfg_if::cfg_if! {
    if #[cfg(feature = "std")] {
        extern crate std as alloc;
    } else {
        extern crate alloc;
    }
}

#[cfg(feature = "atomic-polyfill")]
use portable_atomic as atomic;
#[cfg(not(feature = "atomic-polyfill"))]
use core::sync::atomic;

use alloc::boxed::Box;
use atomic::{AtomicUsize, Ordering};
use once_cell::race::OnceBox;
use core::fmt;
use core::hash::BuildHasher;
use core::hash::Hasher;

pub(crate) const PI: [u64; 4] = [
    0x243f_6a88_85a3_08d3,
    0x1319_8a2e_0370_7344,
    0xa409_3822_299f_31d0,
    0x082e_fa98_ec4e_6c89,
];

#[cfg(all(not(feature = "compile-time-rng"), any(not(feature = "runtime-rng"), fuzzing)))]
const PI2: [u64; 4] = [
    0x4528_21e6_38d0_1377,
    0xbe54_66cf_34e9_0c6c,
    0xc0ac_29b7_c97c_50dd,
    0x3f84_d5b5_b547_0917,
];

cfg_if::cfg_if! {
    if #[cfg(all(feature = "compile-time-rng", any(test, fuzzing)))] {
        #[inline]
        fn get_fixed_seeds() -> &'static [[u64; 4]; 2] {
            use const_random::const_random;

            const RAND: [[u64; 4]; 2] = [
                [
                    const_random!(u64),
                    const_random!(u64),
                    const_random!(u64),
                    const_random!(u64),
                ], [
                    const_random!(u64),
                    const_random!(u64),
                    const_random!(u64),
                    const_random!(u64),
                ]
            ];
            &RAND
        }
    } else if #[cfg(all(feature = "runtime-rng", not(fuzzing)))] {
        #[inline]
        fn get_fixed_seeds() -> &'static [[u64; 4]; 2] {
            use crate::convert::Convert;

            static SEEDS: OnceBox<[[u64; 4]; 2]> = OnceBox::new();

            SEEDS.get_or_init(|| {
                let mut result: [u8; 64] = [0; 64];
                getrandom::fill(&mut result).expect("getrandom::fill() failed.");
                Box::new(result.convert())
            })
        }
    } else if #[cfg(feature = "compile-time-rng")] {
        #[inline]
        fn get_fixed_seeds() -> &'static [[u64; 4]; 2] {
            use const_random::const_random;

            const RAND: [[u64; 4]; 2] = [
                [
                    const_random!(u64),
                    const_random!(u64),
                    const_random!(u64),
                    const_random!(u64),
                ], [
                    const_random!(u64),
                    const_random!(u64),
                    const_random!(u64),
                    const_random!(u64),
                ]
            ];
            &RAND
        }
    } else {
        #[inline]
        fn get_fixed_seeds() -> &'static [[u64; 4]; 2] {
            &[PI, PI2]
        }
    }
}

/// A supplier of Randomness used for different hashers.
/// See [set_random_source].
///
/// The default source advances a shared counter by the persistent source
/// object's address. RandomState mixes that variation with operating-system
/// seeds under `runtime-rng`, embedded seeds under `compile-time-rng`, or
/// public constants if neither feature is enabled. Counter/address variation
/// alone is not a substitute for secret randomness.
pub trait RandomSource {
    fn gen_hasher_seed(&self) -> usize;
}

struct DefaultRandomSource {
    counter: AtomicUsize,
}

impl DefaultRandomSource {
    #[cfg(not(all(target_arch = "arm", target_os = "none")))]
    fn new() -> DefaultRandomSource {
        DefaultRandomSource {
            counter: AtomicUsize::new(&PI as *const _ as usize),
        }
    }

    #[cfg(all(target_arch = "arm", target_os = "none"))]
    const fn default() -> DefaultRandomSource {
        DefaultRandomSource {
            counter: AtomicUsize::new(PI[3] as usize),
        }
    }
}

impl RandomSource for DefaultRandomSource {
    fn gen_hasher_seed(&self) -> usize {
        self.counter.fetch_add(self as *const _ as usize, Ordering::Relaxed)
    }
}

#[cfg(all(target_arch = "arm", target_os = "none"))]
fn get_src() -> &'static dyn RandomSource {
    static SOURCE: DefaultRandomSource = DefaultRandomSource::default();
    &SOURCE
}

#[cfg(not(all(target_arch = "arm", target_os = "none")))]
enum SeedSource {
    Default(DefaultRandomSource),
    Custom(Box<dyn RandomSource + Send + Sync>),
}

#[cfg(not(all(target_arch = "arm", target_os = "none")))]
impl SeedSource {
    fn set(cell: &OnceBox<Self>, source: impl RandomSource + Send + Sync + 'static) -> Result<(), bool> {
        cell.set(Box::new(Self::Custom(Box::new(source))))
            .map_err(|_| matches!(cell.get(), Some(Self::Custom(_))))
    }

    fn get(cell: &OnceBox<Self>) -> &dyn RandomSource {
        match cell.get_or_init(|| Box::new(Self::Default(DefaultRandomSource::new()))) {
            Self::Default(source) => source,
            Self::Custom(source) => source.as_ref(),
        }
    }
}

#[cfg(not(all(target_arch = "arm", target_os = "none")))]
static RAND_SOURCE: OnceBox<SeedSource> = OnceBox::new();

/// Installs the custom per-state source before a constructor first uses the
/// default source. Returns `Err(true)` if a custom source was already installed
/// or `Err(false)` if the default source was already initialized.
#[cfg(not(all(target_arch = "arm", target_os = "none")))]
pub fn set_random_source(source: impl RandomSource + Send + Sync + 'static) -> Result<(), bool> {
    SeedSource::set(&RAND_SOURCE, source)
}

#[cfg(not(all(target_arch = "arm", target_os = "none")))]
fn get_src() -> &'static dyn RandomSource {
    SeedSource::get(&RAND_SOURCE)
}

/// Provides a [Hasher] factory. This is typically used (e.g. by [HashMap]) to create
/// [AHasher]s in order to hash the keys of the map. See `build_hasher` below.
///
/// [build_hasher]: ahash::
/// [Hasher]: std::hash::Hasher
/// [BuildHasher]: std::hash::BuildHasher
/// [HashMap]: std::collections::HashMap
///
/// There are multiple constructors each is documented in more detail below:
///
/// | Constructor   | Dynamically random? | Seed |
/// |---------------|---------------------|------|
/// |`new`          | Each instance unique|_[RandomSource]_|
/// |`generate_with`| Each instance unique|`u64` x 4 + [RandomSource]|
/// |`with_seed`    | Fixed per process   |`usize` + static random number|
/// |`with_seeds`   | Fixed               |`u64` x 4|
///
#[derive(Clone)]
pub struct RandomState {
    pub(crate) k0: u64,
    pub(crate) k1: u64,
    pub(crate) k2: u64,
    pub(crate) k3: u64,
}

impl fmt::Debug for RandomState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad("RandomState { .. }")
    }
}

impl RandomState {
    /// Create a new `RandomState` `BuildHasher` using random keys.
    ///
    /// Each instance will have a unique set of keys derived from [RandomSource].
    ///
    #[inline]
    pub fn new() -> RandomState {
        let src = get_src();
        let fixed = get_fixed_seeds();
        Self::from_keys(&fixed[0], &fixed[1], src.gen_hasher_seed())
    }

    /// Creates a state by mixing the four supplied words with the process's
    /// fixed seeds and a value from the persistent random source. Unlike
    /// [Self::with_seeds], repeated calls normally produce different states.
    /// Fixed or repeated input words cannot compensate for a predictable
    /// process seed when hashing adversarial keys.
    #[inline]
    pub fn generate_with(k0: u64, k1: u64, k2: u64, k3: u64) -> RandomState {
        let src = get_src();
        let fixed = get_fixed_seeds();
        RandomState::from_keys(&fixed[0], &[k0, k1, k2, k3], src.gen_hasher_seed())
    }

    fn from_keys(a: &[u64; 4], b: &[u64; 4], c: usize) -> RandomState {
        let &[k0, k1, k2, k3] = a;
        let mut hasher = AHasher::from_random_state(&RandomState { k0, k1, k2, k3 });
        hasher.write_usize(c);
        let mix = |l: u64, r: u64| {
            let mut h = hasher.clone();
            h.write_u64(l);
            h.write_u64(r);
            h.finish()
        };
        RandomState {
            k0: mix(b[0], b[2]),
            k1: mix(b[1], b[3]),
            k2: mix(b[2], b[1]),
            k3: mix(b[3], b[0]),
        }
    }

    /// Internal. Used by Default.
    #[inline]
    pub(crate) fn with_fixed_keys() -> RandomState {
        let [k0, k1, k2, k3] = get_fixed_seeds()[0];
        RandomState { k0, k1, k2, k3 }
    }

    /// Build a `RandomState` from a single key. The provided key does not need to be of high quality,
    /// but all `RandomState`s created from the same key will produce identical hashers.
    /// (In contrast to `generate_with` above)
    ///
    /// This allows for explicitly setting the seed to be used.
    ///
    /// Note: This method does not require the provided seed to be strong.
    #[inline]
    pub fn with_seed(key: usize) -> RandomState {
        let fixed = get_fixed_seeds();
        RandomState::from_keys(&fixed[0], &fixed[1], key)
    }

    /// Creates a deterministic state from four seed words. At least one word
    /// must be unpredictable when hashing untrusted keys. Zero and repeated
    /// words are allowed, but cannot add entropy. Output is not stable across
    /// versions or architectures.
    #[inline]
    pub const fn with_seeds(k0: u64, k1: u64, k2: u64, k3: u64) -> RandomState {
        let [k0, k1, k2, k3] = expand_seeds([k0, k1, k2, k3]);
        RandomState { k0, k1, k2, k3 }
    }

    /// Calculates the hash of a single value using this build hasher.
    /// For example:
    #[cfg_attr(
        feature = "std",
        doc = r##" # Examples
```
    use std::hash::BuildHasher;
    use ahash::RandomState;

    let hash_builder = RandomState::new();
    let hash = hash_builder.hash_one("Some Data");
```
    "##
    )]
    /// This is similar to:
    #[cfg_attr(
        feature = "std",
        doc = r##" # Examples
```
    use std::hash::{BuildHasher, Hash, Hasher};
    use ahash::RandomState;

    let hash_builder = RandomState::new();
    let mut hasher = hash_builder.build_hasher();
    "Some Data".hash(&mut hasher);
    let hash = hasher.finish();
```
    "##
    )]
    /// This is intended as a convenience for code which *consumes* hashes, such
    /// as the implementation of a hash table or in unit tests that check
    /// whether a custom [`Hash`] implementation behaves as expected.
    ///
    /// This must not be used in any code which *creates* hashes, such as in an
    /// implementation of [`Hash`].  The way to create a combined hash of
    /// multiple values is to call [`Hash::hash`] multiple times using the same
    /// [`Hasher`], not to call this method repeatedly and combine the results.
    #[inline]
    pub fn hash_one<T: Hash>(&self, x: T) -> u64
    where
        Self: Sized,
    {
        BuildHasher::hash_one(self, x)
    }
}

/// Creates an instance of RandomState using keys obtained from the random number generator.
/// Each instance created in this way will have a unique set of keys. (But the resulting instance
/// can be used to create many hashers each or which will have the same keys.)
///
/// This is the same as [RandomState::new()]
///
/// This impl is available with `runtime-rng` (the default), `compile-time-rng`,
/// or the explicit `no-rng` mode. Without one of those features, use a
/// [RandomState] constructor instead.
#[cfg(any(feature = "compile-time-rng", feature = "runtime-rng", feature = "no-rng"))]
impl Default for RandomState {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl BuildHasher for RandomState {
    type Hasher = AHasher;

    /// Constructs a new [AHasher] with keys based on this [RandomState] object.
    /// This means that two different [RandomState]s will will generate
    /// [AHasher]s that will return different hashcodes, but [Hasher]s created from the same [BuildHasher]
    /// will generate the same hashes for the same input data.
    ///
    #[cfg_attr(
        feature = "std",
        doc = r##" # Examples
```
        use ahash::{AHasher, RandomState};
        use std::hash::{Hasher, BuildHasher};

        let build_hasher = RandomState::new();
        let mut hasher_1 = build_hasher.build_hasher();
        let mut hasher_2 = build_hasher.build_hasher();

        hasher_1.write_u32(1234);
        hasher_2.write_u32(1234);

        assert_eq!(hasher_1.finish(), hasher_2.finish());

        let other_build_hasher = RandomState::new();
        let mut different_hasher = other_build_hasher.build_hasher();
        different_hasher.write_u32(1234);
        assert_ne!(different_hasher.finish(), hasher_1.finish());
```
    "##
    )]
    /// [Hasher]: std::hash::Hasher
    /// [BuildHasher]: std::hash::BuildHasher
    /// [HashMap]: std::collections::HashMap
    #[inline]
    fn build_hasher(&self) -> AHasher {
        AHasher::from_random_state(self)
    }

}

// The first 256 bits of the RFC 8439 ChaCha20 block, with the four seed words
// as its key. A fixed nonce and counter are sufficient for this deterministic
// expansion: the stream is not used for encryption. This keeps the const
// constructor and spreads entropy from any seed across all four key roles.
const fn expand_seeds(key: [u64; 4]) -> [u64; 4] {
    let initial = [
        0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574,
        key[0] as u32, (key[0] >> 32) as u32,
        key[1] as u32, (key[1] >> 32) as u32,
        key[2] as u32, (key[2] >> 32) as u32,
        key[3] as u32, (key[3] >> 32) as u32,
        0, 0, 0, 0,
    ];
    let mut x = initial;
    let mut round = 0;
    while round < 10 {
        x = quarter_round(x, 0, 4, 8, 12);
        x = quarter_round(x, 1, 5, 9, 13);
        x = quarter_round(x, 2, 6, 10, 14);
        x = quarter_round(x, 3, 7, 11, 15);
        x = quarter_round(x, 0, 5, 10, 15);
        x = quarter_round(x, 1, 6, 11, 12);
        x = quarter_round(x, 2, 7, 8, 13);
        x = quarter_round(x, 3, 4, 9, 14);
        round += 1;
    }
    let mut words = [0; 4];
    let mut i = 0;
    while i < 4 {
        let j = i * 2;
        words[i] = x[j].wrapping_add(initial[j]) as u64
            | ((x[j + 1].wrapping_add(initial[j + 1]) as u64) << 32);
        i += 1;
    }
    words
}

// Return the array by value to preserve the supported compiler floor for
// constant functions (mutable references in const functions stabilized later).
#[inline(always)]
const fn quarter_round(mut x: [u32; 16], a: usize, b: usize, c: usize, d: usize) -> [u32; 16] {
    x[a] = x[a].wrapping_add(x[b]);
    x[d] = (x[d] ^ x[a]).rotate_left(16);
    x[c] = x[c].wrapping_add(x[d]);
    x[b] = (x[b] ^ x[c]).rotate_left(12);
    x[a] = x[a].wrapping_add(x[b]);
    x[d] = (x[d] ^ x[a]).rotate_left(8);
    x[c] = x[c].wrapping_add(x[d]);
    x[b] = (x[b] ^ x[c]).rotate_left(7);
    x
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn expands_explicit_keys_into_all_roles() {
        // ChaCha20 zero key/nonce/counter reference block, first 32 bytes.
        let base = expand_seeds([0; 4]);
        assert_eq!(
            base,
            [0x903d_f1a0_ade0_b876, 0x28bd_8653_e56a_5d40,
             0x1aed_8da0_b819_d2bd, 0xc70d_778b_ccef_36a8],
        );
        for position in 0..4 {
            let mut key = [0; 4];
            key[position] = 0x0123_4567_89ab_cdef;
            for (new, old) in expand_seeds(key).iter().zip(base) {
                assert_ne!(*new, old);
            }
        }
    }

    #[cfg(not(all(target_arch = "arm", target_os = "none")))]
    #[test]
    fn source_installation_reports_the_incumbent() {
        struct Custom;
        impl RandomSource for Custom {
            fn gen_hasher_seed(&self) -> usize { 42 }
        }

        let custom = OnceBox::new();
        assert_eq!(SeedSource::set(&custom, Custom), Ok(()));
        assert_eq!(SeedSource::get(&custom).gen_hasher_seed(), 42);
        assert_eq!(SeedSource::set(&custom, Custom), Err(true));

        let default = OnceBox::new();
        SeedSource::get(&default);
        assert_eq!(SeedSource::set(&default, Custom), Err(false));
    }

    #[cfg(not(all(target_arch = "arm", target_os = "none")))]
    #[test]
    fn concurrent_source_installation_reports_the_winner() {
        use std::{sync::Barrier, thread};

        struct Custom;
        impl RandomSource for Custom {
            fn gen_hasher_seed(&self) -> usize {
                42
            }
        }

        for _ in 0..16 {
            let cell = OnceBox::new();
            let start = Barrier::new(3);
            thread::scope(|scope| {
                let install = || {
                    start.wait();
                    SeedSource::set(&cell, Custom)
                };
                let a = scope.spawn(install);
                let b = scope.spawn(install);
                start.wait();
                SeedSource::get(&cell);
                let outcomes = [a.join().unwrap(), b.join().unwrap()];
                if matches!(cell.get(), Some(SeedSource::Custom(_))) {
                    assert_eq!(outcomes.iter().filter(|r| r.is_ok()).count(), 1);
                    assert!(outcomes.contains(&Err(true)));
                } else {
                    assert_eq!(outcomes, [Err(false); 2]);
                }
            });
        }
    }

    #[test]
    fn test_unique() {
        let a = RandomState::generate_with(1, 2, 3, 4);
        let b = RandomState::generate_with(1, 2, 3, 4);
        assert_ne!(a.build_hasher().finish(), b.build_hasher().finish());
    }

    #[cfg(all(feature = "runtime-rng", not(all(feature = "compile-time-rng", test))))]
    #[test]
    fn test_not_pi() {
        assert_ne!(PI, get_fixed_seeds()[0]);
    }

    #[cfg(all(feature = "compile-time-rng", any(not(feature = "runtime-rng"), test)))]
    #[test]
    fn test_not_pi_const() {
        assert_ne!(PI, get_fixed_seeds()[0]);
    }

    #[cfg(all(not(feature = "runtime-rng"), not(feature = "compile-time-rng")))]
    #[test]
    fn test_pi() {
        assert_eq!(PI, get_fixed_seeds()[0]);
    }

    #[test]
    fn test_with_seeds_const() {
        const _CONST_RANDOM_STATE: RandomState = RandomState::with_seeds(17, 19, 21, 23);
    }
}
