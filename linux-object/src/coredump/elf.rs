//! The ELF core file (`elf_core_dump` of `fs/binfmt_elf.c`): an ELF header,
//! one `PT_NOTE` program header and one `PT_LOAD` per mapping, the notes,
//! and then, from the next page boundary on, the memory of every mapping
//! the filter keeps -- each page that was never touched left as a hole.
//!
//! Only the 64-bit layout is written; the three architectures differ in
//! `e_machine` and in the register sets the caller hands in.

use super::emit::{Emitter, CHUNK};
use alloc::string::String;
use alloc::vec::Vec;

/// `ET_CORE`.
const ET_CORE: u16 = 4;
/// `PT_LOAD`, `PT_NOTE`.
const PT_LOAD: u32 = 1;
const PT_NOTE: u32 = 4;
/// `PN_XNUM`: more program headers than `e_phnum` holds; the real count is
/// in the `sh_info` of a section header at `e_shoff`.
const PN_XNUM: usize = 0xffff;
/// `ELF_EXEC_PAGESIZE`.
const PAGE: u64 = 4096;
const EHDR_SIZE: usize = 64;
const PHDR_SIZE: usize = 56;
const SHDR_SIZE: usize = 64;

/// Note types (`include/uapi/linux/elf.h`).
pub const NT_PRSTATUS: u32 = 1;
pub const NT_PRFPREG: u32 = 2;
pub const NT_PRPSINFO: u32 = 3;
pub const NT_AUXV: u32 = 6;
pub const NT_SIGINFO: u32 = 0x5349_4749;
pub const NT_FILE: u32 = 0x4649_4c45;

/// `e_machine` of this kernel's own architecture.
pub const fn machine() -> u16 {
    #[cfg(target_arch = "aarch64")]
    {
        183
    }
    #[cfg(target_arch = "riscv64")]
    {
        243
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "riscv64")))]
    {
        62
    }
}

/// `PF_X`, `PF_W`, `PF_R`.
pub const PF_X: u32 = 1;
pub const PF_W: u32 = 2;
pub const PF_R: u32 = 4;

/// One mapping, as `dump_vma_snapshot` takes it down.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vma {
    pub start: u64,
    pub end: u64,
    /// `PF_*` bits.
    pub flags: u32,
    /// Bytes of it that go in the dump, from its start.
    pub dump_size: u64,
    /// The file it maps, for `NT_FILE`, and its offset there in pages.
    pub file: Option<String>,
    pub pgoff: u64,
}

/// What is known about a mapping when the filter decides about it
/// (`vma_dump_size`).
#[derive(Debug, Clone, Copy, Default)]
pub struct VmaKind {
    /// The vDSO, the vsyscall page: always whole.
    pub always: bool,
    /// `MADV_DONTDUMP`.
    pub dontdump: bool,
    /// Device memory (`VM_IO`): never.
    pub io: bool,
    /// `MAP_SHARED`.
    pub shared: bool,
    /// Shared memory of no file anyone can open (shared anonymous memory,
    /// `memfd`, SysV shm): `ANON_SHARED` rather than `FILE_SHARED`.
    pub anon_shared: bool,
    /// Private memory that has been written to (`vma->anon_vma`).
    pub written: bool,
    /// It maps a file.
    pub file: bool,
    /// That file is executable.
    pub file_exec: bool,
    /// It starts at offset 0 of the file, and may be read.
    pub head_readable: bool,
}

/// The memory-type bits (`coredump_filter`).
pub mod types {
    pub const ANON_PRIVATE: u64 = 1 << 0;
    pub const ANON_SHARED: u64 = 1 << 1;
    pub const FILE_PRIVATE: u64 = 1 << 2;
    pub const FILE_SHARED: u64 = 1 << 3;
    pub const ELF_HEADERS: u64 = 1 << 4;
}

/// What the filter keeps of a mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DumpSize {
    Whole,
    Nothing,
    FirstPage,
    /// The first page when it starts with the ELF magic: a library need
    /// not be executable to be one.
    IfElfHeader,
}

/// `vma_dump_size`.
pub fn dump_size(k: &VmaKind, memory_types: u64) -> DumpSize {
    use types::*;
    if k.always {
        return DumpSize::Whole;
    }
    if k.dontdump || k.io {
        return DumpSize::Nothing;
    }
    if k.shared {
        let bit = if k.anon_shared {
            ANON_SHARED
        } else {
            FILE_SHARED
        };
        return if memory_types & bit != 0 {
            DumpSize::Whole
        } else {
            DumpSize::Nothing
        };
    }
    if k.written && memory_types & ANON_PRIVATE != 0 {
        return DumpSize::Whole;
    }
    if !k.file {
        return DumpSize::Nothing;
    }
    if memory_types & FILE_PRIVATE != 0 {
        return DumpSize::Whole;
    }
    if memory_types & ELF_HEADERS != 0 && k.head_readable {
        return if k.file_exec {
            DumpSize::FirstPage
        } else {
            DumpSize::IfElfHeader
        };
    }
    DumpSize::Nothing
}

/// One note: `struct elf_note`, the name and its NUL, the description,
/// each padded to four bytes (`writenote`).
pub fn note(name: &str, kind: u32, desc: &[u8]) -> Vec<u8> {
    let namesz = name.len() + 1;
    let mut out = Vec::with_capacity(12 + pad4(namesz) + pad4(desc.len()));
    out.extend_from_slice(&(namesz as u32).to_le_bytes());
    out.extend_from_slice(&(desc.len() as u32).to_le_bytes());
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    out.resize(12 + pad4(namesz), 0);
    out.extend_from_slice(desc);
    out.resize(12 + pad4(namesz) + pad4(desc.len()), 0);
    out
}

fn pad4(n: usize) -> usize {
    (n + 3) & !3
}

/// The fields of `struct elf_prstatus_common` (`fill_prstatus`).
#[derive(Debug, Clone, Copy, Default)]
pub struct PrStatus {
    pub signo: i32,
    pub sigpend: u64,
    pub sighold: u64,
    pub pid: i32,
    pub ppid: i32,
    pub pgrp: i32,
    pub sid: i32,
    /// User and system time, then the reaped children's, in microseconds.
    pub utime_us: u64,
    pub stime_us: u64,
    pub cutime_us: u64,
    pub cstime_us: u64,
}

fn timeval(us: u64) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[..8].copy_from_slice(&(us / 1_000_000).to_le_bytes());
    out[8..].copy_from_slice(&(us % 1_000_000).to_le_bytes());
    out
}

/// `struct elf_prstatus` on a 64-bit architecture: the common part (112
/// bytes), `pr_reg` (the architecture's `elf_gregset_t`, `regs`), and
/// `pr_fpvalid`, padded to eight bytes.
pub fn prstatus(p: &PrStatus, regs: &[u8], fpvalid: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(112 + regs.len() + 8);
    // pr_info: si_signo, si_code, si_errno.
    out.extend_from_slice(&p.signo.to_le_bytes());
    out.extend_from_slice(&[0u8; 8]);
    // pr_cursig (a short) and its padding.
    out.extend_from_slice(&(p.signo as i16).to_le_bytes());
    out.extend_from_slice(&[0u8; 2]);
    out.extend_from_slice(&p.sigpend.to_le_bytes());
    out.extend_from_slice(&p.sighold.to_le_bytes());
    for id in [p.pid, p.ppid, p.pgrp, p.sid] {
        out.extend_from_slice(&id.to_le_bytes());
    }
    for us in [p.utime_us, p.stime_us, p.cutime_us, p.cstime_us] {
        out.extend_from_slice(&timeval(us));
    }
    out.extend_from_slice(regs);
    out.extend_from_slice(&(fpvalid as i32).to_le_bytes());
    while out.len() % 8 != 0 {
        out.push(0);
    }
    out
}

/// The fields of `struct elf_prpsinfo` (`fill_psinfo`).
#[derive(Debug, Clone, Default)]
pub struct PsInfo {
    /// The state letter, `RSDTZW`.
    pub sname: u8,
    pub nice: i8,
    pub flag: u64,
    pub uid: u32,
    pub gid: u32,
    pub pid: i32,
    pub ppid: i32,
    pub pgrp: i32,
    pub sid: i32,
    pub fname: String,
    /// The argument area, NULs between the words.
    pub args: Vec<u8>,
}

/// `ELF_PRARGSZ`.
const PRARGSZ: usize = 80;

/// `struct elf_prpsinfo` on a 64-bit architecture (136 bytes).
pub fn prpsinfo(p: &PsInfo) -> Vec<u8> {
    let state = b"RSDTZW".iter().position(|&c| c == p.sname).unwrap_or(0) as u8;
    let mut out = Vec::with_capacity(136);
    out.push(state);
    out.push(p.sname);
    out.push((p.sname == b'Z') as u8);
    out.push(p.nice as u8);
    out.extend_from_slice(&[0u8; 4]);
    out.extend_from_slice(&p.flag.to_le_bytes());
    out.extend_from_slice(&p.uid.to_le_bytes());
    out.extend_from_slice(&p.gid.to_le_bytes());
    for id in [p.pid, p.ppid, p.pgrp, p.sid] {
        out.extend_from_slice(&id.to_le_bytes());
    }
    let mut fname = [0u8; 16];
    let n = p.fname.len().min(15);
    fname[..n].copy_from_slice(&p.fname.as_bytes()[..n]);
    out.extend_from_slice(&fname);
    // `pr_psargs`: the first 79 bytes of the arguments, NULs made spaces.
    let mut args = [0u8; PRARGSZ];
    let n = p.args.len().min(PRARGSZ - 1);
    for (d, &s) in args.iter_mut().zip(&p.args[..n]) {
        *d = if s == 0 { b' ' } else { s };
    }
    out.extend_from_slice(&args);
    out
}

/// `fill_files_note`: `NT_FILE`, every mapping of a file: the count, the
/// page size, `(start, end, page offset)` for each, then their paths.
/// `None` when it would be larger than `limit` (`core_file_note_size_limit`).
pub fn files_note(vmas: &[Vma], limit: usize) -> Option<Vec<u8>> {
    let mapped: Vec<&Vma> = vmas.iter().filter(|v| v.file.is_some()).collect();
    let mut out = Vec::new();
    out.extend_from_slice(&(mapped.len() as u64).to_le_bytes());
    out.extend_from_slice(&PAGE.to_le_bytes());
    for v in &mapped {
        out.extend_from_slice(&v.start.to_le_bytes());
        out.extend_from_slice(&v.end.to_le_bytes());
        out.extend_from_slice(&v.pgoff.to_le_bytes());
    }
    for v in &mapped {
        out.extend_from_slice(v.file.as_deref().unwrap_or("").as_bytes());
        out.push(0);
    }
    (out.len() < limit).then_some(out)
}

/// The notes of the dump, in the order `write_note_info` writes them.
pub struct Notes {
    /// The dumping thread first: its `NT_PRSTATUS` and then its other
    /// register notes; every other thread after it the same way.
    pub threads: Vec<(Vec<u8>, Vec<Vec<u8>>)>,
    pub psinfo: Vec<u8>,
    pub siginfo: Vec<u8>,
    pub auxv: Vec<u8>,
    pub files: Option<Vec<u8>>,
}

impl Notes {
    fn bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for (i, (prstatus, rest)) in self.threads.iter().enumerate() {
            out.extend_from_slice(prstatus);
            if i == 0 {
                out.extend_from_slice(&self.psinfo);
                out.extend_from_slice(&self.siginfo);
                out.extend_from_slice(&self.auxv);
                if let Some(f) = &self.files {
                    out.extend_from_slice(f);
                }
            }
            for n in rest {
                out.extend_from_slice(n);
            }
        }
        out
    }
}

/// The dump laid out: everything up to the memory, and where the memory
/// starts.
pub struct Layout {
    /// The ELF header, the program headers and the notes.
    pub head: Vec<u8>,
    /// Offset of the first `PT_LOAD`'s data: a page boundary.
    pub dataoff: u64,
    pub vmas: Vec<Vma>,
    /// The section header of a dump with [`PN_XNUM`] or more segments.
    pub extnum: Option<Vec<u8>>,
}

#[allow(clippy::too_many_arguments)]
fn phdr(
    out: &mut Vec<u8>,
    kind: u32,
    flags: u32,
    off: u64,
    vaddr: u64,
    filesz: u64,
    memsz: u64,
    align: u64,
) {
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&off.to_le_bytes());
    out.extend_from_slice(&vaddr.to_le_bytes());
    out.extend_from_slice(&0u64.to_le_bytes());
    out.extend_from_slice(&filesz.to_le_bytes());
    out.extend_from_slice(&memsz.to_le_bytes());
    out.extend_from_slice(&align.to_le_bytes());
}

/// Lay the dump out (`elf_core_dump` up to its first `dump_emit`).
pub fn layout(notes: &Notes, vmas: Vec<Vma>, e_flags: u32) -> Layout {
    let segs = vmas.len() + 1;
    let e_phnum = segs.min(PN_XNUM) as u16;
    let note_bytes = notes.bytes();
    let notes_off = (EHDR_SIZE + segs * PHDR_SIZE) as u64;
    let after_notes = notes_off + note_bytes.len() as u64;
    let dataoff = after_notes.div_ceil(PAGE) * PAGE;
    let data_size: u64 = vmas.iter().map(|v| v.dump_size).sum();
    let e_shoff = dataoff + data_size;
    let xnum = segs >= PN_XNUM;

    let mut head = Vec::with_capacity(after_notes as usize);
    head.extend_from_slice(b"\x7fELF");
    head.push(2); // ELFCLASS64
    head.push(1); // ELFDATA2LSB
    head.push(1); // EV_CURRENT
    head.push(0); // ELFOSABI_NONE
    head.extend_from_slice(&[0u8; 8]);
    head.extend_from_slice(&ET_CORE.to_le_bytes());
    head.extend_from_slice(&machine().to_le_bytes());
    head.extend_from_slice(&1u32.to_le_bytes());
    head.extend_from_slice(&0u64.to_le_bytes()); // e_entry
    head.extend_from_slice(&(EHDR_SIZE as u64).to_le_bytes()); // e_phoff
    head.extend_from_slice(&(if xnum { e_shoff } else { 0 }).to_le_bytes());
    head.extend_from_slice(&e_flags.to_le_bytes());
    head.extend_from_slice(&(EHDR_SIZE as u16).to_le_bytes());
    head.extend_from_slice(&(PHDR_SIZE as u16).to_le_bytes());
    head.extend_from_slice(&e_phnum.to_le_bytes());
    head.extend_from_slice(&(if xnum { SHDR_SIZE as u16 } else { 0 }).to_le_bytes());
    head.extend_from_slice(&(xnum as u16).to_le_bytes()); // e_shnum
    head.extend_from_slice(&0u16.to_le_bytes()); // e_shstrndx: SHN_UNDEF

    phdr(
        &mut head,
        PT_NOTE,
        0,
        notes_off,
        0,
        note_bytes.len() as u64,
        0,
        4,
    );
    let mut off = dataoff;
    for v in &vmas {
        phdr(
            &mut head,
            PT_LOAD,
            v.flags,
            off,
            v.start,
            v.dump_size,
            v.end - v.start,
            PAGE,
        );
        off += v.dump_size;
    }
    head.extend_from_slice(&note_bytes);

    let extnum = xnum.then(|| {
        let mut sh = alloc::vec![0u8; SHDR_SIZE];
        // sh_type SHT_NULL (0); sh_size = e_shnum (1); sh_link = e_shstrndx
        // (0); sh_info = the real number of segments.
        sh[32..40].copy_from_slice(&1u64.to_le_bytes());
        sh[44..48].copy_from_slice(&(segs as u32).to_le_bytes());
        sh
    });
    Layout {
        head,
        dataoff,
        vmas,
        extnum,
    }
}

/// What reading one page of the process's memory found.
pub enum Page {
    /// Its bytes are in the buffer.
    Data,
    /// Nothing was ever there: a hole (`get_dump_page` returned no page).
    Hole,
}

/// Write the laid-out dump (`elf_core_dump` from its first `dump_emit`).
/// `read` fills a page buffer for the address it is given. `false` when the
/// dump stopped short.
pub async fn write(
    layout: &Layout,
    em: &mut Emitter<'_>,
    mut read: impl FnMut(u64, &mut [u8; CHUNK]) -> Page + Send,
) -> bool {
    if !em.emit(&layout.head).await {
        return false;
    }
    em.skip_to(layout.dataoff);
    let mut page = alloc::boxed::Box::new([0u8; CHUNK]);
    for v in &layout.vmas {
        let mut addr = v.start;
        while addr < v.start + v.dump_size {
            match read(addr, &mut page) {
                Page::Data => {
                    if !em.emit(&page[..]).await {
                        return false;
                    }
                }
                Page::Hole => em.skip(PAGE),
            }
            addr += PAGE;
        }
    }
    if let Some(sh) = &layout.extnum {
        if !em.emit(sh).await {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::super::emit::tests::VecSink;
    use super::*;
    use alloc::vec;
    #[allow(unused_imports)]
    use core::convert::TryInto;

    fn kind() -> VmaKind {
        VmaKind::default()
    }

    #[test]
    fn the_default_filter_keeps_written_and_shared_anonymous_memory() {
        let dflt = 0x33;
        let written = VmaKind {
            written: true,
            ..kind()
        };
        assert_eq!(dump_size(&written, dflt), DumpSize::Whole);
        assert_eq!(dump_size(&kind(), dflt), DumpSize::Nothing);
        let shm = VmaKind {
            shared: true,
            anon_shared: true,
            ..kind()
        };
        assert_eq!(dump_size(&shm, dflt), DumpSize::Whole);
        assert_eq!(
            dump_size(&shm, dflt & !types::ANON_SHARED),
            DumpSize::Nothing
        );
        let file_shared = VmaKind {
            shared: true,
            file: true,
            ..kind()
        };
        assert_eq!(dump_size(&file_shared, dflt), DumpSize::Nothing);
        assert_eq!(dump_size(&file_shared, types::FILE_SHARED), DumpSize::Whole);
    }

    #[test]
    fn a_file_mapping_gives_its_elf_header_page() {
        let exe = VmaKind {
            file: true,
            file_exec: true,
            head_readable: true,
            ..kind()
        };
        assert_eq!(dump_size(&exe, 0x33), DumpSize::FirstPage);
        let lib = VmaKind {
            file_exec: false,
            ..exe
        };
        assert_eq!(dump_size(&lib, 0x33), DumpSize::IfElfHeader);
        assert_eq!(dump_size(&lib, types::FILE_PRIVATE), DumpSize::Whole);
        assert_eq!(dump_size(&lib, 0), DumpSize::Nothing);
    }

    #[test]
    fn dontdump_and_io_lose_to_nothing_but_the_vdso() {
        let dd = VmaKind {
            written: true,
            dontdump: true,
            ..kind()
        };
        assert_eq!(dump_size(&dd, 0x1ff), DumpSize::Nothing);
        let vdso = VmaKind {
            always: true,
            dontdump: true,
            ..kind()
        };
        assert_eq!(dump_size(&vdso, 0), DumpSize::Whole);
    }

    #[test]
    fn a_note_pads_its_name_and_its_description() {
        let n = note("CORE", NT_PRSTATUS, &[1, 2, 3]);
        assert_eq!(n.len(), 12 + 8 + 4);
        assert_eq!(&n[0..4], &5u32.to_le_bytes());
        assert_eq!(&n[4..8], &3u32.to_le_bytes());
        assert_eq!(&n[12..17], b"CORE\0");
    }

    #[test]
    fn prstatus_and_prpsinfo_have_the_uapi_sizes() {
        assert_eq!(
            prstatus(&PrStatus::default(), &[0u8; 27 * 8], true).len(),
            336
        );
        assert_eq!(
            prstatus(&PrStatus::default(), &[0u8; 34 * 8], true).len(),
            392
        );
        assert_eq!(
            prstatus(&PrStatus::default(), &[0u8; 32 * 8], true).len(),
            376
        );
        let ps = prpsinfo(&PsInfo {
            sname: b'R',
            args: b"a\0b".to_vec(),
            fname: "x".into(),
            ..Default::default()
        });
        assert_eq!(ps.len(), 136);
        assert_eq!(&ps[56..59], b"a b");
    }

    #[test]
    fn nt_file_lists_only_mappings_of_files() {
        let vmas = vec![
            Vma {
                start: 0x1000,
                end: 0x3000,
                flags: PF_R,
                dump_size: 0,
                file: Some("/bin/x".into()),
                pgoff: 2,
            },
            Vma {
                start: 0x5000,
                end: 0x6000,
                flags: PF_R | PF_W,
                dump_size: 0x1000,
                file: None,
                pgoff: 0,
            },
        ];
        let n = files_note(&vmas, 1 << 20).unwrap();
        assert_eq!(n.len(), 16 + 24 + 7);
        assert_eq!(&n[0..8], &1u64.to_le_bytes());
        assert_eq!(&n[40..], b"/bin/x\0");
        assert!(files_note(&vmas, 10).is_none());
    }

    #[test]
    fn the_dump_is_a_core_file_whose_segments_hold_the_pages() {
        let vmas = vec![Vma {
            start: 0x10000,
            end: 0x13000,
            flags: PF_R | PF_W,
            dump_size: 0x3000,
            file: None,
            pgoff: 0,
        }];
        let notes = Notes {
            threads: vec![(note("CORE", NT_PRSTATUS, &[0u8; 336]), vec![])],
            psinfo: note("CORE", NT_PRPSINFO, &[0u8; 136]),
            siginfo: note("CORE", NT_SIGINFO, &[0u8; 128]),
            auxv: note("CORE", NT_AUXV, &[0u8; 16]),
            files: None,
        };
        let l = layout(&notes, vmas, 0);
        assert_eq!(l.dataoff % 4096, 0);
        let mut sink = VecSink {
            seekable: true,
            ..Default::default()
        };
        let ok = async_std::task::block_on(async {
            let mut em = Emitter::new(&mut sink, u64::MAX, false, false);
            let ok = write(&l, &mut em, |addr, p| {
                if addr == 0x11000 {
                    Page::Hole
                } else {
                    p.fill((addr >> 12) as u8);
                    Page::Data
                }
            })
            .await;
            ok && em.finish().await
        });
        assert!(ok);
        let d = &sink.data;
        assert_eq!(&d[0..4], b"\x7fELF");
        assert_eq!(u16::from_le_bytes([d[16], d[17]]), ET_CORE);
        assert_eq!(u16::from_le_bytes([d[56], d[57]]), 2);
        let ph = |i: usize, o: usize| {
            u64::from_le_bytes(d[64 + i * 56 + o..64 + i * 56 + o + 8].try_into().unwrap())
        };
        assert_eq!(ph(0, 8), 64 + 2 * 56);
        let data = ph(1, 8) as usize;
        assert_eq!(data as u64, l.dataoff);
        assert_eq!(ph(1, 32), 0x3000);
        assert_eq!(d.len(), data + 0x3000);
        assert!(d[data..data + 4096].iter().all(|&b| b == 0x10));
        assert!(d[data + 4096..data + 8192].iter().all(|&b| b == 0));
        assert!(d[data + 8192..].iter().all(|&b| b == 0x12));
    }

    #[test]
    fn past_0xffff_segments_the_count_moves_to_a_section_header() {
        let vmas: Vec<Vma> = (0..0x10000u64)
            .map(|i| Vma {
                start: i * 4096,
                end: (i + 1) * 4096,
                flags: PF_R,
                dump_size: 0,
                file: None,
                pgoff: 0,
            })
            .collect();
        let notes = Notes {
            threads: vec![],
            psinfo: vec![],
            siginfo: vec![],
            auxv: vec![],
            files: None,
        };
        let l = layout(&notes, vmas, 0);
        assert_eq!(u16::from_le_bytes([l.head[56], l.head[57]]), 0xffff);
        let sh = l.extnum.unwrap();
        assert_eq!(u32::from_le_bytes(sh[44..48].try_into().unwrap()), 0x10001);
    }
}
