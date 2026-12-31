//! The ciphers of the fscrypt modes, each from its crate. A [`Cipher`] is
//! keyed once (with the key `kdf` derived) and then encrypts or decrypts
//! one data unit, or one name, at a time with that unit's 32-byte IV
//! (`union fscrypt_iv`); the modes with a 16-byte IV use its first half.

use alloc::boxed::Box;

use aes::{Aes128, Aes256};
use chacha20::XChaCha12;
use cipher::generic_array::GenericArray;
use cipher::{BlockDecryptMut, BlockEncrypt, BlockEncryptMut, InnerIvInit, KeyInit};
use cts::{Decrypt, Encrypt};
use sha2::{Digest, Sha256};
use xts_mode::Xts128;
use zeroize::Zeroize;

use crate::*;

/// The size of a mode's key, 0 for a mode this crate lacks.
pub fn key_size(mode: u8) -> usize {
    match mode {
        MODE_AES_256_XTS => 64,
        MODE_AES_256_CTS | MODE_ADIANTUM | MODE_AES_256_HCTR2 => 32,
        MODE_AES_128_CBC | MODE_AES_128_CTS => 16,
        _ => 0,
    }
}

/// The size of a mode's IV: what it takes of `union fscrypt_iv`.
pub fn iv_size(mode: u8) -> usize {
    match mode {
        MODE_ADIANTUM | MODE_AES_256_HCTR2 => 32,
        _ => 16,
    }
}

/// The shortest unit a mode encrypts (a name is padded to it).
pub const MIN_LEN: usize = 16;

pub enum Cipher {
    Xts(Box<Xts128<Aes256>>),
    Cts256(Box<Aes256>),
    /// AES-128-CBC with ESSIV: the IV is first encrypted with AES-256
    /// keyed by the SHA-256 of the key.
    CbcEssiv {
        cbc: Box<Aes128>,
        essiv: Box<Aes256>,
    },
    Cts128(Box<Aes128>),
    Adiantum(Box<adiantum::Cipher<XChaCha12, Aes256>>),
    /// `hctr2::Cipher` works through `&mut self`: it is keyed for each
    /// use from the key kept here.
    Hctr2(Box<[u8; 32]>),
}

impl Drop for Cipher {
    fn drop(&mut self) {
        if let Cipher::Hctr2(k) = self {
            k.zeroize();
        }
    }
}

impl Cipher {
    /// The cipher of `mode` keyed with `key` (`key_size(mode)` bytes).
    pub fn new(mode: u8, key: &[u8]) -> Option<Self> {
        if key.len() != key_size(mode) || key.is_empty() {
            return None;
        }
        Some(match mode {
            MODE_AES_256_XTS => Cipher::Xts(Box::new(Xts128::new(
                Aes256::new(GenericArray::from_slice(&key[..32])),
                Aes256::new(GenericArray::from_slice(&key[32..])),
            ))),
            MODE_AES_256_CTS => {
                Cipher::Cts256(Box::new(Aes256::new(GenericArray::from_slice(key))))
            }
            MODE_AES_128_CBC => {
                let mut h: [u8; 32] = Sha256::digest(key).into();
                let essiv = Box::new(Aes256::new(GenericArray::from_slice(&h)));
                h.zeroize();
                Cipher::CbcEssiv {
                    cbc: Box::new(Aes128::new(GenericArray::from_slice(key))),
                    essiv,
                }
            }
            MODE_AES_128_CTS => {
                Cipher::Cts128(Box::new(Aes128::new(GenericArray::from_slice(key))))
            }
            MODE_ADIANTUM => Cipher::Adiantum(Box::new(adiantum::Cipher::new(
                GenericArray::from_slice(key),
            ))),
            MODE_AES_256_HCTR2 => Cipher::Hctr2(Box::new(key.try_into().ok()?)),
            _ => return None,
        })
    }

    /// Encrypt `buf` in place. False if its length does not suit the
    /// mode (shorter than 16 bytes; not whole AES blocks for CBC;
    /// longer than a page for Adiantum).
    pub fn encrypt(&self, iv: &[u8; 32], buf: &mut [u8]) -> bool {
        self.run(iv, buf, true)
    }

    pub fn decrypt(&self, iv: &[u8; 32], buf: &mut [u8]) -> bool {
        self.run(iv, buf, false)
    }

    fn run(&self, iv: &[u8; 32], buf: &mut [u8], enc: bool) -> bool {
        if buf.len() < MIN_LEN {
            return false;
        }
        let iv16 = GenericArray::from_slice(&iv[..16]);
        match self {
            Cipher::Xts(x) => {
                let t: [u8; 16] = iv[..16].try_into().unwrap();
                if enc {
                    x.encrypt_sector(buf, t)
                } else {
                    x.decrypt_sector(buf, t)
                }
                true
            }
            Cipher::Cts256(k) => cts_run(k.as_ref().clone(), iv16, buf, enc),
            Cipher::Cts128(k) => cts_run(k.as_ref().clone(), iv16, buf, enc),
            Cipher::CbcEssiv { cbc: k, essiv } => {
                if buf.len() % 16 != 0 {
                    return false;
                }
                let mut real = *iv16;
                essiv.encrypt_block(&mut real);
                let blocks = buf.chunks_exact_mut(16).map(GenericArray::from_mut_slice);
                if enc {
                    let mut c = cbc::Encryptor::<Aes128>::inner_iv_init(k.as_ref().clone(), &real);
                    blocks.for_each(|b| c.encrypt_block_mut(b));
                } else {
                    let mut c = cbc::Decryptor::<Aes128>::inner_iv_init(k.as_ref().clone(), &real);
                    blocks.for_each(|b| c.decrypt_block_mut(b));
                }
                true
            }
            Cipher::Adiantum(a) => {
                if buf.len() > 4096 {
                    return false;
                }
                if enc {
                    a.encrypt(buf, iv)
                } else {
                    a.decrypt(buf, iv)
                }
                true
            }
            Cipher::Hctr2(key) => {
                let mut c = hctr2::Cipher::<Aes256>::new(GenericArray::from_slice(&key[..]));
                if enc {
                    c.encrypt_in_place(buf, iv)
                } else {
                    c.decrypt_in_place(buf, iv)
                }
                true
            }
        }
    }
}

fn cts_run<C>(k: C, iv: &GenericArray<u8, cipher::consts::U16>, buf: &mut [u8], enc: bool) -> bool
where
    C: cipher::BlockCipher
        + cipher::BlockEncrypt
        + cipher::BlockDecrypt
        + cipher::BlockSizeUser<BlockSize = cipher::consts::U16>,
{
    // fscrypt's CTS is CBC-CS3 (Linux's `cts(cbc(aes))`), which leaves
    // a single block as plain CBC.
    if buf.len() == 16 {
        let b = GenericArray::from_mut_slice(buf);
        if enc {
            cbc::Encryptor::<C>::inner_iv_init(k, iv).encrypt_block_mut(b);
        } else {
            cbc::Decryptor::<C>::inner_iv_init(k, iv).decrypt_block_mut(b);
        }
        return true;
    }
    if enc {
        cts::CbcCs3Enc::inner_iv_init(k, iv).encrypt(buf).is_ok()
    } else {
        cts::CbcCs3Dec::inner_iv_init(k, iv).decrypt(buf).is_ok()
    }
}
