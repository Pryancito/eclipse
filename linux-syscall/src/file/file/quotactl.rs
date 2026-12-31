//! `quotactl(2)`: the disk quota of the filesystem mounted from a block
//! device. The commands are decoded in `linux_object::fs::quota`; here the
//! device and `Q_QUOTAON`'s file are looked up and the caller's buffer read
//! and written (`SYSCALL_DEFINE4(quotactl, ...)`).

use super::*;
use linux_object::fs::quota;

impl Syscall<'_> {
    /// `quotactl(cmd, special, id, addr)`: `cmd` is `QCMD(command, type)`.
    pub fn sys_quotactl(
        &self,
        cmd: u32,
        special: UserInPtr<u8>,
        id: u32,
        addr: usize,
    ) -> SysResult {
        let (cmds, t) = (cmd >> quota::SUBCMDSHIFT, cmd & quota::SUBCMDMASK);
        if t as usize >= quota::MAXQUOTAS {
            return Err(LxError::EINVAL);
        }
        let proc = self.linux_process();
        if special.is_null() {
            if cmds == quota::Q_SYNC {
                quota::sync_all();
                return Ok(0);
            }
            return Err(LxError::ENODEV);
        }
        // `Q_QUOTAON`'s quota file, looked up before the device and its
        // error kept for when the filesystem asks for it.
        let file = (cmds == quota::Q_QUOTAON).then(|| {
            let path = UserInPtr::<u8>::from(addr).as_c_path()?;
            proc.lookup_inode(&path)
        });
        let special = special.as_c_path()?;
        let dev = proc.lookup_inode(&special)?;
        let fs = quota::filesystem_on_device(&dev)?;
        let ops = quota::quota_ops_of(&fs).ok_or(LxError::ENOSYS)?;
        let creds = proc.credentials();
        let groups = proc.groups();
        let in_egroup = |g: u32| creds.egid == g || groups.contains(&g);
        let who = quota::Caller {
            euid: creds.euid,
            in_egroup: &in_egroup,
            sys_admin: proc.capable(linux_object::process::CAP_SYS_ADMIN),
        };
        let input = |n: usize| -> LxResult<alloc::vec::Vec<u8>> {
            Ok(UserInPtr::<u8>::from(addr).read_array(n)?)
        };
        let out = quota::do_quotactl(&*ops, &who, t as usize, cmds, id, &input, file)?;
        if !out.is_empty() {
            UserOutPtr::<u8>::from(addr).write_array(&out)?;
        }
        Ok(0)
    }
}
