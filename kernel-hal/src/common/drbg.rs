//! `CTR_DRBG` with AES-256, the generator of NIST SP 800-90A rev. 1 §10.2.1,
//! without a derivation function: its seed is 48 bytes that are already
//! random.
//!
//! What [`super::rand`] hands out comes from one of these, made for a single
//! request and gone with it.

use aes::cipher::{BlockEncrypt, KeyInit};
use aes::{Aes256, Block};

/// The length of a block.
const BLOCK: usize = 16;
/// `seedlen`: a key and a block.
pub const SEED: usize = 32 + BLOCK;
/// `max_number_of_bits_per_request`, in bytes: 2^19 bits.
pub const MAX_REQUEST: usize = 1 << 16;
/// Blocks encrypted at a time. The software AES works on this many at once,
/// however few it is given.
const BATCH: usize = 4;

/// The working state: `Key`, expanded, and `V`.
pub struct CtrDrbg {
    key: Aes256,
    v: u128,
}

impl CtrDrbg {
    /// `CTR_DRBG_Instantiate_algorithm`, with the personalization string
    /// already in `seed`.
    pub fn new(seed: &[u8; SEED]) -> Self {
        let mut g = CtrDrbg {
            key: Aes256::new(&[0; 32].into()),
            v: 0,
        };
        g.update(seed);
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
    fn update(&mut self, data: &[u8; SEED]) {
        let mut temp = [0u8; SEED];
        for (t, b) in temp.chunks_mut(BLOCK).zip(self.blocks().iter()) {
            t.copy_from_slice(b);
        }
        for (t, d) in temp.iter_mut().zip(data) {
            *t ^= *d;
        }
        let (mut key, mut v) = ([0u8; 32], [0u8; BLOCK]);
        key.copy_from_slice(&temp[..32]);
        v.copy_from_slice(&temp[32..]);
        self.key = Aes256::new(&key.into());
        self.v = u128::from_be_bytes(v);
    }

    /// `CTR_DRBG_Generate_algorithm`, with no additional input. At most
    /// [`MAX_REQUEST`] bytes: what is past them is left as it was, which no
    /// caller may ask for.
    pub fn generate(&mut self, out: &mut [u8]) {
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
        // The batch may have gone past the last block used.
        self.v = v;
        self.update(&[0; SEED]);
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
