//! Encryption policies, as `FS_IOC_SET_ENCRYPTION_POLICY` and
//! `FS_IOC_GET_ENCRYPTION_POLICY(_EX)` pass them, and the context an
//! encrypted inode keeps on disk (the policy plus the inode's nonce).

use alloc::vec::Vec;

use crate::*;

/// `FSCRYPT_POLICY_V1` (the ioctl's version byte) and `FSCRYPT_CONTEXT_V1`
/// (the one on disk) differ; v2 is 2 in both.
pub const POLICY_V1: u8 = 0;
pub const CONTEXT_V1: u8 = 1;
pub const POLICY_V2: u8 = 2;

pub const POLICY_V1_SIZE: usize = 12;
pub const POLICY_V2_SIZE: usize = 24;
pub const CONTEXT_V1_SIZE: usize = 28;
pub const CONTEXT_V2_SIZE: usize = 40;
/// The longest context (what a buffer for one needs).
pub const CONTEXT_MAX: usize = CONTEXT_V2_SIZE;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Policy {
    V1 {
        contents: u8,
        filenames: u8,
        flags: u8,
        descriptor: [u8; KEY_DESCRIPTOR_SIZE],
    },
    V2 {
        contents: u8,
        filenames: u8,
        flags: u8,
        log2_data_unit_size: u8,
        identifier: [u8; KEY_IDENTIFIER_SIZE],
    },
}

/// What a filesystem tells the policy checks about itself.
#[derive(Clone, Copy, Debug)]
pub struct FsLimits {
    /// log2 of the block size.
    pub block_bits: u8,
    /// Inode numbers never change and fit in 32 bits (`IV_INO_LBLK_*`).
    pub stable_32bit_inodes: bool,
    /// Bits in the largest file block number.
    pub lblk_bits: u8,
    /// Data units smaller than a block are possible.
    pub subblock_data_units: bool,
}

/// A policy refused: Linux answers `EINVAL` for every such policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Invalid;

fn valid_modes_v1(c: u8, f: u8) -> bool {
    matches!(
        (c, f),
        (MODE_AES_256_XTS, MODE_AES_256_CTS)
            | (MODE_AES_128_CBC, MODE_AES_128_CTS)
            | (MODE_ADIANTUM, MODE_ADIANTUM)
    )
}

fn valid_modes_v2(c: u8, f: u8) -> bool {
    // SM4 is a valid pair for Linux, but no crate here does it: the
    // policy is refused as a kernel without the algorithm refuses it.
    matches!((c, f), (MODE_AES_256_XTS, MODE_AES_256_HCTR2)) || valid_modes_v1(c, f)
}

fn direct_key_ok(c: u8, f: u8) -> bool {
    // The nonce goes in the IV: only modes with a 32-byte IV hold it.
    c == f && modes::iv_size(c) >= 32
}

impl Policy {
    /// The policy an ioctl passes (`fscrypt_policy_v1` / `_v2`).
    pub fn from_user(b: &[u8]) -> Result<Self, Invalid> {
        match b.first() {
            Some(&POLICY_V1) if b.len() >= POLICY_V1_SIZE => Ok(Policy::V1 {
                contents: b[1],
                filenames: b[2],
                flags: b[3],
                descriptor: b[4..12].try_into().unwrap(),
            }),
            Some(&POLICY_V2) if b.len() >= POLICY_V2_SIZE => {
                if b[5..8] != [0, 0, 0] {
                    return Err(Invalid);
                }
                Ok(Policy::V2 {
                    contents: b[1],
                    filenames: b[2],
                    flags: b[3],
                    log2_data_unit_size: b[4],
                    identifier: b[8..24].try_into().unwrap(),
                })
            }
            _ => Err(Invalid),
        }
    }

    /// The policy as the get ioctls answer it.
    pub fn to_user(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(POLICY_V2_SIZE);
        match *self {
            Policy::V1 {
                contents,
                filenames,
                flags,
                descriptor,
            } => {
                v.extend_from_slice(&[POLICY_V1, contents, filenames, flags]);
                v.extend_from_slice(&descriptor);
            }
            Policy::V2 {
                contents,
                filenames,
                flags,
                log2_data_unit_size,
                identifier,
            } => {
                v.extend_from_slice(&[POLICY_V2, contents, filenames, flags, log2_data_unit_size]);
                v.extend_from_slice(&[0; 3]);
                v.extend_from_slice(&identifier);
            }
        }
        v
    }

    pub fn version(&self) -> u8 {
        match self {
            Policy::V1 { .. } => POLICY_V1,
            Policy::V2 { .. } => POLICY_V2,
        }
    }

    pub fn contents_mode(&self) -> u8 {
        match *self {
            Policy::V1 { contents, .. } | Policy::V2 { contents, .. } => contents,
        }
    }

    pub fn filenames_mode(&self) -> u8 {
        match *self {
            Policy::V1 { filenames, .. } | Policy::V2 { filenames, .. } => filenames,
        }
    }

    pub fn flags(&self) -> u8 {
        match *self {
            Policy::V1 { flags, .. } | Policy::V2 { flags, .. } => flags,
        }
    }

    /// The padding of encrypted names: 4, 8, 16 or 32 bytes.
    pub fn name_padding(&self) -> usize {
        4 << (self.flags() & FLAGS_PAD_MASK)
    }

    /// log2 of the data unit size: the block size unless a v2 policy sets
    /// a smaller one.
    pub fn data_unit_bits(&self, block_bits: u8) -> u8 {
        match *self {
            Policy::V2 {
                log2_data_unit_size,
                ..
            } if log2_data_unit_size != 0 => log2_data_unit_size,
            _ => block_bits,
        }
    }

    /// Whether a filesystem with `fs` takes this policy
    /// (`fscrypt_supported_policy`).
    pub fn supported(&self, fs: &FsLimits) -> bool {
        match *self {
            Policy::V1 {
                contents,
                filenames,
                flags,
                ..
            } => {
                valid_modes_v1(contents, filenames)
                    && flags & !(FLAGS_PAD_MASK | FLAG_DIRECT_KEY) == 0
                    && (flags & FLAG_DIRECT_KEY == 0 || direct_key_ok(contents, filenames))
            }
            Policy::V2 {
                contents,
                filenames,
                flags,
                log2_data_unit_size: du,
                ..
            } => {
                let iv_flags = FLAG_DIRECT_KEY | FLAG_IV_INO_LBLK_64 | FLAG_IV_INO_LBLK_32;
                if !valid_modes_v2(contents, filenames)
                    || flags & !(FLAGS_PAD_MASK | iv_flags) != 0
                    || (flags & iv_flags).count_ones() > 1
                {
                    return false;
                }
                if du != 0
                    && (!fs.subblock_data_units
                        || du > fs.block_bits
                        || du < 9
                        || (du != fs.block_bits && flags & FLAG_IV_INO_LBLK_32 != 0))
                {
                    return false;
                }
                if flags & FLAG_DIRECT_KEY != 0 && !direct_key_ok(contents, filenames) {
                    return false;
                }
                if flags & (FLAG_IV_INO_LBLK_64 | FLAG_IV_INO_LBLK_32) != 0 {
                    let du_bits = self.data_unit_bits(fs.block_bits);
                    let dun_bits = fs.lblk_bits as u32 + (fs.block_bits - du_bits) as u32;
                    if contents != MODE_AES_256_XTS || !fs.stable_32bit_inodes || dun_bits > 32 {
                        return false;
                    }
                }
                true
            }
        }
    }
}

/// What an encrypted inode keeps on disk: its policy and its nonce.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Context {
    pub policy: Policy,
    pub nonce: [u8; NONCE_SIZE],
}

impl Context {
    pub fn parse(b: &[u8]) -> Option<Self> {
        match b.first()? {
            &CONTEXT_V1 if b.len() == CONTEXT_V1_SIZE => Some(Context {
                policy: Policy::V1 {
                    contents: b[1],
                    filenames: b[2],
                    flags: b[3],
                    descriptor: b[4..12].try_into().unwrap(),
                },
                nonce: b[12..28].try_into().unwrap(),
            }),
            &POLICY_V2 if b.len() == CONTEXT_V2_SIZE => Some(Context {
                policy: Policy::V2 {
                    contents: b[1],
                    filenames: b[2],
                    flags: b[3],
                    log2_data_unit_size: b[4],
                    identifier: b[8..24].try_into().unwrap(),
                },
                nonce: b[24..40].try_into().unwrap(),
            }),
            _ => None,
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut v = self.policy.to_user();
        if let Policy::V1 { .. } = self.policy {
            v[0] = CONTEXT_V1;
        }
        v.extend_from_slice(&self.nonce);
        v
    }
}
