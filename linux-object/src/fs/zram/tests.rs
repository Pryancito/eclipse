use super::*;
use crate::fs::devfs::blockdev::BlockDev;
use rcore_fs::vfs::INode;
use zircon_object::vm::{swap, VmObject};

fn dev(bytes: usize) -> Arc<Zram> {
    let dev = Arc::new(Zram::new(9));
    dev.set_disksize(bytes).unwrap();
    dev
}

/// A page that compresses well: a short pattern over and over.
fn pattern(seed: u8) -> Vec<u8> {
    (0..PAGE)
        .map(|i| seed.wrapping_add((i % 7) as u8))
        .collect()
}

/// A page that does not compress: xorshift noise.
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

#[test]
fn sizes_are_read_as_memparse_reads_them() {
    assert_eq!(memparse("4096\n"), Some(4096));
    assert_eq!(memparse("512K"), Some(512 << 10));
    assert_eq!(memparse("1G"), Some(1 << 30));
    assert_eq!(memparse("2m"), Some(2 << 20));
    assert_eq!(memparse("0x1000"), Some(4096));
    assert_eq!(memparse("lots"), None);
}

#[test]
fn pages_written_read_back_and_compress() {
    let d = dev(1 << 20);
    let a = pattern(3);
    let b = noise(7);
    d.write_block(0, &a).unwrap();
    d.write_block(8, &b).unwrap();
    d.write_block(16, &[0; PAGE]).unwrap();
    let mut out = alloc::vec![0; 3 * PAGE];
    d.read_block(0, &mut out).unwrap();
    assert_eq!(&out[..PAGE], &a[..]);
    assert_eq!(&out[PAGE..2 * PAGE], &b[..]);
    assert!(out[2 * PAGE..].iter().all(|&x| x == 0));
    let s = d.stats();
    assert_eq!((s.pages, s.zero_pages, s.whole_pages), (3, 1, 1));
    assert!(
        s.compressed < PAGE + PAGE / 2,
        "the pattern page did not compress"
    );
    // An unwritten page reads as zeros.
    d.read_block(64, &mut out[..PAGE]).unwrap();
    assert!(out[..PAGE].iter().all(|&x| x == 0));
}

#[test]
fn a_sector_written_alone_keeps_the_rest_of_its_page() {
    let d = dev(1 << 20);
    let a = pattern(1);
    d.write_block(0, &a).unwrap();
    d.write_block(3, &[0xee; 512]).unwrap();
    let mut out = alloc::vec![0; PAGE];
    d.read_block(0, &mut out).unwrap();
    assert_eq!(&out[..1536], &a[..1536]);
    assert!(out[1536..2048].iter().all(|&x| x == 0xee));
    assert_eq!(&out[2048..], &a[2048..]);
}

#[test]
fn reset_lets_every_page_go_and_disksize_is_set_once() {
    let d = dev(1 << 20);
    assert_eq!(d.set_disksize(1 << 20), Err(LxError::EBUSY));
    for i in 0..16 {
        d.write_block(i * 8, &noise(i as u64 + 1)).unwrap();
    }
    assert!(d.mem_used() >= 16 * PAGE);
    d.reset().unwrap();
    assert_eq!((d.disksize(), d.mem_used(), d.stats().pages), (0, 0, 0));
    assert_eq!(d.block_count(), 0);
    d.set_disksize(4096).unwrap();
}

#[test]
fn rewritten_pages_let_their_old_bytes_go() {
    let d = dev(1 << 20);
    for round in 0..50u64 {
        d.write_block(0, &noise(round + 1)).unwrap();
    }
    assert_eq!(d.mem_used(), PAGE, "rewrites kept old pages");
    assert_eq!(d.stats().pages, 1);
}

#[test]
fn mem_limit_refuses_writes_past_it() {
    let d = dev(1 << 20);
    d.set_mem_limit(2 * PAGE);
    d.write_block(0, &noise(1)).unwrap();
    d.write_block(8, &noise(2)).unwrap();
    assert!(d.write_block(16, &noise(3)).is_err());
    assert_eq!(d.stats().failed_writes, 1);
    // A page of zeros takes no memory: it still goes in.
    d.write_block(16, &[0; PAGE]).unwrap();
}

#[test]
fn swap_slots_leave_the_header_and_bad_pages_alone() {
    let d = dev(16 * PAGE);
    let s = ZramSwap::new(d, 15, &[3, 4]).unwrap();
    assert_eq!(s.usage(), (13, 0));
    let mut taken = Vec::new();
    while let Some(slot) = s.slots.lock().take() {
        taken.push(slot);
    }
    assert_eq!(taken.len(), 13);
    assert!(!taken.contains(&0) && !taken.contains(&3) && !taken.contains(&4));
}

/// The first page of an area `mkswap` makes over `pages` pages.
fn header(pages: u32) -> Vec<u8> {
    let mut page = alloc::vec![0u8; PAGE];
    page[1024..1028].copy_from_slice(&1u32.to_le_bytes());
    page[1028..1032].copy_from_slice(&(pages - 1).to_le_bytes());
    page[PAGE - 10..].copy_from_slice(b"SWAPSPACE2");
    page
}

#[test]
fn swapon_of_zram_takes_pages_counts_them_and_gives_them_back_at_swapoff() {
    let _one = crate::swap_reclaim::SERIAL.lock();
    swap::set_store(None);
    let d = device(0).unwrap();
    let _ = d.reset();
    d.set_disksize(64 * PAGE).unwrap();
    d.write_block(0, &header(64)).unwrap();
    let node: Arc<dyn INode> = Arc::new(BlockDev::new(0, d.clone(), d.name()));
    crate::fs::swap::activate(node.clone(), String::from("/dev/zram0"), 0).unwrap();
    assert!(swap::store().is_some(), "swapon of zram installed no store");
    assert_eq!(crate::fs::swap::counted_kb(), (63 * 4, 63 * 4));

    let vmo = VmObject::new_paged(4);
    vmo.set_anon_private();
    for p in 0..4 {
        vmo.write(p * PAGE, &pattern(p as u8)).unwrap();
    }
    assert_eq!(vmo.swap_out(0, 4).unwrap(), 4);
    assert_eq!(crate::fs::swap::counted_kb(), (63 * 4, 59 * 4));
    assert!(
        crate::fs::swap::proc_swaps().contains("\t16\t"),
        "Used is not 16 KiB"
    );
    assert_eq!(d.stats().pages, 4 + 1, "the pages and the header");

    // No process maps the object, so swapoff cannot reach its pages: the
    // area stays, and so does the store.
    assert_eq!(crate::fs::swap::deactivate(&*node), Err(LxError::ENOMEM));
    assert!(swap::store().is_some());
    vmo.swap_in_all().unwrap();
    crate::fs::swap::deactivate(&*node).unwrap();
    assert!(swap::store().is_none(), "swapoff left the store in place");
    for p in 0..4 {
        let mut b = alloc::vec![0; PAGE];
        vmo.read(p * PAGE, &mut b).unwrap();
        assert_eq!(b, pattern(p as u8));
    }
    assert_eq!(d.stats().pages, 1, "swapped pages stayed in the device");
    d.reset().unwrap();
}

#[test]
fn the_store_stops_before_the_kernel_heap_runs_short() {
    const M: usize = 1 << 20;
    // An 80 MiB heap that cannot grow: its last 10 MiB are kept.
    assert!(!heap_short(60 * M, 80 * M, 0));
    assert!(heap_short(71 * M, 80 * M, 80 * M));
    // One that can grow to 2 GiB is judged by what it can reach.
    assert!(!heap_short(500 * M, 512 * M, 2048 * M));
    assert!(heap_short(1800 * M, 2000 * M, 2048 * M));
    // A heap of unknown size stops nothing.
    assert!(!heap_short(10, 0, 0));
}

/// A page of the kind a memory hog fills: a counter per page and a ramp
/// of bytes.
fn ramp(page: usize) -> Vec<u8> {
    let mut out = alloc::vec![0u8; PAGE];
    for (k, w) in out.as_chunks_mut::<8>().0.iter_mut().enumerate() {
        let v = match k {
            0 => page * PAGE,
            1 => (page * PAGE) ^ 0x5a5a,
            k => (page * PAGE * 31 + k) & 0xff,
        };
        w.copy_from_slice(&(v as u64).to_le_bytes());
    }
    out
}

#[test]
fn pages_of_every_kind_come_back_through_lz4() {
    let mut table = alloc::vec![0u16; lz4::TABLE];
    let mut packed = alloc::vec![0u8; lz4::worst_size(PAGE)];
    let mut back = alloc::vec![0u8; PAGE];
    let mut runs = alloc::vec![0u8; PAGE];
    // Runs longer than 15 and 255 of literals and of matches, back to back.
    let mut at = 0;
    for (i, len) in [1usize, 14, 15, 16, 270, 3, 600, 19, 1]
        .iter()
        .cycle()
        .enumerate()
    {
        if at >= PAGE {
            break;
        }
        let end = (at + len).min(PAGE);
        let fill = if i % 2 == 0 { 0xaa } else { i as u8 };
        runs[at..end].fill(fill);
        at = end;
    }
    let mut pages = alloc::vec![pattern(1), noise(3), ramp(0), ramp(77), runs];
    pages.push(alloc::vec![7u8; PAGE]);
    // A match that reaches the very end, and one of the last bytes only.
    let mut tail = noise(9);
    tail[PAGE - 64..].fill(1);
    pages.push(tail);
    for (n, page) in pages.iter().enumerate() {
        let len = lz4::compress(page, &mut packed, &mut table).unwrap();
        assert_eq!(
            lz4::decompress(&packed[..len], &mut back),
            Some(PAGE),
            "page {} did not unpack",
            n
        );
        assert_eq!(&back[..], &page[..], "page {} came back changed", n);
    }
    // Short inputs are literals only, and still a block.
    for n in 0..20 {
        let src = &pattern(5)[..n];
        let len = lz4::compress(src, &mut packed, &mut table).unwrap();
        assert_eq!(lz4::decompress(&packed[..len], &mut back), Some(n));
        assert_eq!(&back[..n], src);
    }
    // No room: refused, not cut.
    assert_eq!(
        lz4::compress(&noise(4), &mut packed[..PAGE], &mut table),
        None
    );
    // What is not a block is refused.
    assert_eq!(lz4::decompress(&[0xf0, 0xff], &mut back), None);
}

#[test]
fn a_page_goes_into_zram_in_microseconds_not_milliseconds() {
    extern crate std;
    // The pages of a memory hog packed with lzokay (LZO1X-999) took about
    // 1 ms each even optimized: reclaim, which packs with the object's lock
    // held, then stopped that process's faults for seconds and the OOM
    // killer ran with the swap nearly empty. A debug build of LZ4 takes
    // well under a tenth of that.
    let d = dev(4 << 20);
    let pages: Vec<_> = (0..64).map(ramp).collect();
    let t0 = std::time::Instant::now();
    for (i, p) in pages.iter().enumerate() {
        d.write_block(i * 8, p).unwrap();
    }
    let each = t0.elapsed() / pages.len() as u32;
    assert!(
        each < std::time::Duration::from_micros(500),
        "a page took {:?} to pack",
        each
    );
    assert!(
        d.stats().compressed < 64 * PAGE / 2,
        "the pages did not pack"
    );
    let mut out = alloc::vec![0u8; PAGE];
    for (i, p) in pages.iter().enumerate() {
        d.read_block(i * 8, &mut out).unwrap();
        assert_eq!(&out, p);
    }
}

#[test]
fn comp_algorithm_picks_lzo_before_the_size_and_lz4_is_the_default() {
    let d = Arc::new(Zram::new(8));
    assert_eq!(d.algo(), Algo::Lz4);
    d.set_algo(Algo::by_name("lzo-rle").unwrap()).unwrap();
    d.set_disksize(1 << 20).unwrap();
    assert_eq!(d.set_algo(Algo::Lz4), Err(LxError::EBUSY));
    assert_eq!(d.algo().name(), "lzo-rle");
    let p = ramp(3);
    d.write_block(0, &p).unwrap();
    let mut out = alloc::vec![0u8; PAGE];
    d.read_block(0, &mut out).unwrap();
    assert_eq!(out, p);
    assert!(d.stats().compressed < PAGE / 2);
    assert_eq!(Algo::by_name("zstd"), None);
}
