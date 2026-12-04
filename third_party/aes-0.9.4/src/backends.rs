pub(crate) mod soft;

// Check the serialized ARM schedule against FIPS vectors even on non-ARM hosts.
#[cfg(all(
    test,
    not(all(target_arch = "aarch64", not(miri), not(aes_backend = "soft")))
))]
#[path = "backends/aarch64_aes/expand/words.rs"]
mod arm_key_words;

cpubits::cfg_if! {
    if #[cfg(aes_backend = "soft")] {
        // Do not add other backends if software backend is forced
    } else if #[cfg(all(target_arch = "aarch64", not(miri)))] {
        // Note: Miri does not support AArch64 AES intrinsics yet
        pub(crate) mod aarch64_aes;
    } else if #[cfg(any(target_arch = "x86_64", target_arch = "x86"))] {
        pub(crate) mod x86_aes;
        pub(crate) mod x86_vaes256;
        pub(crate) mod x86_vaes512;
    }
}
