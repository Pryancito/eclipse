//! Linux's fscrypt, as a filesystem needs it: encryption policies and the
//! context each encrypted inode keeps on disk (`policy`), the keys derived
//! from a master key (`kdf`), the ciphers of each mode (`modes`), and
//! filename encryption with the names shown when the key is absent
//! (`names`).
//!
//! The formats and the derivations are Linux's (`fs/crypto`), so a volume
//! written here reads on Linux and the other way round. Every algorithm is
//! a known crate's (RustCrypto's `aes`, `xts-mode`, `cts`, `cbc`,
//! `chacha20`, `sha2`, `hkdf`; `adiantum`, `hctr2`, `siphasher`); what is
//! here is only how fscrypt puts them together. `tests/crypt_util.rs`
//! checks every mode against xfstests' `fscrypt-crypt-util`, the program
//! the ciphertext tests trust.

#![no_std]

extern crate alloc;

pub mod kdf;
pub mod modes;
pub mod names;
pub mod policy;

pub use kdf::{key_identifier, InodeKey, KeyRole};
pub use modes::Cipher;
pub use policy::{Context, FsLimits, Policy};

/// `FSCRYPT_MODE_*`.
pub const MODE_AES_256_XTS: u8 = 1;
pub const MODE_AES_256_CTS: u8 = 4;
pub const MODE_AES_128_CBC: u8 = 5;
pub const MODE_AES_128_CTS: u8 = 6;
pub const MODE_SM4_XTS: u8 = 7;
pub const MODE_SM4_CTS: u8 = 8;
pub const MODE_ADIANTUM: u8 = 9;
pub const MODE_AES_256_HCTR2: u8 = 10;

/// `FSCRYPT_POLICY_FLAGS_*`.
pub const FLAGS_PAD_MASK: u8 = 0x03;
pub const FLAG_DIRECT_KEY: u8 = 0x04;
pub const FLAG_IV_INO_LBLK_64: u8 = 0x08;
pub const FLAG_IV_INO_LBLK_32: u8 = 0x10;

pub const KEY_DESCRIPTOR_SIZE: usize = 8;
pub const KEY_IDENTIFIER_SIZE: usize = 16;
pub const NONCE_SIZE: usize = 16;
/// `FSCRYPT_MAX_KEY_SIZE`: the longest master key (raw).
pub const MAX_KEY_SIZE: usize = 64;
/// The shortest master key a v2 policy accepts (`FSCRYPT_MIN_KEY_SIZE`).
pub const MIN_KEY_SIZE: usize = 16;
