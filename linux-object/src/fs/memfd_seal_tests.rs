//! `fcntl(F_ADD_SEALS)` and `F_GET_SEALS`. Nothing in this crate looked at
//! the seals, and they used to be answered with a blanket 0. That is not a
//! harmless simplification: Firefox seals every shared-memory segment
//! against shrinking and then refuses to map any segment whose
//! `F_GET_SEALS` does not report the seal back, so a kernel that accepts a
//! seal and then denies having it fails on every IPC buffer and frame.

use super::*;

/// A memfd that accepts seals. The inode is what the seals hang off, and
/// holding it is what keeps the registry entry alive.
fn sealable() -> Arc<dyn INode> {
    new_memfd("sealable", MFD_ALLOW_SEALING).unwrap().inode()
}

/// An inode that is not a memfd at all: the backing filesystem's own root.
fn not_a_memfd() -> Arc<dyn INode> {
    MEMFD_FS.root_inode()
}

#[test]
fn the_seals_have_their_linux_values_and_are_one_bit_each() {
    assert_eq!(F_SEAL_SEAL, 0x0001);
    assert_eq!(F_SEAL_SHRINK, 0x0002);
    assert_eq!(F_SEAL_GROW, 0x0004);
    assert_eq!(F_SEAL_WRITE, 0x0008);
    assert_eq!(F_SEAL_FUTURE_WRITE, 0x0010);
    assert_eq!(F_SEAL_EXEC, 0x0020);
    // `F_ADD_SEALS` refuses every bit outside this set, so it has to hold
    // all six of them and nothing else (Linux's `F_ALL_SEALS` since 6.3).
    assert_eq!(F_SEAL_ALL, 0x003F, "the set F_ADD_SEALS accepts moved");
    let each = [
        F_SEAL_SEAL,
        F_SEAL_SHRINK,
        F_SEAL_GROW,
        F_SEAL_WRITE,
        F_SEAL_FUTURE_WRITE,
        F_SEAL_EXEC,
    ];
    for (i, a) in each.iter().enumerate() {
        assert_eq!(a.count_ones(), 1, "seal {i} is not a single bit");
        assert_ne!(a & F_SEAL_ALL, 0, "seal {i} is not in F_SEAL_ALL");
        for b in &each[i + 1..] {
            assert_eq!(a & b, 0, "two seals share a bit: {a:#x} and {b:#x}");
        }
    }
}

#[test]
fn a_seal_added_is_a_seal_reported_back() {
    let inode = sealable();
    assert_eq!(
        memfd_seals(&inode),
        Some(0),
        "a memfd made with MFD_ALLOW_SEALING starts unsealed"
    );
    memfd_add_seals(&inode, F_SEAL_SHRINK).unwrap();
    assert_eq!(memfd_seals(&inode), Some(F_SEAL_SHRINK));
    // The second request adds to the first instead of replacing it. This
    // is the sequence Firefox makes -- shrink first, then write -- and
    // dropping the shrink seal on the way is exactly what makes it refuse
    // the mapping it just sealed.
    memfd_add_seals(&inode, F_SEAL_GROW | F_SEAL_WRITE).unwrap();
    assert_eq!(
        memfd_seals(&inode),
        Some(F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE)
    );
}

#[test]
fn a_seal_belongs_to_one_file_and_not_to_the_next() {
    let a = sealable();
    let b = sealable();
    memfd_add_seals(&a, F_SEAL_WRITE).unwrap();
    assert_eq!(memfd_seals(&a), Some(F_SEAL_WRITE));
    assert_eq!(memfd_seals(&b), Some(0), "the seal landed on another file");
    // And an inode that is not a memfd has no seals at all, however many
    // memfds are live beside it -- `a` and `b` are still held here.
    assert_eq!(memfd_seals(&not_a_memfd()), None);
}

#[test]
fn only_the_six_seals_that_exist_can_be_added() {
    let inode = sealable();
    for bad in [0x0040u32, 0x0080, 0x8000, u32::MAX] {
        assert_eq!(
            memfd_add_seals(&inode, bad),
            Err(LxError::EINVAL),
            "{bad:#x}"
        );
    }
    assert_eq!(
        memfd_seals(&inode),
        Some(0),
        "a refused request sealed something anyway"
    );
    // An empty request is not an unknown bit; Linux takes it.
    assert_eq!(memfd_add_seals(&inode, 0), Ok(()));
}

#[test]
fn a_file_that_cannot_be_sealed_says_so_with_eperm() {
    // Without MFD_ALLOW_SEALING a memfd is born carrying F_SEAL_SEAL, and
    // F_SEAL_SEAL is the one that refuses every later request.
    let shut = new_memfd("shut", 0).unwrap().inode();
    assert_eq!(memfd_seals(&shut), Some(F_SEAL_SEAL));
    assert_eq!(memfd_add_seals(&shut, F_SEAL_WRITE), Err(LxError::EPERM));
    assert_eq!(memfd_seals(&shut), Some(F_SEAL_SEAL));
    // A sealable one can be shut the same way afterwards.
    let inode = sealable();
    memfd_add_seals(&inode, F_SEAL_SEAL).unwrap();
    assert_eq!(memfd_add_seals(&inode, F_SEAL_GROW), Err(LxError::EPERM));
    // EPERM is "this file refuses", which is a different answer from the
    // EINVAL of an unknown bit or of a file that is not a memfd.
    assert_eq!(
        memfd_add_seals(&not_a_memfd(), F_SEAL_GROW),
        Err(LxError::EINVAL)
    );
}

#[test]
fn shrinking_and_growing_are_refused_by_their_own_seal() {
    let inode = sealable();
    inode.resize(4096).unwrap();
    memfd_add_seals(&inode, F_SEAL_SHRINK).unwrap();
    assert!(
        !memfd_resize_allowed(&inode, 0),
        "a shrink to nothing got through F_SEAL_SHRINK"
    );
    assert!(!memfd_resize_allowed(&inode, 4095));
    assert!(
        memfd_resize_allowed(&inode, 4096),
        "staying the same size is not a shrink"
    );
    assert!(
        memfd_resize_allowed(&inode, 8192),
        "F_SEAL_SHRINK refused a grow"
    );

    let other = sealable();
    other.resize(4096).unwrap();
    memfd_add_seals(&other, F_SEAL_GROW).unwrap();
    assert!(
        !memfd_resize_allowed(&other, 4097),
        "a grow got through F_SEAL_GROW"
    );
    assert!(memfd_resize_allowed(&other, 4096));
    assert!(
        memfd_resize_allowed(&other, 0),
        "F_SEAL_GROW refused a shrink"
    );

    // Anything that is not a memfd carries no seals and gets no say.
    assert!(memfd_resize_allowed(&not_a_memfd(), 0));
}

#[test]
fn a_write_seal_and_a_future_write_seal_both_stop_a_write() {
    let resized = sealable();
    assert!(memfd_write_allowed(&resized));
    memfd_add_seals(&resized, F_SEAL_SHRINK | F_SEAL_GROW).unwrap();
    assert!(
        memfd_write_allowed(&resized),
        "a resize seal stopped a write"
    );

    let write = sealable();
    memfd_add_seals(&write, F_SEAL_WRITE).unwrap();
    assert!(!memfd_write_allowed(&write));

    // F_SEAL_FUTURE_WRITE is the one a caller adds to keep the mapping it
    // already holds writable while nobody else may write. From this side
    // it stops a write just like F_SEAL_WRITE, and looking only at
    // F_SEAL_WRITE let every such write through.
    let future = sealable();
    memfd_add_seals(&future, F_SEAL_FUTURE_WRITE).unwrap();
    assert!(!memfd_write_allowed(&future));

    assert!(memfd_write_allowed(&not_a_memfd()));
}

/// An `mmap` that has passed the seal check but not yet installed its
/// mapping holds `F_SEAL_WRITE` off (`EBUSY`), so the seal cannot go on
/// between the two and the writable mapping land after it. Once the
/// mapping is in (the guard dropped) the VMO's own mapping list answers.
#[test]
fn a_shared_map_under_way_holds_off_the_write_seal() {
    let inode = sealable();
    let under_way = memfd_shared_map(&inode, true, true).unwrap();
    assert!(!under_way.write_sealed);
    assert_eq!(memfd_add_seals(&inode, F_SEAL_WRITE), Err(LxError::EBUSY));
    assert_eq!(memfd_seals(&inode), Some(0), "a refused seal was recorded");
    // F_SEAL_FUTURE_WRITE does not care about mappings at all.
    memfd_add_seals(&inode, F_SEAL_FUTURE_WRITE).unwrap();
    drop(under_way);
    memfd_add_seals(&inode, F_SEAL_WRITE).unwrap();

    // A read-only mapping of a descriptor that cannot write holds nothing.
    let other = sealable();
    let read_only = memfd_shared_map(&other, false, false).unwrap();
    memfd_add_seals(&other, F_SEAL_WRITE).unwrap();
    drop(read_only);

    // After the seal: a writable shared map is EPERM, a read-only one is
    // told to drop WRITE from its ceiling.
    assert_eq!(
        memfd_shared_map(&other, true, true).err(),
        Some(LxError::EPERM)
    );
    assert!(memfd_shared_map(&other, false, true).unwrap().write_sealed);
    // And something that is not a memfd is left alone.
    let none = memfd_shared_map(&not_a_memfd(), true, true).unwrap();
    assert!(!none.write_sealed);
}

/// A mapping that is INSTALLED, and no longer only under way, holds
/// `F_SEAL_WRITE` off just the same: the pending count covers the window
/// between the seal check and the mapping, and the VMO's own mapping list
/// covers the rest of the mapping's life. Without the second half a sender
/// could keep a writable view of a buffer it then seals, and change it
/// under a receiver that trusts the seal.
#[test]
fn an_installed_writable_mapping_holds_off_the_write_seal() {
    use zircon_object::vm::{MMUFlags, VmAddressRegion, PAGE_SIZE};
    let file = new_memfd("mapped", MFD_ALLOW_SEALING).unwrap();
    let inode = file.inode();
    inode.resize(PAGE_SIZE).unwrap();
    let (vmo, _) = FileLike::get_vmo_shared(&*file, 0, PAGE_SIZE).unwrap();
    let root = VmAddressRegion::new_root();
    // The root of a libos address space starts at 0, where the host refuses
    // a mapping, and the mock HAL maps with `MAP_FIXED` -- so the page this
    // asks for is one the host has nothing at.
    let where_free = a_page_the_host_has_nothing_at();
    let addr = root
        .map(Some(where_free), vmo.clone(), 0, PAGE_SIZE, MMUFlags::READ)
        .unwrap();
    assert!(vmo.has_writable_mapping(), "the mapping is not counted");
    assert_eq!(
        memfd_add_seals(&inode, F_SEAL_WRITE),
        Err(LxError::EBUSY),
        "sealed under a writable mapping"
    );
    root.unmap(addr, PAGE_SIZE).unwrap();
    assert_eq!(memfd_add_seals(&inode, F_SEAL_WRITE), Ok(()));
}

/// `F_SEAL_FUTURE_WRITE` stops a shared writable mapping as `F_SEAL_WRITE`
/// does: it leaves the mappings that exist alone, not the ones that come
/// after it (`seal_check_write`).
#[test]
fn a_future_write_seal_stops_a_new_writable_mapping_too() {
    let inode = sealable();
    memfd_add_seals(&inode, F_SEAL_FUTURE_WRITE).unwrap();
    assert_eq!(
        memfd_shared_map(&inode, true, true).err(),
        Some(LxError::EPERM),
        "a writable shared map of a future-write-sealed file"
    );
    assert!(memfd_shared_map(&inode, false, true).unwrap().write_sealed);
}

/// `F_SEAL_EXEC` refuses a change of the THREE execute bits and nothing
/// else: a `chmod` that only moves the read and write bits goes through,
/// and no other seal has a say over the mode.
#[test]
fn the_exec_seal_refuses_exactly_the_three_execute_bits() {
    let inode = sealable();
    let mode = inode.metadata().unwrap().mode;
    assert_eq!(mode & 0o111, 0, "a memfd is born without execute bits");
    memfd_add_seals(&inode, F_SEAL_EXEC).unwrap();
    assert!(
        memfd_mode_allowed(&inode, 0o666),
        "F_SEAL_EXEC refused a change of the read and write bits"
    );
    for x in [0o100u16, 0o010, 0o001] {
        assert!(
            !memfd_mode_allowed(&inode, mode | x),
            "{:o} got through F_SEAL_EXEC",
            x
        );
    }

    // And the mode is nobody else's business.
    let grow = sealable();
    grow.resize(4096).unwrap();
    memfd_add_seals(&grow, F_SEAL_GROW | F_SEAL_SHRINK | F_SEAL_WRITE).unwrap();
    assert!(
        memfd_mode_allowed(&grow, 0o777),
        "a seal that is not F_SEAL_EXEC refused a mode change"
    );
    assert!(memfd_mode_allowed(&not_a_memfd(), 0o777));
}

/// `F_SEAL_GROW` refuses a write that ends PAST the file and takes one that
/// ends exactly at it (`shmem_write_begin`), and it is the only seal that
/// looks at where a write ends.
#[test]
fn the_grow_seal_refuses_a_write_that_ends_past_the_file() {
    let inode = sealable();
    inode.resize(4096).unwrap();
    memfd_add_seals(&inode, F_SEAL_GROW).unwrap();
    assert!(
        memfd_grow_allowed(&inode, 4096),
        "a write that ends exactly at the end of the file"
    );
    assert!(memfd_grow_allowed(&inode, 0));
    assert!(!memfd_grow_allowed(&inode, 4097));

    let shrink = sealable();
    shrink.resize(4096).unwrap();
    memfd_add_seals(&shrink, F_SEAL_SHRINK | F_SEAL_WRITE).unwrap();
    assert!(
        memfd_grow_allowed(&shrink, 8192),
        "a seal that is not F_SEAL_GROW refused a write past the end"
    );
    assert!(memfd_grow_allowed(&not_a_memfd(), u64::MAX));
}

/// A `PROT_READ` view of a descriptor open for WRITING holds `F_SEAL_WRITE`
/// off as a writable one does: the mapping's ceiling keeps `WRITE`, so an
/// `mprotect` could raise it after the seal went on. What asks for write
/// access NOW (`VM_WRITE`) is a different question from what may ever
/// (`VM_MAYWRITE`), and only the second one is the seal's.
#[test]
fn a_read_only_view_of_a_writable_descriptor_holds_off_the_write_seal() {
    let inode = sealable();
    let under_way = memfd_shared_map(&inode, false, true).unwrap();
    assert!(!under_way.write_sealed);
    assert_eq!(
        memfd_add_seals(&inode, F_SEAL_WRITE),
        Err(LxError::EBUSY),
        "a mapping that may be made writable later"
    );
    drop(under_way);
    memfd_add_seals(&inode, F_SEAL_WRITE).unwrap();
}

/// The bytes the OOM report blames on memfds are the sizes of the files,
/// not their number: the report that traced the desktop OOM to ~456 MiB of
/// live ramfs blocks is only worth reading if it says how much.
#[test]
fn the_stats_count_the_bytes_a_memfd_pins() {
    let inode = sealable();
    inode.resize(1 << 20).unwrap();
    // `memfd_stats` only `try_lock`s the registry -- it is called from the
    // OOM handler -- so a test running beside this one can make it answer
    // zeros; ask again until it answers.
    // A failed `try_lock` answers zeros for the live memfds as well, so
    // nothing is asserted of an answer that has not got them.
    let mut bytes = 0;
    for _ in 0..1000 {
        let (created, live, b) = memfd_stats();
        if b > 0 {
            assert!(created >= 1 && live >= 1);
            bytes = b;
            break;
        }
    }
    assert!(
        bytes >= (1 << 20),
        "{} bytes for a megabyte of memfd",
        bytes
    );
}

/// An address of this very process that nothing is mapped at, for the test
/// above: `/proc/self/maps` says what is taken.
fn a_page_the_host_has_nothing_at() -> usize {
    extern crate std;
    const PAGE: usize = 4096;
    let maps = std::fs::read_to_string("/proc/self/maps").expect("/proc/self/maps");
    let mut want = 0x4000_0000usize;
    for _ in 0..4096 {
        let taken = maps.lines().any(|line| {
            let mut ends = line.split(['-', ' ']);
            match (ends.next(), ends.next()) {
                (Some(from), Some(to)) => {
                    let from = usize::from_str_radix(from, 16).unwrap_or(0);
                    let to = usize::from_str_radix(to, 16).unwrap_or(0);
                    want < to && from < want + PAGE
                }
                _ => false,
            }
        });
        if !taken {
            return want;
        }
        want += 0x1000_0000;
    }
    panic!("no free page in the host address space");
}
