//! `/proc/keys` and `/proc/key-users`.

use alloc::string::String;
use alloc::sync::Arc;
use core::fmt::Write;

use super::{
    all_keys, key_users, now_secs, Caller, KeyNeed, F_INVALIDATED, F_IN_QUOTA, F_NEGATIVE,
    F_REVOKED,
};
use crate::process::ProcessExt;
use crate::thread::ThreadExt;
use zircon_object::task::Thread;

/// The keyrings and credentials of the thread reading, if one is.
fn reader() -> Option<Caller> {
    let arc = kernel_hal::thread::get_current_thread()?;
    let thread = arc.downcast::<Thread>().ok()?;
    let creds = thread.proc().try_linux()?.credentials();
    let keys = thread.lock_linux().keys.clone();
    Some(Caller { creds, keys })
}

/// How long until it expires, as `proc_keys_show` writes it.
fn timeout(expiry: Option<u64>, now: u64) -> String {
    let Some(e) = expiry else {
        return String::from("perm");
    };
    if e <= now {
        return String::from("expd");
    }
    let t = e - now;
    match t {
        t if t < 60 => alloc::format!("{}s", t),
        t if t < 3600 => alloc::format!("{}m", t / 60),
        t if t < 86400 => alloc::format!("{}h", t / 3600),
        t if t < 7 * 86400 => alloc::format!("{}d", t / 86400),
        t => alloc::format!("{}w", t / (7 * 86400)),
    }
}

/// `/proc/keys`: every key the reader may view (possession counted), one
/// line each: serial, flags, usage, timeout, permissions, owner, type and
/// what the type says.
pub fn proc_keys() -> String {
    let caller = reader();
    let now = now_secs();
    let mut out = String::new();
    for key in all_keys() {
        if let Some(c) = &caller {
            let possessed = c.possesses(&key);
            if !key.permits(&c.creds, possessed, KeyNeed::View) {
                continue;
            }
        }
        let (flags, expiry, perm, uid, gid) = {
            let st = key.state.lock();
            (st.flags, st.expiry, st.perm, st.uid, st.gid)
        };
        let f = |bit: u32, c: char| if flags & bit != 0 { c } else { '-' };
        let _ = writeln!(
            out,
            "{:08x} {}{}{}{}{}{}{} {:5} {:>4} {:08x} {:5} {:5} {:<9.9} {}",
            key.serial(),
            if flags & F_NEGATIVE == 0 { 'I' } else { '-' },
            f(F_REVOKED, 'R'),
            '-',
            f(F_IN_QUOTA, 'Q'),
            '-',
            f(F_NEGATIVE, 'N'),
            f(F_INVALIDATED, 'i'),
            Arc::strong_count(&key) - 1,
            timeout(expiry, now),
            perm,
            uid as i32,
            gid as i32,
            key.type_name(),
            key.proc_describe(),
        );
    }
    out
}

/// `/proc/key-users`: per user, `uid: usage nkeys/nikeys qnkeys/maxkeys
/// qnbytes/maxbytes`.
pub fn proc_key_users() -> String {
    let mut out = String::new();
    for (uid, usage, nkeys, nikeys, qnkeys, qnbytes) in key_users() {
        let (maxkeys, maxbytes) = super::quota_limits(uid);
        let _ = writeln!(
            out,
            "{:5}: {:5} {}/{} {}/{} {}/{}",
            uid, usage, nkeys, nikeys, qnkeys, maxkeys, qnbytes, maxbytes
        );
    }
    out
}
