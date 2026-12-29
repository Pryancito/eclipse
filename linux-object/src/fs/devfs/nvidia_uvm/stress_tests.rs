//! What no single call shows: long runs of calls in any order, with the RM
//! refusing some of them, several threads on the same memory, and ranges of
//! the size programs use. The CPU and the GPU must always read what was last
//! written, and a process that ends must leave nothing in the RM.

extern crate std;

use super::managed_tests::{mmap, prefetch};
use super::mapping_tests::*;
use super::pool_tests::alloc_with;
use super::tests::*;
use super::*;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::AtomicU64;
use std::println;

const BLOCK: u64 = 2 << 20;
/// Where the managed ranges, the external one and the pool are.
const MANAGED: u64 = 0x7f00_0000_0000;
const SLOT: u64 = 16 << 20;
const SLOTS: u64 = 5;
const EXTERNAL: u64 = 0x10_0000;
const EXTERNAL_LENGTH: u64 = 0x10_0000;
const POOL: u64 = 0x2_0400_0000;
/// A status the RM refuses with.
const REFUSED: u32 = 0x51;

/// xorshift64: the same calls for the same seed.
struct Dice(u64);

impl Dice {
    fn roll(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        (self.roll() >> 8) % n
    }

    fn one_in(&mut self, n: u64) -> bool {
        self.below(n) == 0
    }
}

/// A managed range as the program that made it knows it.
struct Known {
    length: u64,
    vmo: Arc<VmObject>,
    /// The number at the start of each page.
    pages: Vec<u64>,
    /// Pages pinned.
    pins: Vec<usize>,
}

struct World {
    process: Process,
    dice: Dice,
    ranges: BTreeMap<u64, Known>,
    /// Video memory the copy engine may still write, which is never freed.
    busy: usize,
    /// The next number to write.
    next: u64,
}

impl World {
    fn new(seed: u64) -> World {
        let process = Process::new();
        assert_eq!(process.register_gpu_va_space(&GPU0), NV_OK);
        World {
            process,
            dice: Dice(seed),
            ranges: BTreeMap::new(),
            busy: 0,
            next: 1,
        }
    }

    fn gpu(&mut self) -> Uuid {
        if self.dice.one_in(3) {
            GPU1
        } else {
            GPU0
        }
    }

    /// A range and a page of it.
    fn page(&mut self) -> Option<(u64, u64)> {
        let nth = self.dice.below(self.ranges.len().max(1) as u64) as usize;
        let (&base, known) = self.ranges.iter().nth(nth)?;
        let pages = known.length / PAGE_4K;
        Some((base, self.dice.below(pages)))
    }

    /// Make a managed range, now and then with a GPU that will not map it.
    fn make(&mut self) {
        let slot = MANAGED + self.dice.below(SLOTS) * SLOT;
        if self.ranges.range(slot..slot + SLOT).next().is_some() {
            return;
        }
        // Whole 64 KiB pages, which can move, three times in four.
        let unit = if self.dice.one_in(4) {
            PAGE_4K
        } else {
            0x1_0000
        };
        let base = slot + self.dice.below(BLOCK / unit) * unit;
        let length = (1 + self.dice.below(3 * BLOCK / unit)) * unit;
        let refused = self.dice.one_in(6);
        if refused {
            self.process.rm.state().refuse.insert(VA_SPACE0, REFUSED);
        }
        let with_gpu0 = self.has_va_space(&GPU0);
        let made = mmap(&self.process, base, length);
        self.process.rm.state().refuse.clear();
        assert_eq!(made.is_err(), refused && with_gpu0);
        if let Ok(vmo) = made {
            let pages = vec![0; (length / PAGE_4K) as usize];
            let known = Known {
                length,
                vmo,
                pages,
                pins: Vec::new(),
            };
            self.ranges.insert(base, known);
        }
    }

    fn has_va_space(&self, uuid: &Uuid) -> bool {
        let va_space = self.process.uvm.va_space.lock();
        va_space.gpu_va_spaces.contains_key(uuid)
    }

    /// A prefetch of part of a range, now and then with a move that fails.
    fn prefetch(&mut self) {
        let Some((base, first)) = self.page() else {
            return;
        };
        let to = if self.dice.one_in(4) { CPU } else { self.gpu() };
        let left = self.ranges[&base].length / PAGE_4K - first;
        let length = (1 + self.dice.below(left)) * PAGE_4K;
        let fails = self.dice.one_in(20);
        if fails {
            let end = match self.dice.below(4) {
                0 => (nvctl::Moved::Not, REFUSED),
                1 => (nvctl::Moved::Busy, REFUSED),
                2 => (nvctl::Moved::Lost, REFUSED),
                _ => (nvctl::Moved::Done, REFUSED),
            };
            self.process.rm.state().move_ends = vec![end];
        }
        let full = self.dice.one_in(10);
        self.process.rm.state().refuse_video = full.then_some(NV_ERR_NO_MEMORY);
        let before = self.process.rm.state().moves.len();
        let known = to == CPU || self.has_va_space(&to);
        let status = prefetch(&self.process, base + first * PAGE_4K, length, &to);
        assert_eq!(status == NV_OK, known);
        let mut state = self.process.rm.state();
        let used = fails && state.move_ends.is_empty();
        if used && state.moves.len() > before {
            // The one that failed is the first of the call.
            let failed = state.moves[before];
            let leaving = state.video.contains_key(&failed.h_to);
            if leaving && !state.in_video.values().any(|&h| h == failed.h_to) {
                self.busy += 1;
            }
        }
        state.move_ends.clear();
        state.refuse_video = None;
    }

    fn cpu_writes(&mut self) {
        let Some((base, page)) = self.page() else {
            return;
        };
        let number = self.next;
        self.next += 1;
        let known = self.ranges.get_mut(&base).expect("a range");
        let at = (page * PAGE_4K) as usize;
        known.vmo.write(at, &number.to_le_bytes()).unwrap();
        known.pages[page as usize] = number;
    }

    /// Where the GPU finds the bytes of `page` of the range at `base` is
    /// where it writes them.
    fn gpu_writes(&mut self) {
        let Some((base, page)) = self.page() else {
            return;
        };
        let number = self.next;
        self.next += 1;
        let addr = base + page * PAGE_4K;
        let block = (addr / BLOCK * BLOCK).max(base);
        let mut state = self.process.rm.state();
        if let Some(&h_video) = state.in_video.get(&block) {
            let at = (addr - block) as usize;
            let video = &mut state.video.get_mut(&h_video).expect("made").3;
            video[at..at + 8].copy_from_slice(&number.to_le_bytes());
        } else {
            let pages = state
                .user_pages
                .values()
                .find(|(_, _, _, pages)| pages.va as u64 == base);
            let Some((_, _, _, pages)) = pages else {
                return;
            };
            let phys = pages.phys[page as usize] as usize;
            kernel_hal::mem::pmem_write(phys, &number.to_le_bytes());
        }
        drop(state);
        self.ranges.get_mut(&base).expect("a range").pages[page as usize] = number;
    }

    fn cpu_reads(&mut self) {
        if let Some((base, page)) = self.page() {
            self.check_page(base, page as usize);
        }
    }

    fn check_page(&self, base: u64, page: usize) {
        let known = &self.ranges[&base];
        let mut bytes = [0u8; 8];
        let read = known.vmo.read(page * PAGE_4K as usize, &mut bytes);
        assert_eq!(read, Ok(()));
        let number = u64::from_le_bytes(bytes);
        assert_eq!(number, known.pages[page], "page {} of {:#x}", page, base);
    }

    /// Pin a page, or let go of one.
    fn pin(&mut self) {
        let Some((base, page)) = self.page() else {
            return;
        };
        let known = self.ranges.get_mut(&base).expect("a range");
        let at = page as usize * PAGE_4K as usize;
        if let Some(page) = known.pins.pop() {
            known.vmo.unpin(page, PAGE_4K as usize).unwrap();
        } else {
            known.vmo.pin(at, PAGE_4K as usize).unwrap();
            known.pins.push(at);
        }
    }

    /// The mapping of a range goes, as munmap's.
    fn munmap(&mut self) {
        let Some((base, _)) = self.page() else {
            return;
        };
        let known = self.ranges.remove(&base).expect("a range");
        for page in known.pins {
            known.vmo.unpin(page, PAGE_4K as usize).unwrap();
        }
    }

    /// A GPU VA space comes or goes; one that cannot map what is there does
    /// not come, and leaves nothing.
    fn va_space(&mut self) {
        // Mostly GPU 0 alone, which is when memory moves.
        let uuid = match (self.has_va_space(&GPU0), self.has_va_space(&GPU1)) {
            (false, _) => GPU0,
            (true, true) => GPU1,
            (true, false) => self.gpu(),
        };
        if self.has_va_space(&uuid) {
            assert_eq!(self.process.unregister_gpu_va_space(&uuid), NV_OK);
            return;
        }
        let refused = self.dice.one_in(4);
        let h_va_space = if uuid == GPU0 { VA_SPACE0 } else { VA_SPACE1 };
        if refused {
            self.process.rm.state().refuse.insert(h_va_space, REFUSED);
        }
        let status = self.process.register_gpu_va_space(&uuid);
        self.process.rm.state().refuse.clear();
        assert!(status == NV_OK || refused);
        if status != NV_OK {
            assert!(self.process.mapped_on(h_va_space).is_empty());
        }
    }

    /// Something on the external range, the RM refusing now and then.
    fn external(&mut self) {
        let base = EXTERNAL + self.dice.below(16) * 0x1_0000;
        let left = (EXTERNAL + EXTERNAL_LENGTH - base) / 0x1_0000;
        let length = (1 + self.dice.below(left)) * 0x1_0000;
        let uuid = self.gpu();
        if self.dice.one_in(5) {
            let mut state = self.process.rm.state();
            state.refuse.insert(VA_SPACE0, REFUSED);
        }
        match self.dice.below(5) {
            0 => {
                self.process
                    .create_external_range(EXTERNAL, EXTERNAL_LENGTH);
            }
            1 => {
                let gpus = [(uuid, READ_WRITE_ATOMIC)];
                self.process.map(base, length, 0, &gpus);
            }
            2 => {
                sparse(&self.process, base, length, &uuid);
            }
            3 => {
                self.process.unmap(base, length, &uuid);
            }
            _ if self.dice.one_in(4) => {
                self.process.free(EXTERNAL, EXTERNAL_LENGTH);
            }
            _ => {}
        }
        self.process.rm.state().refuse.clear();
    }

    fn pool(&mut self) {
        if self.dice.one_in(2) {
            alloc_with(&self.process, POOL, 0x1_0000, &[], 0);
        } else {
            self.process.free(POOL, 0x1_0000);
        }
    }

    fn step(&mut self) {
        match self.dice.below(24) {
            0..=2 => self.make(),
            3..=8 => self.prefetch(),
            9..=11 => self.cpu_writes(),
            12..=14 => self.gpu_writes(),
            15..=17 => self.cpu_reads(),
            18 => self.pin(),
            19 => self.munmap(),
            20 if self.dice.one_in(3) => self.va_space(),
            20..=22 => self.external(),
            _ => self.pool(),
        }
        self.check_rm();
    }

    /// What the RM holds makes sense: nothing freed twice, no two mappings
    /// on the same addresses of a GPU, and each block in video memory under
    /// a mapping.
    fn check_rm(&self) {
        let state = self.process.rm.state();
        assert!(state.strange_frees.is_empty(), "{:x?}", state.strange_frees);
        let mut maps: Vec<(u32, u64, u64)> = state
            .maps
            .values()
            .map(|(_, m)| (m.h_va_space, m.base, m.base + m.length))
            .collect();
        maps.sort_unstable();
        for pair in maps.windows(2) {
            assert!(
                pair[0].0 != pair[1].0 || pair[0].2 <= pair[1].1,
                "{:x?}",
                pair
            );
        }
        for &block in state.in_video.keys() {
            let under = |&&(_, base, end): &&(u32, u64, u64)| base <= block && block < end;
            assert!(maps.iter().any(|m| under(&m)), "{:#x}", block);
        }
        assert_eq!(state.video.len(), state.in_video.len() + self.busy);
    }

    /// Everything written is read, and with the process gone the RM has
    /// nothing of it.
    fn end(mut self) {
        for (&base, known) in &self.ranges {
            for page in 0..known.pages.len() {
                self.check_page(base, page);
            }
        }
        self.check_rm();
        // The program's mappings outlive the file as often as not.
        if self.dice.one_in(2) {
            self.ranges.clear();
        }
        let rm = self.process.rm.clone();
        drop(self.process);
        let state = rm.state();
        assert!(state.maps.is_empty(), "{} mappings left", state.maps.len());
        assert!(state.user_pages.is_empty() && state.lent.is_empty());
        assert!(state.skeds.is_empty() && state.in_video.is_empty());
        assert_eq!(state.video.len(), self.busy);
        assert!(state.strange_frees.is_empty(), "{:x?}", state.strange_frees);
    }
}

/// Names the seed of a run that fails, to run it again.
struct Seed(u64);

impl Drop for Seed {
    fn drop(&mut self) {
        if std::thread::panicking() {
            println!("the run of seed {} failed", self.0);
        }
    }
}

/// Any order of calls, with refusals and failed moves among them, keeps
/// every byte and leaves nothing behind.
#[test]
fn any_order_of_calls_keeps_every_byte() {
    let mut moves = 0;
    for seed in 1..=100 {
        let _seed = Seed(seed);
        let mut world = World::new(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        for _ in 0..250 {
            world.step();
        }
        moves += world.process.rm.state().moves.len();
        world.end();
    }
    assert!(moves > 1000, "{} moves", moves);
}

/// Threads that prefetch out and in while others count in the same memory:
/// no count is lost, whoever wins each race, and nobody waits for ever.
#[test]
fn no_write_is_lost_while_blocks_come_and_go() {
    const LENGTH: u64 = 2 * BLOCK;
    const COUNTS: u64 = 1500;
    let process = Process::new();
    assert_eq!(process.register_gpu_va_space(&GPU0), NV_OK);
    let vmo = mmap(&process, MANAGED, LENGTH).unwrap();
    let left = AtomicU64::new(4);
    std::thread::scope(|threads| {
        for who in 0..4u64 {
            let (vmo, left, process) = (&vmo, &left, &process);
            threads.spawn(move || {
                // Two of them in each block, on pages of their own.
                let at = (who * BLOCK / 2 + who * PAGE_4K) as usize;
                // At least `COUNTS`, and on until blocks have moved under
                // the counting: on a loaded machine the counts could all be
                // done before the prefetching threads were first scheduled,
                // and then nothing was raced at all.
                let mut count = 0;
                while count < COUNTS
                    || (count < 100 * COUNTS
                        && (count % 64 != 0 || process.rm.state().moves.len() <= 2))
                {
                    let mut bytes = [0u8; 8];
                    vmo.read(at, &mut bytes).unwrap();
                    assert_eq!(u64::from_le_bytes(bytes), count);
                    vmo.write(at, &(count + 1).to_le_bytes()).unwrap();
                    count += 1;
                }
                left.fetch_sub(1, Ordering::SeqCst);
            });
        }
        let (process, left) = (&process, &left);
        for to in [GPU0, CPU] {
            threads.spawn(move || {
                while left.load(Ordering::SeqCst) != 0 {
                    assert_eq!(prefetch(process, MANAGED, LENGTH, &to), NV_OK);
                }
            });
        }
    });
    let state = process.rm.state();
    assert!(state.moves.len() > 2);
    assert!(state.strange_frees.is_empty());
}

/// A range of the size of a real program's, there and back twice: a move for
/// each block each way and no more, and one mapping in the RM all along.
#[test]
fn a_large_range_costs_a_move_a_block() {
    const LENGTH: u64 = 256 << 20;
    const BLOCKS: usize = (LENGTH / BLOCK) as usize;
    let process = Process::new();
    assert_eq!(process.register_gpu_va_space(&GPU0), NV_OK);
    let vmo = mmap(&process, MANAGED, LENGTH).unwrap();
    for block in 0..BLOCKS as u64 {
        vmo.write((block * BLOCK) as usize, &(block + 1).to_le_bytes())
            .unwrap();
    }
    for round in 1..=2 {
        assert_eq!(prefetch(&process, MANAGED, LENGTH, &GPU0), NV_OK);
        assert_eq!(process.rm.state().video.len(), BLOCKS);
        assert_eq!(prefetch(&process, MANAGED, LENGTH, &CPU), NV_OK);
        let state = process.rm.state();
        assert_eq!(state.moves.len(), 2 * round * BLOCKS);
        assert!(state.video.is_empty());
        assert_eq!((state.maps.len(), state.user_pages.len()), (1, 1));
    }
    for block in 0..BLOCKS as u64 {
        let mut bytes = [0u8; 8];
        vmo.read((block * BLOCK) as usize, &mut bytes).unwrap();
        assert_eq!(u64::from_le_bytes(bytes), block + 1);
    }
}
