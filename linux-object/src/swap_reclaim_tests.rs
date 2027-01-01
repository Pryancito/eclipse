use super::*;
use alloc::collections::BTreeMap;
use kernel_hal::PhysAddr;
use lock::Mutex;
use zircon_object::{vm::swap::SwapStore, ZxResult};

use super::SERIAL;

/// Keeps every page as its bytes.
#[derive(Default)]
struct Bytes(Mutex<(BTreeMap<u64, alloc::vec::Vec<u8>>, u64)>);

impl SwapStore for Bytes {
    fn store(&self, src: PhysAddr) -> Option<u64> {
        let mut page = alloc::vec![0; PAGE];
        kernel_hal::mem::pmem_read(src, &mut page);
        let mut inner = self.0.lock();
        inner.1 += 1;
        let slot = inner.1;
        inner.0.insert(slot, page);
        Some(slot)
    }
    fn load(&self, slot: u64, dst: PhysAddr) -> ZxResult {
        kernel_hal::mem::pmem_write(dst, &self.0.lock().0[&slot]);
        Ok(())
    }
    fn free(&self, slot: u64) {
        self.0.lock().0.remove(&slot);
    }
}

fn anon(pages: usize, byte: u8) -> Arc<VmObject> {
    let vmo = VmObject::new_paged(pages);
    vmo.set_anon_private();
    for page in 0..pages {
        vmo.write(page * PAGE, &[byte]).unwrap();
    }
    vmo
}

#[test]
fn without_swap_nothing_moves() {
    let _serial = SERIAL.lock();
    swap::set_store(None);
    let vmo = anon(4, 1);
    assert_eq!(reclaim(4 * PAGE), 0);
    assert_eq!(reclaim_from(&[Arc::downgrade(&vmo)], 4 * PAGE), 0);
    assert_eq!(vmo.resident_pages(), 4);
    assert_eq!(count(), 0);
}

#[test]
fn idle_pages_go_until_the_want_is_met_and_the_next_call_starts_further_on() {
    let _serial = SERIAL.lock();
    let store = Arc::new(Bytes::default());
    swap::set_store(Some(store.clone()));
    let objects = [anon(4, 1), anon(4, 2), anon(4, 3)];
    NEXT.store(0, Ordering::Relaxed);
    assert_eq!(reclaim_from(&weak(&objects), 3 * PAGE), 3 * PAGE);
    assert_eq!(
        objects[0].swapped_pages(),
        3,
        "the first object was not asked first"
    );
    assert_eq!(reclaim_from(&weak(&objects), 3 * PAGE), 3 * PAGE);
    assert_eq!(
        objects[1].swapped_pages(),
        3,
        "the second call did not start from the next object"
    );
    for (i, vmo) in objects.iter().enumerate() {
        for page in 0..4 {
            let mut b = [0];
            vmo.read(page * PAGE, &mut b).unwrap();
            assert_eq!(b[0], i as u8 + 1, "a page came back with other bytes");
        }
    }
    assert_eq!(
        store.0.lock().0.len(),
        0,
        "pages read back kept their slots"
    );
    swap::set_store(None);
}

#[test]
fn swappiness_weighs_anonymous_memory_against_the_page_cache() {
    assert_eq!(weigh(140 * PAGE, 60), 60 * PAGE);
    assert_eq!(weigh(PAGE, 200), PAGE);
    assert_eq!(weigh(PAGE, 0), 0);
    assert_eq!(weigh(100 * PAGE, 100), 100 * PAGE);
}

#[test]
fn a_fork_copy_that_fits_asks_nothing_and_one_that_does_not_asks_the_difference() {
    const M: usize = 1 << 20;
    assert_eq!(room_short(100 * M, 500 * M), None);
    assert_eq!(room_short(1000 * M, 500 * M), Some(516 * M));
    // The margin is room the copy needs too.
    assert_eq!(room_short(490 * M, 500 * M), Some(6 * M));
}

fn weak(objects: &[Arc<VmObject>]) -> alloc::vec::Vec<Weak<VmObject>> {
    objects.iter().map(Arc::downgrade).collect()
}

#[test]
fn an_object_that_goes_during_a_pass_is_skipped_and_not_held() {
    let _serial = SERIAL.lock();
    let gone = VmObject::new_paged(1);
    gone.set_anon_private();
    let list = [Arc::downgrade(&gone)];
    drop(gone);
    assert!(list[0].upgrade().is_none(), "the pass list kept it alive");
    assert_eq!(reclaim_from(&list, PAGE), 0);
}

/// A process that serves a disk keeps its memory: swapped out, reading it
/// back could need the disk it serves.
#[test]
fn the_memory_of_a_process_that_serves_a_disk_never_goes_to_swap() {
    use crate::process::LinuxProcess;
    use zircon_object::task::Process;
    use zircon_object::vm::MMUFlags;
    let _one = SERIAL.lock();
    const PID: zircon_object::object::KoID = 57_811;
    let proc = Process::create_with_fixed_id_ext(
        &zircon_object::task::ROOT_JOB,
        PID,
        "udrv-disk",
        LinuxProcess::new(rcore_fs_ramfs::RamFS::new(), 0),
    )
    .unwrap();
    let vmo = anon(4, 7);
    // Mapped lazily, nothing in the page table: libos keeps every process's
    // pages in one host address space, so the place is this test's own.
    let rw = MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER;
    proc.vmar()
        .map_ext(
            Some(0x3_d7a0_0000),
            vmo.clone(),
            0,
            4 * PAGE,
            rw,
            rw,
            false,
            false,
            false,
        )
        .unwrap();
    let ours = |objs: &[Weak<VmObject>]| {
        objs.iter()
            .filter_map(Weak::upgrade)
            .any(|o| Arc::ptr_eq(&o, &vmo))
    };
    assert!(
        ours(&objects()),
        "the shape this test turns on: a swappable object"
    );
    keep_resident(&proc);
    assert!(
        !ours(&objects()),
        "a disk server's memory was offered to swap"
    );
    // Another process wearing the same number (the server's, reaped, given
    // again) is no disk server.
    let job = zircon_object::task::ROOT_JOB.create_child().unwrap();
    let same_pid = Process::create_with_fixed_id_ext(
        &job,
        PID,
        "not-a-disk",
        LinuxProcess::new(rcore_fs_ramfs::RamFS::new(), 0),
    )
    .unwrap();
    let theirs = anon(4, 9);
    same_pid
        .vmar()
        .map_ext(
            Some(0x3_d7b0_0000),
            theirs.clone(),
            0,
            4 * PAGE,
            rw,
            rw,
            false,
            false,
            false,
        )
        .unwrap();
    assert!(
        objects()
            .iter()
            .filter_map(Weak::upgrade)
            .any(|o| Arc::ptr_eq(&o, &theirs)),
        "a process was kept out of swap for the pid it was given"
    );
    same_pid.exit(0);
    proc.exit(0);
    let _ = resident(&crate::process::live_processes());
    assert!(
        !RESIDENT.lock().contains(&proc.birth()),
        "a gone server stays listed"
    );
}

/// `mlock`ed memory is never offered to swap (Linux keeps it unevictable):
/// a key `gpg` or `ssh-agent` locked into RAM must not reach a swap disk.
/// Reclaim took every private anonymous object of every process.
#[test]
fn locked_memory_never_goes_to_swap() {
    use crate::process::{vm_attrs::LockKind, LinuxProcess, ProcessExt};
    use zircon_object::task::Process;
    use zircon_object::vm::MMUFlags;
    let _one = SERIAL.lock();
    const PID: zircon_object::object::KoID = 57_812;
    let proc = Process::create_with_fixed_id_ext(
        &zircon_object::task::ROOT_JOB,
        PID,
        "gpg-agent",
        LinuxProcess::new(rcore_fs_ramfs::RamFS::new(), 0),
    )
    .unwrap();
    let (key, other) = (anon(2, 7), anon(2, 8));
    let rw = MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER;
    // Mapped lazily, at places of this test's own (see above).
    let (at_key, at_other) = (0x3_d7b0_0000, 0x3_d7c0_0000);
    for (at, vmo) in [(at_key, &key), (at_other, &other)] {
        proc.vmar()
            .map_ext(
                Some(at),
                vmo.clone(),
                0,
                2 * PAGE,
                rw,
                rw,
                false,
                false,
                false,
            )
            .unwrap();
    }
    // One page of the key's mapping is locked: the object stays whole.
    proc.linux().with_mm_attrs(|a| {
        a.locked
            .set(at_key + PAGE, at_key + 2 * PAGE, Some(LockKind::Locked))
    });
    let has = |vmo: &Arc<VmObject>| {
        objects()
            .iter()
            .filter_map(Weak::upgrade)
            .any(|o| Arc::ptr_eq(&o, vmo))
    };
    assert!(has(&other), "an unlocked object was not offered");
    assert!(!has(&key), "locked memory was offered to swap");
    // `mlockall(MCL_FUTURE)`: nothing of the process goes.
    proc.linux()
        .with_mm_attrs(|a| a.lock_future = Some(LockKind::Locked));
    assert!(!has(&other), "memory of an mlockall process was offered");
    // What went out before the lock still comes back at `swapoff`.
    let store = Arc::new(Bytes::default());
    swap::set_store(Some(store.clone()));
    assert_eq!(key.swap_out(0, 2).unwrap(), 2);
    bring_back_all();
    assert_eq!(key.swapped_pages(), 0, "swapoff left a locked page out");
    swap::set_store(None);
    proc.exit(0);
}
