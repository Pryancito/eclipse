//! The context a new thread starts with, out of `task.rs` for its size.

use super::*;

impl Syscall<'_> {
    /// Give the child the thread pointer its ABI means by `newtls`.
    ///
    /// For a native process that word **is** the thread pointer, and this is
    /// the `set_field` it always was. For a **32-bit** one it is a pointer to
    /// a `struct user_desc`, because i386 keeps its thread pointer in a
    /// segment base and not in an MSR: the sixteen bytes have to be read and
    /// turned into a descriptor in the child's own slots. Writing the word
    /// itself there would give the thread a `%gs` base of whatever address
    /// the descriptor happened to live at.
    ///
    /// Linux draws the same line in the same place: `copy_thread` calls the
    /// architecture's `set_new_tls`, which for a 32-bit task is
    /// `do_set_thread_area`. See [`crate::compat32::tls`].
    pub(super) fn set_child_thread_pointer(
        &self,
        new_ctx: &mut kernel_hal::context::UserContext,
        newtls: usize,
    ) -> LxResult<()> {
        #[cfg(target_arch = "x86_64")]
        if self.linux_process().abi().is_32bit() {
            return crate::compat32::tls::install_child_compat_tls(new_ctx, newtls);
        }
        new_ctx.set_field(UserContextField::ThreadPointer, newtls);
        Ok(())
    }

    /// The context a new thread starts with: this thread's, with the stack,
    /// the thread pointer and the return value its ABI asks for.
    ///
    /// Its own function so that a test can ask what a thread WOULD start
    /// with without starting one. A started thread runs the caller's context
    /// on the host's executor, which in a test is the test harness itself:
    /// the only honest unit claim about a thread is the context it is handed,
    /// and the end-to-end claim belongs to the probe (`tools/i386-hello`,
    /// step 91, where a 32-bit thread really runs on a stack of its own).
    ///
    /// Everything a thread inherits is in `context_cloned`, and for a 32-bit
    /// process that includes the one bit that decides how it comes back:
    /// `compat32`, which is what `iret` reads to enter compatibility mode.
    /// A thread of a 32-bit process whose context lost it would return to
    /// ring 3 in 64-bit mode and decode its own first instruction as
    /// something else.
    pub(crate) fn thread_start_context(
        &self,
        clone_flags: CloneFlags,
        newsp: usize,
        newtls: usize,
    ) -> LxResult<kernel_hal::context::UserContext> {
        let mut new_ctx = self.thread.context_cloned()?;
        new_ctx.set_field(UserContextField::StackPointer, newsp);
        if clone_flags.contains(CloneFlags::SETTLS) {
            self.set_child_thread_pointer(&mut new_ctx, newtls)?;
        }
        new_ctx.set_field(UserContextField::ReturnValue, 0);
        // A FreeBSD child returns 0 in %rax, 1 in %rdx and a clear carry flag
        // (cpu_fork, sys/amd64/amd64/vm_machdep.c). libc's fork() stub branches
        // on carry, so a stale CF inherited from the parent's context would make
        // the child believe fork() failed. Linux needs only %rax = 0.
        #[cfg(target_arch = "x86_64")]
        if self.linux_process().abi() == linux_object::process::Abi::Freebsd {
            let g = new_ctx.general_mut();
            g.rdx = 1;
            g.rflags &= !1;
        }
        Ok(new_ctx)
    }
}
