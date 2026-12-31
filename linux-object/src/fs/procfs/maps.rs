//! `/proc/<pid>/maps`.

use super::*;

/// `/proc/<pid>/maps` in the format of Documentation/filesystems/proc.rst:
/// `address perms offset dev inode pathname`. Consumers (gdb, GC runtimes,
/// address-sanitizer, `pmap`) split on whitespace, so the columns matter more
/// than their exact widths. The backing VMO's koid stands in for the inode and
/// its kernel-object name for the pathname (empty for anonymous memory, like
/// Linux prints anonymous VMAs).
///
/// Built whole on every read, so every allocation in it is asked for
/// fallibly and a process with more mappings than the heap can describe gets
/// ENOMEM, not a kernel panic: both the row count and the name lengths are
/// the process's to choose (see `VmAddressRegion::try_mappings_dump`).
pub(super) fn proc_pid_maps(proc: &Arc<Process>) -> Result<String> {
    use zircon_object::vm::MMUFlags;
    let mut s = String::new();
    // A zombie has no `mm` (`exit_mm` runs before the exit is reported), even
    // while its address space is still being torn down here.
    if let zircon_object::task::Status::Exited(_) = proc.status() {
        return Ok(s);
    }
    let mm = layout::Mm::of(proc);
    let mut last = None;
    for m in rows_of(proc)? {
        let r = if m.flags.contains(MMUFlags::READ) {
            'r'
        } else {
            '-'
        };
        let w = if m.flags.contains(MMUFlags::WRITE) {
            'w'
        } else {
            '-'
        };
        let x = if m.flags.contains(MMUFlags::EXECUTE) {
            'x'
        } else {
            '-'
        };
        let p = if m.shared { 's' } else { 'p' };
        let name = layout::row_name(&m, mm.as_ref());
        let (major, minor, ino) = layout::row_device(proc, name, &mut last);
        let shown = layout::shown_name(name);
        let name: &str = &shown;
        // The fixed columns are at most 95 bytes; the name is the rest.
        s.try_reserve(MAPS_ROW_FIXED + name.len())
            .map_err(|_| FsError::NoMemory)?;
        let row = s.len();
        let _ = write!(
            s,
            "{:08x}-{:08x} {}{}{}{} {:08x} {:02x}:{:02x} {} ",
            m.start, m.end, r, w, x, p, m.file_offset, major, minor, ino
        );
        end_row(&mut s, row, name);
    }
    // Last, as on Linux: the vsyscall page every 64-bit process has.
    if cfg!(target_arch = "x86_64") && proc.linux().abi() == crate::process::Abi::Linux {
        s.push_str(crate::vsyscall::maps_row());
    }
    Ok(s)
}

/// The most a `maps` row takes besides its name: two 16-digit addresses, the
/// perms, a 16-digit offset, two 8-digit device numbers, a 20-digit inode
/// and the separators and newline.
/// The end of a `maps` row begun at `row` in `s`, after the space that
/// follows its inode (`show_map_vma`): its name from column 73 on
/// (`seq_pad`), if it has one, and the newline.
pub(super) fn end_row(s: &mut String, row: usize, name: &str) {
    if !name.is_empty() {
        while s.len() - row < MAPS_NAME_COLUMN {
            s.push(' ');
        }
        s.push_str(name);
    }
    s.push('\n');
}

/// The column a `maps` row's name starts at: `25 + sizeof(void *) * 6 - 1`.
const MAPS_NAME_COLUMN: usize = 73;

pub(super) const MAPS_ROW_FIXED: usize =
    MAPS_NAME_COLUMN + 16 + 1 + 16 + 1 + 4 + 1 + 16 + 1 + 8 + 1 + 8 + 1 + 20 + 1 + 1;

/// The rows of `proc`'s address space, as `maps` and `smaps` list them:
/// one per uniform run, and cut where a seal starts or ends.
pub(super) fn rows_of(proc: &Arc<Process>) -> Result<Vec<zircon_object::vm::MappingDump>> {
    let rows = proc.vmar().try_mappings_dump().ok_or(FsError::NoMemory)?;
    let sealed = proc
        .try_linux()
        .map(|lp| lp.with_mm_attrs(|a| a.sealed.pieces(0, usize::MAX)))
        .unwrap_or_default();
    if sealed.is_empty() {
        return Ok(rows);
    }
    let mut edges = Vec::new();
    edges
        .try_reserve(sealed.len() * 2)
        .map_err(|_| FsError::NoMemory)?;
    for (s, e, ()) in sealed {
        edges.push(s);
        edges.push(e);
    }
    split_at(rows, &edges)
}

/// `rows` cut at every one of `edges` (sorted) that falls inside one, each
/// piece with its offsets moved on. A sealed part of a VMA is a VMA of its
/// own (`mseal_apply` splits it, `VM_SEALED` being a VMA flag), so `maps`
/// shows it as its own row: a row that ran across the seal made a sealed
/// page look like part of the unsealed mapping before it (kselftest
/// `mseal_test`, `get_vma_size` of the sealed page).
pub(super) fn split_at(
    rows: Vec<zircon_object::vm::MappingDump>,
    edges: &[usize],
) -> Result<Vec<zircon_object::vm::MappingDump>> {
    let mut out = Vec::new();
    out.try_reserve(rows.len() + edges.len())
        .map_err(|_| FsError::NoMemory)?;
    for row in rows {
        let first = edges.partition_point(|&e| e <= row.start);
        let mut piece = row.clone();
        for &edge in edges[first..].iter().take_while(|&&e| e < row.end) {
            let mut rest = piece.clone();
            piece.end = edge;
            let moved = edge - rest.start;
            rest.start = edge;
            rest.vmo_offset += moved;
            rest.file_offset += moved;
            out.push(core::mem::replace(&mut piece, rest));
        }
        out.push(piece);
    }
    Ok(out)
}

#[cfg(test)]
#[path = "maps_seal_tests.rs"]
mod maps_seal_tests;
