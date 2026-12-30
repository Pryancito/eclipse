//! `acct(2)`: turn process accounting on with a file, or off with `NULL`
//! (`linux_object::process::acct`).

use super::*;
use linux_object::process::acct::{self, CAP_SYS_PACCT};

impl Syscall<'_> {
    /// `acct(filename)`.
    pub fn sys_acct(&self, path: UserInPtr<u8>) -> SysResult {
        let lp = self.linux_process();
        if !lp.capable(CAP_SYS_PACCT) {
            return Err(LxError::EPERM);
        }
        if path.is_null() {
            acct::set_file(self.zircon_process(), lp, None)?;
            return Ok(0);
        }
        let path = path.as_c_path()?;
        let inode = lp.lookup_inode_at(FileDesc::CWD, &path, true)?;
        acct::set_file(self.zircon_process(), lp, Some(inode))?;
        Ok(0)
    }
}
