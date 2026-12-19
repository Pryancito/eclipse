use {
    super::*,
    zircon_object::{debuglog::*, dev::*},
};

/// `ZX_LOG_FLAG_READABLE`: the only non-zero `options` `zx_debuglog_create`
/// accepts (`zircon/system/public/zircon/syscalls/log.h`).
const FLAG_READABLE: u32 = 0x4000_0000;

/// Validate `zx_debuglog_create`'s `options`: only `0` and
/// `ZX_LOG_FLAG_READABLE` are legal (`ZX_ERR_INVALID_ARGS` otherwise).
/// Unknown bits used to succeed and also poison every later
/// `debuglog_write` via `flags | self.flags`.
fn debuglog_create_options(options: u32) -> ZxResult {
    if options & !FLAG_READABLE != 0 {
        return Err(ZxError::INVALID_ARGS);
    }
    Ok(())
}

impl Syscall<'_> {
    /// Create a kernel managed debuglog reader or writer.
    pub fn sys_debuglog_create(
        &self,
        rsrc: HandleValue,
        options: u32,
        mut target: UserOutPtr<HandleValue>,
    ) -> ZxResult {
        info!(
            "debuglog.create: resource_handle={:#x?}, options={:#x?}",
            rsrc, options,
        );
        let proc = self.thread.proc();
        if rsrc != 0 {
            // Handle first when a resource is supplied.
            proc.get_object::<Resource>(rsrc)?
                .validate_system(SystemResource::Debuglog)?;
        }
        debuglog_create_options(options)?;
        let dlog = DebugLog::create(options);
        let dlog_right = if options & FLAG_READABLE == 0 {
            Rights::DEFAULT_DEBUGLOG
        } else {
            Rights::DEFAULT_DEBUGLOG | Rights::READ
        };
        install_handle(proc, Handle::new(dlog, dlog_right), &mut target)
    }

    /// Write log entry to debuglog.
    pub fn sys_debuglog_write(
        &self,
        handle_value: HandleValue,
        options: u32,
        buf: UserInPtr<u8>,
        len: usize,
    ) -> ZxResult {
        info!(
            "debuglog.write: handle={:#x?}, options={:#x?}, buf=({:#x?}; {:#x?})",
            handle_value, options, buf, len,
        );
        let proc = self.thread.proc();
        let dlog = proc.get_object_with_rights::<DebugLog>(handle_value, Rights::WRITE)?;
        const LOG_FLAGS_MASK: u32 = 0x10;
        // Handle first: bad options used to hide BAD_HANDLE / WRONG_TYPE.
        if options & !LOG_FLAGS_MASK != 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        // The record takes bytes, not text: a line cut at `DLOG_MAX_DATA` in
        // the middle of a multi-byte character, or one with a stray byte,
        // used to be refused whole as invalid UTF-8.
        let datalen = len.min(DLOG_MAX_DATA);
        let data = buf.read_array(datalen)?;
        dlog.write(Severity::Info, options, self.thread.id(), proc.id(), &data);
        // print to kernel console
        kernel_hal::console::console_write_str(&alloc::string::String::from_utf8_lossy(&data));
        if data.last() != Some(&b'\n') {
            kernel_hal::console::console_write_str("\n");
        }
        Ok(())
    }

    /// Read log entries from debuglog.
    ///
    /// Answers with the number of bytes read, which `zx_debuglog_read` returns
    /// as a positive status. It used to be smuggled out as
    /// `Err(transmute::<u32, ZxError>(len))`: a `ZxError` holding a value that
    /// is not one of its variants, which is undefined behaviour the moment
    /// anything looks at it -- and the dispatcher's own `info!` line formats
    /// every result with `{:?}`.
    pub fn sys_debuglog_read(
        &self,
        handle_value: HandleValue,
        options: u32,
        mut buf: UserOutPtr<u8>,
        len: usize,
    ) -> ZxResult<usize> {
        info!(
            "debuglog.read: handle={:#x?}, options={:#x?}, buf=({:#x?}; {:#x?})",
            handle_value, options, buf, len,
        );
        let proc = self.thread.proc();
        let dlog = proc.get_object_with_rights::<DebugLog>(handle_value, Rights::READ)?;
        // Handle first: options!=0 used to hide BAD_HANDLE / WRONG_TYPE.
        if options != 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        let mut buffer = [0; DLOG_MAX_LEN];
        // The whole record or none of it: `min(len)` used to hand back the
        // head of a record and swallow the rest, which no later read can ask
        // for again.
        let actual_len = dlog.read_within(&mut buffer, len)?;
        if actual_len == 0 {
            return Err(ZxError::SHOULD_WAIT);
        }
        buf.write_array(&buffer[..actual_len])?;
        Ok(actual_len)
    }
}

#[cfg(test)]
mod debuglog_create_options_tests {
    use super::*;

    #[test]
    fn zero_and_readable_are_ok() {
        assert_eq!(debuglog_create_options(0), Ok(()));
        assert_eq!(debuglog_create_options(FLAG_READABLE), Ok(()));
    }

    #[test]
    fn any_other_bit_is_invalid_args() {
        assert_eq!(
            debuglog_create_options(1),
            Err(ZxError::INVALID_ARGS),
            "bit 0 used to poison every later write"
        );
        assert_eq!(debuglog_create_options(0x10), Err(ZxError::INVALID_ARGS));
        assert_eq!(
            debuglog_create_options(FLAG_READABLE | 1),
            Err(ZxError::INVALID_ARGS)
        );
        assert_eq!(
            debuglog_create_options(u32::MAX),
            Err(ZxError::INVALID_ARGS)
        );
    }
}
