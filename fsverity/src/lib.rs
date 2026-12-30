//! fs-verity, as Linux's `fs/verity` defines it: what the kernel side of
//! `FS_IOC_ENABLE_VERITY`, `FS_IOC_MEASURE_VERITY` and
//! `FS_IOC_READ_VERITY_METADATA` computes, and the check of every data block
//! read from a verity file.
//!
//! Everything a filesystem stores is in Linux's format, so a volume written
//! here verifies on Linux and the other way round:
//!
//! - the Merkle tree: each data block hashed (zero-padded to the block size,
//!   the salt zero-padded to the hash's own block size and put in front),
//!   the hashes packed into blocks the same way level by level until one
//!   block is left, whose hash is the root hash; levels stored root first
//!   (`fsverity_init_merkle_tree_params`);
//! - the descriptor: `struct fsverity_descriptor`, 256 bytes and the
//!   built-in signature after them;
//! - the file digest: the hash of the 256-byte descriptor with `sig_size`
//!   zero (`compute_file_digest`).

#![cfg_attr(not(test), no_std)]

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use sha2::{Digest, Sha256, Sha512};

#[cfg(test)]
mod tests;

pub mod sig;

/// `FS_IOC_ENABLE_VERITY`, `_IOW('f', 133, struct fsverity_enable_arg)`.
pub const FS_IOC_ENABLE_VERITY: u32 = 0x4080_6685;
/// `FS_IOC_MEASURE_VERITY`, `_IOWR('f', 134, struct fsverity_digest)`.
pub const FS_IOC_MEASURE_VERITY: u32 = 0xc004_6686;
/// `FS_IOC_READ_VERITY_METADATA`, `_IOWR('f', 135, struct fsverity_read_metadata_arg)`.
pub const FS_IOC_READ_VERITY_METADATA: u32 = 0xc028_6687;

/// `FS_VERITY_FL`, and `STATX_ATTR_VERITY` (the same bit).
pub const FS_VERITY_FL: u32 = 0x0010_0000;

pub const FS_VERITY_HASH_ALG_SHA256: u32 = 1;
pub const FS_VERITY_HASH_ALG_SHA512: u32 = 2;

pub const FS_VERITY_METADATA_TYPE_MERKLE_TREE: u64 = 1;
pub const FS_VERITY_METADATA_TYPE_DESCRIPTOR: u64 = 2;
pub const FS_VERITY_METADATA_TYPE_SIGNATURE: u64 = 3;

/// `sizeof(struct fsverity_enable_arg)`.
pub const ENABLE_ARG_SIZE: usize = 128;
/// `sizeof(struct fsverity_read_metadata_arg)`.
pub const READ_METADATA_ARG_SIZE: usize = 40;
/// `sizeof(struct fsverity_descriptor)`, without the signature.
pub const DESCRIPTOR_SIZE: usize = 256;
/// `FS_VERITY_MAX_DESCRIPTOR_SIZE`.
pub const MAX_DESCRIPTOR_SIZE: usize = 16384;
/// `FS_VERITY_MAX_SIGNATURE_SIZE`.
pub const MAX_SIGNATURE_SIZE: usize = MAX_DESCRIPTOR_SIZE - DESCRIPTOR_SIZE;
/// `FS_VERITY_MAX_LEVELS`.
pub const MAX_LEVELS: usize = 8;
/// `FS_VERITY_MAX_DIGEST_SIZE`.
pub const MAX_DIGEST_SIZE: usize = 64;
/// The longest salt a descriptor holds.
pub const MAX_SALT_SIZE: usize = 32;

/// What goes wrong, as the errno Linux answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// `EINVAL`.
    Invalid,
    /// `EMSGSIZE`.
    MsgSize,
    /// `EFBIG`.
    TooBig,
    /// `EOVERFLOW`.
    Overflow,
    /// `EBADMSG`: a descriptor that is not one.
    BadDescriptor,
}

/// The two hash algorithms fs-verity has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashAlg {
    Sha256,
    Sha512,
}

impl HashAlg {
    /// The algorithm of a `FS_VERITY_HASH_ALG_*` number.
    pub fn from_number(n: u32) -> Option<Self> {
        match n {
            FS_VERITY_HASH_ALG_SHA256 => Some(HashAlg::Sha256),
            FS_VERITY_HASH_ALG_SHA512 => Some(HashAlg::Sha512),
            _ => None,
        }
    }

    pub fn number(self) -> u32 {
        match self {
            HashAlg::Sha256 => FS_VERITY_HASH_ALG_SHA256,
            HashAlg::Sha512 => FS_VERITY_HASH_ALG_SHA512,
        }
    }

    pub fn digest_size(self) -> usize {
        match self {
            HashAlg::Sha256 => 32,
            HashAlg::Sha512 => 64,
        }
    }

    /// The hash's own input block (what the salt is padded to).
    pub fn block_size(self) -> usize {
        match self {
            HashAlg::Sha256 => 64,
            HashAlg::Sha512 => 128,
        }
    }

    /// `fsverity-utils`' name for it (`sha256:...`).
    pub fn name(self) -> &'static str {
        match self {
            HashAlg::Sha256 => "sha256",
            HashAlg::Sha512 => "sha512",
        }
    }

    /// The hash of `parts`, one after the other, into `out`.
    pub fn hash(self, parts: &[&[u8]], out: &mut [u8]) {
        match self {
            HashAlg::Sha256 => {
                let mut h = Sha256::new();
                for p in parts {
                    h.update(p);
                }
                out[..32].copy_from_slice(&h.finalize());
            }
            HashAlg::Sha512 => {
                let mut h = Sha512::new();
                for p in parts {
                    h.update(p);
                }
                out[..64].copy_from_slice(&h.finalize());
            }
        }
    }
}

fn get32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}

fn get64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}

/// `struct fsverity_enable_arg`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnableArg {
    pub hash_algorithm: u32,
    pub block_size: u32,
    pub salt_size: u32,
    pub salt_ptr: u64,
    pub sig_size: u32,
    pub sig_ptr: u64,
}

impl EnableArg {
    /// The checks of `fsverity_ioctl_enable` on the argument itself, in its
    /// order: `EINVAL` for a version other than 1, a reserved field set or a
    /// block size that is not a power of two; `EMSGSIZE` for a salt or a
    /// signature longer than a descriptor holds.
    pub fn parse(raw: &[u8]) -> Result<Self, Error> {
        if raw.len() < ENABLE_ARG_SIZE {
            return Err(Error::Invalid);
        }
        if get32(raw, 0) != 1 {
            return Err(Error::Invalid);
        }
        let arg = EnableArg {
            hash_algorithm: get32(raw, 4),
            block_size: get32(raw, 8),
            salt_size: get32(raw, 12),
            salt_ptr: get64(raw, 16),
            sig_size: get32(raw, 24),
            sig_ptr: get64(raw, 32),
        };
        // `__reserved1` (28..32) and `__reserved2[11]` (40..128).
        if get32(raw, 28) != 0 || raw[40..ENABLE_ARG_SIZE].iter().any(|&b| b != 0) {
            return Err(Error::Invalid);
        }
        if !arg.block_size.is_power_of_two() {
            return Err(Error::Invalid);
        }
        if arg.salt_size as usize > MAX_SALT_SIZE {
            return Err(Error::MsgSize);
        }
        if arg.sig_size as usize > MAX_SIGNATURE_SIZE {
            return Err(Error::MsgSize);
        }
        Ok(arg)
    }
}

/// `struct fsverity_read_metadata_arg`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadMetadataArg {
    pub metadata_type: u64,
    pub offset: u64,
    /// At most `INT_MAX`, as `fsverity_ioctl_read_metadata` clamps it.
    pub length: usize,
    pub buf_ptr: u64,
}

impl ReadMetadataArg {
    pub fn parse(raw: &[u8]) -> Result<Self, Error> {
        if raw.len() < READ_METADATA_ARG_SIZE {
            return Err(Error::Invalid);
        }
        let (offset, length) = (get64(raw, 8), get64(raw, 16));
        if get64(raw, 32) != 0 || offset.checked_add(length).is_none() {
            return Err(Error::Invalid);
        }
        Ok(ReadMetadataArg {
            metadata_type: get64(raw, 0),
            offset,
            length: length.min(i32::MAX as u64) as usize,
            buf_ptr: get64(raw, 24),
        })
    }
}

/// The shape of one file's Merkle tree (`struct merkle_tree_params`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Params {
    pub alg: HashAlg,
    pub digest_size: usize,
    pub log_blocksize: u32,
    pub block_size: usize,
    pub log_arity: u32,
    pub hashes_per_block: usize,
    pub num_levels: usize,
    /// The first block of each level, level 0 (just above the data) last.
    pub level_start: [u64; MAX_LEVELS],
    /// Bytes of the whole tree.
    pub tree_size: u64,
    /// The salt zero-padded to the hash's block size (empty if none).
    padded_salt: Vec<u8>,
    data_size: u64,
}

impl Params {
    /// `fsverity_init_merkle_tree_params` for a file of `data_size` bytes
    /// on a filesystem of `1 << fs_block_bits` byte blocks, with pages of
    /// `1 << page_shift`.
    pub fn new(
        alg_number: u32,
        log_blocksize: u32,
        salt: &[u8],
        data_size: u64,
        fs_block_bits: u32,
        page_shift: u32,
    ) -> Result<Self, Error> {
        let alg = HashAlg::from_number(alg_number).ok_or(Error::Invalid)?;
        let digest_size = alg.digest_size();
        if !(10..=page_shift).contains(&log_blocksize) || log_blocksize > fs_block_bits {
            return Err(Error::Invalid);
        }
        let block_size = 1usize << log_blocksize;
        if block_size < 2 * digest_size {
            return Err(Error::Invalid);
        }
        let log_arity = log_blocksize - digest_size.trailing_zeros();
        let hashes_per_block = 1usize << log_arity;
        let mut blocks_in_level = [0u64; MAX_LEVELS];
        let mut num_levels = 0usize;
        let mut blocks = data_size.div_ceil(block_size as u64);
        while blocks > 1 {
            if num_levels >= MAX_LEVELS {
                return Err(Error::TooBig);
            }
            blocks = blocks.div_ceil(hashes_per_block as u64);
            blocks_in_level[num_levels] = blocks;
            num_levels += 1;
        }
        let mut level_start = [0u64; MAX_LEVELS];
        let mut offset = 0u64;
        for level in (0..num_levels).rev() {
            level_start[level] = offset;
            offset += blocks_in_level[level];
        }
        // The bitmap of verified hash blocks Linux keeps when the block is
        // smaller than a page is limited to 1 MiB.
        if block_size != (1usize << page_shift) && offset > 1 << 23 {
            return Err(Error::TooBig);
        }
        let mut padded_salt = Vec::new();
        if !salt.is_empty() {
            padded_salt = vec![0u8; salt.len().div_ceil(alg.block_size()) * alg.block_size()];
            padded_salt[..salt.len()].copy_from_slice(salt);
        }
        Ok(Params {
            alg,
            digest_size,
            log_blocksize,
            block_size,
            log_arity,
            hashes_per_block,
            num_levels,
            level_start,
            tree_size: offset << log_blocksize,
            padded_salt,
            data_size,
        })
    }

    /// Bytes of file the tree covers.
    pub fn data_size(&self) -> u64 {
        self.data_size
    }

    /// Data blocks of the file.
    pub fn data_blocks(&self) -> u64 {
        self.data_size.div_ceil(self.block_size as u64)
    }

    /// `fsverity_hash_block`: the salted hash of one block, `block` being
    /// shorter only for the last data block (zero-padded here).
    pub fn hash_block(&self, block: &[u8], out: &mut [u8]) {
        if block.len() == self.block_size {
            self.alg.hash(&[&self.padded_salt, block], out);
        } else {
            let mut padded = vec![0u8; self.block_size];
            padded[..block.len()].copy_from_slice(block);
            self.alg.hash(&[&self.padded_salt, &padded], out);
        }
    }
}

/// Builds the tree from the data blocks in order (`build_merkle_tree`),
/// handing each tree block to the filesystem as soon as it is full, at its
/// byte offset in the tree: what lets a tree too big for the filesystem
/// fail at its first block past the end (`EFBIG`), as Linux's does.
pub struct TreeBuilder {
    params: Params,
    /// One pending block per level.
    pending: Vec<Vec<u8>>,
    filled: Vec<usize>,
    next_block: [u64; MAX_LEVELS],
    root: [u8; MAX_DIGEST_SIZE],
    blocks_in: u64,
}

impl TreeBuilder {
    pub fn new(params: Params) -> Self {
        let levels = params.num_levels;
        TreeBuilder {
            pending: (0..levels).map(|_| vec![0u8; params.block_size]).collect(),
            filled: vec![0; levels],
            next_block: params.level_start,
            root: [0; MAX_DIGEST_SIZE],
            blocks_in: 0,
            params,
        }
    }

    pub fn params(&self) -> &Params {
        &self.params
    }

    /// Data blocks taken so far.
    pub fn blocks_in(&self) -> u64 {
        self.blocks_in
    }

    /// Take the next data block (`block_size` bytes, or what is left of the
    /// file for the last one). `write(pos, block)` stores a finished tree
    /// block.
    pub fn push<E>(
        &mut self,
        block: &[u8],
        write: &mut dyn FnMut(u64, &[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        let ds = self.params.digest_size;
        let mut digest = [0u8; MAX_DIGEST_SIZE];
        self.params.hash_block(block, &mut digest);
        self.blocks_in += 1;
        if self.params.num_levels == 0 {
            // A one-block file: its block's hash is the root hash.
            self.root[..ds].copy_from_slice(&digest[..ds]);
            return Ok(());
        }
        self.add(0, &digest[..ds], write)
    }

    /// Put `digest` into the pending block of `level`, and write that block
    /// out and carry its hash up when it is full.
    fn add<E>(
        &mut self,
        level: usize,
        digest: &[u8],
        write: &mut dyn FnMut(u64, &[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        let ds = self.params.digest_size;
        let at = self.filled[level];
        self.pending[level][at..at + ds].copy_from_slice(digest);
        self.filled[level] += ds;
        if self.filled[level] + ds <= self.params.block_size {
            return Ok(());
        }
        self.flush_level(level, write)
    }

    fn flush_level<E>(
        &mut self,
        level: usize,
        write: &mut dyn FnMut(u64, &[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        let ds = self.params.digest_size;
        let bs = self.params.block_size;
        let filled = self.filled[level];
        self.pending[level][filled..].fill(0);
        let mut digest = [0u8; MAX_DIGEST_SIZE];
        self.params.hash_block(&self.pending[level], &mut digest);
        write(
            self.next_block[level] << self.params.log_blocksize,
            &self.pending[level][..bs],
        )?;
        self.next_block[level] += 1;
        self.filled[level] = 0;
        if level + 1 == self.params.num_levels {
            self.root[..ds].copy_from_slice(&digest[..ds]);
            Ok(())
        } else {
            self.add(level + 1, &digest[..ds], write)
        }
    }

    /// Write out the partly filled blocks, bottom up, and give the root hash
    /// (all zeros for an empty file).
    pub fn finish<E>(
        mut self,
        write: &mut dyn FnMut(u64, &[u8]) -> Result<(), E>,
    ) -> Result<[u8; MAX_DIGEST_SIZE], E> {
        for level in 0..self.params.num_levels {
            if self.filled[level] != 0 {
                self.flush_level(level, write)?;
            }
        }
        Ok(self.root)
    }
}

/// The 256-byte descriptor of a file, then its signature.
pub fn descriptor(params: &Params, salt: &[u8], root_hash: &[u8], signature: &[u8]) -> Vec<u8> {
    let mut d = vec![0u8; DESCRIPTOR_SIZE + signature.len()];
    d[0] = 1;
    d[1] = params.alg.number() as u8;
    d[2] = params.log_blocksize as u8;
    d[3] = salt.len() as u8;
    d[4..8].copy_from_slice(&(signature.len() as u32).to_le_bytes());
    d[8..16].copy_from_slice(&params.data_size.to_le_bytes());
    d[16..16 + params.digest_size].copy_from_slice(&root_hash[..params.digest_size]);
    d[80..80 + salt.len()].copy_from_slice(salt);
    d[DESCRIPTOR_SIZE..].copy_from_slice(signature);
    d
}

/// `compute_file_digest`: the hash of the 256-byte descriptor with
/// `sig_size` zero.
pub fn file_digest(alg: HashAlg, desc: &[u8]) -> [u8; MAX_DIGEST_SIZE] {
    let mut head = [0u8; DESCRIPTOR_SIZE];
    head.copy_from_slice(&desc[..DESCRIPTOR_SIZE]);
    head[4..8].fill(0);
    let mut out = [0u8; MAX_DIGEST_SIZE];
    alg.hash(&[&head], &mut out);
    out
}

/// What a verity file's descriptor says, checked (`fsverity_create_info`):
/// what reads of the file are verified against.
#[derive(Debug, Clone)]
pub struct Info {
    pub params: Params,
    pub root_hash: [u8; MAX_DIGEST_SIZE],
    pub file_digest: [u8; MAX_DIGEST_SIZE],
    /// The whole descriptor as stored, signature included.
    pub descriptor: Vec<u8>,
}

impl Info {
    /// `validate_fsverity_descriptor` and `fsverity_init_merkle_tree_params`
    /// on a stored descriptor, for a file of `i_size` bytes.
    pub fn from_descriptor(
        desc: &[u8],
        i_size: u64,
        fs_block_bits: u32,
        page_shift: u32,
    ) -> Result<Self, Error> {
        if desc.len() < DESCRIPTOR_SIZE || desc[0] != 1 {
            return Err(Error::BadDescriptor);
        }
        if desc[112..DESCRIPTOR_SIZE].iter().any(|&b| b != 0) {
            return Err(Error::BadDescriptor);
        }
        let salt_size = desc[3] as usize;
        if salt_size > MAX_SALT_SIZE {
            return Err(Error::BadDescriptor);
        }
        if get64(desc, 8) != i_size {
            return Err(Error::BadDescriptor);
        }
        let sig_size = get32(desc, 4) as usize;
        if sig_size > desc.len() - DESCRIPTOR_SIZE {
            return Err(Error::BadDescriptor);
        }
        let params = Params::new(
            desc[1] as u32,
            desc[2] as u32,
            &desc[80..80 + salt_size],
            i_size,
            fs_block_bits,
            page_shift,
        )?;
        let mut root_hash = [0u8; MAX_DIGEST_SIZE];
        root_hash[..params.digest_size].copy_from_slice(&desc[16..16 + params.digest_size]);
        let file_digest = file_digest(params.alg, desc);
        Ok(Info {
            params,
            root_hash,
            file_digest,
            descriptor: desc[..DESCRIPTOR_SIZE + sig_size].to_vec(),
        })
    }

    /// The built-in signature, if the file has one.
    pub fn signature(&self) -> &[u8] {
        &self.descriptor[DESCRIPTOR_SIZE..]
    }

    /// `struct fsverity_digest` as `FS_IOC_MEASURE_VERITY` answers it.
    pub fn measure(&self, room: u16) -> Result<Vec<u8>, Error> {
        let ds = self.params.digest_size;
        if (room as usize) < ds {
            return Err(Error::Overflow);
        }
        let mut out = Vec::with_capacity(4 + ds);
        out.extend_from_slice(&(self.params.alg.number() as u16).to_ne_bytes());
        out.extend_from_slice(&(ds as u16).to_ne_bytes());
        out.extend_from_slice(&self.file_digest[..ds]);
        Ok(out)
    }

    /// `fsverity_formatted_digest`: what a built-in signature signs.
    pub fn formatted_digest(&self) -> Vec<u8> {
        let ds = self.params.digest_size;
        let mut out = Vec::with_capacity(12 + ds);
        out.extend_from_slice(b"FSVerity");
        out.extend_from_slice(&(self.params.alg.number() as u16).to_le_bytes());
        out.extend_from_slice(&(ds as u16).to_le_bytes());
        out.extend_from_slice(&self.file_digest[..ds]);
        out
    }

    /// The descriptor as `FS_IOC_READ_VERITY_METADATA` gives it: the 256
    /// bytes, `sig_size` zero.
    pub fn descriptor_without_signature(&self) -> [u8; DESCRIPTOR_SIZE] {
        let mut d = [0u8; DESCRIPTOR_SIZE];
        d.copy_from_slice(&self.descriptor[..DESCRIPTOR_SIZE]);
        d[4..8].fill(0);
        d
    }
}

/// Tree blocks already checked against the root hash, kept so that reading
/// a file through does not hash its tree again for every data block: what
/// Linux's `hash_block_verified` bitmap and the page cache do between them.
/// Bounded; past the bound it starts over (a block it no longer holds is
/// read and checked again).
pub struct VerifiedBlocks {
    blocks: BTreeMap<u64, Arc<[u8]>>,
    bytes: usize,
    limit: usize,
}

impl VerifiedBlocks {
    pub fn new(limit: usize) -> Self {
        VerifiedBlocks {
            blocks: BTreeMap::new(),
            bytes: 0,
            limit,
        }
    }

    fn get(&self, index: u64) -> Option<Arc<[u8]>> {
        self.blocks.get(&index).cloned()
    }

    fn put(&mut self, index: u64, block: Arc<[u8]>) {
        if self.bytes + block.len() > self.limit {
            self.blocks.clear();
            self.bytes = 0;
        }
        self.bytes += block.len();
        self.blocks.insert(index, block);
    }

    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }
}

/// Why a block did not verify.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyError<E> {
    /// Its bytes are not the ones the tree was built over (`EIO`).
    Mismatch,
    /// The tree could not be read.
    Read(E),
}

impl Info {
    /// `verify_data_block`: check data block `index` (`data` its bytes,
    /// shorter only at the end of the file) against the tree, climbing from
    /// the data only as far as the first tree block already verified.
    /// `read(pos, buf)` fills `buf` with the tree's bytes at `pos`.
    pub fn verify_block<E>(
        &self,
        verified: &mut VerifiedBlocks,
        index: u64,
        data: &[u8],
        read: &mut dyn FnMut(u64, &mut [u8]) -> Result<(), E>,
    ) -> Result<(), VerifyError<E>> {
        let p = &self.params;
        let ds = p.digest_size;
        if index >= p.data_blocks() {
            // Nothing past the end of the file: Linux never asks.
            return Err(VerifyError::Mismatch);
        }
        // Climb: the tree blocks on the way to the root that are not yet
        // verified, lowest first.
        let mut want = [0u8; MAX_DIGEST_SIZE];
        let mut climb: Vec<(u64, usize)> = Vec::new();
        let mut trusted: Option<(Arc<[u8]>, usize)> = None;
        for level in 0..p.num_levels {
            let in_level = index >> (p.log_arity * (level as u32 + 1));
            let block = p.level_start[level] + in_level;
            let slot =
                ((index >> (p.log_arity * level as u32)) as usize & (p.hashes_per_block - 1)) * ds;
            if let Some(b) = verified.get(block) {
                trusted = Some((b, slot));
                break;
            }
            climb.push((block, slot));
        }
        match trusted {
            Some((b, slot)) => want[..ds].copy_from_slice(&b[slot..slot + ds]),
            None => want[..ds].copy_from_slice(&self.root_hash[..ds]),
        }
        // Descend: each block read, hashed against what the one above it
        // says, then trusted for the next one down.
        for &(block, slot) in climb.iter().rev() {
            let mut buf = vec![0u8; p.block_size];
            read(block << p.log_blocksize, &mut buf).map_err(VerifyError::Read)?;
            let mut got = [0u8; MAX_DIGEST_SIZE];
            p.hash_block(&buf, &mut got);
            if got[..ds] != want[..ds] {
                return Err(VerifyError::Mismatch);
            }
            want[..ds].copy_from_slice(&buf[slot..slot + ds]);
            verified.put(block, Arc::from(buf.into_boxed_slice()));
        }
        let mut got = [0u8; MAX_DIGEST_SIZE];
        p.hash_block(data, &mut got);
        if got[..ds] != want[..ds] {
            return Err(VerifyError::Mismatch);
        }
        Ok(())
    }
}
