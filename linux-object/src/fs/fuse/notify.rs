//! Notifications a server writes (`unique` 0): what it changed behind the
//! kernel's back, so the caches drop what it says is stale.

use super::abi;
use super::conn::Conn;
use crate::error::LxError;

const INVAL_INODE: i32 = 2;
const INVAL_ENTRY: i32 = 3;
const DELETE: i32 = 6;

/// The notification `code` (the header's `error` field) with `p`.
pub fn notify(conn: &Conn, code: i32, p: &[u8]) -> Result<(), LxError> {
    let fs = conn.fs.lock().upgrade();
    match code {
        INVAL_INODE => {
            let ino = abi::u64_at(p, 0).ok_or(LxError::EINVAL)?;
            if let Some(node) = fs.as_ref().and_then(|fs| fs.node(ino)) {
                node.drop_all();
            }
            Ok(())
        }
        INVAL_ENTRY | DELETE => {
            let (head, len_at) = if code == DELETE { (24, 16) } else { (16, 8) };
            let parent = abi::u64_at(p, 0).ok_or(LxError::EINVAL)?;
            let len = abi::u32_at(p, len_at).ok_or(LxError::EINVAL)? as usize;
            if len > abi::NAME_MAX || p.len() < head + len {
                return Err(LxError::EINVAL);
            }
            let name = core::str::from_utf8(&p[head..head + len]).map_err(|_| LxError::EINVAL)?;
            if let Some(node) = fs.as_ref().and_then(|fs| fs.node(parent)) {
                node.drop_name(name);
            }
            Ok(())
        }
        _ => Err(LxError::EINVAL),
    }
}
