//! fs-verity built-in signatures (`fs/verity/signature.c`): whether every
//! verity file must be signed (`/proc/sys/fs/verity/require_signatures`),
//! and the check of a file's signature against the certificates of the
//! `.fs-verity` keyring ([`crate::process::keys::fs_verity_keyring`]).
//!
//! The check is made where Linux makes it, when a file's verity info is
//! built: at `FS_IOC_ENABLE_VERITY` and the first time a verity file is
//! opened on a mount.

use core::sync::atomic::{AtomicBool, Ordering};

use fsverity::sig::{verify_pkcs7, SigError};
use fsverity::Info;

use crate::error::{LxError, LxResult};
use crate::process::keys::fs_verity_keyring;

/// `fsverity_require_signatures`.
pub static REQUIRE_SIGNATURES: AtomicBool = AtomicBool::new(false);

/// `fsverity_verify_signature`: `EPERM` for an unsigned file when
/// signatures are required, `ENOKEY` when the keyring is empty or names no
/// signer, `EKEYREJECTED` for a signature that does not verify, `EBADMSG`
/// for one that does not parse.
pub fn check(info: &Info) -> LxResult<()> {
    let sig = info.signature();
    if sig.is_empty() {
        if REQUIRE_SIGNATURES.load(Ordering::Relaxed) {
            warn!("fs-verity: require_signatures=1, rejecting unsigned file!");
            return Err(LxError::EPERM);
        }
        return Ok(());
    }
    let certs = fs_verity_keyring().certificates();
    if certs.is_empty() {
        warn!("fs-verity: keyring is empty, rejecting signed file!");
        return Err(LxError::ENOKEY);
    }
    verify_pkcs7(&info.formatted_digest(), sig, certs.iter().map(|c| &**c)).map_err(|e| {
        warn!("fs-verity: file signature refused: {:?}", e);
        match e {
            SigError::BadMessage => LxError::EBADMSG,
            SigError::NoKey => LxError::ENOKEY,
            SigError::Rejected => LxError::EKEYREJECTED,
            SigError::NotSupported => LxError::ENOPKG,
        }
    })
}
