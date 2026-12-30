//! The child `waitid(2)` reports: shared by the syscall and by
//! `IORING_OP_WAITID`, whose multishot form looks first (`WNOWAIT`) and
//! reaps only once it has a buffer to put the report in.

use super::*;

impl Syscall<'_> {
    /// Find (and, unless `WNOWAIT`, reap) the child `waitid` would report:
    /// its koid, status word, CPU times and uid; `None` for a `WNOHANG` that
    /// found nothing. `reap_override` replaces the `WNOWAIT` of `options`.
    pub(crate) async fn waitid_find(
        &self,
        idtype: i32,
        id: usize,
        options: u32,
        reap_override: Option<bool>,
    ) -> LxResult<Option<(KoID, i32, linux_object::process::ChildCpu, u32)>> {
        let WaitOptions {
            nohang,
            reap,
            interest: (exited, stopped, continued),
            children,
            nothread,
        } = waitid_options(options)?;
        let reap = reap_override.unwrap_or(reap);
        let interest = WaitInterest {
            exited,
            stopped,
            continued,
            children,
            thread: nothread.then(|| self.thread.id()),
        };
        let caller = self.zircon_process();

        let res = match idtype {
            P_PID => {
                // `kernel_waitid`: an `id_t` read as a `pid_t`, positive.
                let id = crate::intarg::waitid_id(id, false)?;
                let koid = self.vpid(id as KoID);
                match wait_child_reporting(caller, koid, nohang, reap, interest).await {
                    Ok((code, cpu, uid)) => Ok(Some((koid, code, cpu, uid))),
                    Err(LxError::EAGAIN) if nohang => Ok(None),
                    Err(e) => Err(e),
                }
            }
            P_PIDFD => {
                // `if (upid < 0) return -EINVAL;`, before the descriptor is
                // looked up: -1, and `PIDFD_SELF_THREAD` (-10000), which no
                // `waitid` takes, were `EBADF`.
                let fd = crate::intarg::waitid_id(id, true)?;
                let pidfd = PidFd::from_file_like(self.linux_process().get_file_like(fd.into())?)?;
                let target = pidfd.target();
                // A thread that is not a leader is nobody's child.
                if pidfd.thread().is_some() || !is_child_process(caller, target) {
                    return Err(LxError::ECHILD);
                }
                // `kernel_waitid`: `O_NONBLOCK` on the pidfd forces `WNOHANG`
                // for the wait; an empty result becomes `EAGAIN` only when the
                // caller did not already ask for `WNOHANG`. An early return of
                // `EAGAIN` whenever the child was still running skipped
                // `WSTOPPED`/`WCONTINUED` that were already waitable.
                let wait_nohang = nohang || FileLike::flags(pidfd.as_ref()).non_block();
                match wait_child_reporting(caller, target.id(), wait_nohang, reap, interest).await {
                    Ok((code, cpu, uid)) => Ok(Some((target.id(), code, cpu, uid))),
                    Err(LxError::EAGAIN) => {
                        pidfd_waitid_empty(nohang)?;
                        Ok(None)
                    }
                    Err(e) => Err(e),
                }
            }
            P_ALL => match wait_child_any_reporting(caller, nohang, reap, interest, None).await {
                Ok(found) => Ok(Some(found)),
                Err(LxError::EAGAIN) if nohang => Ok(None),
                Err(e) => Err(e),
            },
            P_PGID => {
                // Zero is the caller's own group; a negative id is EINVAL.
                let id = crate::intarg::waitid_id(id, true)?;
                let pgid = if id == 0 {
                    linux_object::process::get_process_pgid(caller.id()).unwrap_or(caller.id())
                } else {
                    self.vpid(id as KoID)
                };
                match wait_child_any_reporting(caller, nohang, reap, interest, Some(pgid)).await {
                    Ok(found) => Ok(Some(found)),
                    Err(LxError::EAGAIN) if nohang => Ok(None),
                    Err(e) => Err(e),
                }
            }
            _ => return Err(LxError::EINVAL),
        };
        res
    }
}
