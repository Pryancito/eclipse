//! What `cudaMallocManaged` asks of UVM: an mmap of the VA space that is
//! managed memory, mapped on every GPU VA space at the same address, and the
//! policy and prefetch calls on it.

use super::managed::*;
use super::mapping_tests::*;
use super::tests::*;
use super::*;
use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

const BASE: u64 = 0x7f00_0000_0000;
const LENGTH: u64 = 0x4000;

/// A [`Process`] with a GPU VA space on both GPUs.
fn with_both() -> Process {
    let process = Process::new();
    assert_eq!(process.register_gpu_va_space(&GPU0), NV_OK);
    assert_eq!(process.register_gpu_va_space(&GPU1), NV_OK);
    process
}

/// The CPU's mmap of `[base, base + length)`.
pub(super) fn mmap(process: &Process, base: u64, length: u64) -> LxResult<Arc<VmObject>> {
    process.uvm.get_vmo(base as usize, length as usize)
}

/// The devices of the managed pages the RM holds, sorted.
fn devices(process: &Process) -> Vec<u32> {
    let mut devices: Vec<u32> = process
        .rm
        .state()
        .user_pages
        .values()
        .map(|(_, _, device, _)| *device)
        .collect();
    devices.sort_unstable();
    devices
}

fn policy(process: &Process, base: u64) -> Policy {
    process.uvm.va_space.lock().managed[&base].policy().clone()
}

fn range_call(process: &Process, cmd: u32, base: u64, length: u64) -> u32 {
    let mut params = vec![0u8; RANGE_SIZE];
    params[..8].copy_from_slice(&base.to_le_bytes());
    params[8..16].copy_from_slice(&length.to_le_bytes());
    process.call(cmd, &mut params)
}

fn gpu_range_call(process: &Process, cmd: u32, base: u64, length: u64, uuid: &Uuid) -> u32 {
    let mut params = vec![0u8; GPU_RANGE_SIZE];
    params[..8].copy_from_slice(&base.to_le_bytes());
    params[8..16].copy_from_slice(&length.to_le_bytes());
    params[GPU_RANGE_GPU..][..16].copy_from_slice(uuid);
    process.call(cmd, &mut params)
}

fn set_preferred(process: &Process, base: u64, length: u64, uuid: &Uuid) -> u32 {
    let mut params = vec![0u8; PREFERRED_SIZE];
    params[..8].copy_from_slice(&base.to_le_bytes());
    params[8..16].copy_from_slice(&length.to_le_bytes());
    params[16..32].copy_from_slice(uuid);
    process.call(cmd::SET_PREFERRED_LOCATION, &mut params)
}

/// UVM_MIGRATE of `[base, base + length)` to `uuid`: the status and the
/// params as they came back.
fn migrate(
    process: &Process,
    base: u64,
    length: u64,
    uuid: &Uuid,
    flags: u32,
    semaphore: u64,
    payload: u32,
) -> (u32, Vec<u8>) {
    let mut params = vec![0u8; MIGRATE_SIZE];
    params[..8].copy_from_slice(&base.to_le_bytes());
    params[8..16].copy_from_slice(&length.to_le_bytes());
    params[16..32].copy_from_slice(uuid);
    params[32..36].copy_from_slice(&flags.to_le_bytes());
    params[40..48].copy_from_slice(&semaphore.to_le_bytes());
    params[48..52].copy_from_slice(&payload.to_le_bytes());
    params[56..64].copy_from_slice(&0x1234u64.to_le_bytes());
    params[64..72].copy_from_slice(&0x5678u64.to_le_bytes());
    let status = process.call(cmd::MIGRATE, &mut params);
    (status, params)
}

/// The mmap is its own pages, zeroed; each GPU's RM memory of them is
/// under that GPU's device, starts at the range, holds every page in order,
/// and is mapped whole at the range's address, read-write.
#[test]
fn an_mmap_is_managed_memory_mapped_on_every_gpu() {
    let process = with_both();
    let vmo = mmap(&process, BASE, LENGTH).unwrap();
    let mut bytes = vec![0xAAu8; LENGTH as usize];
    vmo.read(0, &mut bytes).unwrap();
    assert!(bytes.iter().all(|&b| b == 0));
    let phys: Vec<u64> = (0..(LENGTH / PAGE_4K) as usize)
        .map(|i| vmo.committed_paddr(i).unwrap() as u64)
        .collect();
    assert_eq!(devices(&process), vec![DEVICE0, DEVICE1]);
    let state = process.rm.state();
    for (&h_memory, (by, h_client, h_device, pages)) in &state.user_pages {
        assert_eq!(*by, process.by());
        assert_eq!(*h_client, CLIENT);
        assert_eq!(pages.va, BASE as usize);
        assert_eq!(pages.phys, phys);
        assert!(pages.writable);
        let va_space = if *h_device == DEVICE0 {
            VA_SPACE0
        } else {
            VA_SPACE1
        };
        let (_, mapping) = state
            .maps
            .values()
            .find(|(_, m)| m.h_memory == h_memory)
            .copied()
            .expect("mapped");
        assert_eq!(
            mapping,
            nvctl::ExternalMapping {
                h_client: CLIENT,
                h_device: *h_device,
                h_va_space: va_space,
                h_memory,
                offset: 0,
                base: BASE,
                length: LENGTH,
                read_only: false,
                gpu_caching: nvctl::GpuCaching::Default,
                piece: 2 << 20,
            }
        );
    }
    drop(state);
    // `uvm_api_validate_va_range` takes a range of any kind.
    assert_eq!(process.validate(BASE, LENGTH), NV_OK);
}

/// A GPU VA space registered after the mmap maps the range too, and one
/// unregistered takes its mapping with it.
#[test]
fn a_later_gpu_va_space_maps_the_range_too() {
    let process = Process::new();
    assert_eq!(process.register_gpu_va_space(&GPU0), NV_OK);
    let _vmo = mmap(&process, BASE, LENGTH).unwrap();
    assert_eq!(process.mapped_on(VA_SPACE0), vec![BASE]);
    assert!(process.mapped_on(VA_SPACE1).is_empty());
    assert_eq!(process.register_gpu_va_space(&GPU1), NV_OK);
    assert_eq!(process.mapped_on(VA_SPACE1), vec![BASE]);
    assert_eq!(devices(&process), vec![DEVICE0, DEVICE1]);
    assert_eq!(
        process.uvm.va_space.lock().managed[&BASE].gpus_mapped(),
        vec![GPU0, GPU1]
    );
    assert_eq!(process.unregister_gpu_va_space(&GPU1), NV_OK);
    assert!(process.mapped_on(VA_SPACE1).is_empty());
    assert_eq!(devices(&process), vec![DEVICE0]);
}

/// A GPU VA space that cannot map a managed range is not registered, and
/// leaves nothing behind.
#[test]
fn a_gpu_va_space_that_cannot_map_the_range_is_not_registered() {
    let process = Process::new();
    assert_eq!(process.register_gpu_va_space(&GPU0), NV_OK);
    let _vmo = mmap(&process, BASE, LENGTH).unwrap();
    process.rm.state().refuse.insert(VA_SPACE1, 0x51);
    assert_eq!(process.register_gpu_va_space(&GPU1), 0x51);
    assert!(!process
        .uvm
        .va_space
        .lock()
        .gpu_va_spaces
        .contains_key(&GPU1));
    assert_eq!(devices(&process), vec![DEVICE0]);
}

/// A range some GPU cannot map is not made: the mmap is ENOMEM and nothing
/// stays in the RM.
#[test]
fn a_range_a_gpu_refuses_is_enomem() {
    let process = with_both();
    process.rm.state().refuse.insert(VA_SPACE1, 0x51);
    assert_eq!(
        mmap(&process, BASE, LENGTH).map(|_| ()),
        Err(LxError::ENOMEM)
    );
    assert!(process.rm.state().user_pages.is_empty());
    assert!(process.rm.mapped().is_empty());
    assert!(process.uvm.va_space.lock().managed.is_empty());
    process.rm.state().refuse_pages.insert(DEVICE0, 0x51);
    assert_eq!(
        mmap(&process, BASE, LENGTH).map(|_| ()),
        Err(LxError::ENOMEM)
    );
    assert!(process.rm.state().user_pages.is_empty());
}

/// Once the CPU unmaps the range, the next call frees it on every GPU, and
/// the address can be mapped again.
#[test]
fn munmap_frees_the_range_at_the_next_call() {
    let process = with_both();
    let vmo = mmap(&process, BASE, LENGTH).unwrap();
    assert_eq!(
        range_call(&process, cmd::ENABLE_READ_DUPLICATION, BASE, LENGTH),
        NV_OK
    );
    assert_eq!(devices(&process).len(), 2);
    drop(vmo);
    assert_eq!(
        range_call(&process, cmd::ENABLE_READ_DUPLICATION, BASE, LENGTH),
        NV_ERR_INVALID_ADDRESS
    );
    assert!(process.rm.state().user_pages.is_empty());
    assert!(process.rm.mapped().is_empty());
    assert!(process.uvm.va_space.lock().managed.is_empty());
    assert!(mmap(&process, BASE, LENGTH).is_ok());
}

/// Managed memory overlaps no other range, of any kind; and it must be
/// whole pages the GPU can address.
#[test]
fn managed_memory_overlaps_nothing() {
    let process = with_both();
    let _vmo = mmap(&process, BASE, LENGTH).unwrap();
    let in_use = Err(LxError::EADDRINUSE);
    assert_eq!(mmap(&process, BASE, LENGTH).map(|_| ()), in_use);
    assert_eq!(mmap(&process, BASE + 0x1000, LENGTH).map(|_| ()), in_use);
    assert_eq!(
        process.create_external_range(BASE + 0x1000, 0x1000),
        NV_ERR_UVM_ADDRESS_IN_USE
    );
    assert_eq!(
        mmap(&process, 0x8000_0000_0000, 0x1000).map(|_| ()),
        Err(LxError::EINVAL)
    );
    // One that only touches it is not in use.
    assert!(mmap(&process, BASE + LENGTH, 0x1000).is_ok());
}

/// `cudaMemAdvise` and `cudaStreamAttachMemAsync`: checked, and recorded on
/// every range they cover.
#[test]
fn the_policy_calls_are_checked_and_recorded() {
    let process = with_both();
    let _a = mmap(&process, BASE, LENGTH).unwrap();
    let _b = mmap(&process, BASE + LENGTH, LENGTH).unwrap();
    let both = 2 * LENGTH;
    assert_eq!(set_preferred(&process, BASE, both, &GPU1), NV_OK);
    assert_eq!(
        gpu_range_call(&process, cmd::SET_ACCESSED_BY, BASE, both, &GPU0),
        NV_OK
    );
    assert_eq!(
        range_call(&process, cmd::ENABLE_READ_DUPLICATION, BASE, both),
        NV_OK
    );
    let (group, status) = create_range_group(&process.uvm);
    assert_eq!(status, NV_OK);
    let mut params = vec![0u8; SET_RANGE_GROUP_SIZE];
    params[..8].copy_from_slice(&group.to_le_bytes());
    params[8..16].copy_from_slice(&BASE.to_le_bytes());
    params[16..24].copy_from_slice(&LENGTH.to_le_bytes());
    assert_eq!(process.call(cmd::SET_RANGE_GROUP, &mut params), NV_OK);
    for base in [BASE, BASE + LENGTH] {
        let got = policy(&process, base);
        assert_eq!(got.preferred, Some(GPU1));
        assert!(got.accessed_by.contains(&GPU0));
        assert!(got.read_duplication);
    }
    assert_eq!(policy(&process, BASE).range_group, group);
    assert_eq!(policy(&process, BASE + LENGTH).range_group, 0);

    assert_eq!(
        range_call(&process, cmd::UNSET_PREFERRED_LOCATION, BASE, LENGTH),
        NV_OK
    );
    assert_eq!(
        gpu_range_call(&process, cmd::UNSET_ACCESSED_BY, BASE, LENGTH, &GPU0),
        NV_OK
    );
    assert_eq!(
        range_call(&process, cmd::DISABLE_READ_DUPLICATION, BASE, LENGTH),
        NV_OK
    );
    let got = policy(&process, BASE);
    assert_eq!(got.preferred, None);
    assert!(got.accessed_by.is_empty());
    assert!(!got.read_duplication);
    assert_eq!(policy(&process, BASE + LENGTH).preferred, Some(GPU1));

    // The CPU is a processor too; a GPU not registered is not.
    assert_eq!(set_preferred(&process, BASE, LENGTH, &CPU), NV_OK);
    assert_eq!(
        set_preferred(&process, BASE, LENGTH, &[0x30; 16]),
        NV_ERR_INVALID_DEVICE
    );
    // Not managed memory, or not all of it, or not whole pages.
    assert_eq!(
        set_preferred(&process, BASE, 3 * LENGTH, &GPU0),
        NV_ERR_INVALID_ADDRESS
    );
    assert_eq!(
        set_preferred(&process, 0x10_0000, 0x1000, &GPU0),
        NV_ERR_INVALID_ADDRESS
    );
    assert_eq!(
        set_preferred(&process, BASE, 0x800, &GPU0),
        NV_ERR_INVALID_ADDRESS
    );
    // A range group that is not one here.
    params[..8].copy_from_slice(&(group + 7).to_le_bytes());
    assert_eq!(
        process.call(cmd::SET_RANGE_GROUP, &mut params),
        NV_ERR_OBJECT_NOT_FOUND
    );
}

/// Range groups are checked by id, and the GPUs of system-wide atomics must
/// be registered.
#[test]
fn range_group_migration_and_atomics_are_checked() {
    let process = with_both();
    let (group, _) = create_range_group(&process.uvm);
    let mut params = vec![0u8; MIGRATION_GROUPS_SIZE];
    params[..8].copy_from_slice(&group.to_le_bytes());
    params[256..264].copy_from_slice(&1u64.to_le_bytes());
    assert_eq!(
        process.call(cmd::PREVENT_MIGRATION_RANGE_GROUPS, &mut params),
        NV_OK
    );
    assert_eq!(
        process.call(cmd::ALLOW_MIGRATION_RANGE_GROUPS, &mut params),
        NV_OK
    );
    params[..8].copy_from_slice(&(group + 1).to_le_bytes());
    assert_eq!(
        process.call(cmd::ALLOW_MIGRATION_RANGE_GROUPS, &mut params),
        NV_ERR_OBJECT_NOT_FOUND
    );
    params[256..264].copy_from_slice(&0u64.to_le_bytes());
    assert_eq!(
        process.call(cmd::ALLOW_MIGRATION_RANGE_GROUPS, &mut params),
        NV_ERR_INVALID_ARGUMENT
    );

    let mut params = vec![0u8; MIGRATE_RANGE_GROUP_SIZE];
    params[..8].copy_from_slice(&group.to_le_bytes());
    params[8..24].copy_from_slice(&GPU1);
    assert_eq!(process.call(cmd::MIGRATE_RANGE_GROUP, &mut params), NV_OK);
    params[8..24].copy_from_slice(&[0x30; 16]);
    assert_eq!(
        process.call(cmd::MIGRATE_RANGE_GROUP, &mut params),
        NV_ERR_INVALID_DEVICE
    );

    let mut params = vec![0u8; GPU_ONLY_SIZE];
    params[..16].copy_from_slice(&GPU0);
    assert_eq!(
        process.call(cmd::ENABLE_SYSTEM_WIDE_ATOMICS, &mut params),
        NV_OK
    );
    assert_eq!(
        process.call(cmd::DISABLE_SYSTEM_WIDE_ATOMICS, &mut params),
        NV_OK
    );
    params[..16].copy_from_slice(&[0x30; 16]);
    assert_eq!(
        process.call(cmd::ENABLE_SYSTEM_WIDE_ATOMICS, &mut params),
        NV_ERR_INVALID_DEVICE
    );
}

/// `cudaMemPrefetchAsync`: done at once, its semaphore released, and
/// nothing left for user space to move.
#[test]
fn a_prefetch_completes_at_once_and_releases_its_semaphore() {
    let process = with_both();
    let _vmo = mmap(&process, BASE, LENGTH).unwrap();
    let mut semaphore = Box::new(0u32);
    let at = &mut *semaphore as *mut u32 as u64;
    let (status, params) = migrate(&process, BASE, LENGTH, &GPU1, 1, at, 0x77);
    assert_eq!(status, NV_OK);
    assert_eq!(*semaphore, 0x77);
    assert_eq!(u64_at(&params, 56), 0);
    assert_eq!(u64_at(&params, 64), 0);
    assert_eq!(migrate(&process, BASE, LENGTH, &CPU, 0, 0, 0).0, NV_OK);
    // A semaphore with a synchronous migration, an unknown flag.
    assert_eq!(
        migrate(&process, BASE, LENGTH, &GPU0, 0, at, 1).0,
        NV_ERR_INVALID_ARGUMENT
    );
    assert_eq!(
        migrate(&process, BASE, LENGTH, &GPU0, 0x8, 0, 0).0,
        NV_ERR_INVALID_ARGUMENT
    );
    // Not to a GPU with a GPU VA space; not managed memory.
    assert_eq!(
        migrate(&process, BASE, LENGTH, &[0x30; 16], 0, 0, 0).0,
        NV_ERR_INVALID_DEVICE
    );
    assert_eq!(
        migrate(&process, 0x10_0000, 0x1000, &GPU0, 0, 0, 0).0,
        NV_ERR_INVALID_ADDRESS
    );
    assert_eq!(*semaphore, 0x77);
}

/// A 64 KiB aligned range over three blocks: the end of one, one whole, and
/// the start of the next.
const WIDE: u64 = 0x7f00_0010_0000;
const WIDE_LENGTH: u64 = 0x31_0000;
const WIDE_BLOCKS: [u64; 3] = [WIDE, 0x7f00_0020_0000, 0x7f00_0040_0000];

/// A [`Process`] with a GPU VA space on GPU 0 only, and [`WIDE`] mapped, each
/// page holding its number.
fn wide() -> (Process, Arc<VmObject>) {
    let process = Process::new();
    assert_eq!(process.register_gpu_va_space(&GPU0), NV_OK);
    let vmo = mmap(&process, WIDE, WIDE_LENGTH).unwrap();
    for page in 0..WIDE_LENGTH / PAGE_4K {
        vmo.write((page * PAGE_4K) as usize, &(page + 1).to_le_bytes())
            .unwrap();
    }
    (process, vmo)
}

/// What the CPU reads at `addr` of [`WIDE`].
fn number_at(vmo: &VmObject, addr: u64) -> zircon_object::ZxResult<u64> {
    let mut bytes = [0u8; 8];
    vmo.read((addr - WIDE) as usize, &mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

fn away(process: &Process) -> Vec<u64> {
    process.uvm.va_space.lock().managed[&WIDE].away_blocks()
}

pub(super) fn prefetch(process: &Process, base: u64, length: u64, to: &Uuid) -> u32 {
    migrate(process, base, length, to, 0, 0, 0).0
}

/// A prefetch to the GPU moves the blocks it touches and no other, each to
/// video memory of its own; the CPU's touch of one brings that one back with
/// what it held, and its video memory is free again. A prefetch to the CPU
/// brings the rest.
#[test]
fn a_prefetch_moves_blocks_and_a_touch_brings_them_back() {
    let (process, vmo) = wide();
    assert_eq!(prefetch(&process, WIDE_BLOCKS[1], PAGE_4K, &GPU0), NV_OK);
    assert_eq!(away(&process), vec![WIDE_BLOCKS[1]]);
    assert_eq!(prefetch(&process, WIDE, WIDE_LENGTH, &GPU0), NV_OK);
    assert_eq!(away(&process), WIDE_BLOCKS);
    {
        let state = process.rm.state();
        let moves: Vec<(u64, u64, u64)> = state
            .moves
            .iter()
            .map(|m| (m.base, m.length, m.from_offset))
            .collect();
        assert_eq!(
            moves,
            vec![
                (WIDE_BLOCKS[1], 0x20_0000, 0x10_0000),
                (WIDE_BLOCKS[0], 0x10_0000, 0),
                (WIDE_BLOCKS[2], 0x1_0000, 0x30_0000),
            ]
        );
        assert_eq!(state.video.len(), 3);
        for (by, h_client, h_device, _) in state.video.values() {
            assert_eq!((*by, *h_client, *h_device), (process.by(), CLIENT, DEVICE0));
        }
    }

    // The last page of the whole block: that block, and no other.
    let last = WIDE_BLOCKS[2] - PAGE_4K;
    assert_eq!(number_at(&vmo, last), Ok((last - WIDE) / PAGE_4K + 1));
    assert_eq!(away(&process), vec![WIDE_BLOCKS[0], WIDE_BLOCKS[2]]);
    assert_eq!(process.rm.state().video.len(), 2);

    assert_eq!(prefetch(&process, WIDE, WIDE_LENGTH, &CPU), NV_OK);
    assert!(away(&process).is_empty());
    assert!(process.rm.state().video.is_empty());
    for page in 0..WIDE_LENGTH / PAGE_4K {
        assert_eq!(number_at(&vmo, WIDE + page * PAGE_4K), Ok(page + 1));
    }
}

/// What the GPU writes while a block is away is what the CPU then reads, by
/// a fault of its mapping too; and what the CPU writes goes out next time.
#[test]
fn what_the_gpu_wrote_is_what_comes_back() {
    let (process, vmo) = wide();
    assert_eq!(prefetch(&process, WIDE, WIDE_LENGTH, &GPU0), NV_OK);
    {
        let mut state = process.rm.state();
        let h_video = state.in_video[&WIDE_BLOCKS[1]];
        state.video.get_mut(&h_video).unwrap().3[..8].copy_from_slice(&77u64.to_le_bytes());
    }
    // `commit_page` is what a fault asks for the page to map.
    let page = ((WIDE_BLOCKS[1] - WIDE) / PAGE_4K) as usize;
    let paddr = vmo.commit_page(page, kernel_hal::MMUFlags::WRITE).unwrap();
    let mut bytes = [0u8; 8];
    kernel_hal::mem::pmem_read(paddr, &mut bytes);
    assert_eq!(u64::from_le_bytes(bytes), 77);
    assert_eq!(away(&process), vec![WIDE_BLOCKS[0], WIDE_BLOCKS[2]]);

    vmo.write((WIDE_BLOCKS[1] - WIDE) as usize, &78u64.to_le_bytes())
        .unwrap();
    assert_eq!(prefetch(&process, WIDE_BLOCKS[1], PAGE_4K, &GPU0), NV_OK);
    let state = process.rm.state();
    let h_video = state.in_video[&WIDE_BLOCKS[1]];
    assert_eq!(state.video[&h_video].3[..8], 78u64.to_le_bytes());
}

/// What two GPUs map stays where both reach it: a prefetch moves nothing,
/// and a GPU VA space that comes later brings back what had moved.
#[test]
fn a_range_of_two_gpus_stays_in_system_memory() {
    let (process, vmo) = wide();
    assert_eq!(prefetch(&process, WIDE, WIDE_LENGTH, &GPU0), NV_OK);
    assert_eq!(away(&process).len(), 3);
    assert_eq!(process.register_gpu_va_space(&GPU1), NV_OK);
    assert!(away(&process).is_empty());
    assert_eq!(prefetch(&process, WIDE, WIDE_LENGTH, &GPU1), NV_OK);
    assert!(away(&process).is_empty());
    assert_eq!(process.rm.state().moves.len(), 6);
    assert_eq!(number_at(&vmo, WIDE), Ok(1));
    // With one of them gone it moves again.
    assert_eq!(process.unregister_gpu_va_space(&GPU0), NV_OK);
    assert_eq!(prefetch(&process, WIDE, 1 << 16, &GPU1), NV_OK);
    assert_eq!(away(&process), vec![WIDE]);
}

/// A range that is not whole 64 KiB pages stays: the GPU maps it in 4 KiB
/// ones, which video memory is not made of.
#[test]
fn a_range_of_small_pages_stays_in_system_memory() {
    let process = Process::new();
    assert_eq!(process.register_gpu_va_space(&GPU0), NV_OK);
    let _vmo = mmap(&process, BASE, LENGTH).unwrap();
    assert_eq!(prefetch(&process, BASE, LENGTH, &GPU0), NV_OK);
    assert!(process.rm.state().moves.is_empty());
    assert!(process.rm.state().video.is_empty());
}

/// With no video memory left the prefetch succeeds and the range is where
/// it was, as it is for Linux's when it cannot evict.
#[test]
fn a_full_gpu_leaves_the_range_where_it_is() {
    let (process, vmo) = wide();
    process.rm.state().refuse_video = Some(NV_ERR_NO_MEMORY);
    assert_eq!(prefetch(&process, WIDE, WIDE_LENGTH, &GPU0), NV_OK);
    assert!(away(&process).is_empty());
    assert!(process.rm.state().moves.is_empty());
    assert_eq!(number_at(&vmo, WIDE), Ok(1));
    // Room again, and it goes.
    process.rm.state().refuse_video = None;
    assert_eq!(prefetch(&process, WIDE, WIDE_LENGTH, &GPU0), NV_OK);
    assert_eq!(away(&process), WIDE_BLOCKS);
}

/// However a move to video memory fails, the CPU reads what was there, the
/// video memory is given back unless the copy engine may still write it, and
/// the range does not try again.
#[test]
fn a_move_that_fails_leaves_the_bytes_where_they_were() {
    for (moved, kept) in [
        (nvctl::Moved::Not, 0),
        (nvctl::Moved::Busy, 1),
        (nvctl::Moved::Lost, 0),
    ]
    .iter()
    .copied()
    {
        let (process, vmo) = wide();
        process.rm.state().move_ends = vec![(moved, 0x65)];
        assert_eq!(prefetch(&process, WIDE, WIDE_LENGTH, &GPU0), NV_OK);
        assert!(away(&process).is_empty(), "{:?}", moved);
        assert_eq!(process.rm.state().video.len(), kept, "{:?}", moved);
        assert_eq!(number_at(&vmo, WIDE), Ok(1), "{:?}", moved);
        assert_eq!(prefetch(&process, WIDE, WIDE_LENGTH, &GPU0), NV_OK);
        assert_eq!(process.rm.state().moves.len(), 1, "{:?}", moved);
    }
}

/// A block that cannot be brought back is an error for whoever touched it,
/// never the bytes it had before it left, and it can be asked for again.
#[test]
fn a_block_that_does_not_come_back_is_an_error() {
    let (process, vmo) = wide();
    assert_eq!(prefetch(&process, WIDE, PAGE_4K, &GPU0), NV_OK);
    process.rm.state().move_ends = vec![(nvctl::Moved::Not, 0x65)];
    assert_eq!(number_at(&vmo, WIDE), Err(zircon_object::ZxError::IO));
    assert_eq!(away(&process), vec![WIDE]);
    assert_eq!(number_at(&vmo, WIDE), Ok(1));
    assert!(away(&process).is_empty());
}

/// A touch while this CPU copies for the RM is refused, not waited for: the
/// RM waits for the copy. Memory that is home is no matter.
#[test]
fn a_copy_for_the_rm_never_asks_the_rm() {
    let (process, vmo) = wide();
    let copying = RmCopy::begin();
    assert_eq!(number_at(&vmo, WIDE), Ok(1));
    drop(copying);
    assert_eq!(prefetch(&process, WIDE, PAGE_4K, &GPU0), NV_OK);
    let copying = RmCopy::begin();
    assert_eq!(
        number_at(&vmo, WIDE),
        Err(zircon_object::ZxError::BAD_STATE)
    );
    drop(copying);
    assert_eq!(number_at(&vmo, WIDE), Ok(1));
}

/// Memory somebody pinned, to reach it by its physical address, does not
/// leave until it is let go.
#[test]
fn pinned_memory_does_not_leave() {
    let (process, vmo) = wide();
    assert_eq!(prefetch(&process, WIDE, WIDE_LENGTH, &GPU0), NV_OK);
    vmo.pin(0, PAGE_4K as usize).unwrap();
    assert_eq!(away(&process), WIDE_BLOCKS[1..]);
    assert_eq!(prefetch(&process, WIDE, PAGE_4K, &GPU0), NV_OK);
    assert_eq!(away(&process), WIDE_BLOCKS[1..]);
    vmo.unpin(0, PAGE_4K as usize).unwrap();
    assert_eq!(prefetch(&process, WIDE, PAGE_4K, &GPU0), NV_OK);
    assert_eq!(away(&process), WIDE_BLOCKS);
}

/// A GPU VA space that goes gives back what it had; a range that goes gives
/// its video memory back without copying what nobody can read; and closing
/// the file brings home what is still mapped.
#[test]
fn what_is_away_ends_with_its_gpu_its_range_and_its_file() {
    let (process, vmo) = wide();
    assert_eq!(prefetch(&process, WIDE, WIDE_LENGTH, &GPU0), NV_OK);
    assert_eq!(process.unregister_gpu_va_space(&GPU0), NV_OK);
    assert!(process.rm.state().video.is_empty());
    assert_eq!(number_at(&vmo, WIDE_BLOCKS[2]), Ok(0x301));

    assert_eq!(process.register_gpu_va_space(&GPU0), NV_OK);
    assert_eq!(prefetch(&process, WIDE, WIDE_LENGTH, &GPU0), NV_OK);
    let moves = process.rm.state().moves.len();
    drop(vmo);
    let gone = range_call(&process, cmd::ENABLE_READ_DUPLICATION, WIDE, WIDE_LENGTH);
    assert_eq!(gone, NV_ERR_INVALID_ADDRESS);
    assert_eq!(process.rm.state().moves.len(), moves);
    assert!(process.rm.state().video.is_empty());
    assert!(process.rm.state().user_pages.is_empty());

    let (process, vmo) = wide();
    let rm = process.rm.clone();
    assert_eq!(prefetch(&process, WIDE, WIDE_LENGTH, &GPU0), NV_OK);
    drop(process);
    assert!(rm.state().video.is_empty());
    assert_eq!(number_at(&vmo, WIDE_BLOCKS[1]), Ok(0x101));
}

/// A program that ends with memory in the GPU, whose files are closed with
/// that memory still mapped, does not have it copied back for nobody.
#[test]
fn a_program_that_ends_copies_nothing_back() {
    let (process, vmo) = wide();
    let rm = process.rm.clone();
    assert_eq!(prefetch(&process, WIDE, WIDE_LENGTH, &GPU0), NV_OK);
    let moves = rm.state().moves.len();
    rm.state().over = true;
    drop(process);
    let state = rm.state();
    assert_eq!(state.moves.len(), moves);
    assert!(state.video.is_empty() && state.maps.is_empty());
    drop(state);
    drop(vmo);
    assert!(rm.state().user_pages.is_empty());
}

/// With the moves turned off a prefetch succeeds and moves nothing, and a
/// range made then, which is a single mapping, does not move later either.
#[test]
fn nothing_moves_while_the_moves_are_off() {
    let (process, vmo) = wide();
    process.rm.state().no_migration = true;
    assert_eq!(prefetch(&process, WIDE, WIDE_LENGTH, &GPU0), NV_OK);
    assert!(process.rm.state().moves.is_empty());
    assert_eq!(number_at(&vmo, WIDE), Ok(1));
    let _whole = mmap(&process, BASE + (1 << 30), 2 << 20).unwrap();
    process.rm.state().no_migration = false;
    assert_eq!(prefetch(&process, BASE + (1 << 30), 2 << 20, &GPU0), NV_OK);
    assert!(process.rm.state().moves.is_empty());
    assert_eq!(prefetch(&process, WIDE, WIDE_LENGTH, &GPU0), NV_OK);
    assert_eq!(away(&process), WIDE_BLOCKS);
    let state = process.rm.state();
    let mut pieces: Vec<u64> = state.maps.values().map(|(_, m)| m.piece).collect();
    pieces.sort_unstable();
    assert_eq!(pieces, vec![0, 2 << 20]);
}

/// A long prefetch goes a piece at a time before the call, each byte in one
/// piece; a short one, or one that asks for nothing, goes whole in the call.
#[test]
fn a_long_prefetch_is_cut_in_pieces() {
    let mut params = vec![0u8; MIGRATE_SIZE];
    let length = 2 * MIGRATE_PIECE + 0x1_0000;
    params[..8].copy_from_slice(&WIDE.to_le_bytes());
    params[8..16].copy_from_slice(&length.to_le_bytes());
    params[16..32].copy_from_slice(&GPU0);
    params[32..36].copy_from_slice(&1u32.to_le_bytes());
    params[40..48].copy_from_slice(&0x1000u64.to_le_bytes());
    let mut at = Vec::new();
    let mut done = 0;
    while let Some(piece) = migrate_piece(&params, done) {
        at.push((u64_at(&piece, 0), u64_at(&piece, 8)));
        assert_eq!(piece[16..32], GPU0);
        assert_eq!((u32_at(&piece, 32), u64_at(&piece, 40)), (0, 0));
        done += MIGRATE_PIECE;
    }
    assert_eq!(
        at,
        vec![
            (WIDE, MIGRATE_PIECE),
            (WIDE + MIGRATE_PIECE, MIGRATE_PIECE),
            (WIDE + 2 * MIGRATE_PIECE, 0x1_0000),
        ]
    );
    params[8..16].copy_from_slice(&MIGRATE_PIECE.to_le_bytes());
    assert!(migrate_piece(&params, 0).is_none());
    params[8..16].copy_from_slice(&0u64.to_le_bytes());
    assert!(migrate_piece(&params, 0).is_none());
}

/// A long prefetch as the ioctl makes it, its params in the caller's memory:
/// a piece at a time and then the call, which finds nothing left to move.
/// Every byte is the program's afterwards, and nothing goes ahead of a call
/// that is not a long prefetch, or with `uvm_migrate` at `N`.
#[test]
fn a_long_prefetch_goes_ahead_of_its_ioctl_in_pieces() {
    let process = Process::new();
    assert_eq!(process.register_gpu_va_space(&GPU0), NV_OK);
    let base = 0x7f00_0020_0000u64;
    const BLOCK: u64 = 2 << 20;
    let length = 2 * MIGRATE_PIECE + BLOCK;
    let vmo = mmap(&process, base, length).unwrap();
    for block in 0..length / BLOCK {
        let word = (block + 1).to_le_bytes();
        vmo.write((block * BLOCK) as usize + 0x1000, &word).unwrap();
    }
    let mut params = vec![0u8; MIGRATE_SIZE];
    params[..8].copy_from_slice(&base.to_le_bytes());
    params[8..16].copy_from_slice(&length.to_le_bytes());
    params[16..32].copy_from_slice(&GPU0);
    let at = params.as_mut_ptr() as usize;
    let ahead = |cmd, at, done| process.uvm.migrate_ahead(cmd, at, done, &plain());

    process.rm.state().no_migration = true;
    assert_eq!(ahead(cmd::MIGRATE, at, 0), None);
    process.rm.state().no_migration = false;
    assert_eq!(ahead(cmd::VALIDATE_VA_RANGE, at, 0), None);
    assert_eq!(ahead(cmd::MIGRATE, 0, 0), None, "params nobody can read");
    assert!(process.rm.state().moves.is_empty());

    let (mut done, mut pieces) = (0, 0);
    while let Some(next) = ahead(cmd::MIGRATE, at, done) {
        assert!(next > done);
        done = next;
        pieces += 1;
    }
    assert_eq!(pieces, 3);
    let blocks = (length / BLOCK) as usize;
    assert_eq!(process.rm.state().moves.len(), blocks);
    assert_eq!(process.uvm.ioctl(cmd::MIGRATE, at, &plain()), Ok(0));
    assert_eq!(u32_at(&params, MIGRATE_STATUS), NV_OK);
    assert_eq!(process.rm.state().moves.len(), blocks);

    for block in 0..length / BLOCK {
        let mut word = [0u8; 8];
        vmo.read((block * BLOCK) as usize + 0x1000, &mut word)
            .unwrap();
        assert_eq!(u64::from_le_bytes(word), block + 1);
    }
    assert!(process.rm.state().video.is_empty());
}
