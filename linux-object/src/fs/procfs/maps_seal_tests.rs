//! `maps` rows cut where a seal starts or ends.

use super::*;
use zircon_object::vm::{MMUFlags, MappingDump};

const PAGE: usize = 4096;

fn row(start: usize, end: usize, offset: usize) -> MappingDump {
    MappingDump {
        start,
        end,
        flags: MMUFlags::READ,
        vmo_offset: offset,
        file_offset: offset,
        shared: false,
        ceiling: MMUFlags::READ | MMUFlags::WRITE,
        vmo_id: 7,
        name: String::new(),
    }
}

fn spans(rows: &[MappingDump]) -> Vec<(usize, usize, usize)> {
    rows.iter()
        .map(|r| (r.start, r.end, r.file_offset))
        .collect()
}

/// kselftest `mseal_test` `merge_and_split`: sealing one page in the middle
/// of a 22-page run shows it as a row of its own, the pages around it as
/// two more, with their offsets carried on. One row was shown for all 22.
#[test]
fn a_seal_inside_a_row_cuts_it_in_three() {
    let base = 0x10_0000;
    let rows = split_at(
        alloc::vec![row(base, base + 22 * PAGE, 0)],
        &[base + 5 * PAGE, base + 6 * PAGE],
    )
    .unwrap();
    assert_eq!(
        spans(&rows),
        [
            (base, base + 5 * PAGE, 0),
            (base + 5 * PAGE, base + 6 * PAGE, 5 * PAGE),
            (base + 6 * PAGE, base + 22 * PAGE, 6 * PAGE),
        ],
        "a sealed page is not its own row"
    );
}

/// An edge on a row's own boundary, or outside every row, cuts nothing.
#[test]
fn edges_at_or_past_a_rows_ends_cut_nothing() {
    let rows = split_at(
        alloc::vec![row(0x2000, 0x4000, 0x100), row(0x8000, 0x9000, 0)],
        &[0x1000, 0x2000, 0x4000, 0x6000, 0x9000],
    )
    .unwrap();
    assert_eq!(spans(&rows), [(0x2000, 0x4000, 0x100), (0x8000, 0x9000, 0)]);
}

/// The same through `/proc/<pid>/maps` of a real address space: one page
/// sealed in the middle of a mapping is a row of its own.
#[test]
fn maps_shows_a_sealed_page_as_its_own_row() {
    use crate::process::{LinuxProcess, ProcessExt};
    use zircon_object::task::ROOT_JOB;
    use zircon_object::vm::VmObject;
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        49_430,
        "sealed",
        LinuxProcess::new(rcore_fs_ramfs::RamFS::new(), 0),
    )
    .unwrap();
    let at = proc
        .vmar()
        .map(
            Some(0x1000_0000),
            VmObject::new_paged(4),
            0,
            4 * PAGE,
            MMUFlags::READ | MMUFlags::USER,
        )
        .unwrap();
    proc.linux()
        .with_mm_attrs(|a| a.sealed.set(at + PAGE, at + 2 * PAGE, Some(())));
    let maps = proc_pid_maps(&proc).unwrap();
    let starts: Vec<&str> = maps
        .lines()
        .filter_map(|l| l.split('-').next())
        .filter(|s| s.starts_with("1000"))
        .collect();
    assert_eq!(
        starts,
        ["10000000", "10001000", "10002000"],
        "the sealed page is not its own row in\n{}",
        maps
    );
}
