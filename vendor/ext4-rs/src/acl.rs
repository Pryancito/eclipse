//! POSIX ACLs as ext4 keeps them (`fs/ext4/acl.h`): version 1, the owner,
//! group, mask and other entries without an id. The VFS hands them in
//! `posix_acl_xattr` form (version 2, every entry 8 bytes).

use alloc::vec::Vec;

use crate::{le, Error, Result};

const XATTR_VERSION: u32 = 2;
const EXT4_VERSION: u32 = 1;
const USER: u16 = 2;
const GROUP: u16 = 8;

fn has_id(tag: u16) -> bool {
    tag == USER || tag == GROUP
}

/// `posix_acl_xattr` bytes as ext4 stores them.
pub fn to_disk(v: &[u8]) -> Result<Vec<u8>> {
    if v.len() < 4 || !(v.len() - 4).is_multiple_of(8) || le::u32(v, 0) != XATTR_VERSION {
        return Err(Error::Invalid);
    }
    let mut out = Vec::with_capacity(v.len());
    out.extend_from_slice(&EXT4_VERSION.to_le_bytes());
    for e in v[4..].chunks(8) {
        let tag = le::u16(e, 0);
        out.extend_from_slice(&e[0..4]);
        if has_id(tag) {
            out.extend_from_slice(&e[4..8]);
        }
    }
    Ok(out)
}

/// ext4's ACL bytes as `posix_acl_xattr`.
pub fn from_disk(d: &[u8]) -> Result<Vec<u8>> {
    if d.len() < 4 || le::u32(d, 0) != EXT4_VERSION {
        return Err(Error::Corrupt("acl"));
    }
    let mut out = Vec::new();
    out.extend_from_slice(&XATTR_VERSION.to_le_bytes());
    let mut i = 4;
    while i < d.len() {
        if i + 4 > d.len() {
            return Err(Error::Corrupt("acl"));
        }
        let tag = le::u16(d, i);
        out.extend_from_slice(&d[i..i + 4]);
        if has_id(tag) {
            if i + 8 > d.len() {
                return Err(Error::Corrupt("acl"));
            }
            out.extend_from_slice(&d[i + 4..i + 8]);
            i += 8;
        } else {
            out.extend_from_slice(&u32::MAX.to_le_bytes());
            i += 4;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn round_trip() {
        let mut v = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in [
            (1u16, 6u16, u32::MAX),
            (2, 4, 1000),
            (4, 4, u32::MAX),
            (0x10, 7, u32::MAX),
            (0x20, 0, u32::MAX),
        ] {
            v.extend_from_slice(&tag.to_le_bytes());
            v.extend_from_slice(&perm.to_le_bytes());
            v.extend_from_slice(&id.to_le_bytes());
        }
        let d = super::to_disk(&v).unwrap();
        assert_eq!(d.len(), 4 + 4 + 8 + 4 + 4 + 4);
        assert_eq!(super::from_disk(&d).unwrap(), v);
    }
}
