//! x86 backend selection, including the OS register state for each VAES width.

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[repr(u8)]
pub(super) enum Backend {
    // Keep the all-zero representation valid when zeroize wipes an AES object.
    Soft = 0,
    Aes,
    Vaes256,
    Vaes512,
}

impl Backend {
    #[inline]
    pub(super) fn uses_aes_keys(self) -> bool {
        self != Self::Soft
    }
}

impl Default for Backend {
    #[inline]
    fn default() -> Self {
        selected()
    }
}

// Rust's target-feature prerequisites include the transitive SSE chain for AVX,
// AES -> SSE2, VAES -> AES + AVX2, and AVX512F -> AVX2 + FMA + F16C.
#[cfg(target_arch = "x86")]
const AES_EDX: u32 = (1 << 25) | (1 << 26); // SSE, SSE2
#[cfg(target_arch = "x86_64")]
const AES_EDX: u32 = 0; // SSE and SSE2 are part of the x86-64 baseline.
const AES_ECX: u32 = 1 << 25;
const XSAVE_ECX: u32 = (1 << 26) | (1 << 27); // XSAVE and OSXSAVE
const AVX_ECX: u32 = (1 << 0) | (1 << 9) | (1 << 19) | (1 << 20) | (1 << 28);
const AVX2_EBX: u32 = 1 << 5;
const VAES_ECX: u32 = 1 << 9;
const AVX512F_EBX: u32 = 1 << 16;
const FMA_F16C_ECX: u32 = (1 << 12) | (1 << 29);
const XMM_STATE: u64 = 0x02;
const YMM_STATE: u64 = 0x06;
const ZMM_STATE: u64 = 0xe6;

// Keep the register-to-backend decision separate from instruction execution.
// XCR0 is read only if both XSAVE and OSXSAVE are reported.
fn from_features(
    leaf1_ecx: u32,
    leaf1_edx: u32,
    leaf7_ebx: u32,
    leaf7_ecx: u32,
    xcr0: u64,
) -> Backend {
    if leaf1_ecx & AES_ECX == 0 || leaf1_edx & AES_EDX != AES_EDX {
        return Backend::Soft;
    }
    // Legacy AES-NI can use XMM without XSAVE. AVX and VAES cannot.
    if leaf1_ecx & XSAVE_ECX == XSAVE_ECX && xcr0 & XMM_STATE == 0 {
        return Backend::Soft;
    }
    let vaes = leaf1_ecx & (AVX_ECX | XSAVE_ECX) == (AVX_ECX | XSAVE_ECX)
        && leaf7_ebx & AVX2_EBX != 0
        && leaf7_ecx & VAES_ECX != 0
        && xcr0 & YMM_STATE == YMM_STATE;
    if !vaes {
        return Backend::Aes;
    }
    if leaf7_ebx & AVX512F_EBX != 0
        && leaf1_ecx & FMA_F16C_ECX == FMA_F16C_ECX
        && xcr0 & ZMM_STATE == ZMM_STATE
    {
        Backend::Vaes512
    } else {
        Backend::Vaes256
    }
}

#[cfg(not(any(miri, target_env = "sgx", target_os = "none", target_os = "uefi")))]
#[allow(unused_unsafe, reason = "older supported Rust lacks safe CPUID")]
fn detect() -> Backend {
    #[cfg(target_arch = "x86")]
    use core::arch::x86 as arch;
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64 as arch;

    // SAFETY: CPUID is available on the supported hosted x86/x86-64 targets.
    let max_leaf = unsafe { arch::__cpuid(0) }.eax;
    if max_leaf < 1 {
        return Backend::Soft;
    }
    // SAFETY: CPUID is available and reports support for leaf 1.
    let leaf1 = unsafe { arch::__cpuid(1) };
    if leaf1.ecx & AES_ECX == 0 || leaf1.edx & AES_EDX != AES_EDX {
        return Backend::Soft;
    }
    let xcr0 = if leaf1.ecx & XSAVE_ECX == XSAVE_ECX {
        // SAFETY: XSAVE and OSXSAVE establish that XGETBV with index zero is supported.
        unsafe { arch::_xgetbv(0) }
    } else {
        0
    };
    let (leaf7_ebx, leaf7_ecx) = if max_leaf >= 7 {
        // SAFETY: CPUID is available and reports support for leaf 7.
        let leaf7 = unsafe { arch::__cpuid_count(7, 0) };
        (leaf7.ebx, leaf7.ecx)
    } else {
        (0, 0)
    };
    from_features(leaf1.ecx, leaf1.edx, leaf7_ebx, leaf7_ecx, xcr0)
}

#[cfg(any(miri, target_env = "sgx", target_os = "none", target_os = "uefi"))]
fn detect() -> Backend {
    // Match cpufeatures: these targets only use explicitly compiled features.
    Backend::Soft
}

#[inline]
pub(super) fn selected() -> Backend {
    if cfg!(all(target_feature = "vaes", target_feature = "avx512f")) {
        return Backend::Vaes512;
    }
    use core::sync::atomic::{AtomicU8, Ordering::Relaxed};

    const UNINITIALIZED: u8 = u8::MAX;
    static SELECTED: AtomicU8 = AtomicU8::new(UNINITIALIZED);

    let mut value = SELECTED.load(Relaxed);
    if value == UNINITIALIZED {
        let compiled = if cfg!(target_feature = "vaes") {
            Backend::Vaes256
        } else if cfg!(target_feature = "aes") {
            Backend::Aes
        } else {
            Backend::Soft
        };
        let best = compiled.max(detect()) as u8;
        value = match SELECTED.compare_exchange(UNINITIALIZED, best, Relaxed, Relaxed) {
            Ok(_) => best,
            Err(selected) => selected,
        };
    }
    match value {
        x if x == Backend::Vaes512 as u8 => Backend::Vaes512,
        x if x == Backend::Vaes256 as u8 => Backend::Vaes256,
        x if x == Backend::Aes as u8 => Backend::Aes,
        _ => Backend::Soft,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_requires_aes_keys_and_each_widths_cpu_and_os_state() {
        // Intel CPUID leaf 1 ECX: AES, the SSE chain used by AVX, AVX,
        // XSAVE/OSXSAVE, FMA, and F16C. Leaf 7: AVX2, AVX512F, VAES.
        let ecx1 = 0x3e18_1201;
        let edx1 = 0x0600_0000;
        let ebx7 = 0x0001_0020;
        let ecx7 = 0x0000_0200;

        let select = |ecx, ebx, vaes, state| from_features(ecx, edx1, ebx, vaes, state);
        assert_eq!(select(ecx1, ebx7, ecx7, 0xe7), Backend::Vaes512);
        assert_eq!(select(ecx1, ebx7, ecx7, 0x7), Backend::Vaes256);
        assert_eq!(select(ecx1, ebx7, ecx7, 0x3), Backend::Aes);
        assert_eq!(select(ecx1, ebx7, ecx7, 0x1), Backend::Soft);
        assert_eq!(select(1 << 25, 0, 0, 0), Backend::Aes);
        assert_eq!(select(ecx1 & !(1 << 25), ebx7, ecx7, 0xe7), Backend::Soft);
        for bit in [0, 9, 19, 20, 26, 27, 28] {
            assert_eq!(select(ecx1 & !(1 << bit), ebx7, ecx7, 0xe7), Backend::Aes);
        }
        for bit in [12, 29] {
            assert_eq!(
                select(ecx1 & !(1 << bit), ebx7, ecx7, 0xe7),
                Backend::Vaes256
            );
        }
        assert_eq!(select(ecx1, ebx7 & !(1 << 5), ecx7, 0xe7), Backend::Aes);
        assert_eq!(
            select(ecx1, ebx7 & !(1 << 16), ecx7, 0xe7),
            Backend::Vaes256
        );
        assert_eq!(select(ecx1, ebx7, 0, 0xe7), Backend::Aes);
        for bit in [5, 6, 7] {
            assert_eq!(
                select(ecx1, ebx7, ecx7, 0xe7 & !(1 << bit)),
                Backend::Vaes256
            );
        }
        #[cfg(target_arch = "x86")]
        for bit in [25, 26] {
            assert_eq!(
                from_features(ecx1, edx1 & !(1 << bit), ebx7, ecx7, 0xe7),
                Backend::Soft
            );
        }
    }
}
