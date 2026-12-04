# age-core Rust library

This crate contains common structs and functions used across the `age` crates.

You are probably looking for the [`age`](https://crates.io/crates/age) crate
itself. You should only need to directly depend on this crate if you are
implementing a custom recipient type.

## Windows plugin connections

Plugin phases automatically enforce a shared limit of 64 MiB of wire traffic
and 4,096 frames, including ignored commands, responses, grease, and the
terminating frame. A frame can have a header of up to 64 KiB (including its
newline) and a decoded body of up to 16 MiB. Treat an exceeded receive budget as
a failed connection, not a recoverable protocol response.

Owned Windows child pipes time out after 120 seconds without read or write
progress. On transport failure the client closes its pipes and terminates the
owned child. An already finished protocol still allows graceful process shutdown.
Idle deadlines do not apply to caller callbacks, optional diagnostic writes,
or a plugin's own standard streams.

Owned `Stanza` values wipe their fields on drop. Borrow fields for processing;
any independent copy remains the caller's responsibility.

## License

Licensed under either of

 * Apache License, Version 2.0, ([LICENSE-APACHE](LICENSE-APACHE) or
   http://www.apache.org/licenses/LICENSE-2.0)
 * MIT license ([LICENSE-MIT](LICENSE-MIT) or http://opensource.org/licenses/MIT)

at your option.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally
submitted for inclusion in the work by you, as defined in the Apache-2.0
license, shall be dual licensed as above, without any additional terms or
conditions.
