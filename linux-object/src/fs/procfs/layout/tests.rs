//! Fixed pids live in 49_40x here.

use super::*;
use crate::process::LinuxProcess;
use rcore_fs_ramfs::RamFS;
use zircon_object::vm::{MMUFlags, VmObject, PAGE_SIZE};

const LAYOUT: ImageLayout = ImageLayout {
    start_code: 0x40_1000,
    end_code: 0x40_9876,
    start_data: 0x60_c000,
    end_data: 0x60_d0a8,
    start_brk: 0x10_0000_0000,
    start_stack: 0x7fff_ffff_e6f0,
};

const ARGS: ArgArea = ArgArea {
    arg_start: 0x7fff_ffff_ec1d,
    arg_end: 0x7fff_ffff_ec32,
    env_start: 0x7fff_ffff_ec32,
    env_end: 0x7fff_ffff_efe2,
};

fn mm(brk: usize) -> Mm {
    Mm {
        layout: Some(LAYOUT),
        args: Some(ARGS),
        brk,
    }
}

fn filled(mm: Option<Mm>, permitted: bool) -> [i64; 48] {
    let mut rest = [0i64; 48];
    fill_stat(&mut rest, mm, permitted);
    rest
}

fn field(rest: &[i64; 48], n: usize) -> i64 {
    rest[n - 5]
}

fn row(start: usize, end: usize, name: &str) -> MappingDump {
    MappingDump {
        start,
        end,
        flags: MMUFlags::READ | MMUFlags::WRITE,
        vmo_offset: 0,
        file_offset: 0,
        shared: false,
        ceiling: MMUFlags::RXW,
        vmo_id: 1,
        name: String::from(name),
    }
}

/// Each of the ten in its own field, in the order `do_task_stat` writes
/// them: `ps -o start_stack` and every reader that finds a process's code or
/// heap from here read 0 for all of them.
#[test]
fn a_reader_that_may_look_gets_the_ten_addresses_in_their_fields() {
    let rest = filled(Some(mm(LAYOUT.start_brk)), true);
    assert_eq!(field(&rest, 26), 0x40_1000);
    assert_eq!(field(&rest, 27), 0x40_9876);
    assert_eq!(field(&rest, 28), 0x7fff_ffff_e6f0);
    assert_eq!(field(&rest, 45), 0x60_c000);
    assert_eq!(field(&rest, 46), 0x60_d0a8);
    assert_eq!(field(&rest, 47), 0x10_0000_0000);
    assert_eq!(field(&rest, 48), 0x7fff_ffff_ec1d);
    assert_eq!(field(&rest, 49), 0x7fff_ffff_ec32);
    assert_eq!(field(&rest, 50), 0x7fff_ffff_ec32);
    assert_eq!(field(&rest, 51), 0x7fff_ffff_efe2);
    let others: Vec<usize> = (5..=52)
        .filter(|n| !matches!(n, 26..=28 | 45..=51))
        .filter(|&n| field(&rest, n) != 0)
        .collect();
    assert!(others.is_empty(), "wrote fields {:?} too", others);
}

/// `mm ? (permitted ? mm->start_code : 1) : 0`, and the other eight only
/// with both: another user's process says it has code, not where its stack
/// is (which ASLR hides).
#[test]
fn a_reader_that_may_not_look_learns_only_that_there_is_code() {
    let rest = filled(Some(mm(LAYOUT.start_brk)), false);
    assert_eq!(field(&rest, 26), 1);
    assert_eq!(field(&rest, 27), 1);
    for n in [28, 45, 46, 47, 48, 49, 50, 51] {
        assert_eq!(field(&rest, n), 0, "field {}", n);
    }
}

/// A zombie has no `mm`, so all ten are 0 whoever asks.
#[test]
fn without_memory_all_ten_are_zero() {
    assert_eq!(filled(None, true), [0i64; 48]);
    assert_eq!(filled(None, false), [0i64; 48]);
}

/// A process no loader started has an `mm` and no record of it.
#[test]
fn a_process_with_no_record_reads_zero_where_it_may_look() {
    assert_eq!(filled(Some(Mm::default()), true), [0i64; 48]);
}

/// `vma_is_initial_heap`: `vm_start < brk && vm_end > start_brk`, both
/// strict, so a heap that has not grown has no row and the rows on either
/// side of it are not the heap.
#[test]
fn the_heap_is_the_anonymous_row_over_the_breaks_range() {
    let b = LAYOUT.start_brk;
    let grown = mm(b + 0x21000);
    let name = |start, end, mm: &Mm| String::from(row_name(&row(start, end, ""), Some(mm)));
    assert_eq!(name(b, b + 0x22000, &grown), "[heap]");
    // The break's reservation can run past the break; the row is still the heap.
    assert_eq!(name(b, b + 0x100000, &grown), "[heap]");
    // A row ending where the heap starts, and one starting where it ends.
    assert_eq!(name(b - 0x1000, b, &grown), "");
    assert_eq!(name(b + 0x21000, b + 0x22000, &grown), "");
    // Nothing grown yet: no row is the heap.
    assert_eq!(name(b, b + 0x1000, &mm(b)), "");
}

/// `vma_is_initial_stack`: the row holding `start_stack`, ends included.
#[test]
fn the_stack_is_the_anonymous_row_holding_the_first_stack_pointer() {
    let s = LAYOUT.start_stack;
    let m = mm(LAYOUT.start_brk);
    let name = |start, end| String::from(row_name(&row(start, end, ""), Some(&m)));
    assert_eq!(name(s - 0x80_0000, s + 0x1910), "[stack]");
    assert_eq!(name(s - 0x1000, s), "[stack]");
    assert_eq!(name(s, s + 0x1000), "[stack]");
    assert_eq!(name(s + 1, s + 0x1000), "");
    assert_eq!(name(s - 0x2000, s - 1), "");
}

/// A file mapping keeps its path, wherever it is: only anonymous rows are
/// named after what they hold.
#[test]
fn a_named_row_keeps_its_name() {
    let m = mm(LAYOUT.start_brk + 0x1000);
    let s = LAYOUT.start_stack;
    let b = LAYOUT.start_brk;
    assert_eq!(
        row_name(&row(b, b + 0x1000, "/memfd:x"), Some(&m)),
        "/memfd:x"
    );
    assert_eq!(row_name(&row(s - 0x1000, s + 0x1000, "/x"), Some(&m)), "/x");
}

/// No record, no `mm`: nothing to call a row after.
#[test]
fn without_a_record_no_row_is_named() {
    let s = LAYOUT.start_stack;
    let b = LAYOUT.start_brk;
    let none = Mm {
        brk: b + 0x1000,
        ..Mm::default()
    };
    assert_eq!(row_name(&row(b, b + 0x1000, ""), Some(&none)), "");
    assert_eq!(row_name(&row(s - 0x1000, s + 0x1000, ""), Some(&none)), "");
    assert_eq!(row_name(&row(b, b + 0x1000, ""), None), "");
}

fn a_process(pid: u64) -> Arc<Process> {
    Process::create_with_fixed_id_ext(&ROOT_JOB, pid, "layout", LinuxProcess::new(RamFS::new(), 0))
        .unwrap()
}

fn stat_field(stat: &str, n: usize) -> i64 {
    let after = &stat[stat.rfind(')').unwrap() + 2..];
    after.split(' ').nth(n - 3).unwrap().trim().parse().unwrap()
}

/// The whole way through: what the loader recorded is what `stat` prints.
#[test]
fn stat_prints_what_the_loader_recorded() {
    let proc = a_process(49_401);
    proc.linux().set_image_layout(Some(LAYOUT));
    proc.linux().set_arg_area(Some(ARGS));
    let stat = proc_pid_stat(&proc);
    assert_eq!(stat_field(&stat, 26), 0x40_1000, "{}", stat);
    assert_eq!(stat_field(&stat, 28), 0x7fff_ffff_e6f0, "{}", stat);
    assert_eq!(stat_field(&stat, 47), 0x10_0000_0000, "{}", stat);
    assert_eq!(stat_field(&stat, 51), 0x7fff_ffff_efe2, "{}", stat);
    proc.exit(0);
    let stat = proc_pid_stat(&proc);
    assert_eq!(
        stat_field(&stat, 26),
        0,
        "a zombie still had code: {}",
        stat
    );
}

/// And what `maps` names: an anonymous row over the break and one over the
/// first stack pointer, in a real address space.
#[test]
fn maps_names_the_heap_and_the_stack() {
    let proc = a_process(49_402);
    let rw = MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER;
    // At fixed addresses: `None` is page 0 in a Linux address space, which
    // under libos only root may map (see
    // `vsize_is_in_bytes_and_rss_in_pages_of_what_is_mapped_and_resident`).
    let map = |at: usize, pages: usize| {
        proc.vmar()
            .map(
                Some(at),
                VmObject::new_paged(pages),
                0,
                pages * PAGE_SIZE,
                rw,
            )
            .unwrap()
    };
    let heap = map(0x1000_0000, 4);
    let stack = map(0x2000_0000, 2);
    let other = map(0x3000_0000, 1);
    proc.linux().set_image_layout(Some(ImageLayout {
        start_brk: heap,
        start_stack: stack + 0x10f0,
        ..ImageLayout::default()
    }));
    proc.linux().set_brk(heap + 0x2010);
    let maps = proc_pid_maps(&proc).unwrap();
    let name_of = |at: usize| {
        let line = maps
            .lines()
            .find(|l| l.starts_with(&alloc::format!("{:08x}-", at)))
            .unwrap_or_else(|| panic!("no row at {:#x} in\n{}", at, maps));
        String::from(line.split_whitespace().nth(5).unwrap_or(""))
    };
    assert_eq!(name_of(heap), "[heap]", "{}", maps);
    assert_eq!(name_of(stack), "[stack]", "{}", maps);
    assert_eq!(name_of(other), "", "{}", maps);
}

fn kind(start: usize, pages: usize, flags: MMUFlags, shared: bool, id: u64) -> MappingDump {
    MappingDump {
        flags,
        shared,
        vmo_id: id,
        ..row(start, start + pages * PAGE_SIZE, "")
    }
}

const R: MMUFlags = MMUFlags::READ;
const RW: MMUFlags = MMUFlags::READ.union(MMUFlags::WRITE);
const RX: MMUFlags = MMUFlags::READ.union(MMUFlags::EXECUTE);

/// `vm_stat_account`: writable and private is data, executable and not
/// writable is exec, the stack is the stack whatever its flags, and nothing
/// else counts -- not a read-only row, not a shared writable one (executable
/// or not), and not a writable and executable one as code.
#[test]
fn each_row_counts_where_vm_stat_account_puts_it() {
    let s = LAYOUT.start_stack;
    let rows = [
        kind(0x1000_0000, 1, RW, false, 10),
        kind(0x1100_0000, 2, RW, true, 11),
        kind(0x1200_0000, 4, R, false, 12),
        kind(0x1300_0000, 8, RX, false, 13),
        kind(0x1400_0000, 16, RW | MMUFlags::EXECUTE, false, 14),
        kind(0x1500_0000, 32, MMUFlags::EXECUTE, false, 15),
        kind(0x1600_0000, 64, MMUFlags::empty(), false, 16),
        kind(0x1700_0000, 128, RW | MMUFlags::EXECUTE, true, 18),
        kind(s - 128 * PAGE_SIZE, 129, RW, false, 17),
    ];
    let sizes = Sizes::of(&rows, Some(&mm(LAYOUT.start_brk)));
    assert_eq!(sizes.data, (1 + 16) * PAGE_SIZE, "{:?}", sizes);
    assert_eq!(sizes.exec, (8 + 32) * PAGE_SIZE, "{:?}", sizes);
    assert_eq!(sizes.stack, 129 * PAGE_SIZE, "{:?}", sizes);
}

/// The stack is every row of its object: split by an `mprotect` it is still
/// the stack, as a `VM_GROWSDOWN` VMA is, and a row of another object next
/// to it is not.
#[test]
fn the_stack_is_every_row_of_the_object_holding_the_first_stack_pointer() {
    let s = LAYOUT.start_stack;
    let base = s - 8 * PAGE_SIZE;
    let rows = [
        kind(base - PAGE_SIZE, 1, RW, false, 20),
        kind(base, 1, R, false, 21),
        kind(base + PAGE_SIZE, 9, RW, false, 21),
    ];
    let sizes = Sizes::of(&rows, Some(&mm(LAYOUT.start_brk)));
    assert_eq!(sizes.stack, 10 * PAGE_SIZE, "{:?}", sizes);
    assert_eq!(sizes.data, PAGE_SIZE, "{:?}", sizes);
}

/// `task_mem`: the text is `end_code` rounded up less `start_code` rounded
/// down; `VmExe` is that but never more than what is executable, and
/// `VmLib` the rest of it.
#[test]
fn vmexe_is_the_text_and_vmlib_the_rest_of_the_executable_memory() {
    // 0x40_1000..0x40_9876 is nine pages once rounded.
    let code = |pages| [kind(0x40_1000, pages, RX, false, 30)];
    let sizes = Sizes::of(&code(14), Some(&mm(LAYOUT.start_brk)));
    assert_eq!(sizes.text, 9 * PAGE_SIZE);
    assert_eq!((sizes.exe(), sizes.lib()), (9 * PAGE_SIZE, 5 * PAGE_SIZE));
    // Less executable memory than text: all of it is the executable's.
    let sizes = Sizes::of(&code(3), Some(&mm(LAYOUT.start_brk)));
    assert_eq!((sizes.exe(), sizes.lib()), (3 * PAGE_SIZE, 0));
    assert_eq!(sizes.text, 9 * PAGE_SIZE, "statm's text is not clamped");
    // A code segment that starts inside a page (as `lld` lays them out)
    // counts from that page: 0x40_1234..0x40_2010 is two pages, not one.
    let unaligned = Mm {
        layout: Some(ImageLayout {
            start_code: 0x40_1234,
            end_code: 0x40_2010,
            ..LAYOUT
        }),
        ..mm(LAYOUT.start_brk)
    };
    assert_eq!(Sizes::of(&[], Some(&unaligned)).text, 2 * PAGE_SIZE);
}

/// A zombie has nothing; a process with no record has no text and no stack,
/// and its data and code still count.
#[test]
fn without_a_record_there_is_no_text_and_no_stack() {
    let s = LAYOUT.start_stack;
    let rows = [
        kind(0x1000_0000, 2, RW, false, 40),
        kind(0x1100_0000, 3, RX, false, 41),
        kind(s - PAGE_SIZE, 2, RW, false, 42),
    ];
    assert_eq!(Sizes::of(&rows, None), Sizes::default());
    let sizes = Sizes::of(&rows, Some(&Mm::default()));
    assert_eq!(
        sizes,
        Sizes {
            data: 4 * PAGE_SIZE,
            stack: 0,
            exec: 3 * PAGE_SIZE,
            text: 0,
        }
    );
}

fn kb(status: &str, key: &str) -> usize {
    let line = status
        .lines()
        .find(|l| l.starts_with(&alloc::format!("{}:\t", key)))
        .unwrap_or_else(|| panic!("no {} in\n{}", key, status));
    line[key.len() + 2..]
        .trim()
        .strip_suffix("kB")
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

/// The whole way through, on a real address space: `status` and `statm`
/// say what is mapped, kind by kind.
#[test]
fn status_and_statm_say_how_much_there_is_of_each_kind() {
    let proc = a_process(49_403);
    let map = |at: usize, pages: usize, flags: MMUFlags, share: bool| {
        let vmo = VmObject::new_paged(pages);
        if share {
            vmo.set_share_on_fork();
        }
        let flags = flags | MMUFlags::USER;
        proc.vmar()
            .map(Some(at), vmo, 0, pages * PAGE_SIZE, flags)
            .unwrap()
    };
    let code = map(0x40_0000, 3, RX, false);
    map(0x60_0000, 4, RW, false);
    map(0x70_0000, 8, RW, true);
    map(0x7f00_0000, 5, RX, false);
    let stack = map(0x7ff0_0000, 6, RW, false);
    proc.linux().set_image_layout(Some(ImageLayout {
        start_code: code,
        end_code: code + 2 * PAGE_SIZE + 0x10,
        start_stack: stack + 0x5ff0,
        ..ImageLayout::default()
    }));
    let status = proc_pid_status(&proc);
    let page_kb = PAGE_SIZE / 1024;
    assert_eq!(kb(&status, "VmData"), 4 * page_kb, "{}", status);
    assert_eq!(kb(&status, "VmStk"), 6 * page_kb, "{}", status);
    assert_eq!(kb(&status, "VmExe"), 3 * page_kb, "{}", status);
    assert_eq!(kb(&status, "VmLib"), 5 * page_kb, "{}", status);
    assert_eq!(kb(&status, "VmSwap"), 0, "{}", status);
    let statm: Vec<usize> = proc_pid_statm(&proc)
        .split_whitespace()
        .map(|f| f.parse().unwrap())
        .collect();
    assert_eq!((statm[3], statm[4], statm[5], statm[6]), (3, 0, 4 + 6, 0));
}

#[test]
fn a_maps_row_names_its_files_device_and_inode_and_anonymous_memory_none() {
    let proc = a_process(49_409);
    let lp = proc.linux();
    let file = lp
        .root_inode()
        .create("layout_lib.so", rcore_fs::vfs::FileType::File, 0o755)
        .unwrap();
    let ino = file.metadata().unwrap().inode as u64;
    let mut last = None;
    for anon in ["", "[heap]", "[stack]", "[vdso]"] {
        assert_eq!(row_device(&proc, anon, &mut last), (0, 0, 0), "{}", anon);
    }
    assert_eq!(row_device(&proc, "/layout_lib.so", &mut last).2, ino);
    // The next row of the same file is answered from `last`.
    assert_eq!(
        last.as_ref().map(|(n, _)| n.as_str()),
        Some("/layout_lib.so")
    );
    assert_eq!(row_device(&proc, "/layout_lib.so", &mut last).2, ino);
    assert_eq!(row_device(&proc, "/no_such_lib.so", &mut last), (0, 0, 0));
}
