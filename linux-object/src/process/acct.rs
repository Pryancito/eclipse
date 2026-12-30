//! Process accounting, `acct(2)`: one `struct acct_v3` appended to the file
//! named for each process that exits (`kernel/acct.c`).
//!
//! One file for the whole machine, as before PID namespaces had their own.
//! Nothing is written, and nothing is asked of an exit, until `acct` names a
//! file: the recorder is handed to the object layer the first time it does.

use super::*;
use crate::error::{LxError, LxResult};
use alloc::sync::Arc;
use rcore_fs::vfs::{FileType, INode};

/// `CAP_SYS_PACCT`.
pub const CAP_SYS_PACCT: u32 = 20;

/// `sizeof(struct acct_v3)`.
pub const ACCT_V3_LEN: usize = 64;
/// `ACCT_VERSION`, little-endian (`ACCT_BYTEORDER` is 0 there).
const ACCT_VERSION: u8 = 3;
/// `ac_flag` bits.
const AFORK: u8 = 0x01;
const ACORE: u8 = 0x08;
const AXSIG: u8 = 0x10;
/// `AHZ`: the units of every time in a record.
const AHZ: u64 = 100;
const NS_PER_AHZ: u64 = 1_000_000_000 / AHZ;

lazy_static::lazy_static! {
    /// The file, and the offset the next record goes at if the file is not
    /// longer than that by then: two exits at once each get a place of
    /// their own, and neither writes under the lock.
    static ref ACCT_FILE: Mutex<Option<(Arc<dyn INode>, usize)>> = Mutex::new(None);
}

/// `encode_comp_t`: 13 bits of mantissa, a base-8 exponent in the top 3,
/// rounded; `0xffff` when it does not fit.
pub fn encode_comp_t(mut value: u64) -> u16 {
    const MANTSIZE: u32 = 13;
    const EXPSIZE: u32 = 3;
    const MAXFRACT: u64 = (1 << MANTSIZE) - 1;
    let (mut exp, mut rnd) = (0u32, 0u64);
    while value > MAXFRACT {
        rnd = value & (1 << (EXPSIZE - 1));
        value >>= EXPSIZE;
        exp += 1;
    }
    if rnd != 0 {
        value += 1;
        if value > MAXFRACT {
            value >>= EXPSIZE;
            exp += 1;
        }
    }
    if exp > (1 << EXPSIZE) - 1 {
        return !0;
    }
    ((exp << MANTSIZE) as u64 + value) as u16
}

/// `encode_float`: `value` as the bits of an IEEE single, truncated.
pub fn encode_float(mut value: u64) -> u32 {
    if value == 0 {
        return 0;
    }
    let mut exp: u32 = 190;
    while (value as i64) > 0 {
        value <<= 1;
        exp -= 1;
    }
    ((value >> 40) as u32 & 0x7f_ffff) | (exp << 23)
}

/// What one record says, before it is laid out.
pub struct Record {
    pub flag: u8,
    pub tty: u16,
    pub exitcode: u32,
    pub uid: u32,
    pub gid: u32,
    pub pid: u32,
    pub ppid: u32,
    /// Seconds since the epoch.
    pub btime: u32,
    pub elapsed_ns: u64,
    pub utime_ns: u64,
    pub stime_ns: u64,
    pub comm: [u8; 16],
}

impl Record {
    /// `struct acct_v3`, as `fill_ac` and `do_acct_process` lay it out.
    pub fn bytes(&self) -> [u8; ACCT_V3_LEN] {
        let mut b = [0u8; ACCT_V3_LEN];
        b[0] = self.flag;
        b[1] = ACCT_VERSION;
        b[2..4].copy_from_slice(&self.tty.to_le_bytes());
        for (i, v) in [
            self.exitcode,
            self.uid,
            self.gid,
            self.pid,
            self.ppid,
            self.btime,
            encode_float(self.elapsed_ns / NS_PER_AHZ),
        ]
        .iter()
        .enumerate()
        {
            b[4 + 4 * i..8 + 4 * i].copy_from_slice(&v.to_le_bytes());
        }
        b[32..34].copy_from_slice(&encode_comp_t(self.utime_ns / NS_PER_AHZ).to_le_bytes());
        b[34..36].copy_from_slice(&encode_comp_t(self.stime_ns / NS_PER_AHZ).to_le_bytes());
        // ac_mem, ac_io, ac_rw, ac_minflt, ac_majflt, ac_swaps: not counted.
        b[48..64].copy_from_slice(&self.comm);
        b
    }
}

/// `acct(path)` once the path is resolved, or `acct(NULL)` with `None`:
/// `EACCES` for anything but a regular file the caller may write.
///
/// The file it stops writing gets one last record, of the caller, as it
/// stands (`acct_pin_kill` runs `do_acct_process` on `current`).
pub fn set_file(caller: &Process, lp: &LinuxProcess, file: Option<Arc<dyn INode>>) -> LxResult<()> {
    if let Some(inode) = &file {
        let metadata = inode.metadata()?;
        match metadata.type_ {
            // `file_open_name(O_WRONLY | O_APPEND)` says so first.
            FileType::Dir => return Err(LxError::EISDIR),
            FileType::File => {}
            _ => return Err(LxError::EACCES),
        }
        lp.check_access(&metadata, 0o2, true)?;
        zircon_object::task::set_exit_recorder(record_exit);
    }
    if is_on() {
        record_exit(caller, 0);
    }
    *ACCT_FILE.lock() = file.map(|f| (f, 0));
    Ok(())
}

/// Whether accounting is on.
pub fn is_on() -> bool {
    ACCT_FILE.lock().is_some()
}

/// The exit of `proc` with `retcode` (as `Process::exit` takes it), written
/// to the accounting file if there is one.
fn record_exit(proc: &Process, retcode: i64) {
    let Some(file) = ACCT_FILE.lock().as_ref().map(|(f, _)| f.clone()) else {
        return;
    };
    let Some(lp) = proc.try_linux() else {
        return;
    };
    let creds = lp.credentials();
    let now = kernel_hal::timer::timer_now().as_nanos() as u64;
    let start = lp.start_time_ns();
    let boot = kernel_hal::timer::wall_clock_now()
        .saturating_sub(kernel_hal::timer::timer_now())
        .as_nanos() as u64;
    let (utime_ns, stime_ns) = proc.cpu_time_ns();
    let mut comm = [0u8; 16];
    let name = crate::fs::proc_comm(proc);
    let n = name.len().min(15);
    comm[..n].copy_from_slice(&name.as_bytes()[..n]);
    let mut flag = 0;
    if !lp.has_execed() {
        flag |= AFORK;
    }
    if retcode < 0 {
        flag |= AXSIG;
        if -retcode & 0x80 != 0 {
            flag |= ACORE;
        }
    }
    let record = Record {
        flag,
        tty: crate::fs::ctty::stat_fields(lp).0 as u16,
        exitcode: wait_status_exited(retcode) as u32,
        uid: creds.ruid,
        gid: creds.rgid,
        pid: proc.id() as u32,
        ppid: lp.parent().map(|p| p.id() as u32).unwrap_or(0),
        btime: ((boot + start) / 1_000_000_000) as u32,
        elapsed_ns: now.saturating_sub(start),
        utime_ns,
        stime_ns,
        comm,
    };
    // `O_APPEND`: at the end as it is now, one record at a time.
    let Ok(size) = file.metadata().map(|m| m.size) else {
        return;
    };
    let at = {
        let mut slot = ACCT_FILE.lock();
        match slot.as_mut() {
            Some((f, next)) if Arc::ptr_eq(f, &file) => {
                let at = size.max(*next);
                *next = at + ACCT_V3_LEN;
                at
            }
            // Turned off or moved on meanwhile.
            _ => return,
        }
    };
    let _ = file.write_at(at, &record.bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::convert::TryInto;

    #[test]
    fn small_values_are_exact_and_big_ones_take_an_exponent() {
        assert_eq!(encode_comp_t(0), 0);
        assert_eq!(encode_comp_t(8191), 8191);
        // 8192 = 1024 * 8: mantissa 1024, exponent 1.
        assert_eq!(encode_comp_t(8192), (1 << 13) | 1024);
        assert_eq!(encode_comp_t(u64::MAX), 0xffff);
    }

    #[test]
    fn a_float_is_the_bits_of_the_single_it_stands_for() {
        for v in [1u64, 2, 3, 100, 12345, 1 << 30] {
            assert_eq!(encode_float(v), (v as f32).to_bits(), "{v}");
        }
        assert_eq!(encode_float(0), 0);
    }

    #[test]
    fn a_record_is_laid_out_as_acct_v3() {
        let mut comm = [0u8; 16];
        comm[..4].copy_from_slice(b"true");
        let r = Record {
            flag: AFORK,
            tty: 0x8801,
            exitcode: 0x100,
            uid: 1000,
            gid: 100,
            pid: 42,
            ppid: 1,
            btime: 1_700_000_000,
            elapsed_ns: 2_000_000_000,
            utime_ns: 30_000_000,
            stime_ns: 10_000_000,
            comm,
        };
        let b = r.bytes();
        assert_eq!(&b[..4], &[AFORK, 3, 0x01, 0x88]);
        assert_eq!(u32::from_le_bytes(b[4..8].try_into().unwrap()), 0x100);
        assert_eq!(u32::from_le_bytes(b[16..20].try_into().unwrap()), 42);
        assert_eq!(
            f32::from_bits(u32::from_le_bytes(b[28..32].try_into().unwrap())),
            200.0
        );
        assert_eq!(u16::from_le_bytes(b[32..34].try_into().unwrap()), 3);
        assert_eq!(&b[48..52], b"true");
    }
}
