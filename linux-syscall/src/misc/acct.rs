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
        let (inode, walked) = lp.lookup_inode_walked(FileDesc::CWD, &path, true)?;
        // `acct_on` opens the file `O_WRONLY|O_APPEND`: on a read-only mount
        // that is `EROFS` (LTP acct01), whatever the file's own mode says.
        if inode.metadata()?.type_ == rcore_fs::vfs::FileType::File
            && linux_object::fs::path_is_read_only(&walked.path())
        {
            return Err(LxError::EROFS);
        }
        acct::set_file(self.zircon_process(), lp, Some(inode))?;
        Ok(0)
    }
}

#[cfg(test)]
mod tests;
