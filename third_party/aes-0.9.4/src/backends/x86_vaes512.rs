use super::x86_aes::RoundKeys;
use cipher::{
    Block, BlockCipherDecBackend, BlockCipherDecClosure, BlockCipherEncBackend,
    BlockCipherEncClosure, BlockSizeUser, ParBlocks, ParBlocksSizeUser,
    consts::{U4, U8, U16, U64},
    inout::{InOut, InOutBuf},
    typenum::Unsigned,
};

mod encdec;

pub(crate) type Aes128<'a> = Aes<'a, 11>;
pub(crate) type Aes192<'a> = Aes<'a, 13>;
pub(crate) type Aes256<'a> = Aes<'a, 15>;

#[derive(Clone, Copy)]
pub(crate) struct Aes<'a, const RK: usize> {
    rk: &'a RoundKeys<RK>,
    rk4: encdec::RoundKeys4<RK>,
}

impl<'a, const RK: usize> Aes<'a, RK> {
    #[inline]
    #[target_feature(enable = "avx512f,vaes")]
    pub(crate) fn encrypt(rk: &'a RoundKeys<RK>, f: impl BlockCipherEncClosure<BlockSize = U16>) {
        let rk4 = encdec::broadcast_keys(rk);
        let backend = Self { rk, rk4 };
        f.call(&backend)
    }

    #[inline]
    #[target_feature(enable = "avx512f,vaes")]
    pub(crate) fn decrypt(rk: &'a RoundKeys<RK>, f: impl BlockCipherDecClosure<BlockSize = U16>) {
        let rk4 = encdec::broadcast_keys(rk);
        let backend = Self { rk, rk4 };
        f.call(&backend)
    }
}

impl<const RK: usize> BlockSizeUser for Aes<'_, RK> {
    type BlockSize = U16;
}

// Block size of 64 is chosen based on the 32 ZMM registers in 64-bit mode.
//
// Round keys use 11, 13, 15 registers for AES-128/192/256 respectively.
// It results in 21, 19, 17 registers available for blocks with each register containing 4 blocks.
// We use the closest power-of-two value.
// TODO: bench bigger cipher-specific values
impl<const RK: usize> ParBlocksSizeUser for Aes<'_, RK> {
    type ParBlocksSize = U64;
}

impl<const RK: usize> BlockCipherEncBackend for Aes<'_, RK> {
    #[inline(always)]
    fn encrypt_block(&self, block: InOut<'_, '_, Block<Self>>) {
        // SAFETY: this trait impl is used only by the `Self::encrypt` method marked with
        // `#[target_feature(enable = "avx512f,vaes")]`
        unsafe { super::x86_aes::encrypt(self.rk, block) };
    }

    #[inline(always)]
    fn encrypt_par_blocks(&self, blocks: InOut<'_, '_, ParBlocks<Self>>) {
        // SAFETY: this trait impl is used only by the `Self::encrypt` method marked with
        // `#[target_feature(enable = "avx512f,vaes")]`
        unsafe { encdec::batch_encrypt(&self.rk4, blocks) };
    }

    #[inline(always)]
    fn encrypt_tail_blocks(&self, blocks: InOutBuf<'_, '_, Block<Self>>) {
        assert!(blocks.len() < Self::ParBlocksSize::USIZE);

        // SAFETY: the backend was constructed by `Self::encrypt`, which requires
        // `#[target_feature(enable = "avx512f,vaes")]`. Each group holds a whole number
        // of vectors.
        unsafe {
            let (groups, blocks) = blocks.into_chunks::<U16>();
            for group in groups {
                encdec::batch_encrypt(&self.rk4, group);
            }
            let (groups, blocks) = blocks.into_chunks::<U8>();
            for group in groups {
                encdec::batch_encrypt(&self.rk4, group);
            }
            let (groups, blocks) = blocks.into_chunks::<U4>();
            for group in groups {
                encdec::batch_encrypt(&self.rk4, group);
            }
            for block in blocks {
                self.encrypt_block(block);
            }
        }
    }
}

impl<const RK: usize> BlockCipherDecBackend for Aes<'_, RK> {
    #[inline(always)]
    fn decrypt_block(&self, block: InOut<'_, '_, Block<Self>>) {
        // SAFETY: this trait impl is used only by the `Self::decrypt` method marked with
        // `#[target_feature(enable = "avx512f,vaes")]`
        unsafe { super::x86_aes::decrypt(self.rk, block) };
    }

    #[inline(always)]
    fn decrypt_par_blocks(&self, blocks: InOut<'_, '_, ParBlocks<Self>>) {
        // SAFETY: this trait impl is used only by the `Self::decrypt` method marked with
        // `#[target_feature(enable = "avx512f,vaes")]`
        unsafe { encdec::batch_decrypt(&self.rk4, blocks) };
    }

    #[inline(always)]
    fn decrypt_tail_blocks(&self, blocks: InOutBuf<'_, '_, Block<Self>>) {
        assert!(blocks.len() < Self::ParBlocksSize::USIZE);

        // SAFETY: the backend was constructed by `Self::decrypt`, which requires
        // `#[target_feature(enable = "avx512f,vaes")]`. Each group holds a whole number
        // of vectors.
        unsafe {
            let (groups, blocks) = blocks.into_chunks::<U16>();
            for group in groups {
                encdec::batch_decrypt(&self.rk4, group);
            }
            let (groups, blocks) = blocks.into_chunks::<U8>();
            for group in groups {
                encdec::batch_decrypt(&self.rk4, group);
            }
            let (groups, blocks) = blocks.into_chunks::<U4>();
            for group in groups {
                encdec::batch_decrypt(&self.rk4, group);
            }
            for block in blocks {
                self.decrypt_block(block);
            }
        }
    }
}
