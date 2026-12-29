//! The `prctl(2)` options of `security/commoncap.c`'s `cap_task_prctl`:
//! the keep-caps flag, the securebits and the ambient set. Each acts on the
//! CALLING thread's credentials, as on Linux (`thread_creds`).

use super::*;
use linux_object::process::CAP_LAST_CAP;

/// `<linux/prctl.h>`.
pub(super) const PR_GET_SECUREBITS: i32 = 27;
/// See [`PR_GET_SECUREBITS`].
pub(super) const PR_SET_SECUREBITS: i32 = 28;
/// See [`PR_GET_SECUREBITS`].
pub(super) const PR_CAP_AMBIENT: i32 = 47;

/// The `arg2` of `PR_CAP_AMBIENT`.
const PR_CAP_AMBIENT_IS_SET: usize = 1;
const PR_CAP_AMBIENT_RAISE: usize = 2;
const PR_CAP_AMBIENT_LOWER: usize = 3;
const PR_CAP_AMBIENT_CLEAR_ALL: usize = 4;

/// What `PR_CAP_AMBIENT` asks, its arguments checked as `cap_task_prctl`
/// checks them: `CLEAR_ALL` with every other argument 0, the rest with a
/// valid capability in `arg3` and 0 in `arg4` and `arg5`.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum AmbientOp {
    IsSet(u32),
    Raise(u32),
    Lower(u32),
    ClearAll,
}

pub(super) fn ambient_op(a2: usize, a3: usize, a4: usize, a5: usize) -> LxResult<AmbientOp> {
    if a2 == PR_CAP_AMBIENT_CLEAR_ALL {
        if a3 != 0 || a4 != 0 || a5 != 0 {
            return Err(LxError::EINVAL);
        }
        return Ok(AmbientOp::ClearAll);
    }
    if a3 > CAP_LAST_CAP as usize || a4 != 0 || a5 != 0 {
        return Err(LxError::EINVAL);
    }
    let cap = a3 as u32;
    match a2 {
        PR_CAP_AMBIENT_IS_SET => Ok(AmbientOp::IsSet(cap)),
        PR_CAP_AMBIENT_RAISE => Ok(AmbientOp::Raise(cap)),
        PR_CAP_AMBIENT_LOWER => Ok(AmbientOp::Lower(cap)),
        _ => Err(LxError::EINVAL),
    }
}

impl Syscall<'_> {
    /// `PR_SET_KEEPCAPS`, `PR_GET_KEEPCAPS`, `PR_GET_SECUREBITS`,
    /// `PR_SET_SECUREBITS` and `PR_CAP_AMBIENT`.
    pub(super) fn prctl_caps(
        &self,
        option: i32,
        a2: usize,
        a3: usize,
        a4: usize,
        a5: usize,
    ) -> SysResult {
        let proc = self.linux_process();
        match option {
            PR_SET_KEEPCAPS => {
                let on = keepcaps_arg(a2)?;
                proc.try_set_keep_caps(on)?;
                Ok(0)
            }
            PR_GET_KEEPCAPS => Ok(proc.keep_caps() as usize),
            PR_GET_SECUREBITS => Ok(proc.securebits() as usize),
            PR_SET_SECUREBITS => {
                proc.set_securebits(a2 as u64)?;
                Ok(0)
            }
            PR_CAP_AMBIENT => match ambient_op(a2, a3, a4, a5)? {
                AmbientOp::IsSet(cap) => {
                    Ok((proc.capabilities().ambient & (1u64 << cap) != 0) as usize)
                }
                op => {
                    proc.change_capabilities_with_bits(|caps, bits| match op {
                        AmbientOp::Raise(cap) => caps.ambient_raise(cap, bits),
                        AmbientOp::Lower(cap) => {
                            caps.ambient &= !(1u64 << cap);
                            Ok(())
                        }
                        _ => {
                            caps.ambient = 0;
                            Ok(())
                        }
                    })?;
                    Ok(0)
                }
            },
            _ => Err(LxError::EINVAL),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ambient_arguments_are_checked_like_cap_task_prctl() {
        assert_eq!(ambient_op(4, 0, 0, 0), Ok(AmbientOp::ClearAll));
        assert_eq!(ambient_op(4, 1, 0, 0), Err(LxError::EINVAL));
        assert_eq!(ambient_op(1, 5, 0, 0), Ok(AmbientOp::IsSet(5)));
        assert_eq!(ambient_op(2, 5, 0, 0), Ok(AmbientOp::Raise(5)));
        assert_eq!(ambient_op(3, 5, 0, 0), Ok(AmbientOp::Lower(5)));
        assert_eq!(
            ambient_op(2, CAP_LAST_CAP as usize + 1, 0, 0),
            Err(LxError::EINVAL)
        );
        assert_eq!(ambient_op(2, 5, 1, 0), Err(LxError::EINVAL));
        assert_eq!(ambient_op(5, 5, 0, 0), Err(LxError::EINVAL));
        assert_eq!(ambient_op(0, 0, 0, 0), Err(LxError::EINVAL));
    }
}
