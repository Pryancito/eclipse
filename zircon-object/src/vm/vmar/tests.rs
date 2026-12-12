use super::*;

/// `new_root` handed out its hosted window with a counter that only ever
/// went up: `BASE + SIZE * i`, a TiB apiece, never reusing the window of a
/// process that had gone. Only about 127 of them fit under the top of a
/// 47-bit user address space, so the 128th root VMAR of the system's life
/// got a base the host will not map -- and it failed *silently* there, with
/// every later `mmap` into that window coming back `ENOMEM` from inside a
/// page fault, in whatever unrelated code happened to run next. Caught by a
/// test that creates two thousand processes: the failure landed on an ELF
/// loader test hundreds of lines away.
#[test]
#[cfg(feature = "aspace-separate")]
fn the_hosted_address_space_windows_are_reused() {
    // Each root is dropped before the next one is made, so one window would
    // be enough for all of these. With the counter, the run dies partway.
    for round in 0..aspace_window::WINDOWS + 8 {
        let vmar = VmAddressRegion::new_root();
        assert!(
            vmar.addr() + vmar.size <= VmAddressRegion::hosted_windows().end,
            "round {} got a window at {:#x}, past the top of the hosted range",
            round,
            vmar.addr()
        );
        let vmo = VmObject::new_paged(1);
        let flags = MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER;
        vmar.map_at(0, vmo, 0, 0x1000, flags)
            .expect("a reused window has to still be mappable");
    }
}

/// The hosted range is where guests live and nowhere the kernel runs:
/// the libos fault bridge turns a `syscall` instruction into a guest
/// trap by its address alone, so this process's own code -- the test
/// binary, its libc, its stack -- must all lie outside the range, or a
/// kernel syscall would be dressed up as a guest's and the kernel would
/// hang on its own futex.
#[test]
#[cfg(feature = "aspace-separate")]
fn the_hosted_windows_never_overlap_the_kernel_s_own_code() {
    let range = VmAddressRegion::hosted_windows();
    assert_eq!(range.start, aspace_window::BASE);
    assert_eq!(
        range.end,
        aspace_window::BASE + aspace_window::SIZE * aspace_window::WINDOWS
    );
    let here = the_hosted_windows_never_overlap_the_kernel_s_own_code as fn() as *const () as usize;
    assert!(
        !range.contains(&here),
        "this binary at {:#x} is inside {:#x?}",
        here,
        range
    );
    let on_the_stack = &range as *const _ as usize;
    assert!(
        !range.contains(&on_the_stack),
        "the stack at {:#x} is inside {:#x?}",
        on_the_stack,
        range
    );
    let in_libc = libc_address();
    assert!(
        !range.contains(&in_libc),
        "libc at {:#x} is inside {:#x?}",
        in_libc,
        range
    );
}

/// An address inside the host's C library, which is where the kernel's
/// own syscalls come from.
#[cfg(feature = "aspace-separate")]
fn libc_address() -> usize {
    extern "C" {
        fn getpid() -> i32;
    }
    getpid as unsafe extern "C" fn() -> i32 as *const () as usize
}

/// Lets go of a thread this test parked, however the test ends.
///
/// Four tests here block a scoped thread on a channel and release it at
/// the end. But `std::thread::scope` joins on the way out, so an
/// assertion that fails before the release never reaches it and the
/// scope waits for a thread that will never wake: the test **hangs**
/// instead of failing, and the whole binary hangs with it under
/// `--test-threads=1`. A job the CI has to time out says a great deal
/// less than a failing assertion with a test name on it. Releasing from
/// a `Drop` runs on the unwinding path too.
pub(super) struct Release(pub(super) std::sync::mpsc::Sender<()>);

impl Drop for Release {
    fn drop(&mut self) {
        // The parked thread may have gone already, so this may fail.
        let _ = self.0.send(());
    }
}

/// Set by a test to stop a page fault in the window between `commit_page`
/// and the PTE install; see `fault_publish_hook`. Global, and the test
/// binary runs its tests in parallel threads, so every hook here filters
/// on the faulting address — other tests' VMARs live elsewhere and pass
/// straight through.
#[allow(clippy::type_complexity)]
pub(super) static FAULT_PUBLISH_HOOK: Mutex<Option<Arc<dyn Fn(VirtAddr) + Send + Sync>>> =
    Mutex::new(None);

/// Clears [`FAULT_PUBLISH_HOOK`] however the test ends, panic included.
pub(super) struct FaultPublishHookGuard;

/// Only one test at a time may own [`FAULT_PUBLISH_HOOK`]: it is a single
/// global and three tests install their own closure into it. The CI runs
/// with `--test-threads=1`, which is exactly why a collision here would
/// only ever show up on a developer's machine.
pub(super) fn hook_turn() -> std::sync::MutexGuard<'static, ()> {
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    TURN.lock().unwrap_or_else(|e| e.into_inner())
}

impl Drop for FaultPublishHookGuard {
    fn drop(&mut self) {
        *FAULT_PUBLISH_HOOK.lock() = None;
    }
}

/// `range_is_mapped`: what a syscall asks before it dereferences a user
/// pointer, and the question the obvious two-lookup version gets wrong.
mod range_is_mapped {
    use super::*;

    /// A root VMAR with `[base, base+0x1000)` and `[base+0x2000, base+0x3000)`
    /// mapped and the page between them left unmapped -- the shape of any
    /// address space with two libraries and a gap.
    fn vmar_with_a_hole() -> (Arc<VmAddressRegion>, usize) {
        let vmar = VmAddressRegion::new_root();
        let base = vmar.addr();
        let vmo = VmObject::new_paged(1);
        let flags = MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER;
        vmar.map_at(0, vmo.clone(), 0, 0x1000, flags).unwrap();
        vmar.map_at(0x2000, vmo, 0, 0x1000, flags).unwrap();
        (vmar, base)
    }

    #[test]
    fn a_range_inside_one_mapping_is_mapped() {
        let (vmar, base) = vmar_with_a_hole();
        assert!(vmar.range_is_mapped(base, 1));
        assert!(vmar.range_is_mapped(base, 0x1000));
        assert!(vmar.range_is_mapped(base + 0xfff, 1));
    }

    /// The bug. The two ends both resolve, so `find_mapping(addr).is_some()
    /// && find_mapping(end).is_some()` answered yes -- and the page in
    /// between is not mapped at all. A syscall buffer of this shape used to
    /// get a green light and then take a kernel page fault with no fixup
    /// behind it, which is a kernel DoS reachable from any syscall.
    #[test]
    fn a_range_that_spans_a_hole_is_not_mapped() {
        let (vmar, base) = vmar_with_a_hole();
        let end = base + 0x2000;
        assert!(vmar.find_mapping(base).is_some(), "the first end resolves");
        assert!(vmar.find_mapping(end).is_some(), "so does the last");
        assert!(
            vmar.find_mapping(base + 0x1000).is_none(),
            "and the page between them is not mapped"
        );
        assert!(
            !vmar.range_is_mapped(base, 0x2001),
            "a range with an unmapped page in the middle is not mapped"
        );
    }

    /// ...but two mappings that abut must still be crossable, or a buffer
    /// straddling two adjacent `mmap`s gets a spurious EFAULT.
    #[test]
    fn a_range_that_spans_two_touching_mappings_is_mapped() {
        let vmar = VmAddressRegion::new_root();
        let base = vmar.addr();
        let vmo = VmObject::new_paged(1);
        let flags = MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER;
        vmar.map_at(0, vmo.clone(), 0, 0x1000, flags).unwrap();
        vmar.map_at(0x1000, vmo, 0, 0x1000, flags).unwrap();
        assert!(vmar.range_is_mapped(base, 0x2000));
        assert!(vmar.range_is_mapped(base + 0xfff, 2), "across the seam");
    }

    #[test]
    fn a_range_that_starts_or_ends_outside_any_mapping_is_not_mapped() {
        let (vmar, base) = vmar_with_a_hole();
        assert!(
            !vmar.range_is_mapped(base + 0x1000, 1),
            "starts in the hole"
        );
        assert!(!vmar.range_is_mapped(base, 0x1001), "runs into the hole");
        assert!(
            !vmar.range_is_mapped(base + 0x2fff, 2),
            "runs off the end of the last mapping"
        );
    }

    /// No byte is touched, so no mapping is needed -- what a zero-length
    /// `read` or `write` relies on.
    #[test]
    fn a_zero_length_range_needs_no_mapping_at_all() {
        let (vmar, base) = vmar_with_a_hole();
        assert!(vmar.range_is_mapped(base, 0));
        assert!(vmar.range_is_mapped(base + 0x1000, 0), "even in the hole");
        assert!(vmar.range_is_mapped(usize::MAX, 0));
    }

    /// A bounds check whose arithmetic overflows must refuse, not accept.
    /// The version this replaces answered `true` here.
    #[test]
    fn a_length_that_wraps_the_address_space_is_refused() {
        let (vmar, base) = vmar_with_a_hole();
        assert!(!vmar.range_is_mapped(usize::MAX, 2));
        assert!(!vmar.range_is_mapped(base, usize::MAX));
    }
}

#[test]
fn create_child() {
    let root_vmar = VmAddressRegion::new_root();
    let child = root_vmar
        .allocate_at(0, 0x2000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
        .expect("failed to create child VMAR");

    // test invalid argument
    assert_eq!(
        root_vmar
            .allocate_at(0x2001, 0x1000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
            .err(),
        Some(ZxError::INVALID_ARGS)
    );
    assert_eq!(
        root_vmar
            .allocate_at(0x2000, 1, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
            .err(),
        Some(ZxError::INVALID_ARGS)
    );
    assert_eq!(
        root_vmar
            .allocate_at(0, 0x1000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
            .err(),
        Some(ZxError::INVALID_ARGS)
    );
    assert_eq!(
        child
            .allocate_at(0x1000, 0x2000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
            .err(),
        Some(ZxError::INVALID_ARGS)
    );
}

/// A valid virtual address base to mmap.
const MAGIC: usize = 0xdead_beaf;

#[test]
#[allow(unsafe_code)]
fn map() {
    let vmar = VmAddressRegion::new_root();
    let vmo = VmObject::new_paged(4);
    let flags = MMUFlags::READ | MMUFlags::WRITE;

    // A window past the end of the VMO is valid (Zircon maps it and lets
    // it fault); see `past_end_tests`. Misalignment is not.
    assert_eq!(
        vmar.map_at(0, vmo.clone(), 0x1000, 1, flags),
        Err(ZxError::INVALID_ARGS)
    );
    assert_eq!(
        vmar.map_at(0, vmo.clone(), 1, 0x1000, flags),
        Err(ZxError::INVALID_ARGS)
    );

    vmar.map_at(0, vmo.clone(), 0, 0x4000, flags).unwrap();
    vmar.map_at(0x12000, vmo.clone(), 0x2000, 0x1000, flags)
        .unwrap();

    unsafe {
        ((vmar.addr() + 0x2000) as *mut usize).write(MAGIC);
        assert_eq!(((vmar.addr() + 0x12000) as *const usize).read(), MAGIC);
    }
}

/// ```text
/// +--------+--------+--------+--------+
/// |           root              ....  |
/// +--------+--------+--------+--------+
/// |      child1     | child2 |
/// +--------+--------+--------+
/// | g-son1 | g-son2 |
/// +--------+--------+
/// ```
struct Sample {
    root: Arc<VmAddressRegion>,
    child1: Arc<VmAddressRegion>,
    child2: Arc<VmAddressRegion>,
    grandson1: Arc<VmAddressRegion>,
    grandson2: Arc<VmAddressRegion>,
}

impl Sample {
    fn new() -> Self {
        let root = VmAddressRegion::new_root();
        let child1 = root
            .allocate_at(0, 0x2000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
            .unwrap();
        let child2 = root
            .allocate_at(0x2000, 0x1000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
            .unwrap();
        let grandson1 = child1
            .allocate_at(0, 0x1000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
            .unwrap();
        let grandson2 = child1
            .allocate_at(0x1000, 0x1000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
            .unwrap();
        Sample {
            root,
            child1,
            child2,
            grandson1,
            grandson2,
        }
    }
}

#[test]
fn unmap_vmar() {
    let s = Sample::new();
    let base = s.root.addr();
    s.child1.unmap(base, 0x1000).unwrap();
    assert!(s.grandson1.is_dead());
    assert!(s.grandson2.is_alive());

    // partial overlap sub-region should fail.
    let s = Sample::new();
    let base = s.root.addr();
    assert_eq!(
        s.root.unmap(base + 0x1000, 0x2000),
        Err(ZxError::INVALID_ARGS)
    );

    // unmap nothing should success.
    let s = Sample::new();
    let base = s.root.addr();
    s.child1.unmap(base + 0x8000, 0x1000).unwrap();
}

/// A child may be as large as its parent, so sub-regions nested without
/// limit, and `destroy` walks them one frame per level. The tower stops
/// `ROOT_VMAR_MAX_HEIGHT` levels under the root with `OUT_OF_RANGE`.
#[test]
fn sub_regions_stop_at_the_root_max_height() {
    let root = VmAddressRegion::new_root();
    let mut vmar = root.clone();
    for level in 1..=ROOT_VMAR_MAX_HEIGHT {
        vmar = vmar
            .allocate_at(0, 0x1000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
            .unwrap_or_else(|e| panic!("level {} refused: {:?}", level, e));
    }
    assert_eq!(
        vmar.allocate_at(0, 0x1000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
            .err(),
        Some(ZxError::OUT_OF_RANGE)
    );
    root.destroy().unwrap();
    assert!(vmar.is_dead());
}

#[test]
fn destroy() {
    let s = Sample::new();
    s.child1.destroy().unwrap();
    assert!(s.child1.is_dead());
    assert!(s.grandson1.is_dead());
    assert!(s.grandson2.is_dead());
    assert!(s.child2.is_alive());
    // address space should be released
    assert!(s
        .root
        .allocate_at(0, 0x1000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
        .is_ok());
}

#[test]
fn clear_destroys_children_and_keeps_root_alive() {
    // Sample only allocates sub-VMARs (no VMO mmap), so this is sandbox-safe.
    let s = Sample::new();
    s.root.clear().unwrap();
    assert!(s.child1.is_dead());
    assert!(s.grandson1.is_dead());
    assert!(s.grandson2.is_dead());
    assert!(s.child2.is_dead());
    assert!(s.root.is_alive());
    assert_eq!(s.root.count(), 0);
    assert_eq!(s.root.used_size(), 0);
    // Process-exit `clear` keeps the VMAR, unlike `destroy`.
    assert!(s
        .root
        .allocate_at(0, 0x1000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
        .is_ok());
    assert_eq!(s.root.count(), 1);
}

#[test]
fn unmap_mapping() {
    //   +--------+--------+--------+--------+--------+
    // 1 [--------------------------|xxxxxxxx|--------]
    // 2 [xxxxxxxx|-----------------]
    // 3          [--------|xxxxxxxx]
    // 4          [xxxxxxxx]
    let vmar = VmAddressRegion::new_root();
    let base = vmar.addr();
    let vmo = VmObject::new_paged(5);
    let flags = MMUFlags::READ | MMUFlags::WRITE;
    vmar.map_at(0, vmo, 0, 0x5000, flags).unwrap();
    assert_eq!(vmar.count(), 1);
    assert_eq!(vmar.used_size(), 0x5000);

    // 0. unmap none.
    vmar.unmap(base + 0x5000, 0x1000).unwrap();
    assert_eq!(vmar.count(), 1);
    assert_eq!(vmar.used_size(), 0x5000);

    // 1. unmap middle.
    vmar.unmap(base + 0x3000, 0x1000).unwrap();
    assert_eq!(vmar.count(), 2);
    assert_eq!(vmar.used_size(), 0x4000);

    // 2. unmap prefix.
    vmar.unmap(base, 0x1000).unwrap();
    assert_eq!(vmar.count(), 2);
    assert_eq!(vmar.used_size(), 0x3000);

    // 3. unmap postfix.
    vmar.unmap(base + 0x2000, 0x1000).unwrap();
    assert_eq!(vmar.count(), 2);
    assert_eq!(vmar.used_size(), 0x2000);

    // 4. unmap all.
    vmar.unmap(base + 0x1000, 0x1000).unwrap();
    assert_eq!(vmar.count(), 1);
    assert_eq!(vmar.used_size(), 0x1000);
}

#[test]
#[allow(unsafe_code)]
fn copy_on_write_update_mapping() {
    let vmar = VmAddressRegion::new_root();
    let vmo = VmObject::new_paged(1);
    vmo.test_write(0, 1);
    vmar.map_at(0, vmo.clone(), 0, PAGE_SIZE, MMUFlags::RXW)
        .unwrap();
    let child_vmo = vmo.create_child(false, 0, 1 * PAGE_SIZE).unwrap();
    // The clone was created after the map, so the two vmo share pages.
    assert_eq!(
        vmo.commit_page(0, MMUFlags::READ),
        child_vmo.commit_page(0, MMUFlags::READ)
    );
    assert_eq!(vmo.test_read(0), 1);
    assert_eq!(child_vmo.test_read(0), 1);
    unsafe {
        assert_eq!((vmar.addr() as *const u8).read(), 1);
    }
    vmo.test_write(0, 2);
    // Here, since the page was copied on write, the actual page used in the vmo should be changed.
    assert_ne!(
        vmo.commit_page(0, MMUFlags::READ),
        child_vmo.commit_page(0, MMUFlags::READ)
    );
    assert_eq!(vmo.test_read(0), 2);
    assert_eq!(child_vmo.test_read(0), 1);
    // The mapping should update to reflect this change.
    // Since we do not have page fault handler in the libOS,
    // so manually simulate the page fault before read to it
    vmar.handle_page_fault(vmar.addr(), MMUFlags::READ).unwrap();
    unsafe {
        assert_eq!((vmar.addr() as *const u8).read(), 2);
    }
}

#[test]
fn create_child_blocks_on_locked_alias_mapping() {
    use std::{sync::mpsc, time::Duration};

    let vmar = VmAddressRegion::new_root_zircon();
    let vmo = VmObject::new_paged(1);
    vmo.test_write(0, 1);
    vmar.map_at(0, vmo.clone(), 0, PAGE_SIZE, MMUFlags::RXW)
        .unwrap();
    vmar.map_at(PAGE_SIZE, vmo.clone(), 0, PAGE_SIZE, MMUFlags::RXW)
        .unwrap();
    let base = vmar.addr();
    let alias = vmar.find_mapping(base + PAGE_SIZE).unwrap();

    let (locked_tx, locked_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release = Release(release_tx);
    let (done_tx, done_rx) = mpsc::channel();
    let mut child_vmo = None;
    std::thread::scope(|s| {
        let alias = alias.clone();
        s.spawn(move || {
            let _guard = alias.inner.lock();
            locked_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        locked_rx.recv().unwrap();
        let vmo = vmo.clone();
        s.spawn(move || {
            done_tx.send(vmo.create_child(false, 0, PAGE_SIZE)).unwrap();
        });
        assert!(
            done_rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "create_child must wait for the contended alias mapping before dropping WRITE"
        );
        drop(release);
        child_vmo = Some(
            done_rx
                .recv_timeout(Duration::from_secs(1))
                .unwrap()
                .unwrap(),
        );
    });

    let child_vmo = child_vmo.unwrap();
    assert_eq!(child_vmo.test_read(0), 1);
    vmo.test_write(0, 2);
    assert_eq!(vmo.test_read(0), 2);
    assert_eq!(child_vmo.test_read(0), 1);
}

#[test]
fn create_child_serializes_publish_window() {
    use std::{sync::mpsc, time::Duration};

    let vmar = VmAddressRegion::new_root_zircon();
    let vmo = VmObject::new_paged(1);
    vmo.test_write(0, 1);
    vmar.map_at(0, vmo.clone(), 0, PAGE_SIZE, MMUFlags::RXW)
        .unwrap();
    vmar.map_at(PAGE_SIZE, vmo.clone(), 0, PAGE_SIZE, MMUFlags::RXW)
        .unwrap();
    let alias = vmar.find_mapping(vmar.addr() + PAGE_SIZE).unwrap();

    let (locked_tx, locked_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release = Release(release_tx);
    let (first_tx, first_rx) = mpsc::channel();
    let (second_tx, second_rx) = mpsc::channel();
    let mut first_child = None;
    let mut second_child = None;
    std::thread::scope(|s| {
        let alias = alias.clone();
        s.spawn(move || {
            let _guard = alias.inner.lock();
            locked_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        locked_rx.recv().unwrap();

        let first_vmo = vmo.clone();
        s.spawn(move || {
            first_tx
                .send(first_vmo.create_child(false, 0, PAGE_SIZE))
                .unwrap();
        });
        assert!(
            first_rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "first create_child should be waiting for the contended alias mapping"
        );

        let second_vmo = vmo.clone();
        s.spawn(move || {
            second_tx
                .send(second_vmo.create_child(false, 0, PAGE_SIZE))
                .unwrap();
        });
        assert!(
            second_rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "second create_child should wait behind the in-progress publish window"
        );

        drop(release);
        first_child = Some(
            first_rx
                .recv_timeout(Duration::from_secs(1))
                .unwrap()
                .unwrap(),
        );
        second_child = Some(
            second_rx
                .recv_timeout(Duration::from_secs(1))
                .unwrap()
                .unwrap(),
        );
    });

    let first_child = first_child.unwrap();
    let second_child = second_child.unwrap();
    assert_eq!(first_child.test_read(0), 1);
    assert_eq!(second_child.test_read(0), 1);
    vmo.test_write(0, 2);
    assert_eq!(vmo.test_read(0), 2);
    assert_eq!(first_child.test_read(0), 1);
    assert_eq!(second_child.test_read(0), 1);
}

/// A decommitted page is gone for every mapper: the object's own mapping
/// and a borrower's both re-fault into a fresh zero page afterwards (the
/// libOS page table cannot be queried, so the effect is observed through
/// the mappings themselves, the way `copy_on_write_update_mapping` does).
#[test]
fn decommit_unmaps_every_mapping() {
    let vmar = VmAddressRegion::new_root_zircon();
    let vmo = VmObject::new_paged(2);
    vmo.test_write(1, 7);
    vmar.map_at(0, vmo.clone(), 0, 2 * PAGE_SIZE, MMUFlags::READ)
        .unwrap();
    let addr = vmar.addr() + PAGE_SIZE;
    vmar.handle_page_fault(addr, MMUFlags::READ).unwrap();
    unsafe {
        assert_eq!((addr as *const u8).read(), 7);
    }
    // A borrower over the same object, mapped and faulted too.
    let borrower = VmObject::new_paged_borrowing(2, vmo.clone(), 0);
    vmar.map_at(
        4 * PAGE_SIZE,
        borrower.clone(),
        0,
        2 * PAGE_SIZE,
        MMUFlags::READ,
    )
    .unwrap();
    let baddr = vmar.addr() + 5 * PAGE_SIZE;
    vmar.handle_page_fault(baddr, MMUFlags::READ).unwrap();
    unsafe {
        assert_eq!(
            (baddr as *const u8).read(),
            7,
            "the borrower reads the cache's frame"
        );
    }

    vmo.decommit(PAGE_SIZE, PAGE_SIZE).unwrap();
    assert!(vmo.committed_paddr(1).is_none());
    // Both mappings were told to drop the page; a new fault brings a
    // fresh zero page, not the freed frame's bytes.
    vmar.handle_page_fault(addr, MMUFlags::READ).unwrap();
    unsafe {
        assert_eq!(
            (addr as *const u8).read(),
            0,
            "own mapping still saw the freed frame"
        );
    }
    vmar.handle_page_fault(baddr, MMUFlags::READ).unwrap();
    unsafe {
        assert_eq!(
            (baddr as *const u8).read(),
            0,
            "borrower still saw the freed frame"
        );
    }
    assert_eq!(vmo.test_read(1), 0);
}

/// Regression test for issue #1263.
///
/// A fault resolves its frame with `commit_page` and publishes it later,
/// with no VMO lock held in between. `decommit` frees the frames and then
/// unmaps every PTE that points at them — every PTE that *exists*, which
/// does not include the one this fault is still carrying. Before the
/// decommit generation, the fault came back and mapped the freed frame
/// anyway, leaving userspace writing into memory the allocator had already
/// handed to somebody else.
///
/// The window is only reachable through `fault_publish_hook`: anything
/// else that could stall the fault holds a lock `decommit`'s unmap pass
/// needs, so the two would serialize and the race would never happen.
#[test]
fn page_fault_never_publishes_a_decommitted_frame() {
    use std::{
        sync::{mpsc, Mutex as StdMutex},
        time::Duration,
    };

    let vmar = VmAddressRegion::new_root_zircon();
    let vmo = VmObject::new_paged(1);
    vmo.test_write(0, 7);
    vmar.map_at(0, vmo.clone(), 0, PAGE_SIZE, MMUFlags::READ)
        .unwrap();
    let addr = vmar.addr();
    let mapping = vmar.find_mapping(addr).unwrap();

    let _turn = hook_turn();
    let (reached_tx, reached_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release = Release(release_tx);
    let reached_tx = StdMutex::new(reached_tx);
    let release_rx = StdMutex::new(release_rx);
    let fired = AtomicBool::new(false);
    *FAULT_PUBLISH_HOOK.lock() = Some(Arc::new(move |va: VirtAddr| {
        // Once, and only for this test's mapping.
        if va != addr || fired.swap(true, Ordering::SeqCst) {
            return;
        }
        reached_tx.lock().unwrap().send(()).unwrap();
        release_rx.lock().unwrap().recv().unwrap();
    }));
    let _hook_guard = FaultPublishHookGuard;

    std::thread::scope(|s| {
        let vmar = vmar.clone();
        s.spawn(move || {
            vmar.handle_page_fault(addr, MMUFlags::READ).unwrap();
        });
        // The fault now holds a frame it has not published yet.
        reached_rx.recv_timeout(Duration::from_secs(60)).unwrap();
        vmo.decommit(0, PAGE_SIZE).unwrap();
        assert!(vmo.committed_paddr(0).is_none());
        drop(release);
    });

    // The libOS page table cannot be queried, but `update` reports a page
    // with no host mapping as `NotMapped`, which answers the only question
    // here: did the fault install a PTE after all?
    let published = mapping
        .page_table
        .lock()
        .update(addr, None, Some(MMUFlags::READ))
        .is_ok();
    assert!(
        !published,
        "the fault published a PTE onto a frame `decommit` had already freed"
    );
}

/// The same window, reached through the other two operations that free
/// frames.
///
/// `decommit` has had the guard since issue #1263. `zx_vmo_set_size` down
/// and `zx_vmo_op_range(ZX_VMO_OP_ZERO)` over a whole page free frames
/// just as surely, and a fault that is between `commit_page` and its PTE
/// install cannot be reached by their unmap pass either -- its PTE does
/// not exist yet. Without the window the fault came back and published a
/// frame that was already in the allocator's hands.
///
/// `op` is the operation under test; it must leave page 0 of `vmo`
/// uncommitted.
fn fault_never_publishes_a_freed_frame(resizable: bool, op: fn(&Arc<VmObject>)) {
    use std::{
        sync::{mpsc, Mutex as StdMutex},
        time::Duration,
    };

    let _turn = hook_turn();
    let vmar = VmAddressRegion::new_root_zircon();
    let vmo = VmObject::new_paged_with_resizable(resizable, 1);
    vmo.test_write(0, 7);
    vmar.map_at(0, vmo.clone(), 0, PAGE_SIZE, MMUFlags::READ)
        .unwrap();
    let addr = vmar.addr();
    let mapping = vmar.find_mapping(addr).unwrap();

    let (reached_tx, reached_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release = Release(release_tx);
    let reached_tx = StdMutex::new(reached_tx);
    let release_rx = StdMutex::new(release_rx);
    let fired = AtomicBool::new(false);
    *FAULT_PUBLISH_HOOK.lock() = Some(Arc::new(move |va: VirtAddr| {
        if va != addr || fired.swap(true, Ordering::SeqCst) {
            return;
        }
        reached_tx.lock().unwrap().send(()).unwrap();
        release_rx.lock().unwrap().recv().unwrap();
    }));
    let _hook_guard = FaultPublishHookGuard;

    std::thread::scope(|s| {
        let vmar = vmar.clone();
        s.spawn(move || {
            // Whatever the fault decides, it must not be a published PTE.
            let _ = vmar.handle_page_fault(addr, MMUFlags::READ);
        });
        // A generous deadline, because it only decides how long we wait
        // before calling a live run a hang: the fault is parked in the
        // hook and nothing else here can take longer.
        reached_rx.recv_timeout(Duration::from_secs(60)).unwrap();
        op(&vmo);
        assert!(
            vmo.committed_paddr(0).is_none(),
            "the operation under test did not free the frame"
        );
        drop(release);
    });

    let published = mapping
        .page_table
        .lock()
        .update(addr, None, Some(MMUFlags::READ))
        .is_ok();
    assert!(
        !published,
        "the fault published a PTE onto a frame that had already been freed"
    );
}

#[test]
fn page_fault_never_publishes_a_frame_a_shrink_freed() {
    fault_never_publishes_a_freed_frame(true, |vmo| vmo.set_len(0).unwrap());
}

#[test]
fn page_fault_never_publishes_a_frame_a_zero_freed() {
    fault_never_publishes_a_freed_frame(false, |vmo| vmo.zero(0, PAGE_SIZE).unwrap());
}

/// The decommit window stays open until the last stale PTE is gone, not
/// just until the frames are released: a fault that starts while the unmap
/// pass is still running must not trust its snapshot either.
#[test]
fn decommit_window_stays_open_through_the_unmap_pass() {
    use std::{sync::mpsc, time::Duration, time::Instant};

    let vmar = VmAddressRegion::new_root_zircon();
    let vmo = VmObject::new_paged(1);
    vmo.test_write(0, 7);
    vmar.map_at(0, vmo.clone(), 0, PAGE_SIZE, MMUFlags::READ)
        .unwrap();
    let mapping = vmar.find_mapping(vmar.addr()).unwrap();
    assert!(vmo.decommit_snapshot().is_some(), "quiescent to start with");

    let (locked_tx, locked_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release = Release(release_tx);
    let (done_tx, done_rx) = mpsc::channel();
    std::thread::scope(|s| {
        let mapping = mapping.clone();
        s.spawn(move || {
            let _guard = mapping.inner.lock();
            locked_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        locked_rx.recv().unwrap();

        let decommitter = vmo.clone();
        s.spawn(move || {
            done_tx.send(decommitter.decommit(0, PAGE_SIZE)).unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while vmo.decommit_snapshot().is_some() {
            assert!(Instant::now() < deadline, "decommit never opened a window");
            std::thread::yield_now();
        }
        // Blocked in the unmap pass on the mapping lock above, so the
        // window is open with the frames already gone.
        assert!(
            done_rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "decommit should be waiting for the contended mapping"
        );
        assert!(vmo.decommit_snapshot().is_none());
        drop(release);
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
    });
    assert!(
        vmo.decommit_snapshot().is_some(),
        "the window must close once the unmap pass is done"
    );
}

/// A borrower's faults publish the page cache's frames, so a decommit on
/// the cache has to invalidate them — the borrower's own counters never
/// move.
#[test]
fn borrower_watches_the_cache_decommit_generation() {
    let cache = VmObject::new_paged(1);
    cache.test_write(0, 7);
    let borrower = VmObject::new_paged_borrowing(1, cache.clone(), 0);
    let snapshot = borrower.decommit_snapshot();
    assert!(borrower.decommit_seq_intact(snapshot));
    cache.decommit(0, PAGE_SIZE).unwrap();
    assert!(
        !borrower.decommit_seq_intact(snapshot),
        "a decommit on the page cache left a borrower's in-flight fault believing its frame"
    );
}

#[test]
fn remap_shrink_in_place() {
    let vmar = VmAddressRegion::new_root();
    let base = vmar.addr();
    let vmo = VmObject::new_paged(4);
    let flags = MMUFlags::READ | MMUFlags::WRITE;
    vmar.map_at(0, vmo, 0, 0x4000, flags).unwrap();

    let ret = vmar.remap(base, 0x4000, 0x2000, false, None).unwrap();
    assert_eq!(ret, base);
    assert_eq!(vmar.used_size(), 0x2000);
    // Same-size call is a no-op.
    let ret = vmar.remap(base, 0x2000, 0x2000, false, None).unwrap();
    assert_eq!(ret, base);
    assert_eq!(vmar.used_size(), 0x2000);
}

#[test]
fn remap_grow_in_place() {
    let vmar = VmAddressRegion::new_root();
    let base = vmar.addr();
    let vmo = VmObject::new_paged(2);
    let flags = MMUFlags::READ | MMUFlags::WRITE;
    vmar.map_at(0, vmo, 0, 0x2000, flags).unwrap();

    // Nothing after the mapping: growth extends without moving, even
    // without MAYMOVE, by attaching an anonymous demand-paged tail.
    let ret = vmar.remap(base, 0x2000, 0x4000, false, None).unwrap();
    assert_eq!(ret, base);
    assert_eq!(vmar.used_size(), 0x4000);
}

#[test]
#[allow(unsafe_code)]
fn remap_move_preserves_content() {
    let vmar = VmAddressRegion::new_root();
    let base = vmar.addr();
    let vmo = VmObject::new_paged(2);
    vmo.test_write(0, 42);
    let flags = MMUFlags::READ | MMUFlags::WRITE;
    vmar.map_at(0, vmo, 0, 0x2000, flags).unwrap();
    // Block the address right after so in-place growth is impossible.
    let blocker = VmObject::new_paged(1);
    vmar.map_at(0x2000, blocker, 0, 0x1000, flags).unwrap();

    // Without MAYMOVE the grow must fail...
    assert_eq!(
        vmar.remap(base, 0x2000, 0x4000, false, None),
        Err(ZxError::NO_MEMORY)
    );
    // ...with MAYMOVE it relocates, keeping the bytes (same VmObject).
    let new_addr = vmar.remap(base, 0x2000, 0x4000, true, None).unwrap();
    assert_ne!(new_addr, base);
    unsafe {
        assert_eq!((new_addr as *const u8).read(), 42);
    }
    // The old range is gone: remapping it again reports no mapping.
    assert_eq!(
        vmar.remap(base, 0x2000, 0x2000, true, None),
        Err(ZxError::NOT_FOUND)
    );
}

#[test]
#[allow(unsafe_code)]
fn remap_fixed_target() {
    let vmar = VmAddressRegion::new_root();
    let base = vmar.addr();
    let vmo = VmObject::new_paged(1);
    vmo.test_write(0, 7);
    let flags = MMUFlags::READ | MMUFlags::WRITE;
    vmar.map_at(0, vmo, 0, 0x1000, flags).unwrap();

    // Target overlapping the old range is invalid.
    assert_eq!(
        vmar.remap(base, 0x1000, 0x1000, true, Some(base)),
        Err(ZxError::INVALID_ARGS)
    );
    let target = base + 0x8000;
    let ret = vmar
        .remap(base, 0x1000, 0x2000, true, Some(target))
        .unwrap();
    assert_eq!(ret, target);
    unsafe {
        assert_eq!((target as *const u8).read(), 7);
    }
}

/// A musl thread stack: ONE `mmap(PROT_NONE)`, then `mprotect` to
/// read-write of everything above the guard page at the bottom. The dump
/// used to hand the whole mapping the flags of its first page -- the
/// guard -- so a thread stack read as not writable. The loader's
/// signal-frame check believed it and refused to deliver a signal to any
/// thread but the first, which is `seteuid` in a threaded musl program
/// (musl stops every other thread with SIGRT34) dying on a forced
/// SIGSEGV, and gzdoom never getting past its version banner.
#[test]
fn a_thread_stacks_guard_page_does_not_make_the_stack_unwritable() {
    let vmar = VmAddressRegion::new_root();
    let base = vmar.addr();
    let pages = 4;
    let rw = MMUFlags::READ | MMUFlags::WRITE;
    vmar.map_at(
        0,
        VmObject::new_paged(pages),
        0,
        pages * PAGE_SIZE,
        MMUFlags::empty(),
    )
    .unwrap();
    vmar.protect(base + PAGE_SIZE, (pages - 1) * PAGE_SIZE, rw)
        .unwrap();

    let rows = vmar.mappings_dump();
    assert_eq!(rows.len(), 2, "guard and stack are separate VMAs: {rows:?}");
    assert_eq!((rows[0].start, rows[0].end), (base, base + PAGE_SIZE));
    assert!(
        !rows[0].flags.contains(MMUFlags::WRITE),
        "the guard page stays unwritable"
    );
    assert_eq!(
        (rows[1].start, rows[1].end),
        (base + PAGE_SIZE, base + pages * PAGE_SIZE)
    );
    assert!(
        rows[1].flags.contains(MMUFlags::WRITE),
        "the stack itself is writable, whatever the guard below it says"
    );
    assert_eq!(rows[1].vmo_offset, PAGE_SIZE, "the row carries its offset");
}

#[test]
fn mappings_dump_lists_sorted_rows() {
    let vmar = VmAddressRegion::new_root();
    let base = vmar.addr();
    let rw = MMUFlags::READ | MMUFlags::WRITE;
    let ro = MMUFlags::READ;
    // Map out of order to check the dump sorts by start address.
    vmar.map_at(0x3000, VmObject::new_paged(1), 0, 0x1000, ro)
        .unwrap();
    vmar.map_at(0, VmObject::new_paged(2), 0, 0x2000, rw)
        .unwrap();

    let rows = vmar.mappings_dump();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].start, base);
    assert_eq!(rows[0].end, base + 0x2000);
    assert!(rows[0].flags.contains(MMUFlags::WRITE));
    assert!(!rows[0].shared);
    assert_eq!(rows[1].start, base + 0x3000);
    assert!(!rows[1].flags.contains(MMUFlags::WRITE));

    // `MAP_SHARED` flips the shared bit; a second mapper of a private
    // object (what an `munmap` of its middle makes) does not.
    let vmo = VmObject::new_paged(1);
    vmar.map_at(0x5000, vmo.clone(), 0, 0x1000, rw).unwrap();
    vmar.map_at(0x7000, vmo, 0, 0x1000, rw).unwrap();
    let shared = VmObject::new_paged(1);
    shared.set_share_on_fork();
    vmar.map_at(0x9000, shared, 0, 0x1000, rw).unwrap();
    let rows = vmar.mappings_dump();
    assert_eq!(rows.len(), 5);
    assert!(!rows[2].shared && !rows[3].shared);
    assert!(rows[4].shared);
}

/// `run_containing` answers, for every address, the row of
/// `mappings_dump` that holds it -- including inside a mapping a partial
/// `mprotect` split into runs (a musl thread stack: guard page, then the
/// writable rest), and nothing in a hole.
#[test]
fn run_containing_is_the_dump_row_holding_the_address() {
    let vmar = VmAddressRegion::new_root();
    let base = vmar.addr();
    let rw = MMUFlags::READ | MMUFlags::WRITE;
    vmar.map_at(0, VmObject::new_paged(4), 0, 0x4000, rw)
        .unwrap();
    vmar.map_at(0x6000, VmObject::new_paged(1), 0, 0x1000, MMUFlags::READ)
        .unwrap();
    vmar.protect(base, 0x1000, MMUFlags::empty()).unwrap();
    let rows = vmar.mappings_dump();
    assert_eq!(rows.len(), 3, "guard page, writable rest, read-only");
    for addr in (base..base + 0x8000).step_by(0x800) {
        let want = rows
            .iter()
            .find(|r| addr >= r.start && addr < r.end)
            .map(|r| (r.start, r.end, r.flags));
        assert_eq!(vmar.run_containing(addr), want, "at {addr:#x}");
    }
}

#[test]
fn remap_rejects_bad_args() {
    let vmar = VmAddressRegion::new_root();
    let base = vmar.addr();
    let vmo = VmObject::new_paged(2);
    let flags = MMUFlags::READ | MMUFlags::WRITE;
    vmar.map_at(0, vmo, 0, 0x2000, flags).unwrap();

    // Unaligned old address / zero sizes.
    assert_eq!(
        vmar.remap(base + 1, 0x1000, 0x1000, true, None),
        Err(ZxError::INVALID_ARGS)
    );
    assert_eq!(
        vmar.remap(base, 0, 0x1000, true, None),
        Err(ZxError::INVALID_ARGS)
    );
    assert_eq!(
        vmar.remap(base, 0x1000, 0, true, None),
        Err(ZxError::INVALID_ARGS)
    );
    // Old range spanning past its mapping: no single covering mapping.
    assert_eq!(
        vmar.remap(base, 0x3000, 0x3000, true, None),
        Err(ZxError::NOT_FOUND)
    );
}

/// Kernel-chosen placement (`map(None, ..)`) packs upward with no overlap,
/// and every placed page resolves through `find_mapping`. This is the fast
/// path — each mapping lands just above the previous one — and the
/// `debug_assert!(test_map(..))` inside `find_free_area` fires if a returned
/// slot is ever occupied.
#[test]
fn auto_placement_packs_upward() {
    let vmar = VmAddressRegion::new_root();
    let base = vmar.addr();
    let flags = MMUFlags::READ | MMUFlags::WRITE;
    let mut addrs = Vec::new();
    for _ in 0..64 {
        let a = vmar
            .map(None, VmObject::new_paged(1), 0, 0x1000, flags)
            .unwrap();
        assert!(
            !addrs.contains(&a),
            "auto-placement returned an occupied slot"
        );
        addrs.push(a);
    }
    addrs.sort_unstable();
    assert_eq!(addrs[0], base);
    for w in addrs.windows(2) {
        assert_eq!(w[1] - w[0], 0x1000);
    }
    assert_eq!(vmar.count(), 64);
    for &a in &addrs {
        assert!(vmar.find_mapping(a).is_some());
    }
    assert!(vmar.find_mapping(base + 64 * 0x1000).is_none());
}

/// When the space above the top mapping is exhausted, placement falls back
/// to first-fit and reuses a hole left by `unmap`. A small child arena makes
/// "exhausted" reachable in a test.
#[test]
fn auto_placement_reuses_holes_when_full() {
    let root = VmAddressRegion::new_root();
    let arena = root
        .allocate_at(0, 0x10000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
        .unwrap();
    let base = arena.addr();
    let flags = MMUFlags::READ | MMUFlags::WRITE;

    for _ in 0..16 {
        arena
            .map(None, VmObject::new_paged(1), 0, 0x1000, flags)
            .unwrap();
    }
    // Arena full: the top is exhausted and there is no hole.
    assert_eq!(
        arena.map(None, VmObject::new_paged(1), 0, 0x1000, flags),
        Err(ZxError::NO_MEMORY)
    );

    // Open a hole in the middle; the next placement must reuse exactly it.
    let hole = base + 0x8000;
    arena.unmap(hole, 0x1000).unwrap();
    let reused = arena
        .map(None, VmObject::new_paged(1), 0, 0x1000, flags)
        .unwrap();
    assert_eq!(reused, hole);
}

/// First-fit must step over a child sub-VMAR, never place across it.
#[test]
fn auto_placement_skips_children() {
    let root = VmAddressRegion::new_root();
    let base = root.addr();
    let flags = MMUFlags::READ | MMUFlags::WRITE;
    let _child = root
        .allocate_at(0x2000, 0x2000, VmarFlags::CAN_MAP_RXW, PAGE_SIZE)
        .unwrap();
    // A 4-page region cannot start at 0 (it would cross the child at
    // 0x2000), so it must be placed at or above the child's end.
    let a = root
        .map(None, VmObject::new_paged(4), 0, 0x4000, flags)
        .unwrap();
    assert!(a >= base + 0x4000);
}

/// Cutting the FRONT of a mapping moves its start address — its BTreeMap key
/// — so `unmap` must reinsert the survivor under the new key or later
/// lookups miss a live region.
#[test]
fn unmap_prefix_reinserts_under_new_key() {
    let vmar = VmAddressRegion::new_root();
    let base = vmar.addr();
    let flags = MMUFlags::READ | MMUFlags::WRITE;
    vmar.map_at(0, VmObject::new_paged(4), 0, 0x4000, flags)
        .unwrap();
    // Remove the first two pages: the mapping now starts at base+0x2000.
    vmar.unmap(base, 0x2000).unwrap();
    assert!(vmar.find_mapping(base).is_none());
    assert!(vmar.find_mapping(base + 0x1000).is_none());
    assert!(vmar.find_mapping(base + 0x2000).is_some());
    assert!(vmar.find_mapping(base + 0x3000).is_some());
    let rows = vmar.mappings_dump();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].start, base + 0x2000);
    assert_eq!(rows[0].end, base + 0x4000);
}

/// `shmat` mapped with `RXW` and no `USER` -- the one caller of `map` that
/// did -- and every attached MIT-SHM image SIGSEGV'd at its first byte
/// once shm ids were global enough for the attach to land on the right
/// segment. `map` fixes the permission ceiling at `RXW`, so nothing puts
/// `USER` back for the fault check; it has to arrive in the flags.
#[test]
fn a_mapping_created_without_user_denies_a_user_write() {
    let vmar = VmAddressRegion::new_root();
    let vmo = VmObject::new_paged(1);
    let addr = vmar.map(None, vmo, 0, PAGE_SIZE, MMUFlags::RXW).unwrap();
    assert_eq!(
        vmar.handle_page_fault(addr, MMUFlags::WRITE | MMUFlags::USER),
        Err(ZxError::ACCESS_DENIED),
        "the pre-fix shmat shape: RXW recorded, USER never inserted"
    );
    let vmo = VmObject::new_paged(1);
    let addr = vmar
        .map(None, vmo, 0, PAGE_SIZE, MMUFlags::RXW | MMUFlags::USER)
        .unwrap();
    vmar.handle_page_fault(addr, MMUFlags::WRITE | MMUFlags::USER)
        .expect("with USER in the flags the same store is accepted");
}

/// musl mallocng / pthread_create / ld.so: `mmap(PROT_NONE)` then
/// `mprotect` a slice to RW. The first user store is WRITE|USER; if
/// USER was dropped when raising RXW, that store SIGSEGVs.
#[test]
fn mprotect_after_prot_none_allows_user_write() {
    let vmar = VmAddressRegion::new_root();
    let base = vmar.addr();
    let vmo = VmObject::new_paged(2);
    // Empty flags = the pre-fix PROT_NONE encoding. `protect` must
    // still put USER back from the incoming mask / permission ceiling.
    vmar.map_ext(
        Some(0),
        vmo,
        0,
        0x2000,
        MMUFlags::RXW | MMUFlags::USER,
        MMUFlags::empty(),
        false,
        false,
        false,
    )
    .unwrap();
    vmar.protect(
        base + 0x1000,
        0x1000,
        MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER,
    )
    .unwrap();
    assert_eq!(
        vmar.handle_page_fault(base, MMUFlags::WRITE | MMUFlags::USER),
        Err(ZxError::ACCESS_DENIED),
        "the still-PROT_NONE guard page must deny WRITE|USER"
    );
    vmar.handle_page_fault(base + 0x1000, MMUFlags::WRITE | MMUFlags::USER)
        .expect("mprotect(RW) slice must accept a user write fault");
}
