//! `CTR_DRBG` with AES-256, the generator of NIST SP 800-90A rev. 1 §10.2.1,
//! without a derivation function: its seed is 48 bytes that are already
//! random.
//!
//! What [`super::rand`] hands out comes from one of these, made for a single
//! request and gone with it.

use aes::cipher::{BlockEncrypt, KeyInit};
use aes::{Aes256, Block};
use zeroize::Zeroize;

/// The length of a block.
const BLOCK: usize = 16;
/// `seedlen`: a key and a block.
pub const SEED: usize = 32 + BLOCK;
/// `max_number_of_bits_per_request`, in bytes: 2^19 bits.
pub const MAX_REQUEST: usize = 1 << 16;
/// Blocks encrypted at a time. The software AES works on this many at once,
/// however few it is given.
const BATCH: usize = 4;

/// `AES(0, 1)`, `AES(0, 2)` and `AES(0, 3)`: what every instantiation starts
/// by working out, whatever its seed.
const FIRST: [u8; SEED] = [
    0x53, 0x0f, 0x8a, 0xfb, 0xc7, 0x45, 0x36, 0xb9, 0xa9, 0x63, 0xb4, 0xf1, 0xc4, 0xcb, 0x73, 0x8b,
    0xce, 0xa7, 0x40, 0x3d, 0x4d, 0x60, 0x6b, 0x6e, 0x07, 0x4e, 0xc5, 0xd3, 0xba, 0xf3, 0x9d, 0x18,
    0x72, 0x60, 0x03, 0xca, 0x37, 0xa6, 0x2a, 0x74, 0xd1, 0xa2, 0xf5, 0x8e, 0x75, 0x06, 0x35, 0x8e,
];

/// The working state: `Key`, expanded, and `V`.
pub struct CtrDrbg {
    key: Aes256,
    v: u128,
}

/// `V` is wiped here and the expanded key by `aes`, so that what was handed
/// out cannot be worked out again from a stack read later.
impl Drop for CtrDrbg {
    fn drop(&mut self) {
        self.v.zeroize();
    }
}

impl CtrDrbg {
    /// `CTR_DRBG_Instantiate_algorithm`, with the personalization string
    /// already in `seed`.
    pub fn new(seed: &[u8; SEED]) -> Self {
        Self::keyed(FIRST, seed)
    }

    /// The state that `temp`, three blocks of the one before, and `data`
    /// give.
    fn keyed(mut temp: [u8; SEED], data: &[u8; SEED]) -> Self {
        for (t, d) in temp.iter_mut().zip(data) {
            *t ^= *d;
        }
        let (mut key, mut v) = ([0u8; 32], [0u8; BLOCK]);
        key.copy_from_slice(&temp[..32]);
        v.copy_from_slice(&temp[32..]);
        let g = CtrDrbg {
            key: Aes256::new((&key).into()),
            v: u128::from_be_bytes(v),
        };
        temp.zeroize();
        key.zeroize();
        v.zeroize();
        g
    }

    /// The next blocks of `AES(Key, ++V)`.
    fn blocks(&mut self) -> [Block; BATCH] {
        let mut b = [Block::default(); BATCH];
        for b in b.iter_mut() {
            self.v = self.v.wrapping_add(1);
            *b = self.v.to_be_bytes().into();
        }
        self.key.encrypt_blocks(&mut b);
        b
    }

    /// `CTR_DRBG_Update`: a key and a `V` that say nothing of the ones
    /// before.
    #[cfg(test)]
    fn update(&mut self, data: &[u8; SEED]) {
        let mut temp = [0u8; SEED];
        for (t, b) in temp.chunks_mut(BLOCK).zip(self.blocks().iter()) {
            t.copy_from_slice(b);
        }
        *self = Self::keyed(temp, data);
    }

    /// `CTR_DRBG_Generate_algorithm`, with no additional input, for a
    /// generator that goes on.
    #[cfg(test)]
    fn generate(&mut self, out: &mut [u8]) {
        self.output(out);
        self.update(&[0; SEED]);
    }

    /// The same for the last request of a generator. What the algorithm does
    /// after the output is to replace the state; here it is wiped on the way
    /// out ([`Drop`]).
    pub fn generate_last(mut self, out: &mut [u8]) {
        self.output(out);
    }

    /// The bytes of a request. At most [`MAX_REQUEST`]: what is past them is
    /// left as it was, which no caller may ask for.
    fn output(&mut self, out: &mut [u8]) {
        debug_assert!(out.len() <= MAX_REQUEST);
        let mut used = BATCH;
        let mut batch = [Block::default(); BATCH];
        let mut v = self.v;
        for piece in out.chunks_mut(BLOCK).take(MAX_REQUEST / BLOCK) {
            if used == BATCH {
                batch = self.blocks();
                used = 0;
            }
            piece.copy_from_slice(&batch[used][..piece.len()]);
            used += 1;
            v = v.wrapping_add(1);
        }
        for b in batch.iter_mut() {
            b.as_mut_slice().zeroize();
        }
        // The batch may have gone past the last block used.
        self.v = v;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex<const N: usize>(s: &str) -> [u8; N] {
        let mut out = [0; N];
        for (i, b) in out.iter_mut().enumerate() {
            *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap();
        }
        out
    }

    /// NIST's CAVP, `CTR_DRBG.rsp`, AES-256 without a derivation function
    /// and without reseeding, the first case: two requests of 512 bits, of
    /// which the second is given.
    #[test]
    fn it_is_nists_ctr_drbg() {
        let mut g = CtrDrbg::new(&unhex(
            "df5d73faa468649edda33b5cca79b0b05600419ccb7a879ddfec9db32ee494e5\
             531b51de16a30f769262474c73bec010",
        ));
        let mut out = [0u8; 64];
        g.generate(&mut out);
        g.generate(&mut out);
        assert_eq!(
            out,
            unhex(
                "d1c07cd95af8a7f11012c84ce48bb8cb87189e99d40fccb1771c619bdf82ab22\
                 80b1dc2f2581f39164f7ac0c510494b3a43c41b7db17514c87b107ae793e01c5"
            )
        );
    }

    /// The blocks written down are the ones AES gives.
    #[test]
    fn an_instantiation_starts_from_the_zero_key() {
        let mut zero = CtrDrbg {
            key: Aes256::new(&[0; 32].into()),
            v: 0,
        };
        let seed = core::array::from_fn(|i| i as u8);
        zero.update(&seed);
        let mut g = CtrDrbg::new(&seed);
        assert_eq!(g.v, zero.v);
        assert_eq!(g.blocks(), zero.blocks());
    }

    #[test]
    fn the_last_request_gives_what_any_other_gives() {
        for n in [1, 16, 64, 65, 512] {
            let (mut a, mut b) = (std::vec![0u8; n], std::vec![0u8; n]);
            CtrDrbg::new(&[9; SEED]).generate(&mut a);
            CtrDrbg::new(&[9; SEED]).generate_last(&mut b);
            assert_eq!(a, b);
        }
    }

    /// `V` after a request counts the blocks handed out and not those of the
    /// batch, so a request gives the same bytes however it is cut short.
    #[test]
    fn a_short_request_is_the_start_of_a_long_one() {
        let seed = [7; SEED];
        let mut long = [0u8; 200];
        CtrDrbg::new(&seed).generate(&mut long);
        for n in 0..long.len() {
            let mut short = [0u8; 200];
            let mut g = CtrDrbg::new(&seed);
            g.generate(&mut short[..n]);
            assert_eq!(short[..n], long[..n]);
            assert!(short[n..].iter().all(|b| *b == 0));
            let blocks = (n as u128 + 15) / 16;
            let mut by_hand = CtrDrbg::new(&seed);
            by_hand.v += blocks;
            by_hand.update(&[0; SEED]);
            assert_eq!(g.v, by_hand.v, "after {} bytes", n);
        }
    }
}
