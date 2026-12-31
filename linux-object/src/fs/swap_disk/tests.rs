extern crate std;
use super::*;
use kernel_hal::mem::PhysFrame;
use zcore_drivers::{scheme::Scheme, DeviceError, DeviceResult};

/// A disk in memory that counts its writes.
struct Platter {
    data: Mutex<Vec<u8>>,
    writes: AtomicUsize,
}

impl Platter {
    fn new(pages: usize) -> Arc<Self> {
        Arc::new(Platter {
            data: Mutex::new(alloc::vec![0; pages * PAGE]),
            writes: AtomicUsize::new(0),
        })
    }

    fn page(&self, i: usize) -> Vec<u8> {
        self.data.lock()[i * PAGE..(i + 1) * PAGE].to_vec()
    }
}

impl Scheme for Platter {
    fn name(&self) -> &str {
        "platter"
    }
}

impl BlockScheme for Platter {
    fn read_block(&self, block_id: usize, buf: &mut [u8]) -> DeviceResult {
        let d = self.data.lock();
        let at = block_id * 512;
        let src = d.get(at..at + buf.len()).ok_or(DeviceError::InvalidParam)?;
        buf.copy_from_slice(src);
        Ok(())
    }

    fn write_block(&self, block_id: usize, buf: &[u8]) -> DeviceResult {
        let mut d = self.data.lock();
        let at = block_id * 512;
        d.get_mut(at..at + buf.len())
            .ok_or(DeviceError::InvalidParam)?
            .copy_from_slice(buf);
        self.writes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn flush(&self) -> DeviceResult {
        Ok(())
    }

    fn block_count(&self) -> usize {
        self.data.lock().len() / 512
    }
}

/// A page that compresses well.
fn pattern(seed: u8) -> Vec<u8> {
    (0..PAGE)
        .map(|i| seed.wrapping_add((i % 7) as u8))
        .collect()
}

/// A page that does not compress.
fn noise(seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..PAGE)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn frame_with(bytes: &[u8]) -> PhysFrame {
    let f = PhysFrame::new().unwrap();
    kernel_hal::mem::pmem_write(f.paddr(), bytes);
    f
}

fn read_frame(f: &PhysFrame) -> Vec<u8> {
    let mut b = alloc::vec![0; PAGE];
    kernel_hal::mem::pmem_read(f.paddr(), &mut b);
    b
}

fn store(pages: usize) -> (Arc<Platter>, DiskSwap) {
    let disk = Platter::new(pages);
    let s = DiskSwap::new(disk.clone(), pages - 1, &[], pages, 1 << 20).unwrap();
    (disk, s)
}

#[test]
fn a_page_goes_to_its_slot_of_the_disk_and_comes_back_from_there() {
    let (disk, s) = store(16);
    let pages = [pattern(4), noise(9)];
    let slots: Vec<u64> = pages
        .iter()
        .map(|p| s.store(frame_with(p).paddr()).unwrap())
        .collect();
    // Kept in memory until written: nothing waits for the disk yet.
    assert_eq!(disk.writes.load(Ordering::Relaxed), 0);
    assert!(slots.iter().all(|&slot| !s.may_block(slot)));
    assert_eq!(s.write_out(8), 2);
    for (p, &slot) in pages.iter().zip(&slots) {
        assert_eq!(&disk.page(slot as usize), p, "slot {slot} not on the disk");
        assert!(s.may_block(slot), "a written page is still in memory");
        assert!(!s.front.holds(slot as usize));
        let out = PhysFrame::new().unwrap();
        s.load(slot, out.paddr()).unwrap();
        assert_eq!(&read_frame(&out), p);
    }
    assert_eq!(s.usage(), (15, 2));
    for slot in slots {
        s.free(slot);
    }
    assert_eq!(s.usage(), (15, 0));
}

#[test]
fn a_page_not_written_yet_comes_back_from_memory() {
    let (disk, s) = store(16);
    let slot = s.store(frame_with(&pattern(1)).paddr()).unwrap();
    let out = PhysFrame::new().unwrap();
    s.load(slot, out.paddr()).unwrap();
    assert_eq!(read_frame(&out), pattern(1));
    // Let go of before the writer came to it: it is never written.
    s.free(slot);
    assert_eq!(s.write_out(8), 0);
    assert_eq!(disk.writes.load(Ordering::Relaxed), 0);
    assert_eq!(s.usage(), (15, 0));
}

#[test]
fn a_slot_let_go_of_while_it_is_written_is_not_taken_until_the_write_ends() {
    let (_disk, s) = store(3);
    let first = s.store(frame_with(&pattern(2)).paddr()).unwrap();
    let mut buf = alloc::vec![0; PAGE];
    assert_eq!(s.next(&mut buf), Some(first as usize));
    assert_eq!(buf, pattern(2));
    s.free(first);
    // Two slots (pages 1 and 2): the one being written is not free yet.
    let second = s.store(frame_with(&pattern(3)).paddr()).unwrap();
    assert_ne!(second, first);
    assert!(s.store(frame_with(&pattern(5)).paddr()).is_none());
    s.written(first as usize, true);
    assert_eq!(s.usage(), (2, 1));
    let third = s.store(frame_with(&pattern(6)).paddr()).unwrap();
    assert_eq!(third, first);
}

#[test]
fn a_write_that_fails_leaves_the_page_in_memory() {
    let (_disk, s) = store(4);
    let slot = s.store(frame_with(&pattern(7)).paddr()).unwrap();
    let mut buf = alloc::vec![0; PAGE];
    assert_eq!(s.next(&mut buf), Some(slot as usize));
    s.written(slot as usize, false);
    assert!(!s.may_block(slot));
    let out = PhysFrame::new().unwrap();
    s.load(slot, out.paddr()).unwrap();
    assert_eq!(read_frame(&out), pattern(7));
}

#[test]
fn the_memory_in_front_of_the_disk_is_bounded() {
    assert_eq!(front_limit(1 << 30), 64 << 20);
    assert_eq!(front_limit(512 << 20), 32 << 20);
    assert_eq!(front_limit(16 << 20), 4 << 20);
}

#[test]
fn swapon_of_a_partition_writes_pages_to_it_and_swapoff_brings_them_back() {
    use crate::fs::devfs::blockdev::BlockDev;
    use rcore_fs::vfs::INode;
    use zircon_object::vm::{swap, VmObject};

    let _one = crate::swap_reclaim::SERIAL.lock();
    swap::set_store(None);
    let disk = Platter::new(64);
    let mut header = alloc::vec![0u8; PAGE];
    header[1024..1028].copy_from_slice(&1u32.to_le_bytes());
    header[1028..1032].copy_from_slice(&63u32.to_le_bytes());
    header[PAGE - 10..].copy_from_slice(b"SWAPSPACE2");
    disk.write_block(0, &header).unwrap();
    let node: Arc<dyn INode> = Arc::new(BlockDev::new(
        7,
        disk.clone(),
        alloc::string::String::from("vdswap"),
    ));
    crate::fs::swap::activate(node.clone(), "/dev/vdswap".into(), 0).unwrap();
    assert!(
        swap::store().is_some(),
        "swapon of a partition installed no store"
    );
    assert_eq!(crate::fs::swap::counted_kb(), (63 * 4, 63 * 4));

    let vmo = VmObject::new_paged(4);
    vmo.set_anon_private();
    for p in 0..4 {
        vmo.write(p * PAGE, &pattern(p as u8 + 1)).unwrap();
    }
    assert_eq!(vmo.swap_out(0, 4).unwrap(), 4);
    // The writer puts them on the disk by itself.
    let mut waited = 0;
    while disk.writes.load(Ordering::Relaxed) < 1 + 4 {
        assert!(waited < 500, "the writer wrote nothing in 5 s");
        std::thread::sleep(std::time::Duration::from_millis(10));
        waited += 1;
    }
    let on_disk = (1..64)
        .filter(|&i| disk.page(i) != alloc::vec![0; PAGE])
        .count();
    assert_eq!(on_disk, 4);
    let swaps = crate::fs::swap::proc_swaps();
    assert!(swaps.contains("partition\t252\t\t16\t"), "{}", swaps);

    vmo.swap_in_all().unwrap();
    for p in 0..4 {
        let mut b = alloc::vec![0; PAGE];
        vmo.read(p * PAGE, &mut b).unwrap();
        assert_eq!(b, pattern(p as u8 + 1));
    }
    crate::fs::swap::deactivate(&*node).unwrap();
    assert!(swap::store().is_none(), "swapoff left the store in place");
}

#[test]
fn a_files_extents_become_runs_of_whole_pages() {
    const P: u64 = PAGE as u64;
    // Two extents that follow each other on the disk are one run; one
    // that does not starts another.
    assert_eq!(
        runs_of(&[
            (0, 10 * P, 2 * P),
            (2 * P, 12 * P, P),
            (3 * P, 40 * P, 2 * P)
        ]),
        [
            Run {
                page: 0,
                at: 10 * P,
                pages: 3
            },
            Run {
                page: 3,
                at: 40 * P,
                pages: 2
            },
        ]
    );
    // Extents of 1 KiB blocks: only the whole pages count, the rest of
    // each is no slot.
    assert_eq!(
        runs_of(&[(1024, 7 * P + 1024, 2 * P)]),
        [Run {
            page: 1,
            at: 8 * P,
            pages: 1
        }]
    );
    // Not on a sector of the disk: nothing.
    assert!(runs_of(&[(0, 100, 4 * P)]).is_empty());
}

#[test]
fn a_page_of_a_file_in_no_run_holds_no_slot() {
    let runs = [
        Run {
            page: 0,
            at: 0,
            pages: 2,
        },
        Run {
            page: 4,
            at: 0,
            pages: 1,
        },
    ];
    assert_eq!(uncovered(&runs, 7), [2, 3, 5, 6]);
    assert_eq!(uncovered(&[], 3), [0, 1, 2]);
}

#[test]
fn a_slot_of_a_file_is_written_where_its_page_is_on_the_disk() {
    let disk = Platter::new(64);
    // Pages 0-1 of the file at disk pages 10-11, pages 3-4 at 30-31; page 2
    // is nowhere (a hole the header did not list).
    let runs = alloc::vec![
        Run {
            page: 0,
            at: 10 * PAGE as u64,
            pages: 2
        },
        Run {
            page: 3,
            at: 30 * PAGE as u64,
            pages: 2
        },
    ];
    let s = DiskSwap::in_file(disk.clone(), 4, &[], 5, 1 << 20, runs).unwrap();
    assert_eq!(s.usage(), (3, 0), "slots 1, 3 and 4");
    let slots: Vec<u64> = (0..3)
        .map(|i| s.store(frame_with(&pattern(i + 10)).paddr()).unwrap())
        .collect();
    assert!(s.store(frame_with(&pattern(20)).paddr()).is_none());
    assert_eq!(s.write_out(8), 3);
    let at = |slot: u64| match slot {
        1 => 11,
        3 => 30,
        4 => 31,
        other => panic!("slot {} is no page of the file", other),
    };
    for (i, &slot) in slots.iter().enumerate() {
        assert_eq!(disk.page(at(slot)), pattern(i as u8 + 10));
        let out = PhysFrame::new().unwrap();
        s.load(slot, out.paddr()).unwrap();
        assert_eq!(read_frame(&out), pattern(i as u8 + 10));
    }
}
