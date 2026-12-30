//! `security.capability` across user namespaces (`cap_convert_nscap`,
//! `cap_inode_getsecurity`): file capabilities set from inside a user
//! namespace are stored as a v3 value whose `rootid` is the kernel uid of
//! that namespace's root, and a read gives each namespace the value as it
//! sees it: v3 with the root it maps, v2 where the root is its own (or an
//! ancestor's) root, `EOVERFLOW` where it is neither. generic/633's
//! `fscaps` test reads a capability set for rootid 10000 as rootid 0 from a
//! namespace mapping 0 to 10000.

use alloc::sync::Arc;
use alloc::vec::Vec;
use linux_object::error::{LxError, LxResult};
use linux_object::process::{IdKind, UserNamespace};

pub(super) const NAME: &str = "security.capability";

const REVISION_MASK: u32 = 0xff00_0000;
const REVISION_2: u32 = 0x0200_0000;
const REVISION_3: u32 = 0x0300_0000;
const FLAGS_EFFECTIVE: u32 = 0x1;
/// `XATTR_CAPS_SZ_2` and `_3`: the magic, two `{permitted, inheritable}`
/// pairs, and for v3 the root id.
const SZ_2: usize = 20;
const SZ_3: usize = 24;

fn magic(v: &[u8]) -> u32 {
    u32::from_le_bytes([v[0], v[1], v[2], v[3]])
}

/// The root id a valid value names: 0 for v2. `None` for any other value.
fn root_of(v: &[u8]) -> Option<u32> {
    match v.len() {
        SZ_2 if magic(v) & REVISION_MASK == REVISION_2 => Some(0),
        SZ_3 if magic(v) & REVISION_MASK == REVISION_3 => {
            Some(u32::from_le_bytes([v[20], v[21], v[22], v[23]]))
        }
        _ => None,
    }
}

fn rebuild(v: &[u8], root: Option<u32>) -> Vec<u8> {
    let mut m = match root {
        Some(_) => REVISION_3,
        None => REVISION_2,
    };
    m |= magic(v) & FLAGS_EFFECTIVE;
    let mut out = Vec::with_capacity(SZ_3);
    out.extend_from_slice(&m.to_le_bytes());
    out.extend_from_slice(&v[4..SZ_2]);
    if let Some(r) = root {
        out.extend_from_slice(&r.to_le_bytes());
    }
    out
}

/// What a `setxattr` from a caller in `ns` stores (`cap_convert_nscap`):
/// `None` keeps the value as given (a v2 one from the initial namespace).
pub(super) fn on_set(value: &[u8], ns: &Arc<UserNamespace>) -> LxResult<Option<Vec<u8>>> {
    let root = root_of(value).ok_or(LxError::EINVAL)?;
    if value.len() == SZ_2 && ns.is_initial() {
        return Ok(None);
    }
    let kroot = ns.down(IdKind::Uid, root).ok_or(LxError::EINVAL)?;
    Ok(Some(rebuild(value, Some(kroot))))
}

/// What a `getxattr` from a caller in `ns` reads of `stored`
/// (`cap_inode_getsecurity`).
pub(super) fn on_get(stored: Vec<u8>, ns: &Arc<UserNamespace>) -> LxResult<Vec<u8>> {
    let Some(kroot) = root_of(&stored) else {
        return Err(LxError::EINVAL);
    };
    match ns.up(IdKind::Uid, kroot) {
        Some(mapped) if mapped != 0 => return Ok(rebuild(&stored, Some(mapped))),
        _ => {}
    }
    // `vfsuid_root_in_currentns`: the root of this namespace or of one of
    // its ancestors.
    let mut at = Some(ns);
    while let Some(n) = at {
        if n.up(IdKind::Uid, kroot) == Some(0) {
            return Ok(if stored.len() == SZ_2 {
                stored
            } else {
                rebuild(&stored, None)
            });
        }
        at = n.parent();
    }
    Err(LxError::EOVERFLOW)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v3(root: u32) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&(REVISION_3 | 1).to_le_bytes());
        v.extend_from_slice(&[0x00, 0x20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        v.extend_from_slice(&root.to_le_bytes());
        v
    }

    fn child(first: u32) -> Arc<UserNamespace> {
        let init = UserNamespace::initial();
        let ns = UserNamespace::new_child(&init, 0, 0).unwrap();
        let map = alloc::format!("0 {} 10000", first);
        ns.write_map(IdKind::Uid, &map, &init, (0, 0), true, true)
            .unwrap();
        ns
    }

    #[test]
    fn a_value_reads_as_each_namespace_sees_its_root() {
        let init = UserNamespace::initial();
        assert_eq!(on_get(v3(1000), &init).unwrap(), v3(1000));
        let ns = child(10000);
        assert_eq!(on_get(v3(1000), &ns), Err(LxError::EOVERFLOW));
        let v2 = on_get(v3(10000), &ns).unwrap();
        assert_eq!(v2.len(), SZ_2);
        assert_eq!(magic(&v2), REVISION_2 | 1);
        assert_eq!(on_get(v3(10005), &ns).unwrap(), v3(5));
    }

    #[test]
    fn a_value_set_in_a_namespace_names_its_kernel_root() {
        let init = UserNamespace::initial();
        let v2 = rebuild(&v3(0), None);
        assert_eq!(on_set(&v2, &init).unwrap(), None);
        assert_eq!(on_set(&v3(1000), &init).unwrap(), Some(v3(1000)));
        let ns = child(10000);
        assert_eq!(on_set(&v2, &ns).unwrap(), Some(v3(10000)));
        assert_eq!(on_set(&v3(20000), &ns), Err(LxError::EINVAL));
        assert_eq!(on_set(&[1, 2, 3], &init), Err(LxError::EINVAL));
    }
}
