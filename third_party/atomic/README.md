Generic `Atomic<T>` for Rust
============================

[![Crates.io](https://img.shields.io/crates/v/atomic.svg)](https://crates.io/crates/atomic)

Shared operations on `Atomic<T>` require `T: AtomicValue`: thin raw
pointers or types implementing the unsafe `AtomicBytes` representation
contract. Numeric primitives and arrays of byte-safe elements are supported
out of the box. Padded, potentially uninitialized, and pointer-containing
representations cannot implement `AtomicBytes`. Thin raw pointers are
handled separately and preserve provenance. `new`, `get_mut`, and
`into_inner` require only `T: Copy`.

`Atomic::<T>::is_lock_free()` reports whether shared operations use native
atomics for the type's size and alignment. With the default `fallback`
feature, other shared operations use an exclusive hashed spinlock (even for
loads). The table is limited to 64 locks, so different values can contend.
Waiting is not bounded or fair. Without fallback, unsupported shared
operations panic. A zero-sized byte-safe representation uses fallback too.

This crate is `no_std` by default. The default fallback backend requires
pointer-width atomic compare-and-swap. The stable MSRV declared by this
package is Rust 1.60. The `nightly` feature enables 128-bit native atomics
where Rust exposes them and alignment permits.

## Usage

KD4 uses this local, patched package rather than the original crates.io
version. Build its API documentation with `cargo doc`.

## License

Licensed under either of

 * Apache License, Version 2.0, ([LICENSE-APACHE](LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
 * MIT license ([LICENSE-MIT](LICENSE-MIT) or http://opensource.org/licenses/MIT)

at your option.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any
additional terms or conditions.
