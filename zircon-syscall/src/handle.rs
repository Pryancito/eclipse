use {super::*, core::convert::TryFrom};

/// The rights a duplicated or replaced handle ends up with.
///
/// `ZX_RIGHT_SAME_RIGHTS` is a sentinel (bit 31), not a right: no object ever
/// has it, so a handle that ends up holding it holds nothing else either and
/// every later use of it is `ACCESS_DENIED`. Which is what
/// `zx_handle_replace(h, ZX_RIGHT_SAME_RIGHTS)` produced -- `duplicate` answered
/// the sentinel with the source handle's rights and `replace` answered it with
/// the sentinel itself. One decision, written twice, drifted.
///
/// Zircon spells the sentinel test as an exact comparison and lets anything
/// mixed with it fall through to the subset check below, where it is refused
/// because no source handle has bit 31. Testing it with `contains` -- as both
/// callers did -- quietly accepted `SAME_RIGHTS | READ`.
///
/// `handle_table::replacement_rights` is proved never to answer more than the
/// handle holds. What it answers is the handle's rights or `requested`, so the
/// truncation keeps every bit.
fn replacement_rights(handle_rights: Rights, requested: Rights) -> ZxResult<Rights> {
    handle_table::replacement_rights(handle_rights.bits(), requested.bits())
        .map(Rights::from_bits_truncate)
        .ok_or(ZxError::INVALID_ARGS)
}

/// How many values `zx_handle_close_many` reads from the caller at once.
const CLOSE_MANY_CHUNK: usize = 1024;

impl Syscall<'_> {
    /// Creates a duplicate of handle.
    ///
    /// Referring to the same underlying object, with new access rights rights.
    pub fn sys_handle_duplicate(
        &self,
        handle_value: HandleValue,
        rights: u32,
        mut new_handle_value: UserOutPtr<HandleValue>,
    ) -> ZxResult {
        let rights = Rights::try_from(rights)?;
        info!(
            "handle.dup: handle={:#x?}, rights={:?}",
            handle_value, rights
        );
        let proc = self.thread.proc();
        let new_value = proc.dup_handle_operating_rights(handle_value, |handle_rights| {
            if !handle_rights.contains(Rights::DUPLICATE) {
                return Err(ZxError::ACCESS_DENIED);
            }
            replacement_rights(handle_rights, rights)
        })?;
        install_handle_value(proc, new_value, &mut new_handle_value)
    }

    /// Close a handle and reclaim the underlying object if no other handles to it exist.
    pub fn sys_handle_close(&self, handle: HandleValue) -> ZxResult {
        info!("handle.close: handle={:?}", handle);
        if handle == INVALID_HANDLE {
            return Ok(());
        }
        let proc = self.thread.proc();
        proc.remove_handle(handle)?;
        Ok(())
    }

    /// Close a number of handles.
    pub fn sys_handle_close_many(
        &self,
        handles: UserInPtr<HandleValue>,
        num_handles: usize,
    ) -> ZxResult {
        info!(
            "handle.close_many: handles=({:#x?}; {:#x?})",
            handles, num_handles,
        );
        let proc = self.thread.proc();
        // Every valid value is closed whatever the ones before it were, and
        // a bad one only decides the answer: Zircon's `RemoveHandles`. This
        // used to stop at the first bad value, so the handles after it stayed
        // open while the caller, told the call failed, had no way to know
        // which ones.
        //
        // A chunk at a time: `num_handles` is the caller's, and reading them
        // all at once had the kernel heap hold as many as it named (4 bytes
        // each, gigabytes for a big enough mapping) when a table holds at most
        // `MAX_HANDLE_COUNT`. A value is closed once, so a chunk that names
        // one already gone is the same `BAD_HANDLE` the whole array was.
        let mut answer = Ok(());
        let mut values = alloc::vec![INVALID_HANDLE; num_handles.min(CLOSE_MANY_CHUNK)];
        for at in (0..num_handles).step_by(CLOSE_MANY_CHUNK) {
            let chunk = &mut values[..(num_handles - at).min(CLOSE_MANY_CHUNK)];
            handles.add(at).read_into(chunk)?;
            let named: alloc::vec::Vec<HandleValue> = chunk
                .iter()
                .copied()
                .filter(|&value| value != INVALID_HANDLE)
                .collect();
            if let Err(e) = proc.remove_handles(&named) {
                answer = Err(e);
            }
        }
        answer
    }

    /// Creates a replacement for handle.
    ///
    /// Referring to the same underlying object, with new access rights rights.
    pub fn sys_handle_replace(
        &self,
        handle_value: HandleValue,
        rights: u32,
        mut out: UserOutPtr<HandleValue>,
    ) -> ZxResult {
        let rights = Rights::try_from(rights)?;
        info!(
            "handle.replace: handle={:#x?}, rights={:?}",
            handle_value, rights
        );
        let proc = self.thread.proc();
        // The old handle goes away below, so a bad `out` used to leave the
        // caller with no handle to the object at all.
        check_out(proc, &out)?;
        // One step: see `replace_handle_operating_rights` for the leak the
        // duplicate-then-remove pair had. `out` was checked above, so only
        // a mapping torn down by a sibling between that check and the write
        // below can still lose the handle, as in Zircon, where the old
        // handle is gone whatever happens to the new one.
        let new_value = proc.replace_handle_operating_rights(handle_value, |handle_rights| {
            replacement_rights(handle_rights, rights)
        })?;
        install_handle_value(proc, new_value, &mut out)
    }
}

#[cfg(test)]
mod replacement_rights_tests {
    use super::*;

    #[test]
    fn the_same_rights_sentinel_gives_back_the_handles_own_rights() {
        // `replace` used to answer this with the sentinel itself, so the
        // replacement handle held bit 31 and nothing else: no TRANSFER, no READ,
        // no WRITE. The handle came back looking valid and then failed
        // ACCESS_DENIED on first use, with nothing saying why.
        let have = Rights::READ | Rights::WRITE | Rights::TRANSFER;
        let got = replacement_rights(have, Rights::SAME_RIGHTS).expect("accepted");
        assert_eq!(got, have);
        assert!(
            !got.contains(Rights::SAME_RIGHTS),
            "the sentinel must never end up on a handle"
        );
    }

    #[test]
    fn a_subset_is_granted_and_anything_more_is_refused() {
        let have = Rights::READ | Rights::WRITE;
        assert_eq!(replacement_rights(have, Rights::READ), Ok(Rights::READ));
        assert_eq!(replacement_rights(have, have), Ok(have));
        assert_eq!(
            replacement_rights(have, Rights::empty()),
            Ok(Rights::empty())
        );
        // Asking for a right the source does not have is INVALID_ARGS, never a
        // silently narrowed handle.
        assert_eq!(
            replacement_rights(have, Rights::READ | Rights::EXECUTE),
            Err(ZxError::INVALID_ARGS)
        );
        assert_eq!(
            replacement_rights(Rights::empty(), Rights::READ),
            Err(ZxError::INVALID_ARGS)
        );
    }

    #[test]
    fn the_sentinel_mixed_with_a_real_right_is_refused() {
        // Tested with `contains`, this took the sentinel branch and handed back
        // every right the source had -- an escalation from a request that Zircon
        // rejects. No object carries bit 31, so the subset check refuses it.
        let have = Rights::READ | Rights::WRITE;
        assert_eq!(
            replacement_rights(have, Rights::SAME_RIGHTS | Rights::READ),
            Err(ZxError::INVALID_ARGS)
        );
    }
}
