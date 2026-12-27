//! The commands that neither make nor map a range.

use super::mapping_tests::*;
use super::tests::*;
use super::tools::*;
use super::*;
use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

const BASE: u64 = 0x7f00_0000_0000;

fn put(params: &mut [u8], at: usize, value: u64) {
    params[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

/// Every one of them, with the size of its params and where its status is,
/// from uvm_ioctl.h.
const LAYOUTS: [(u32, usize, usize); 11] = [
    (62, 40, 32),
    (63, 40, 32),
    (64, 16, 8),
    (67, 4, 0),
    (69, 4, 0),
    (70, 24, 20),
    (71, 24, 20),
    (77, 16, 8),
    (78, 56, 52),
    (79, 4, 0),
    (80, 32, 24),
];

/// They are laid out as uvm_ioctl.h lays them out, and before
/// UVM_INITIALIZE each is NV_ERR_ILLEGAL_ACTION with nothing else touched.
#[test]
fn they_are_the_modules_and_need_a_va_space() {
    for (cmd, size, status) in LAYOUTS {
        assert_eq!(layout(cmd), Some((size, status)), "{}", name(cmd));
        let open = uvm_on(&FakeRm::new());
        let mut params = vec![0x55u8; size];
        open.call(cmd, &mut params, &plain());
        assert_eq!(status_at(&params, status), NV_ERR_ILLEGAL_ACTION);
        params[status..status + 4].fill(0x55);
        assert!(params.iter().all(|&b| b == 0x55), "{}", name(cmd));
    }
}

#[test]
fn the_ones_with_nothing_to_do_succeed() {
    let process = Process::new();
    for cmd in [
        cmd::CLEAN_UP_ZOMBIE_RESOURCES,
        cmd::CLEAR_ALL_ACCESS_COUNTERS,
        cmd::TOOLS_FLUSH_EVENTS,
    ] {
        let mut params = vec![0xFFu8; STATUS_ONLY_SIZE];
        assert_eq!(process.call(cmd, &mut params), NV_OK, "{}", name(cmd));
    }
}

/// A managed range nothing maps any more is gone after
/// UVM_CLEAN_UP_ZOMBIE_RESOURCES, on the GPUs too.
#[test]
fn cleaning_up_zombies_frees_an_unmapped_managed_range() {
    let process = Process::new();
    assert_eq!(process.register_gpu_va_space(&GPU0), NV_OK);
    let vmo = process.uvm.get_vmo(BASE as usize, 0x2000).unwrap();
    assert_eq!(process.mapped_on(VA_SPACE0), vec![BASE]);
    let mut params = vec![0u8; STATUS_ONLY_SIZE];
    process.call(cmd::CLEAN_UP_ZOMBIE_RESOURCES, &mut params);
    assert_eq!(process.mapped_on(VA_SPACE0), vec![BASE]);
    drop(vmo);
    process.call(cmd::CLEAN_UP_ZOMBIE_RESOURCES, &mut params);
    assert!(process.mapped_on(VA_SPACE0).is_empty());
}

/// False for a GPU registered here, whatever came in; any other is no
/// device, and the answer goes back as it came.
#[test]
fn no_gpu_reaches_pageable_memory() {
    let process = Process::new();
    let ask = |uuid: &Uuid| {
        let mut params = vec![1u8; PAGEABLE_ON_GPU_SIZE];
        params[..16].copy_from_slice(uuid);
        let status = process.call(cmd::PAGEABLE_MEM_ACCESS_ON_GPU, &mut params);
        (params[PAGEABLE_ON_GPU_ACCESS], status)
    };
    assert_eq!(ask(&GPU0), (0, NV_OK));
    assert_eq!(unregister_gpu(&process.uvm, &GPU0), NV_OK);
    assert_eq!(ask(&GPU0), (1, NV_ERR_INVALID_DEVICE));
    assert_eq!(ask(&GPU1), (0, NV_OK));
}

/// Managed memory only, every byte of it, with no flag but UNMAP; what is in
/// it stays.
#[test]
fn discard_takes_managed_memory() {
    let process = Process::new();
    let vmo = process.uvm.get_vmo(BASE as usize, 0x4000).unwrap();
    vmo.write(0x1000, &[7; 4]).unwrap();
    assert_eq!(process.create_external_range(BASE + 0x4000, 0x1000), NV_OK);
    let discard = |base: u64, length: u64, flags: u64| {
        let mut params = vec![0u8; DISCARD_SIZE];
        put(&mut params, 0, base);
        put(&mut params, 8, length);
        put(&mut params, DISCARD_FLAGS, flags);
        process.call(cmd::DISCARD, &mut params)
    };
    assert_eq!(discard(BASE, 0x4000, 0), NV_OK);
    assert_eq!(discard(BASE + 0x1000, 0x1000, 1), NV_OK);
    let mut kept = [0u8; 4];
    vmo.read(0x1000, &mut kept).unwrap();
    assert_eq!(kept, [7; 4]);
    for flags in [2, 3, 1 << 32] {
        assert_eq!(discard(BASE, 0x4000, flags), NV_ERR_INVALID_ARGUMENT);
    }
    for (base, length) in [
        (BASE, 0x5000),
        (BASE - 0x1000, 0x2000),
        (BASE + 0x4000, 0x1000),
        (BASE + 0x800, 0x1000),
        (BASE, 0),
    ] {
        assert_eq!(discard(base, length, 0), NV_ERR_INVALID_ADDRESS);
    }
}

/// The range is checked first, with the offset in it, then the GPU, and a
/// good one is not supported.
#[test]
fn device_p2p_is_not_supported() {
    let process = Process::new();
    let alloc = |base: u64, length: u64, offset: u64, uuid: &Uuid| {
        let mut params = vec![0u8; DEVICE_P2P_SIZE];
        put(&mut params, 0, base);
        put(&mut params, 8, length);
        put(&mut params, 16, offset);
        params[DEVICE_P2P_GPU..][..16].copy_from_slice(uuid);
        process.call(cmd::ALLOC_DEVICE_P2P, &mut params)
    };
    let stranger = [9; 16];
    assert_eq!(alloc(BASE, 0x1000, 0, &GPU0), NV_ERR_NOT_SUPPORTED);
    assert_eq!(alloc(BASE, 0x1000, 0, &stranger), NV_ERR_INVALID_DEVICE);
    assert_eq!(alloc(BASE, 0x1000, 8, &stranger), NV_ERR_INVALID_ARGUMENT);
    assert_eq!(alloc(BASE, 0, 0, &GPU0), NV_ERR_INVALID_ARGUMENT);
}

/// The CPU at 0, then each registered GPU: at its instance in the first
/// version, every eighth id in the second. Exactly the table is written.
#[test]
fn the_uuid_tables_name_the_registered_gpus() {
    let process = Process::new();
    for (cmd, processors, gpu1) in [
        (cmd::TOOLS_GET_PROCESSOR_UUID_TABLE, 33, 2),
        (cmd::TOOLS_GET_PROCESSOR_UUID_TABLE_V2, 257, 9),
    ] {
        let mut table = vec![[0xAAu8; 16]; processors + 1];
        let mut params = vec![0u8; UUID_TABLE_SIZE];
        put(&mut params, 0, table.as_mut_ptr() as u64);
        assert_eq!(process.call(cmd, &mut params), NV_OK);
        for (id, uuid) in table.iter().enumerate() {
            let want = match id {
                0 => CPU,
                1 => GPU0,
                _ if id == gpu1 => GPU1,
                _ if id == processors => [0xAA; 16],
                _ => [0; 16],
            };
            assert_eq!(*uuid, want, "{} {}", name(cmd), id);
        }
        put(&mut params, 0, 0);
        assert_eq!(process.call(cmd, &mut params), NV_ERR_INVALID_ADDRESS);
    }
    // One not registered has no entry.
    assert_eq!(unregister_gpu(&process.uvm, &GPU0), NV_OK);
    let mut table = vec![[0xAAu8; 16]; 33];
    let mut params = vec![0u8; UUID_TABLE_SIZE];
    put(&mut params, 0, table.as_mut_ptr() as u64);
    process.call(cmd::TOOLS_GET_PROCESSOR_UUID_TABLE, &mut params);
    assert_eq!(table[1], [0; 16]);
    assert_eq!(table[2], GPU1);
}

/// (status, bytes copied) of `cmd` between `buffer` and `target`.
fn process_memory(process: &Process, cmd: u32, buffer: u64, size: u64, target: u64) -> (u32, u64) {
    let mut params = vec![0xFFu8; PROCESS_MEMORY_SIZE];
    put(&mut params, 0, buffer);
    put(&mut params, 8, size);
    put(&mut params, 16, target);
    let status = process.call(cmd, &mut params);
    (status, u64_at(&params, PROCESS_MEMORY_DONE))
}

/// Read and written at any byte, across pages and from one managed range
/// into the next, and nothing beside what was asked is touched.
#[test]
fn a_debugger_reads_and_writes_managed_memory() {
    let process = Process::new();
    let first = process.uvm.get_vmo(BASE as usize, 0x2000).unwrap();
    let second = process.uvm.get_vmo(BASE as usize + 0x2000, 0x2000).unwrap();
    let bytes: Vec<u8> = (0..0x2100u32).map(|i| (i % 251) as u8 + 1).collect();
    let target = BASE + 0xff0;
    let len = bytes.len() as u64;
    let write = cmd::TOOLS_WRITE_PROCESS_MEMORY;
    let read = cmd::TOOLS_READ_PROCESS_MEMORY;
    let from = bytes.as_ptr() as u64;
    assert_eq!(
        process_memory(&process, write, from, len, target),
        (NV_OK, len)
    );
    let mut all = vec![0u8; 0x4000];
    first.read(0, &mut all[..0x2000]).unwrap();
    second.read(0, &mut all[0x2000..]).unwrap();
    let (at, end) = (0xff0, 0xff0 + bytes.len());
    assert_eq!(all[at..end], bytes);
    assert!(all[..at].iter().chain(&all[end..]).all(|&b| b == 0));
    let mut back = vec![0u8; bytes.len()];
    let to = back.as_mut_ptr() as u64;
    assert_eq!(
        process_memory(&process, read, to, len, target),
        (NV_OK, len)
    );
    assert_eq!(back, bytes);
    assert_eq!(process_memory(&process, read, to, 0, target), (NV_OK, 0));
}

/// What is not managed memory stops it, with how far it got; a buffer that
/// is not the caller's is an invalid argument.
#[test]
fn a_debuggers_copy_stops_at_the_end_of_managed_memory() {
    let process = Process::new();
    let _vmo = process.uvm.get_vmo(BASE as usize, 0x2000).unwrap();
    assert_eq!(process.create_external_range(BASE + 0x2000, 0x1000), NV_OK);
    let mut buffer = vec![0u8; 0x3000];
    let at = buffer.as_mut_ptr() as u64;
    for cmd in [
        cmd::TOOLS_READ_PROCESS_MEMORY,
        cmd::TOOLS_WRITE_PROCESS_MEMORY,
    ] {
        assert_eq!(
            process_memory(&process, cmd, at, 0x2000, BASE + 0x800),
            (NV_ERR_INVALID_ADDRESS, 0x1800)
        );
        assert_eq!(
            process_memory(&process, cmd, at, 8, BASE - 8),
            (NV_ERR_INVALID_ADDRESS, 0)
        );
        assert_eq!(
            process_memory(&process, cmd, 0, 8, BASE),
            (NV_ERR_INVALID_ARGUMENT, 0)
        );
    }
}

/// UVM_POPULATE_PAGEABLE of `[base, +length)` by a process whose memory
/// answers as `pin` says: the status.
fn populate(
    process: &Process,
    base: u64,
    length: u64,
    flags: u32,
    pin: &dyn Fn(usize, usize, bool) -> LxResult<nvctl::UserPages>,
) -> u32 {
    let mut params = vec![0u8; POPULATE_SIZE];
    put(&mut params, 0, base);
    put(&mut params, 8, length);
    params[POPULATE_FLAGS..][..4].copy_from_slice(&flags.to_le_bytes());
    let caller = NvCaller {
        pin_user_pages: pin,
        ..plain()
    };
    process
        .uvm
        .call(cmd::POPULATE_PAGEABLE, &mut params, &caller);
    status_at(&params, POPULATE_STATUS)
}

fn pinned(va: usize, writable: bool) -> LxResult<nvctl::UserPages> {
    Ok(nvctl::UserPages {
        va,
        phys: Vec::new(),
        writable,
        keep: Box::new(()),
    })
}

/// Every page once and in order, for writing where it is writable and for
/// reading where it is not, however long the range and wherever the two meet.
#[test]
fn populate_makes_every_page_of_the_range() {
    const FIRST: usize = 0x10_0000;
    const PAGES: usize = 1200;
    // Read-only from this page on: in the middle of a batch.
    const READ_ONLY_FROM: usize = 700;
    let process = Process::new();
    let made = spin::Mutex::new(Vec::new());
    let pin = |va: usize, count: usize, write: bool| {
        let page = (va - FIRST) / 0x1000;
        if write && page + count > READ_ONLY_FROM {
            return Err(LxError::EFAULT);
        }
        // Writable memory must not be left at a read, which makes no
        // private copy of the page.
        if !write && page < READ_ONLY_FROM {
            return Err(LxError::EFAULT);
        }
        made.lock().extend(page..page + count);
        pinned(va, write)
    };
    let length = PAGES as u64 * 0x1000;
    assert_eq!(populate(&process, FIRST as u64, length, 0, &pin), NV_OK);
    assert_eq!(*made.lock(), (0..PAGES).collect::<Vec<_>>());
}

#[test]
fn populate_refuses_what_the_module_refuses() {
    let process = Process::new();
    let any = |va: usize, _count: usize, write: bool| pinned(va, write);
    let _vmo = process.uvm.get_vmo(BASE as usize, 0x2000).unwrap();
    for flags in [1, 2, 4, 8] {
        assert_eq!(
            populate(&process, 0x10_0000, 0x1000, flags, &any),
            NV_ERR_INVALID_ARGUMENT
        );
    }
    for (base, length) in [
        (0x10_0800, 0x1000),
        (0x10_0000, 0),
        (BASE, 0x1000),
        (BASE - 0x1000, 0x2000),
    ] {
        assert_eq!(
            populate(&process, base, length, 0, &any),
            NV_ERR_INVALID_ADDRESS
        );
    }
    assert_eq!(populate(&process, BASE - 0x1000, 0x1000, 0, &any), NV_OK);
    assert_eq!(populate(&process, BASE + 0x2000, 0x1000, 0, &any), NV_OK);
    let unmapped = |_: usize, _: usize, _: bool| Err(LxError::EFAULT);
    assert_eq!(
        populate(&process, 0x10_0000, 0x3000, 0, &unmapped),
        NV_ERR_INVALID_ADDRESS
    );
    let full = |_: usize, _: usize, _: bool| Err(LxError::ENOMEM);
    assert_eq!(
        populate(&process, 0x10_0000, 0x3000, 0, &full),
        NV_ERR_NO_MEMORY
    );
}
