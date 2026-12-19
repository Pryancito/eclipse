//! The sleep ahead of a nouveau `EXEC` whose waits go to the CPU: `sys_ioctl`
//! awaits it before the sync arm runs. Out of `drm_scheme.rs` for its size
//! ceiling; the shape tests in `pre_wait_resolve_tests.rs` read this file
//! next to it.

use super::*;

/// How long the pre-wait may hold an `EXEC`: the arm's own `WAIT_TIMEOUT_US`.
///
/// Past it this answers `EIO` itself, which is what the arm answers for
/// the same fences after the same 10 s. It used to hand the `EXEC` on to
/// the arm instead, and the arm starts a 10 s deadline of its own and
/// SPINS a core for it, since `io_control` cannot sleep: one fence that did
/// not land in time cost 20 s, the second half of them a CPU spinning in
/// the GPU driver. That is the ~20 s freeze of the GPU desktop that came in
/// with this pre-wait (29c046eb, 2026-11-01); before it the same `EXEC`
/// waited 10 s in all.
pub(super) const EXEC_WAIT_TIMEOUT_US: u64 = 10_000_000;

/// `EXEC`s this pre-wait ended with `EIO` (their CPU waits never landed).
static EXEC_WAIT_TIMEOUTS: AtomicU32 = AtomicU32::new(0);

/// Lines [`exec_wait_gave_up`] writes to dmesg at most: a client whose
/// fence never comes back retries and times out on every frame, and klog
/// writes synchronously to the UART.
const MAX_EXEC_WAIT_TIMEOUT_REPORTS: u32 = 8;

/// The pre-wait ran out: say which fences, once per `EXEC` up to the
/// budget, and answer the `EIO` the arm would have answered 10 s later.
fn exec_wait_gave_up(handles: &[u32], points: &[u64], data: usize) -> LxResult<()> {
    release_exec_sigs(data);
    let n = EXEC_WAIT_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
    if n < MAX_EXEC_WAIT_TIMEOUT_REPORTS {
        kernel_hal::klog_warn!(
            "[drm] EXEC: {} CPU wait(s) still unsignaled after {} us -- EIO now, without \
             the driver's second 10 s spin; pid={} (handle:target/current) {}{}",
            handles.len(),
            EXEC_WAIT_TIMEOUT_US,
            drm::current_pid(),
            zcore_drivers::scheme::syncobj::describe(handles, Some(points)),
            if n + 1 == MAX_EXEC_WAIT_TIMEOUT_REPORTS {
                " -- further EXEC wait timeouts will not be reported"
            } else {
                ""
            }
        );
    }
    Err(LxError::EIO)
}

/// The `EXEC` at `data` is answered EIO before it reached the driver: what
/// it was to signal will never be submitted. Release those points as
/// errored ([`zcore_drivers::scheme::syncobj::fail_point`]), as a failed
/// job's fences are signaled with an error in Linux, or a `WAIT_FOR_SUBMIT`
/// waiter on one (NVK's, INT64_MAX deadline) waits forever. Only the
/// caller's own handles; an array that cannot be read is left alone.
fn release_exec_sigs(data: usize) {
    let Ok(kreq) = ucopy_in(data, zcore_drivers::display::EXEC_REQUEST_BYTES) else {
        return;
    };
    // SAFETY: `kreq` is a kernel copy of `EXEC_REQUEST_BYTES`.
    let (sig_ptr, sig_count) =
        unsafe { zcore_drivers::display::exec_sig_list(kreq.as_ptr() as usize) };
    if sig_ptr == 0 || sig_count == 0 || sig_count > zcore_drivers::display::EXEC_MAX_WAITS {
        return;
    }
    let Ok(ksigs) = ucopy_in(
        sig_ptr,
        sig_count as usize * zcore_drivers::display::EXEC_SYNC_BYTES,
    ) else {
        return;
    };
    let pid = drm::current_pid();
    // SAFETY: `ksigs` is a kernel copy of the `sig_count` entries.
    for (handle, point, binary) in
        unsafe { zcore_drivers::display::exec_sig_entries(ksigs.as_ptr() as usize, sig_count) }
    {
        if zcore_drivers::scheme::syncobj::usable_by(pid, handle) {
            zcore_drivers::scheme::syncobj::fail_point(handle, point, binary);
        }
    }
}

impl DrmDev {
    /// Sleep until the waits of a nouveau `EXEC` that its arm would do on the
    /// CPU have landed.
    ///
    /// An `EXEC` hands the GPU the waits it can (an ACQUIRE on a semaphore
    /// of the submitting context, or of a peer context it can map) and waits
    /// for the rest on the CPU, inside the synchronous arm -- spinning,
    /// because `io_control` cannot sleep. On a desktop that rest is the
    /// compositor's release of the client's buffer, so every Vulkan or zink
    /// frame spun a core until the compositor had let go of the image.
    ///
    /// Same split as [`Self::syncobj_wait_sleep`]: the driver names the set
    /// ([`drm::exec_cpu_waits`], exactly the one its arm would CPU-wait, so a
    /// wait the GPU takes is not held back here), this sleeps on it with
    /// `wait_ready`, and the arm then finds those syncobjs signaled. Every
    /// early return leaves the `EXEC` behaving exactly as before; running
    /// out of time answers `EIO` here (see [`EXEC_WAIT_TIMEOUT_US`]).
    pub async fn exec_wait_sleep(&self, cmd: u32, data: usize) -> LxResult<()> {
        if !zcore_drivers::display::nouveau_uapi_enabled()
            || !zcore_drivers::display::is_exec_ioctl(cmd)
        {
            return Ok(());
        }
        // `data` and the wait array are the caller's own pointers, checked
        // before they are read: the driver's arm reads them after
        // `io_control` has vetted the fd, and this runs on anything
        // userspace hands us.
        let Ok(kreq) = ucopy_in(data, zcore_drivers::display::EXEC_REQUEST_BYTES) else {
            return Ok(());
        };
        // SAFETY: `kreq` is a kernel copy of `EXEC_REQUEST_BYTES`.
        let (wait_ptr, wait_count) =
            unsafe { zcore_drivers::display::exec_wait_list(kreq.as_ptr() as usize) };
        if wait_count == 0 || wait_count > zcore_drivers::display::EXEC_MAX_WAITS {
            return Ok(());
        }
        let Ok(kwaits) = ucopy_in(
            wait_ptr,
            wait_count as usize * zcore_drivers::display::EXEC_SYNC_BYTES,
        ) else {
            return Ok(());
        };
        // Every wait landed already (the common case of a frame: its waits
        // are the frames before it): nothing to sleep on, whichever of them
        // the driver would wait for on the CPU, and no need to ask it which.
        // That question is a trip to the driver's process when the GPU is
        // served, a tenth of a frame.
        // SAFETY: `kwaits` is a kernel copy of the `wait_count` entries.
        if let Some((all, points)) =
            unsafe { zcore_drivers::display::exec_waits(kwaits.as_ptr() as usize, wait_count) }
        {
            if let Some(Ok(_)) =
                zcore_drivers::scheme::syncobj::wait_ready(&all, Some(&points), true, u64::MAX)
            {
                return Ok(());
            }
        }
        // The card the `EXEC` goes to, and only it: asking every card made
        // a trip to each served one that is not this file's.
        let Some((handles, points)) = self.driver().and_then(|d| {
            let pid = drm::current_pid();
            if d.takes_ioctl_messages() {
                d.exec_cpu_waits(data, pid)
            } else {
                // The kernel's own driver reads the request it is handed:
                // hand it a kernel copy of the struct (its arrays it
                // copies itself, see `driver_copy`).
                super::driver_copy::on_kernel_copy(cmd, data, |at| d.exec_cpu_waits(at, pid))
                    .ok()
                    .and_then(|(waits, _)| waits)
            }
        }) else {
            return Ok(());
        };
        let deadline_us = kernel_hal::timer::timer_now().as_micros() as u64 + EXEC_WAIT_TIMEOUT_US;
        let deadline = Duration::from_micros(deadline_us);
        let mut acct = PreWaitAccount::new(zcore_drivers::scheme::prewait::Kind::ExecWait);
        loop {
            // `wait_ready` resolves the pending fences itself, under the
            // table lock it takes anyway: no `poll_pending()` in front of it.
            match zcore_drivers::scheme::syncobj::wait_ready(
                &handles,
                Some(&points),
                true,
                deadline_us,
            ) {
                Some(answer) => {
                    if matches!(
                        answer,
                        Err(zcore_drivers::scheme::syncobj::WaitOutcome::Timeout)
                    ) {
                        acct.timed_out();
                        return exec_wait_gave_up(&handles, &points, data);
                    }
                    return Ok(());
                }
                None => {
                    if !fence_poll_wait(acct.probes, acct.start, deadline, acct.irq_gen).await? {
                        acct.timed_out();
                        return exec_wait_gave_up(&handles, &points, data);
                    }
                    acct.probe();
                }
            }
        }
    }
}
