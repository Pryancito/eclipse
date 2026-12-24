//! ELF loading of Zircon and Linux.
use crate::{error::*, vm::*};
use alloc::sync::Arc;
use alloc::vec;
use core::convert::TryFrom;
#[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
use xmas_elf::program::ProgramHeader;
use xmas_elf::{
    header::{Class, Machine},
    program::{Flags, SegmentData, Type},
    sections::{SectionData, SectionHeader, ShType, SHN_LORESERVE},
    symbol_table::{DynEntry64, Entry},
    ElfFile,
};

/// Magic bytes every ELF file starts with.
const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
/// `EI_CLASS` for a 32-bit image.
const ELF_CLASS32: u8 = 1;
/// `EI_CLASS` for a 64-bit image.
const ELF_CLASS64: u8 = 2;
/// `EI_DATA` for two's complement little-endian.
const ELF_DATA_LSB: u8 = 1;
/// `SHT_NOBITS`: a section that occupies no space in the file (`.bss`), so its
/// `sh_offset` says nothing about where its bytes are.
const SHT_NOBITS: u64 = 8;

/// Read a little-endian integer of `width` bytes at `at`.
///
/// The caller has already established that `at + width` is inside `data`.
fn read_le(data: &[u8], at: usize, width: usize) -> u64 {
    let mut value = 0u64;
    for i in (0..width).rev() {
        value = (value << 8) | data[at + i] as u64;
    }
    value
}

/// Where each class puts the fields this check reads, and how big one table
/// entry is. The ELF header is the one structure whose layout has to be known
/// by hand here: the parser cannot be asked where its tables are until it has
/// already sliced them out.
struct HeaderLayout {
    /// Size of the ELF header, which `parse_header` slices whole.
    header_size: usize,
    /// Width of an offset field (`e_phoff`, `p_offset`, ...).
    offset_width: usize,
    /// Offset of `e_phoff`; `e_shoff` follows one offset-width later.
    ph_offset_at: usize,
    /// Offset of `e_phentsize`; `e_phnum`, `e_shentsize` and `e_shnum` are the
    /// three `u16` that follow it.
    ph_entry_size_at: usize,
    /// Size of one program header entry.
    ph_entry_size: u64,
    /// Size of one section header entry.
    sh_entry_size: u64,
    /// Alignment every header struct of this class needs.
    ///
    /// `xmas_elf` reads each one with `zero::read`, which casts the file's own
    /// bytes to a `#[repr(C)]` struct and builds a `&T` from the result. Every
    /// field of those structs is at most one offset wide, so the alignment the
    /// reference needs is the offset width.
    entry_align: usize,
    /// Offsets of `p_offset` and `p_filesz` inside a program header.
    segment_fields: (usize, usize),
    /// Offsets of `sh_type`, `sh_offset` and `sh_size` inside a section header.
    section_fields: (usize, usize, usize),
}

impl HeaderLayout {
    /// The layout `EI_CLASS` names, or `None` when it names no class this
    /// parser knows.
    fn of_class(class: u8) -> Option<Self> {
        match class {
            ELF_CLASS32 => Some(Self {
                header_size: 52,
                offset_width: 4,
                ph_offset_at: 28,
                ph_entry_size_at: 42,
                ph_entry_size: 32,
                sh_entry_size: 40,
                entry_align: 4,
                segment_fields: (4, 16),
                section_fields: (4, 16, 20),
            }),
            ELF_CLASS64 => Some(Self {
                header_size: 64,
                offset_width: 8,
                ph_offset_at: 32,
                ph_entry_size_at: 54,
                ph_entry_size: 56,
                sh_entry_size: 64,
                entry_align: 8,
                segment_fields: (8, 32),
                section_fields: (4, 24, 32),
            }),
            _ => None,
        }
    }
}

/// Check that every byte range `xmas_elf` will slice out of `data` lies inside
/// it, and reject the file when any does not.
///
/// `xmas_elf::ElfFile::new` looks at the first 16 bytes and then trusts the
/// rest. `parse_header` goes on to slice `data[16..64]` for a 64-bit image
/// without consulting the length again; `parse_program_header` and
/// `parse_section_header` index the file at `e_phoff` and `e_shoff` with no
/// bounds check at all; and `ProgramHeader::raw_data`, which every `get_data`
/// goes through, slices `p_offset .. p_offset + p_filesz`. Each of those is a
/// plain slice index, so a malformed file panics the parser -- and `execve`
/// hands it whatever bytes the calling process named, which makes a kernel
/// panic something any unprivileged program can ask for with a 20-byte file.
///
/// Linux answers the same files with `ENOEXEC`: `fs/binfmt_elf.c` checks
/// `e_phentsize`, `e_phnum` and the extent of the program header table before
/// reading a single entry. So does this. Call it before `ElfFile::new` on any
/// data that came from userspace.
///
/// Fitting inside the file is not the whole of it. Every header the parser
/// hands back is a `#[repr(C)]` struct mapped straight onto the file's bytes,
/// so each one also has to START at an address that struct can live at --
/// `zero::read` builds the reference without checking, and a misaligned `&T`
/// is undefined behaviour whatever the machine makes of the loads. Linux never
/// meets this: it copies the tables into a buffer of its own
/// (`elf_read`/`kmalloc`) instead of casting in place, so the requirement is
/// this loader's own. It is the check [`section_data`] already makes for a
/// section's CONTENTS, asked of the tables the parser slices first.
pub fn check_elf_bounds(data: &[u8]) -> ZxResult {
    check_elf_bounds_in(data, data.len())
}

/// [`check_elf_bounds`] of the first bytes of a `file_len`-byte file: the
/// header tables must lie in `data`, the segments only in the file. For a
/// loader that parses the headers alone and maps the segments from the file
/// itself (`execve` from the page cache), and that slices no segment out of
/// `data` it has not made sure `data` holds.
pub fn check_elf_bounds_in(data: &[u8], file_len: usize) -> ZxResult {
    // Not an ELF at all: the same error `ElfFile::new` would have given, so a
    // shell script or a JPEG still fails the way it always did.
    if data.len() < ELF_MAGIC.len() || data[..ELF_MAGIC.len()] != ELF_MAGIC {
        return Err(ZxError::INVALID_ARGS);
    }
    if data.len() <= ELF_DATA_AT {
        return Err(ZxError::INVALID_ARGS);
    }
    // The parser maps its header structs straight onto the bytes, so it reads
    // every field in the host's byte order. A big-endian image would be read
    // as garbage, lengths included.
    if data[ELF_DATA_AT] != ELF_DATA_LSB {
        return Err(ZxError::INVALID_ARGS);
    }
    let layout = HeaderLayout::of_class(data[ELF_CLASS_AT]).ok_or(ZxError::INVALID_ARGS)?;
    if data.len() < layout.header_size {
        return Err(ZxError::INVALID_ARGS);
    }
    let segments_len = file_len.max(data.len()) as u64;
    let file_len = data.len() as u64;

    // Where the image sits decides every address below, and `parse_header`
    // reads the header's own second half as a `HeaderPt2_<P>` at `base + 16`
    // -- aligned exactly when the image is, since 16 is a multiple of both
    // widths. Nothing in this function's signature promises an aligned slice,
    // and a `Vec<u8>` asks its allocator for an alignment of one.
    let base = data.as_ptr() as usize;
    check_aligned(base, layout.entry_align)?;

    // The two tables themselves, then every entry of each.
    let ph_table = TableExtent::read(data, &layout, 0)?;
    let sh_table = TableExtent::read(data, &layout, 1)?;
    check_table_fits(&ph_table, layout.ph_entry_size, file_len)?;
    check_table_fits(&sh_table, layout.sh_entry_size, file_len)?;

    let (p_offset_at, p_filesz_at) = layout.segment_fields;
    for entry in ph_table.entries() {
        // Per entry rather than per table: the stride is `e_phentsize`, a
        // number the file chooses, so a table at an aligned offset with an
        // odd stride leaves entry 0 where it belongs and every entry after
        // it one byte out.
        check_aligned(base.wrapping_add(entry), layout.entry_align)?;
        let offset = read_le(data, entry + p_offset_at, layout.offset_width);
        let file_size = read_le(data, entry + p_filesz_at, layout.offset_width);
        check_range_fits(offset, file_size, segments_len)?;
    }

    // `e_shstrndx` is not checked here. It is an index rather than an extent,
    // and the only file it could be measured against a table for is one that
    // has a table -- which is not the file that panicked. See
    // [`section_count`], which is where every section index is bounded now.

    let (sh_type_at, sh_offset_at, sh_size_at) = layout.section_fields;
    for entry in sh_table.entries() {
        check_aligned(base.wrapping_add(entry), layout.entry_align)?;
        // `.bss` and friends are declared in the file but not stored in it, so
        // NEITHER their size NOR their offset says anything about it. The Go
        // linker is the one that makes this matter: it gives `.noptrbss` a
        // file offset past the end of the image (1573024 in a 1441976-byte
        // binary), which is legal -- a `SHT_NOBITS` section has no bytes to
        // locate -- and which Linux never looks at, because `execve` reads
        // program headers and ignores the section table outright. Requiring
        // the offset to be inside the file refused every static Go binary with
        // `elf: cannot parse ...: INVALID_ARGS`.
        //
        // Nothing in this kernel slices by `sh_offset` without a bound of its
        // own: `section_bytes` returns `&[]` for `SHT_NOBITS` before it looks
        // at the offset, and `section_data` hands a section to the parser only
        // once its type is the one asked for. So this check was the belt on
        // top of the braces, and the belt was the wrong size.
        if read_le(data, entry + sh_type_at, 4) == SHT_NOBITS {
            continue;
        }
        let offset = read_le(data, entry + sh_offset_at, layout.offset_width);
        let size = read_le(data, entry + sh_size_at, layout.offset_width);
        check_range_fits(offset, size, file_len)?;
    }
    Ok(())
}

/// Parse `data` into an [`ElfFile`], having first checked that every range the
/// parser will slice out of it exists.
///
/// This is the constructor to use for any image that came from userspace.
/// `ElfFile::new` on its own reads sixteen bytes and trusts the rest, so
/// calling it directly and remembering to bound the data first is a thing to
/// get wrong once; there is nothing to forget here.
pub fn parse_checked_elf(data: &[u8]) -> ZxResult<ElfFile<'_>> {
    parse_checked_elf_in(data, data.len())
}

/// [`parse_checked_elf`] of the head of a `file_len`-byte file: see
/// [`check_elf_bounds_in`].
pub fn parse_checked_elf_in(data: &[u8], file_len: usize) -> ZxResult<ElfFile<'_>> {
    check_elf_bounds_in(data, file_len)?;
    ElfFile::new(data).map_err(|e| {
        warn!("elf: not a valid ELF image: {}", e);
        ZxError::INVALID_ARGS
    })
}

/// Byte offset of `EI_CLASS` in the ELF identification bytes.
const ELF_CLASS_AT: usize = 4;
/// Byte offset of `EI_DATA` in the ELF identification bytes.
const ELF_DATA_AT: usize = 5;

/// One of the two header tables, as the ELF header describes it.
struct TableExtent {
    /// `e_phoff` / `e_shoff`.
    offset: u64,
    /// `e_phentsize` / `e_shentsize`.
    entry_size: u64,
    /// `e_phnum` / `e_shnum`.
    count: u64,
}

impl TableExtent {
    /// Read the table's three header fields. `which` is 0 for the program
    /// header table and 1 for the section header table, which sit next to each
    /// other in both classes.
    fn read(data: &[u8], layout: &HeaderLayout, which: usize) -> ZxResult<Self> {
        let offset_at = layout.ph_offset_at + which * layout.offset_width;
        let entry_size_at = layout.ph_entry_size_at + which * 4;
        Ok(Self {
            offset: read_le(data, offset_at, layout.offset_width),
            entry_size: read_le(data, entry_size_at, 2),
            count: read_le(data, entry_size_at + 2, 2),
        })
    }

    /// Byte offset of each entry, once the table is known to fit.
    fn entries(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.count).map(move |i| (self.offset + i * self.entry_size) as usize)
    }
}

/// Check that a header table fits in the file and that its entries are at
/// least as large as the struct the parser will read out of each one.
fn check_table_fits(table: &TableExtent, min_entry_size: u64, file_len: u64) -> ZxResult {
    if table.count == 0 {
        // No table; the iterator yields nothing and nothing is sliced.
        return Ok(());
    }
    if table.entry_size < min_entry_size {
        return Err(ZxError::INVALID_ARGS);
    }
    check_range_fits(table.offset, table.count * table.entry_size, file_len)
}

/// Check that a `#[repr(C)]` header struct may be built at `at`.
fn check_aligned(at: usize, align: usize) -> ZxResult {
    if at.is_multiple_of(align) {
        Ok(())
    } else {
        Err(ZxError::INVALID_ARGS)
    }
}

/// Check that `offset .. offset + size` lies inside a file of `file_len`
/// bytes, without letting the sum wrap first.
fn check_range_fits(offset: u64, size: u64, file_len: u64) -> ZxResult {
    let end = offset.checked_add(size).ok_or(ZxError::INVALID_ARGS)?;
    if end > file_len {
        return Err(ZxError::INVALID_ARGS);
    }
    Ok(())
}

/// Extensional ELF loading methods for `VmAddressRegion`.
pub trait VmarExt {
    /// Create `VMObject` from all LOAD segments of `elf` and map them to this VMAR.
    /// Return the first `VMObject`.
    fn load_from_elf(&self, elf: &ElfFile) -> ZxResult<Arc<VmObject>>;
    /// Map LOAD segments by borrowing pages from a shared image VMO (no per-exec
    /// byte copy). Falls back to a private copy when a segment cannot borrow.
    fn load_from_elf_image(&self, elf: &ElfFile, image: &Arc<VmObject>) -> ZxResult<Arc<VmObject>>;
    /// [`load_from_elf_image`](Self::load_from_elf_image), and with `lazy` the
    /// borrowed segments are mapped without touching a page: each is read
    /// from `image` on the fault that first needs it, as Linux maps a
    /// program. `elf` may then be the headers alone (see
    /// [`parse_checked_elf_in`]): a segment that must be copied is read from
    /// `image`.
    fn load_from_elf_image_ext(
        &self,
        elf: &ElfFile,
        image: &Arc<VmObject>,
        lazy: bool,
    ) -> ZxResult<Arc<VmObject>>;
    /// Same as `load_from_elf`, but the `vmo` is an existing one instead of a lot of new ones.
    fn map_from_elf(&self, elf: &ElfFile, vmo: Arc<VmObject>) -> ZxResult;
}

impl VmarExt for VmAddressRegion {
    fn load_from_elf(&self, elf: &ElfFile) -> ZxResult<Arc<VmObject>> {
        #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
        {
            return self.load_from_elf_with_host_pages(elf);
        }

        #[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
        {
            let mut first_vmo = None;
            for ph in elf.program_iter() {
                // A `p_type` outside the handful of values `xmas_elf` knows
                // makes `get_type` an `Err`, and unwrapping it panicked the
                // kernel on a one-byte edit. Linux's own loader switches on
                // `p_type` and ignores what it does not recognise.
                if ph.get_type() != Ok(Type::Load) {
                    continue;
                }
                let vmo = make_vmo(elf, ph)?;
                let offset = ph.virtual_addr() as usize / PAGE_SIZE * PAGE_SIZE;
                let flags = ph.flags().to_mmu_flags();
                trace!("ph:{:#x?}, offset:{:#x?}, flags:{:#x?}", ph, offset, flags);
                //映射vmo物理内存块到 VMAR
                self.map_at(offset, vmo.clone(), 0, vmo.len(), flags)?;
                debug!("Map [{:x}, {:x})", offset, offset + vmo.len());
                first_vmo.get_or_insert(vmo);
            }
            // An ELF with no LOAD segment maps nothing, so there is no first
            // VMO to hand back; unwrapping the `None` panicked the kernel.
            first_vmo.ok_or(ZxError::INVALID_ARGS)
        }
    }

    fn load_from_elf_image(&self, elf: &ElfFile, image: &Arc<VmObject>) -> ZxResult<Arc<VmObject>> {
        self.load_from_elf_image_ext(elf, image, false)
    }

    fn load_from_elf_image_ext(
        &self,
        elf: &ElfFile,
        image: &Arc<VmObject>,
        lazy: bool,
    ) -> ZxResult<Arc<VmObject>> {
        #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
        {
            let _ = (image, lazy);
            return self.load_from_elf_with_host_pages(elf);
        }

        #[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
        {
            let mut first_vmo = None;
            for ph in elf.program_iter() {
                if ph.get_type() != Ok(Type::Load) {
                    continue;
                }
                let (vmo, borrowed) = make_vmo_from_image(elf, image, ph)?;
                let offset = ph.virtual_addr() as usize / PAGE_SIZE * PAGE_SIZE;
                let flags = ph.flags().to_mmu_flags();
                trace!(
                    "ph:{:#x?} borrow-map offset:{:#x?} flags:{:#x?}",
                    ph,
                    offset,
                    flags
                );
                // Mapping a borrowed segment eagerly commits every page of
                // it, which for a page-cache image reads the whole segment
                // from the file before the program starts.
                let map_range = !(lazy && borrowed);
                self.map_ext(
                    Some(offset),
                    vmo.clone(),
                    0,
                    vmo.len(),
                    MMUFlags::RXW,
                    flags,
                    false,
                    map_range,
                    false,
                )?;
                first_vmo.get_or_insert(vmo);
            }
            first_vmo.ok_or(ZxError::INVALID_ARGS)
        }
    }

    fn map_from_elf(&self, elf: &ElfFile, vmo: Arc<VmObject>) -> ZxResult {
        for ph in elf.program_iter() {
            if ph.get_type() != Ok(Type::Load) {
                continue;
            }
            let offset = ph.virtual_addr() as usize;
            let flags = ph.flags().to_mmu_flags();
            let vmo_offset = pages(ph.physical_addr() as usize) * PAGE_SIZE;
            let len = pages(ph.mem_size() as usize) * PAGE_SIZE;
            self.map_at(offset, vmo.clone(), vmo_offset, len, flags)?;
        }
        Ok(())
    }
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
trait HostPageElfExt {
    fn load_from_elf_with_host_pages(&self, elf: &ElfFile) -> ZxResult<Arc<VmObject>>;
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
impl HostPageElfExt for VmAddressRegion {
    fn load_from_elf_with_host_pages(&self, elf: &ElfFile) -> ZxResult<Arc<VmObject>> {
        // Fuchsia AArch64 ELF files use 4 KiB-aligned PT_LOAD boundaries, but
        // Apple Silicon only permits mmap at 16 KiB granularity.  Adjacent ELF
        // segments can consequently occupy the same host page.  Back the full
        // image with one VMO and map each run of host pages once, with the union
        // of all segment permissions that touch it.
        let size = elf.load_segment_size();
        let vmo = VmObject::new_paged(pages(size));
        let mut page_flags = vec![MMUFlags::empty(); pages(size)];

        for ph in elf.program_iter() {
            if ph.get_type() != Ok(Type::Load) {
                continue;
            }
            let data = match ph.get_data(elf).map_err(|_| ZxError::INVALID_ARGS)? {
                SegmentData::Undefined(data) => data,
                _ => return Err(ZxError::INVALID_ARGS),
            };
            let start = ph.virtual_addr() as usize;
            vmo.write(start, data)?;

            let first_page = start / PAGE_SIZE;
            let end_page = pages(start + ph.mem_size() as usize);
            let flags = ph.flags().to_mmu_flags();
            for page in &mut page_flags[first_page..end_page] {
                *page |= flags;
            }
        }

        let mut start_page = 0;
        while start_page < page_flags.len() {
            let flags = page_flags[start_page];
            let mut end_page = start_page + 1;
            while end_page < page_flags.len() && page_flags[end_page] == flags {
                end_page += 1;
            }
            if !flags.is_empty() {
                let offset = start_page * PAGE_SIZE;
                self.map_at(
                    offset,
                    vmo.clone(),
                    offset,
                    (end_page - start_page) * PAGE_SIZE,
                    flags,
                )?;
            }
            start_page = end_page;
        }
        Ok(vmo)
    }
}

trait FlagsExt {
    fn to_mmu_flags(&self) -> MMUFlags;
}

impl FlagsExt for Flags {
    fn to_mmu_flags(&self) -> MMUFlags {
        let mut flags = MMUFlags::USER;
        if self.is_read() {
            flags.insert(MMUFlags::READ);
        }
        if self.is_write() {
            flags.insert(MMUFlags::WRITE);
        }
        if self.is_execute() {
            flags.insert(MMUFlags::EXECUTE);
        }
        flags
    }
}

#[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
/// Build the VMO backing one LOAD segment.
///
/// `load_from_elf` is the only caller and it has already filtered the segment
/// type, so there is no type check here: an `assert_eq!` on it used to stand
/// in this line, unreachable, next to the arithmetic that could actually be
/// reached with a hostile value.
fn make_vmo(elf: &ElfFile, ph: ProgramHeader) -> ZxResult<Arc<VmObject>> {
    let page_offset = ph.virtual_addr() as usize % PAGE_SIZE;
    // (VirtAddr余数 + MemSiz)的pages
    //
    // `mem_size` is a `u64` straight out of the file. `pages()` rounds up with
    // a `wrapping_add`, so a size near the top of the range used to come back
    // as a handful of pages -- a VMO far too small for the data about to be
    // written into it -- instead of failing.
    let pages = segment_pages(ph.mem_size(), page_offset)?;
    trace!(
        "VmObject new pages: {:#x}, virtual_addr: {:#x}",
        pages,
        page_offset
    );
    let vmo = VmObject::new_paged(pages);
    let data = match ph.get_data(elf).map_err(|_| ZxError::INVALID_ARGS)? {
        SegmentData::Undefined(data) => data,
        _ => return Err(ZxError::INVALID_ARGS),
    };
    //调用 VMObjectTrait.write, 分配物理内存，后写入程序数据
    vmo.write(page_offset, data)?;
    Ok(vmo)
}

#[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
/// Map one LOAD segment by borrowing from the exec image VMO.
///
/// This is the hot path for `fork+exec` of large binaries (Firefox content
/// processes): the image is already in `ELF_VMO_CACHE`, and each **read-only**
/// LOAD becomes a `MAP_PRIVATE`-shaped borrower instead of a full byte copy.
/// Writable segments (`.data` / BSS) always take a private copy: borrowing
/// them left busybox (and other static musl binaries) with corrupt globals —
/// near-null faults like `READ @ 0x2a` with `rbx=2` — because the first write
/// path / BSS pad on a capped borrower did not match the eager `make_vmo`
/// semantics those programs rely on at startup.
///
/// Falls back to [`make_vmo`] for writable segments, misaligned headers, or
/// when the image cannot cover the file bytes.
///
/// The second half of the answer is whether the segment borrows from `image`
/// (`false`: a private copy, already filled).
fn make_vmo_from_image(
    elf: &ElfFile,
    image: &Arc<VmObject>,
    ph: ProgramHeader,
) -> ZxResult<(Arc<VmObject>, bool)> {
    // Writable LOADs must be private copies. Sharing the ELF cache through a
    // borrower for `.data` corrupted process state on the first exec after the
    // borrow path landed (busybox SIGSEGV @ 0x2a during eclipse-init bring-up).
    if ph.flags().is_write() {
        return Ok((copy_segment(elf, image, ph)?, false));
    }
    let page_offset = ph.virtual_addr() as usize % PAGE_SIZE;
    let pages = segment_pages(ph.mem_size(), page_offset)?;
    let file_off = ph.offset() as usize;
    // ELF: p_offset ≡ p_vaddr (mod PAGE_SIZE). Without that the file page
    // and the VA page do not line up and borrowing would map the wrong bytes.
    if file_off % PAGE_SIZE != page_offset {
        return Ok((copy_segment(elf, image, ph)?, false));
    }
    let base_offset = file_off - page_offset;
    let file_size = ph.file_size() as usize;
    // Pure BSS: nothing to borrow from the image.
    let visible = if file_size == 0 {
        0
    } else {
        page_offset.saturating_add(file_size)
    };
    let need = base_offset.saturating_add(visible);
    if visible > 0 && need > image.len() {
        return Ok((copy_segment(elf, image, ph)?, false));
    }
    let vmo = VmObject::new_paged_borrowing_capped(pages, image.clone(), base_offset, visible);
    // Bytes past `p_filesz` in the last file page must be zero (Linux
    // `padzero`); the borrower otherwise exposes whatever follows in the
    // image. One partial page at most.
    if visible > 0 && !visible.is_multiple_of(PAGE_SIZE) {
        let page_end = visible.div_ceil(PAGE_SIZE) * PAGE_SIZE;
        let page_end = page_end.min(pages * PAGE_SIZE);
        if page_end > visible {
            vmo.zero(visible, page_end - visible)?;
        }
    }
    Ok((vmo, true))
}

#[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
/// A private copy of one LOAD segment: [`make_vmo`] when `elf` holds its
/// bytes, and otherwise -- `elf` is the headers alone -- read from `image`,
/// which is the whole file.
fn copy_segment(
    elf: &ElfFile,
    image: &Arc<VmObject>,
    ph: ProgramHeader,
) -> ZxResult<Arc<VmObject>> {
    let file_off = ph.offset() as usize;
    let file_size = ph.file_size() as usize;
    let end = file_off
        .checked_add(file_size)
        .ok_or(ZxError::INVALID_ARGS)?;
    if end <= elf.input.len() {
        return make_vmo(elf, ph);
    }
    if end > image.len() {
        return Err(ZxError::INVALID_ARGS);
    }
    let page_offset = ph.virtual_addr() as usize % PAGE_SIZE;
    let vmo = VmObject::new_paged(segment_pages(ph.mem_size(), page_offset)?);
    let mut buf = vec![0u8; file_size.min(64 * 1024)];
    let mut done = 0;
    while done < file_size {
        let n = (file_size - done).min(buf.len());
        image.read(file_off + done, &mut buf[..n])?;
        vmo.write(page_offset + done, &buf[..n])?;
        done += n;
    }
    Ok(vmo)
}

/// Pages a LOAD segment needs, counting the part of its first page that sits
/// below `virtual_addr`.
///
/// `mem_size` is a `u64` the file chose, so it is bounded here rather than
/// handed to `pages()`, which rounds up with a `wrapping_add`. The bound is
/// the user address space itself, which is what Linux checks too
/// (`p_memsz > TASK_SIZE` is `EINVAL` in `load_elf_binary`): a segment that
/// could not be mapped whatever else is in the way is not worth allocating a
/// VMO for, and every size that passes rounds up without wrapping.
///
/// Public so the loader's tests can measure it directly: it is reached in
/// anger only through `load_from_elf`, and there every way of getting it
/// wrong comes back as the same `INVALID_ARGS` from a later step.
pub fn segment_pages(mem_size: u64, page_offset: usize) -> ZxResult<usize> {
    let bytes = mem_size
        .checked_add(page_offset as u64)
        .filter(|&bytes| bytes <= USER_ASPACE_SIZE)
        .ok_or(ZxError::INVALID_ARGS)?;
    Ok(pages(bytes as usize))
}

/// Pages an image must span for a LOAD segment that ends at
/// `virtual_addr + mem_size`, saturating rather than wrapping.
///
/// Both fields come from the file. A sum that does not fit is reported as the
/// largest page count there is, which the caller's allocation then refuses --
/// the old unchecked add wrapped to a small number and the allocation
/// succeeded, leaving the image mapped into a region far too short for it.
///
/// Public for the same reason as [`segment_pages`].
pub fn segment_end_pages(virtual_addr: u64, mem_size: u64) -> usize {
    let end = virtual_addr.saturating_add(mem_size);
    let end = usize::try_from(end).unwrap_or(usize::MAX);
    // `usize::MAX` rounds up to `usize::MAX / PAGE_SIZE + 1` pages, which is
    // exactly the count whose byte size overflows: saturate there instead.
    end.checked_add(PAGE_SIZE - 1)
        .map_or(usize::MAX / PAGE_SIZE, |rounded| rounded / PAGE_SIZE)
}

/// The bytes section `sh` stores in the file, or nothing when it stores none
/// that are there.
///
/// `SectionHeader::raw_data` unwraps `get_type()` -- an `Err` for any
/// `sh_type` the parser does not know -- asserts the section is not
/// `SHT_NULL`, and then slices the file with an unchecked add. This does none
/// of that.
fn section_bytes<'a>(elf: &ElfFile<'a>, sh: &SectionHeader) -> &'a [u8] {
    // A section that stores no bytes in the file has none to hand back,
    // whatever its `sh_offset` and `sh_size` say. Its size is also the one
    // `check_elf_bounds` cannot bound -- it describes memory, not the file --
    // so leaving this to the slice below would put the only guard on a number
    // nothing has checked.
    if sh.get_type() == Ok(ShType::NoBits) {
        return &[];
    }
    let start = sh.offset() as usize;
    let end = start.saturating_add(sh.size() as usize);
    // Every other section is bounded by `check_elf_bounds`, so this slice
    // exists; the fallback is there because nothing in the type system says so.
    elf.input.get(start..end).unwrap_or(&[])
}

/// The nul-terminated name at `offset` in a string table.
///
/// Public so the loader's tests can reach it: it is the one place in this file
/// whose whole job is to be the bounded version of something that panics, and
/// through its callers every failure looks like a section that was not found.
///
/// Every name lookup in `xmas_elf` goes through `zero::read_str`, which panics
/// twice over: `"No null byte in input"` when the table does not terminate,
/// and `"Non-utf8 string"` when the bytes are not UTF-8. Both are bytes the
/// file chose, so both were a kernel panic reachable from `execve`. Neither
/// can be checked from outside, because the check is what the panic replaces:
/// the scan has to be the bounded one.
pub fn str_at(table: &[u8], offset: u32) -> Option<&str> {
    let rest = table.get(offset as usize..)?;
    let len = rest.iter().position(|&b| b == 0)?;
    core::str::from_utf8(&rest[..len]).ok()
}

/// How many sections of `elf` can be read at all.
///
/// `e_shnum` is a `u16` the file chooses, but `SHN_LORESERVE` and everything
/// above it are escape values rather than section indices, so a table holds at
/// most that many however large the count says it is.
///
/// `ElfFile::section_header` knows neither bound. It `assert!`s on a reserved
/// index, and below one it slices `e_shoff + index * e_shentsize` out of the
/// file with no bounds check at all -- `e_shnum` included, so an index the
/// table does not contain is read exactly as if it did.
///
/// Neither is something [`check_elf_bounds`] can bound. It measures the table
/// by walking its entries, and the file that panicked is the one with no
/// entries to walk: with `e_shnum == 0` there is nothing to measure `e_shoff`
/// and `e_shentsize` against, and a 64-byte image whose `e_shentsize` is
/// `0xffff` was a kernel panic from `execve`. So the bound lives here, at the
/// read, where it holds for every file whether or not it was checked first.
fn section_count(elf: &ElfFile) -> u16 {
    elf.header.pt2.sh_count().min(SHN_LORESERVE)
}

/// The section at `index`, or nothing when the file has no such section.
fn section_at<'a>(elf: &ElfFile<'a>, index: u16) -> Option<SectionHeader<'a>> {
    if index >= section_count(elf) {
        return None;
    }
    elf.section_header(index).ok()
}

/// Every section of `elf`, stopping where the parser would `assert!` instead.
fn sections<'b, 'a>(elf: &'b ElfFile<'a>) -> impl Iterator<Item = SectionHeader<'a>> + 'b {
    (0..section_count(elf)).filter_map(move |index| elf.section_header(index).ok())
}

/// The section header table's own string table, which holds section names.
fn section_names<'a>(elf: &ElfFile<'a>) -> &'a [u8] {
    match section_at(elf, elf.header.pt2.sh_str_index()) {
        Some(names) => section_bytes(elf, &names),
        None => &[],
    }
}

/// Find a section by name, without going through [`str_at`]'s panicking
/// counterpart in the parser.
fn find_section<'a>(elf: &ElfFile<'a>, name: &str) -> Option<SectionHeader<'a>> {
    let names = section_names(elf);
    sections(elf).find(|sh| str_at(names, sh.name()) == Some(name))
}

/// Size and file alignment of one entry of a section `xmas_elf` hands back as
/// a slice, for the types this loader asks for.
///
/// The alignment is a property of where the section sits in the file, not just
/// of the struct: `zero::read_array` builds the slice with
/// `slice::from_raw_parts` straight off the section's bytes, and every entry
/// type here carries fields as wide as the class. A real linker gives these
/// sections an `sh_addralign` to match, but `sh_offset` is a number the file
/// chooses and nothing makes it honour it.
fn section_entry_layout(elf: &ElfFile, ty: ShType) -> Option<(usize, usize)> {
    let is_64 = matches!(elf.header.pt1.class(), Class::SixtyFour);
    let align = if is_64 { 8 } else { 4 };
    let size = match ty {
        ShType::SymTab | ShType::DynSym => {
            if is_64 {
                24
            } else {
                16
            }
        }
        ShType::Rela => {
            if is_64 {
                24
            } else {
                12
            }
        }
        ShType::Rel => {
            if is_64 {
                16
            } else {
                8
            }
        }
        _ => return None,
    };
    Some((size, align))
}

/// A section's contents, as the type the caller asked for.
///
/// Three checks the parser leaves out. It dispatches on `sh_type` alone, so
/// asking it for `.dynsym` and being handed a note section, or a group, or a
/// 32-bit note it answers with `unimplemented!()`, is a matter of what the
/// file says; naming the expected type here means only the types this loader
/// understands are ever parsed.
///
/// The other two are what `zero::read_array` needs to build the slice and does
/// not check. It ASSERTS that the section divides exactly into entries -- a
/// `.dynsym` one byte short of a whole symbol panicked the kernel -- and it
/// then calls `slice::from_raw_parts` on the section's first byte, where a
/// misaligned address is undefined behaviour however whole the entries are.
/// That one is worse than the panic beside it: the debug build's precondition
/// check for it does not unwind, so the machine aborts where a kernel cannot
/// even report what happened. The address is the image's own plus the offset
/// the file chose, so both go into the check.
fn section_data<'a>(
    elf: &ElfFile<'a>,
    sh: &SectionHeader<'a>,
    expected: ShType,
) -> Option<SectionData<'a>> {
    if sh.get_type() != Ok(expected) {
        return None;
    }
    if let Some((entry_size, align)) = section_entry_layout(elf, expected) {
        if !(sh.size() as usize).is_multiple_of(entry_size) {
            warn!(
                "elf: section of {} bytes does not divide into {}-byte entries",
                sh.size(),
                entry_size
            );
            return None;
        }
        let at = (elf.input.as_ptr() as usize).wrapping_add(sh.offset() as usize);
        if !at.is_multiple_of(align) {
            warn!(
                "elf: section at offset {:#x} is not aligned to {} bytes",
                sh.offset(),
                align
            );
            return None;
        }
    }
    sh.get_data(elf).ok()
}

/// Extensional ELF loading methods for `ElfFile`.
pub trait ElfExt {
    /// Get total size of all LOAD segments.
    fn load_segment_size(&self) -> usize;
    /// Get address of the given `symbol`.
    fn get_symbol_address(&self, symbol: &str) -> Option<u64>;
    /// Get the program interpreter path name.
    fn get_interpreter(&self) -> Result<&str, &str>;
    /// Get address of elf phdr
    fn get_phdr_vaddr(&self) -> Option<u64>;
    /// Get the symbol table for dynamic linking (.dynsym section).
    fn dynsym(&self) -> Result<&[DynEntry64], &'static str>;
    /// Relocate according to the dynamic relocation section (.rel.dyn section).
    ///
    /// `scratch_vmar` is where an `R_X86_64_IRELATIVE` entry (if any) borrows a
    /// throwaway page for its resolver's stack. It must NOT be `vmar` itself
    /// when `vmar` is a tightly-packed sub-region (as both call sites' interp/
    /// image VMARs are, sized to their LOAD segments with zero spare room) —
    /// pass the PARENT address space, which still has free space to carve a
    /// page from. Unused (and fine to pass the same VMAR) on any binary with no
    /// IRELATIVE relocations, i.e. every non-glibc / non-dynamically-linked one.
    fn relocate(
        &self,
        vmar: Arc<VmAddressRegion>,
        scratch_vmar: &Arc<VmAddressRegion>,
    ) -> Result<(), &'static str>;
}

/// The ELF relocation types this loader applies, spelled and numbered as
/// `elf/elf.h` spells and numbers them.
///
/// They used to be declared inside `relocate`'s body, where no test could
/// name them -- and only the three x86_64 types the tests build images for
/// were pinned at all, by accident, through the write each one makes. The
/// other seven are numbers nothing here can check by running anything: a
/// wrong `R_AARCH64_RELATIVE` would relocate every PIE binary on aarch64 to
/// the wrong address, and this host cannot boot aarch64.
///
/// Symbol-resolving types, which write `S + A`. `R_X86_64_64` is a direct
/// 64-bit write, the `GLOB_DAT` pair create a GOT entry and the `JUMP_SLOT`
/// pair a PLT entry.
const R_X86_64_64: u32 = 1;
/// See [`R_X86_64_64`].
const R_X86_64_GLOB_DAT: u32 = 6;
/// See [`R_X86_64_64`].
const R_X86_64_JUMP_SLOT: u32 = 7;
/// See [`R_X86_64_64`].
const R_RISCV_64: u32 = 2;
/// See [`R_X86_64_64`]: the riscv64 PLT entry (`S`).
const R_RISCV_JUMP_SLOT: u32 = 5;
/// See [`R_X86_64_64`]: the aarch64 direct 64-bit write (`S + A`), what
/// `ld.so` and `libc.so` carry for pointers to preemptible symbols. 0x101.
const R_AARCH64_ABS64: u32 = 257;
/// See [`R_X86_64_64`]. 0x401, written in decimal because decimal is the base
/// `elf.h` writes the aarch64 block in.
const R_AARCH64_GLOB_DAT: u32 = 1025;
/// See [`R_AARCH64_GLOB_DAT`]. 0x402.
const R_AARCH64_JUMP_SLOT: u32 = 1026;

/// Base-relative types, which write `B + A`: the load base plus the addend,
/// with no symbol involved. Nearly every entry of a PIE binary's `.rela.dyn`
/// is one of these, so an arch missing from this set does not fail loudly --
/// it loads a binary whose every internal pointer is left unrelocated.
const R_X86_64_RELATIVE: u32 = 8;
/// See [`R_X86_64_RELATIVE`].
const R_RISCV_RELATIVE: u32 = 3;
/// See [`R_X86_64_RELATIVE`]. 0x403.
const R_AARCH64_RELATIVE: u32 = 1027;

/// `R_X86_64_IRELATIVE`: the value to write is not a fixed address but the
/// RETURN VALUE of calling a resolver function at `base + addend` (an IFUNC).
///
/// glibc's own dynamic linker (`ld-linux-x86-64.so.2`) uses CPU-feature
/// dispatched routines (optimized memcpy/memset/strlen etc.) even internally,
/// so a real glibc interpreter's `.rela.plt` legitimately carries these.
/// Collected and resolved in a batch after the main relocation loop (see
/// `resolve_irelative_x86_64`), because resolving one requires actually
/// EXECUTING the resolver, which the per-entry loop has no business doing
/// mid-scan. Only the x86_64 trap plumbing to do that exists, so on every
/// other arch the type is classified and then skipped.
const R_X86_64_IRELATIVE: u32 = 37;

/// What `relocate` must do with one relocation type. The three it applies are
/// not variations on one another: each writes a different value, so a type
/// classified into the wrong one writes a plausible word to a real address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RelocKind {
    /// Write `S + A`: the symbol's address plus the addend.
    Symbol,
    /// Write `B + A`: the load base plus the addend.
    BaseRelative,
    /// Call a resolver at `B + A` and write what it returns.
    Irelative,
    /// Not a type this loader applies. Logged and skipped, never a panic: one
    /// user program must not be able to take the kernel down.
    Unknown,
}

/// `EM_RISCV`, which `xmas_elf` has no name for.
const EM_RISCV: u16 = 243;

/// Classify one relocation type of an image for `machine` (its `e_machine`).
///
/// Relocation types are processor-specific (ELF gABI): the number alone means
/// nothing. This used to match the number across all three machines at once,
/// so on x86_64 type 2 (`R_X86_64_PC32`, a 32-bit PC-relative field) was taken
/// for `R_RISCV_64` and got an absolute 64-bit word written over it, 3
/// (`R_X86_64_GOT32`) for `R_RISCV_RELATIVE`, and aarch64's `R_AARCH64_ABS64`
/// (257) was skipped as unknown, leaving those pointers unrelocated.
///
/// Not `cfg`-gated on the loader's own arch: an aarch64 or riscv64 image is
/// classified the same whatever the loader runs on, and a host test reaches
/// every arm.
#[inline]
fn reloc_kind(machine: Machine, ty: u32) -> RelocKind {
    match (machine, ty) {
        (Machine::X86_64, R_X86_64_64 | R_X86_64_GLOB_DAT | R_X86_64_JUMP_SLOT)
        | (Machine::Other(EM_RISCV), R_RISCV_64 | R_RISCV_JUMP_SLOT)
        | (Machine::AArch64, R_AARCH64_ABS64 | R_AARCH64_GLOB_DAT | R_AARCH64_JUMP_SLOT) => {
            RelocKind::Symbol
        }
        (Machine::X86_64, R_X86_64_RELATIVE)
        | (Machine::Other(EM_RISCV), R_RISCV_RELATIVE)
        | (Machine::AArch64, R_AARCH64_RELATIVE) => RelocKind::BaseRelative,
        (Machine::X86_64, R_X86_64_IRELATIVE) => RelocKind::Irelative,
        _ => RelocKind::Unknown,
    }
}

/// Where a relocation writes: `base + r_offset`, or nothing when that address
/// does not exist.
///
/// `r_offset` is a `u64` straight out of the file and `base` is wherever the
/// image was mapped, so their sum was an unchecked add reached once per
/// relocation entry. Every dynamically linked program takes this path, because
/// the loader relocates the ELF interpreter itself, and that one is mapped
/// after the main image -- at a base that is not zero, which is what it takes
/// for the add to overflow. In debug that panicked the kernel from `execve`;
/// in release it wrapped, and the wrapped address could still land inside a
/// real mapping of the same process, so the relocation quietly wrote a word
/// somewhere it was never meant to go. An address outside the address space is
/// something this loop already has an answer for.
fn reloc_addr(base: usize, offset: u64) -> Result<usize, &'static str> {
    usize::try_from(offset)
        .ok()
        .and_then(|offset| base.checked_add(offset))
        .ok_or("relocation target outside the address space")
}

impl ElfExt for ElfFile<'_> {
    fn load_segment_size(&self) -> usize {
        self.program_iter()
            .filter(|ph| ph.get_type() == Ok(Type::Load))
            // Both fields come from the file, so their sum is the loader's to
            // bound: it used to be an unchecked `u64` add, and `pages()` then
            // wrapped whatever came out of it.
            .map(|ph| segment_end_pages(ph.virtual_addr(), ph.mem_size()))
            .max()
            .unwrap_or(0)
            * PAGE_SIZE
    }

    fn get_symbol_address(&self, symbol: &str) -> Option<u64> {
        // Every section, asked for its contents whatever its type, used to run
        // through the parser's whole dispatch: a group section indexed
        // `data[0]` on an empty one, a 32-bit note reached an
        // `unimplemented!()`, and anything it hands back as a slice asserted
        // on the section's size. Only symbol tables are of any interest here.
        let names = find_section(self, ".strtab")
            .map(|strtab| section_bytes(self, &strtab))
            .unwrap_or(&[]);
        for section in sections(self) {
            if let Some(SectionData::SymbolTable64(entries)) =
                section_data(self, &section, ShType::SymTab)
            {
                for e in entries {
                    if str_at(names, e.name()) == Some(symbol) {
                        return Some(e.value());
                    }
                }
            }
        }
        None
    }

    fn get_interpreter(&self) -> Result<&str, &str> {
        let header = self
            .program_iter()
            .find(|ph| ph.get_type() == Ok(Type::Interp))
            .ok_or("no interp header")?;
        let data = match header.get_data(self)? {
            SegmentData::Undefined(data) => data,
            _ => return Err("bad interp"),
        };
        // An interpreter path with no terminator ran this scan off the end of
        // the segment and panicked the kernel.
        let len = data
            .iter()
            .position(|&b| b == 0)
            .ok_or("interp path is not nul-terminated")?;
        let path = core::str::from_utf8(&data[..len]).map_err(|_| "failed to convert to utf8")?;
        Ok(path)
    }

    /*
     * [ ERROR ] page fualt from user mode 0x40 READ
     */

    fn get_phdr_vaddr(&self) -> Option<u64> {
        if let Some(phdr) = self
            .program_iter()
            .find(|ph| ph.get_type() == Ok(Type::Phdr))
        {
            // if phdr exists in program header, use it
            Some(phdr.virtual_addr())
        } else if let Some(elf_addr) = self
            .program_iter()
            .find(|ph| ph.get_type() == Ok(Type::Load) && ph.offset() == 0)
        {
            // otherwise, check if elf is loaded from the beginning, then phdr can be inferred.
            //
            // Both halves come from the file, and this used to be an unchecked
            // `u64` add: a `PT_LOAD` at file offset 0 with a `p_vaddr` near the
            // top of the range panicked the kernel here, from `execve` on. An
            // address that does not exist is no phdr, which is a case this
            // already has: the loader leaves `AT_PHDR` out.
            let inferred = elf_addr
                .virtual_addr()
                .checked_add(self.header.pt2.ph_offset());
            if inferred.is_none() {
                warn!("elf: inferred phdr address does not fit, tls might not work");
            }
            inferred
        } else {
            warn!("elf: no phdr found, tls might not work");
            None
        }
    }

    fn dynsym(&self) -> Result<&[DynEntry64], &'static str> {
        let section = find_section(self, ".dynsym").ok_or(".dynsym not found")?;
        match section_data(self, &section, ShType::DynSym).ok_or("corrupted .dynsym")? {
            SectionData::DynSymbolTable64(dsym) => Ok(dsym),
            _ => Err("bad .dynsym"),
        }
    }

    #[allow(unsafe_code)]
    // `scratch_vmar` only feeds `resolve_irelative_x86_64`, which is gated to
    // x86_64 (IFUNC resolution means *executing* the resolver, and only the
    // x86_64 trap plumbing to do that exists). On every other arch the
    // parameter is genuinely unused, and the crate's `#[deny(warnings)]` turns
    // that into a build failure — aarch64 and riscv64 did not compile at all.
    // Scoped to those arches so the lint keeps its teeth on x86_64.
    #[cfg_attr(not(target_arch = "x86_64"), allow(unused_variables))]
    fn relocate(
        &self,
        vmar: Arc<VmAddressRegion>,
        scratch_vmar: &Arc<VmAddressRegion>,
    ) -> Result<(), &'static str> {
        // The types themselves, and which of the three things each one
        // asks for, are `reloc_kind` and the constants above it.
        #[cfg(target_arch = "x86_64")]
        let mut irelative: alloc::vec::Vec<(usize, usize)> = alloc::vec::Vec::new();

        let base = vmar.addr();
        let machine = self.header.pt2.machine().as_machine();
        // `.dynsym` may be absent for binaries that only carry RELATIVE
        // relocations; resolve it lazily so those still get applied.
        let dynsym = self.dynsym().ok();
        let mut found_any = false;

        // One-entry mapping cache. Relocation targets are heavily clustered
        // (GOT / PLT / .data.rel.ro live in one or two mappings), while
        // `Vmar::write_memory` re-resolves the mapping with a linear VMAR
        // scan on EVERY call — O(entries × mappings) per exec for a PIE
        // binary with thousands of R_*_RELATIVE entries.
        let mut cached: Option<Arc<VmMapping>> = None;
        let write_word = |cached: &mut Option<Arc<VmMapping>>,
                          addr: usize,
                          value: usize|
         -> Result<(), &'static str> {
            let bytes = value.to_ne_bytes();
            if let Some(map) = cached.as_ref() {
                if map
                    .write_memory_if_contains(addr, &bytes)
                    .map_err(|_| "Invalid Vmar")?
                {
                    return Ok(());
                }
            }
            let map = vmar.find_mapping(addr).ok_or("Invalid Vmar")?;
            if !map
                .write_memory_if_contains(addr, &bytes)
                .map_err(|_| "Invalid Vmar")?
            {
                // Boundary case (write straddles the mapping end): preserve the
                // old clamped-partial-write behaviour.
                vmar.write_memory(addr, &bytes)
                    .map_err(|_| "Invalid Vmar")?;
            }
            *cached = Some(map);
            Ok(())
        };

        // Apply both the general dynamic relocations (`.rela.dyn`) and the PLT
        // relocations (`.rela.plt`). The latter holds the JUMP_SLOT entries that
        // back the procedure linkage table; skipping it leaves call targets
        // pointing at unrelocated stubs (observed as a jump to a low address and
        // an Invalid Opcode #UD fault).
        // Names for the log line below, read the bounded way.
        let dynstr = find_section(self, ".dynstr")
            .map(|dynstr| section_bytes(self, &dynstr))
            .unwrap_or(&[]);
        for &sec_name in [".rela.dyn", ".rela.plt"].iter() {
            let section = match find_section(self, sec_name) {
                Some(section) => section,
                None => continue,
            };
            let entries = match section_data(self, &section, ShType::Rela) {
                Some(SectionData::Rela64(entries)) => entries,
                Some(_) => continue,
                None => return Err("corrupted relocation section"),
            };
            found_any = true;
            for entry in entries.iter() {
                match reloc_kind(machine, entry.get_type()) {
                    RelocKind::Symbol => {
                        let dynsym = match dynsym {
                            Some(dynsym) => dynsym,
                            None => {
                                warn!("relocate: symbol relocation but no .dynsym; skipping");
                                continue;
                            }
                        };
                        // The index is a `u32` the file chose, and indexing
                        // the slice with it panicked the kernel on any entry
                        // naming a symbol past the end of `.dynsym`.
                        let sym = match dynsym.get(entry.get_symbol_table_index() as usize) {
                            Some(sym) => sym,
                            None => {
                                warn!(
                                    "relocate: symbol index {} is outside .dynsym ({} entries)",
                                    entry.get_symbol_table_index(),
                                    dynsym.len()
                                );
                                continue;
                            }
                        };
                        // An undefined symbol (shndx == 0) is resolved later by the
                        // dynamic linker in user space (or is simply unavailable to
                        // the in-kernel loader). Skip it instead of panicking — a
                        // user binary must never be able to crash the kernel.
                        if sym.shndx() == 0 {
                            let name = str_at(dynstr, sym.name()).unwrap_or("<unknown>");
                            warn!("relocate: undefined symbol {:?}, skipping", name);
                            continue;
                        }
                        // `S + A`. The VALUE is ABI arithmetic on numbers
                        // the file chose and is allowed to wrap: a negative
                        // `r_addend` is ordinary in a real object, and the
                        // dynamic linkers this loader stands in for compute it
                        // in plain C. Only the ADDRESS has to exist.
                        let symval = base.wrapping_add(sym.value() as usize);
                        let value = symval.wrapping_add(entry.get_addend() as usize);
                        let addr = reloc_addr(base, entry.get_offset())?;
                        trace!("GOT write: {:#x} @ {:#x}", value, addr);
                        write_word(&mut cached, addr, value)?;
                    }
                    RelocKind::BaseRelative => {
                        // `B + A`, same split as above: the value may wrap,
                        // the address may not.
                        let value = base.wrapping_add(entry.get_addend() as usize);
                        let addr = reloc_addr(base, entry.get_offset())?;
                        trace!("RELATIVE write: {:#x} @ {:#x}", value, addr);
                        write_word(&mut cached, addr, value)?;
                    }
                    RelocKind::Irelative => {
                        #[cfg(target_arch = "x86_64")]
                        {
                            let got_addr = reloc_addr(base, entry.get_offset())?;
                            // The resolver is CALLED, so unlike a plain value
                            // it has to be an address that exists; the scratch
                            // mapping rejects it otherwise.
                            let resolver_addr = base.wrapping_add(entry.get_addend() as usize);
                            irelative.push((got_addr, resolver_addr));
                            continue;
                        }
                        // Nowhere else can run a resolver, so the entry is
                        // skipped like any type this loader does not apply.
                        #[cfg(not(target_arch = "x86_64"))]
                        warn!(
                            "relocate: skipping unsupported relocation type {} in {}",
                            entry.get_type(),
                            sec_name
                        );
                    }
                    // Unsupported relocation type (e.g. TLS relocations). Log
                    // and skip rather than `unimplemented!()`, which would
                    // panic the whole kernel because of one user program.
                    RelocKind::Unknown => {
                        warn!(
                            "relocate: skipping unsupported relocation type {} in {}",
                            entry.get_type(),
                            sec_name
                        );
                    }
                }
            }
        }

        // Resolve every collected IRELATIVE entry by actually running its
        // resolver, then write the results back through the same `write_word`
        // path as every other relocation type.
        #[cfg(target_arch = "x86_64")]
        if !irelative.is_empty() {
            let n = irelative.len();
            match resolve_irelative_x86_64(scratch_vmar, &irelative) {
                Ok(resolved) => {
                    let got = resolved.len();
                    for (addr, value) in resolved {
                        write_word(&mut cached, addr, value)?;
                    }
                    debug!("relocate: resolved {}/{} IRELATIVE entries", got, n);
                }
                Err(e) => {
                    warn!(
                        "relocate: IRELATIVE batch resolution failed ({}); {} entries left unresolved",
                        e, n
                    );
                }
            }
        }

        if found_any {
            Ok(())
        } else {
            Err(".rela.dyn not found")
        }
    }
}

/// The return address an IRELATIVE resolver is made to come back to.
///
/// Deliberately unmapped, canonical, and cheap to recognise: `ret` popping
/// this into RIP takes an immediate instruction-fetch `#PF` at EXACTLY this
/// address, which is how a resolver's return is detected.
///
/// It must be **non-zero**: a NULL-derived bug elsewhere in the resolver
/// could coincidentally jump to 0, and the fault would then be read as a
/// clean return and whatever happened to be in RAX written into a live GOT
/// slot. It must also lie in the **first page**, which is the one page no
/// image is ever mapped over: `linux-object`'s loader reserves
/// `[0, PIE_LOAD_BASE)` as a low-address guard before it maps a PIE, and a
/// non-PIE's absolute vaddrs start far above it. Move this into a mapped,
/// executable page and every resolver in the batch returns into real code
/// instead of faulting, which is not a crash but the IFUNC path silently
/// never working again -- the symptom this whole function exists to fix.
///
/// It lived inside the function body, where nothing could name it and no
/// test could reach it: the function resolves relocations by *executing*
/// user code, so there is no test to write against the function itself.
#[cfg(target_arch = "x86_64")]
const IRELATIVE_SENTINEL_RETURN: usize = 0x8;

/// Is this page fault the resolver returning, rather than the resolver
/// crashing?
///
/// The address must match exactly and the fault must be an **instruction
/// fetch**. Both halves carry weight. A range instead of an equality would
/// read a wild jump to a nearby low address as a clean return; dropping the
/// `EXECUTE` test would read a resolver that *dereferenced* the sentinel --
/// a plausible null-ish pointer bug -- as a clean return. Either one writes
/// a value the resolver never returned into a live GOT slot, which is the
/// one outcome the fail-closed contract exists to prevent.
#[cfg(target_arch = "x86_64")]
fn is_irelative_sentinel_return(vaddr: usize, flags: MMUFlags) -> bool {
    vaddr == IRELATIVE_SENTINEL_RETURN && flags.contains(MMUFlags::EXECUTE)
}

/// Where the sentinel return address is seeded in the one-page scratch stack.
///
/// `ret` reads the word AT the stack pointer, so the seeded word has to be
/// the last one that fits inside the page: one word below its top. Seeding at
/// the top itself writes the eight bytes that follow the page, which is
/// either a refused write or somebody else's memory.
#[cfg(target_arch = "x86_64")]
fn irelative_scratch_sp(scratch: usize) -> usize {
    scratch + PAGE_SIZE - core::mem::size_of::<usize>()
}

/// Resolve a batch of `R_X86_64_IRELATIVE` relocations by actually EXECUTING
/// each resolver function once, synchronously, in a brief ring-3 excursion into
/// the target address space. Unlike every other relocation type, IRELATIVE's
/// value is not a fixed address — it is the RETURN VALUE of *calling* the
/// resolver at `base + addend`, exactly what a real ld.so does for its own
/// IFUNCs (glibc's `elf_ifunc_invoke`). The kernel does it here because this
/// loader eagerly relocates the ELF interpreter itself in kernel space, before
/// it ever runs its own bootstrap — real Linux never needs this, since ld.so
/// self-relocates in userspace and resolves its own IFUNCs as ordinary running
/// C code.
///
/// Leaving these unresolved (the previous behaviour: skip + warn) left the GOT
/// slot at zero, so any call through it jumped to address 0. That is silent
/// death for a glibc-linked desktop stack specifically: the interpreter
/// bootstraps far enough to load and run the main program (labwc logs
/// correctly through its whole configuration/output-setup phase — none of
/// which happens to call a broken slot), but the first render pass — heavy on
/// memcpy/memset for the software (pixman) blit path, both IFUNC-resolved in
/// glibc — hits one and the process goes silently dark: modeset succeeds, the
/// log stops dead, nothing is ever drawn. Confirmed by reproducing the exact
/// symptom in QEMU with a glibc labwc/wlroots stack and tracing the fault to
/// `relocate: skipping unsupported relocation type 37 in .rela.plt`.
///
/// A resolver is a small ABI-guaranteed leaf function (checks CPUID/HWCAP,
/// returns a function pointer; no syscalls, no callbacks into the loader, no
/// blocking), so running it via the SAME synchronous user-mode entry primitive
/// every thread already uses (`UserContext::enter_uspace`) is safe: any trap
/// other than the deliberately-unmapped sentinel return address we set up
/// (a clean instruction-fetch page fault, chosen so `ret` cannot be confused
/// with a legitimate jump) aborts the WHOLE batch rather than writing a
/// possibly-bogus value into a live GOT slot — the same fail-closed contract
/// `relocate()` already has for every other error path. A real hardware
/// interrupt (the 250 Hz timer) is serviced and the SAME resolver call is
/// simply resumed, exactly as the normal thread-execution loop
/// (`loader/src/linux.rs::run_user`) already does for ordinary user code.
#[cfg(target_arch = "x86_64")]
fn resolve_irelative_x86_64(
    vmar: &Arc<VmAddressRegion>,
    entries: &[(usize, usize)],
) -> Result<alloc::vec::Vec<(usize, usize)>, &'static str> {
    use kernel_hal::context::{TrapReason, UserContext, UserContextField};

    // A scratch stack: this runs before the process has a real stack (that is
    // allocated by the caller AFTER this relocation pass), so borrow one page
    // from the interpreter's own VMAR for the duration of this call, then give
    // it back. One word (the sentinel return address) is all any of these
    // leaf resolvers need.
    let scratch = vmar
        .map(
            None,
            VmObject::new_paged(1),
            0,
            PAGE_SIZE,
            MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER,
        )
        .map_err(|_| "IRELATIVE: failed to map scratch stack")?;
    let sp = irelative_scratch_sp(scratch);
    let unmap_scratch = || {
        let _ = vmar.unmap(scratch, PAGE_SIZE);
    };
    if vmar
        .write_memory(sp, &IRELATIVE_SENTINEL_RETURN.to_ne_bytes())
        .is_err()
    {
        unmap_scratch();
        return Err("IRELATIVE: failed to seed scratch stack");
    }

    let mut resolved = alloc::vec::Vec::with_capacity(entries.len());
    // One CR3 write for the whole batch rather than one per entry; nothing
    // between entries needs the kernel's own address space.
    //
    // What was loaded goes back afterwards, not the kernel's table: an
    // `execve` relocates the new image after its address space is already
    // the process's (and loaded), and goes back to user mode in the same
    // poll. With the kernel's table loaded there, the new program faulted at
    // its first instruction for ever: each fault mapped the page into the
    // process's table, and the CPU went on translating through the kernel's
    // (an installed system's first boot, now and then). It only worked when
    // something on the way out gave the CPU away and the thread was taken
    // up again, address space and all.
    let loaded = kernel_hal::vm::current_vmtoken();
    kernel_hal::vm::activate_paging(vmar.table_phys());

    let mut aborted = false;
    for &(got_addr, resolver_addr) in entries {
        let mut ctx = UserContext::new();
        ctx.setup_uspace(resolver_addr, sp, &[0, 0, 0]);
        // Loop instead of a single `enter_uspace`: a real hardware interrupt
        // (the periodic timer) legitimately traps here too. Service it and
        // resume the SAME context exactly where it left off — x86 interrupts
        // are precise, so this is indistinguishable from the interrupt never
        // having happened, from the resolver's point of view.
        loop {
            ctx.enter_uspace();
            match ctx.trap_reason() {
                TrapReason::Interrupt(vector) => {
                    kernel_hal::interrupt::handle_irq(vector);
                    continue;
                }
                TrapReason::PageFault(vaddr, flags)
                    if is_irelative_sentinel_return(vaddr, flags) =>
                {
                    resolved.push((got_addr, ctx.get_field(UserContextField::ReturnValue)));
                    break;
                }
                other => {
                    warn!(
                        "relocate: IRELATIVE resolver at {:#x} did not return cleanly ({:?}); \
                         aborting the remaining {} entr{} in this batch",
                        resolver_addr,
                        other,
                        entries.len() - resolved.len(),
                        if entries.len() - resolved.len() == 1 {
                            "y"
                        } else {
                            "ies"
                        }
                    );
                    aborted = true;
                    break;
                }
            }
        }
        if aborted {
            break;
        }
    }

    kernel_hal::vm::activate_paging(loaded);
    unmap_scratch();
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::boxed::Box;

    /// `PT_LOAD`, `PT_INTERP`, `PT_PHDR`, and a type no ELF standard names.
    const PT_LOAD: u32 = 1;
    const PT_INTERP: u32 = 3;
    const PT_PHDR: u32 = 6;
    /// Between `PT_TLS` and `PT_LOOS`, so `get_type` answers `Err` for it --
    /// which is the value this loader used to `unwrap`.
    const PT_UNKNOWN: u32 = 0x42;
    /// `PF_R | PF_X`.
    const PF_RX: u32 = 4 | 1;

    /// `SHT_PROGBITS`, `SHT_STRTAB` and `SHT_NOBITS`.
    const SHT_PROGBITS: u32 = 1;
    const SHT_STRTAB: u32 = 3;
    const SHT_NOBITS_U32: u32 = 8;

    /// Room for every image built here; the largest is a header, five
    /// section headers and the three tables the dynamic-linking tests read.
    const IMAGE_CAP: usize = 1024;

    /// The backing store of a synthetic image.
    ///
    /// A `Vec<u8>` asks its allocator for an alignment of one, so an image
    /// built in one would be aligned, or not, by luck -- and part of what is
    /// under test here is an alignment rule. Aligned to eight, a test sees
    /// exactly the skew it asked for and no other.
    #[repr(align(8))]
    struct Buffer([u8; IMAGE_CAP]);

    /// A little-endian ELF image, assembled field by field.
    struct Image {
        buf: Box<Buffer>,
        /// Where in [`Buffer`] the image starts. Zero everywhere but in the
        /// tests about the address the image itself sits at.
        skew: usize,
        /// How many of its bytes the loader is shown.
        len: usize,
        /// Offset of `e_phoff`; the class decides it and everything after it.
        ph_offset_at: usize,
        /// Offset of `e_phentsize`.
        ph_entry_size_at: usize,
        /// Width of one offset field, so one setter serves both classes.
        offset_width: usize,
    }

    impl Image {
        /// A 64-bit header with no tables: the fields `ElfFile::new` reads,
        /// and nothing else.
        fn elf64() -> Self {
            Self::elf64_at(0)
        }

        /// The same image, starting `skew` bytes into an aligned buffer.
        fn elf64_at(skew: usize) -> Self {
            let mut img = Image {
                buf: Box::new(Buffer([0; IMAGE_CAP])),
                skew,
                len: 64,
                ph_offset_at: 32,
                ph_entry_size_at: 54,
                offset_width: 8,
            };
            img.put(0, &ELF_MAGIC);
            img.put8(ELF_CLASS_AT, ELF_CLASS64);
            img.put8(ELF_DATA_AT, ELF_DATA_LSB);
            img.put8(6, 1); // EI_VERSION
            img.put16(16, 2); // e_type = ET_EXEC
            img.put16(18, 0x3e); // e_machine = EM_X86_64
            img.put16(52, 64); // e_ehsize
            img.put16(54, 56); // e_phentsize
            img.put16(58, 64); // e_shentsize
            img
        }

        /// A 32-bit header, whose fields sit somewhere else entirely.
        fn elf32_at(skew: usize) -> Self {
            let mut img = Image {
                buf: Box::new(Buffer([0; IMAGE_CAP])),
                skew,
                len: 52,
                ph_offset_at: 28,
                ph_entry_size_at: 42,
                offset_width: 4,
            };
            img.put(0, &ELF_MAGIC);
            img.put8(ELF_CLASS_AT, ELF_CLASS32);
            img.put8(ELF_DATA_AT, ELF_DATA_LSB);
            img.put8(6, 1);
            img.put16(16, 2);
            img.put16(18, 3); // EM_386
            img.put16(40, 52); // e_ehsize
            img.put16(42, 32); // e_phentsize
            img.put16(46, 40); // e_shentsize
            img
        }

        fn put(&mut self, at: usize, bytes: &[u8]) {
            let at = self.skew + at;
            self.buf.0[at..at + bytes.len()].copy_from_slice(bytes);
        }
        fn put8(&mut self, at: usize, v: u8) {
            self.put(at, &[v]);
        }
        fn put16(&mut self, at: usize, v: u16) {
            self.put(at, &v.to_le_bytes());
        }
        fn put32(&mut self, at: usize, v: u32) {
            self.put(at, &v.to_le_bytes());
        }
        fn put64(&mut self, at: usize, v: u64) {
            self.put(at, &v.to_le_bytes());
        }
        /// An offset field, as wide as this image's class.
        fn put_off(&mut self, at: usize, v: u64) {
            match self.offset_width {
                4 => self.put32(at, v as u32),
                _ => self.put64(at, v),
            }
        }

        fn phoff(&mut self, v: u64) {
            self.put_off(self.ph_offset_at, v);
        }
        fn shoff(&mut self, v: u64) {
            self.put_off(self.ph_offset_at + self.offset_width, v);
        }
        fn phentsize(&mut self, v: u16) {
            self.put16(self.ph_entry_size_at, v);
        }
        fn phnum(&mut self, v: u16) {
            self.put16(self.ph_entry_size_at + 2, v);
        }
        fn shentsize(&mut self, v: u16) {
            self.put16(self.ph_entry_size_at + 4, v);
        }
        fn shnum(&mut self, v: u16) {
            self.put16(self.ph_entry_size_at + 6, v);
        }
        fn shstrndx(&mut self, v: u16) {
            self.put16(self.ph_entry_size_at + 8, v);
        }

        /// One 64-bit program header at file offset `at`.
        fn program_header(
            &mut self,
            at: usize,
            ty: u32,
            offset: u64,
            vaddr: u64,
            sizes: (u64, u64),
        ) {
            let (filesz, memsz) = sizes;
            self.put32(at, ty);
            self.put32(at + 4, PF_RX);
            self.put64(at + 8, offset);
            self.put64(at + 16, vaddr);
            self.put64(at + 24, vaddr); // p_paddr
            self.put64(at + 32, filesz);
            self.put64(at + 40, memsz);
            self.put64(at + 48, 0x1000); // p_align
        }

        /// One 64-bit section header at file offset `at`.
        fn section_header(&mut self, at: usize, name: u32, ty: u32, offset: u64, size: u64) {
            self.put32(at, name);
            self.put32(at + 4, ty);
            self.put64(at + 24, offset);
            self.put64(at + 32, size);
        }

        /// One 64-bit `Elf64_Sym` at file offset `at`: a name's offset into a
        /// string table, the section the symbol belongs to, and its value.
        /// Section zero is an undefined symbol.
        fn symbol(&mut self, at: usize, name: u32, shndx: u16, value: u64) {
            self.put32(at, name);
            self.put8(at + 4, 0x12); // STB_GLOBAL | STT_FUNC
            self.put16(at + 6, shndx);
            self.put64(at + 8, value);
        }

        /// One 64-bit `Elf64_Rela` at file offset `at`. `r_info` carries the
        /// symbol index in its upper half and the relocation type in its
        /// lower one.
        fn relocation(&mut self, at: usize, offset: u64, sym: u32, ty: u32, addend: i64) {
            self.put64(at, offset);
            self.put64(at + 8, (u64::from(sym) << 32) | u64::from(ty));
            self.put64(at + 16, addend as u64);
        }

        /// How many bytes of the image the loader is shown.
        fn shown(&mut self, len: usize) {
            self.len = len;
        }

        fn bytes(&self) -> &[u8] {
            &self.buf.0[self.skew..self.skew + self.len]
        }
    }

    /// Shorthand for the one error every rejection here answers with.
    fn refused() -> ZxResult {
        Err(ZxError::INVALID_ARGS)
    }

    /// A 64-bit image with one `PT_LOAD` segment, shown whole.
    ///
    /// The segment's bytes are the 16 at file offset 0x80, so the image is
    /// header + one program header + a page's worth of room for data.
    fn one_load_segment(vaddr: u64) -> Image {
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(1);
        img.program_header(64, PT_LOAD, 0x80, vaddr, (16, 16));
        img.put(0x80, b"0123456789abcdef");
        img.shown(0x90);
        img
    }

    // ---- the header itself -------------------------------------------------

    #[test]
    fn a_well_formed_image_passes() {
        let img = one_load_segment(0x20_0000);
        assert_eq!(check_elf_bounds(img.bytes()), Ok(()));
        assert!(parse_checked_elf(img.bytes()).is_ok());
    }

    #[test]
    fn a_file_that_is_not_an_elf_is_refused() {
        assert_eq!(check_elf_bounds(b"#!/bin/sh\necho hi\n"), refused());
        // A shell script fails several ways at once. This one is a perfectly
        // good image with one byte of its magic changed, so the magic is the
        // only thing that can refuse it.
        let mut img = Image::elf64();
        img.put8(2, b'l');
        assert_eq!(check_elf_bounds(img.bytes()), refused());
    }

    #[test]
    fn a_file_shorter_than_the_magic_is_refused() {
        assert_eq!(check_elf_bounds(&ELF_MAGIC[..3]), refused());
    }

    #[test]
    fn a_file_of_nothing_but_the_magic_is_refused() {
        // Five bytes: magic and a class, with no `EI_DATA` behind it. The
        // class byte is read before the length is checked against the class's
        // header size, so the length has to be checked first.
        assert_eq!(
            check_elf_bounds(&[0x7f, b'E', b'L', b'F', ELF_CLASS64]),
            refused()
        );
    }

    #[test]
    fn a_big_endian_image_is_refused() {
        let mut img = Image::elf64();
        img.put8(ELF_DATA_AT, 2); // ELFDATA2MSB
        assert_eq!(check_elf_bounds(img.bytes()), refused());
    }

    #[test]
    fn a_class_the_parser_does_not_know_is_refused() {
        for class in [0u8, 3, 0xff] {
            let mut img = Image::elf64();
            img.put8(ELF_CLASS_AT, class);
            assert_eq!(check_elf_bounds(img.bytes()), refused(), "class {}", class);
        }
    }

    #[test]
    fn a_header_one_byte_short_of_its_own_class_is_refused() {
        // The 20-byte file that used to panic the parser, and its 32-bit twin.
        let mut img = Image::elf64();
        img.shown(63);
        assert_eq!(check_elf_bounds(img.bytes()), refused());
        let mut img = Image::elf32_at(0);
        img.shown(51);
        assert_eq!(check_elf_bounds(img.bytes()), refused());
    }

    #[test]
    fn a_header_of_exactly_its_own_size_passes() {
        assert_eq!(check_elf_bounds(Image::elf64().bytes()), Ok(()));
        assert_eq!(check_elf_bounds(Image::elf32_at(0).bytes()), Ok(()));
    }

    // ---- where each class keeps the fields this check reads ----------------

    #[test]
    fn each_class_reads_its_table_fields_where_that_class_puts_them() {
        for (mut img, class) in [
            (Image::elf64(), ELF_CLASS64),
            (Image::elf32_at(0), ELF_CLASS32),
        ] {
            // Six distinct values, so a field read from the wrong offset
            // cannot come back looking right.
            img.phoff(0x11);
            img.shoff(0x22);
            img.phentsize(0x33);
            img.phnum(0x44);
            img.shentsize(0x55);
            img.shnum(0x66);
            let layout = HeaderLayout::of_class(class).unwrap();
            let ph = TableExtent::read(img.bytes(), &layout, 0).unwrap();
            let sh = TableExtent::read(img.bytes(), &layout, 1).unwrap();
            assert_eq!((ph.offset, ph.entry_size, ph.count), (0x11, 0x33, 0x44));
            assert_eq!((sh.offset, sh.entry_size, sh.count), (0x22, 0x55, 0x66));
        }
    }

    // ---- the program header table -------------------------------------------

    #[test]
    fn a_program_header_table_past_the_end_of_the_file_is_refused() {
        let mut img = Image::elf64();
        img.phoff(0x1000);
        img.phnum(1);
        assert_eq!(check_elf_bounds(img.bytes()), refused());
    }

    #[test]
    fn a_program_header_table_one_byte_too_long_is_refused() {
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(1);
        img.shown(119);
        assert_eq!(check_elf_bounds(img.bytes()), refused());
    }

    #[test]
    fn a_program_header_table_that_ends_at_the_last_byte_passes() {
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(1);
        img.program_header(64, PT_LOAD, 0, 0, (0, 0));
        img.shown(120);
        assert_eq!(check_elf_bounds(img.bytes()), Ok(()));
    }

    // ---- the head of a file, parsed alone (`execve` from the page cache) ----

    /// A head of 120 bytes (header + one program header) of a 0x3000-byte
    /// file whose one segment is at 0x2000.
    fn head_of_a_file() -> Image {
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(1);
        img.program_header(64, PT_LOAD, 0x2000, 0x2000, (0x10, 0x10));
        img.shown(120);
        img
    }

    #[test]
    fn a_head_may_leave_its_segments_to_the_file() {
        let img = head_of_a_file();
        assert_eq!(check_elf_bounds(img.bytes()), refused());
        assert_eq!(check_elf_bounds_in(img.bytes(), 0x3000), Ok(()));
        assert_eq!(check_elf_bounds_in(img.bytes(), 0x200f), refused());
    }

    #[test]
    fn a_head_must_hold_its_own_tables_whatever_the_file_size() {
        let mut img = head_of_a_file();
        img.shown(119);
        assert_eq!(check_elf_bounds_in(img.bytes(), 0x3000), refused());
    }

    #[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
    #[test]
    fn a_segment_the_head_does_not_hold_is_copied_from_the_file() {
        let img = head_of_a_file();
        let elf = parse_checked_elf_in(img.bytes(), 0x3000).unwrap();
        let file = VmObject::new_paged(3);
        file.write(0x2000, b"0123456789abcdef").unwrap();
        let ph = elf.program_iter().next().unwrap();
        let vmo = copy_segment(&elf, &file, ph).unwrap();
        let mut got = [0u8; 16];
        vmo.read(0, &mut got).unwrap();
        assert_eq!(&got, b"0123456789abcdef");
    }

    // ---- borrowing a segment from the image, and copying it ----
    //
    // Every test from here to the end of this block answers a mutant of
    // `make_vmo_from_image` / `copy_segment` that the suite let live: the
    // borrow path of `execve` had one test, and it took the one road where
    // every guard says yes.

    /// An image of `pages` pages whose byte at `at` is `at`'s low byte, so a
    /// copy that starts or stops at the wrong place reads a byte that says
    /// where it came from.
    fn image_of(pages: usize, marks: &[usize]) -> Arc<VmObject> {
        let vmo = VmObject::new_paged(pages);
        for &at in marks {
            vmo.write(at, &[at as u8]).unwrap();
        }
        vmo
    }

    /// ELF requires `p_offset ≡ p_vaddr (mod PAGE_SIZE)`; a segment that
    /// breaks it cannot be borrowed, because the file page and the address
    /// page do not line up and the borrower would show the wrong bytes.
    /// It is copied instead -- and the copy is what the process runs, so the
    /// bytes matter as much as the decision.
    #[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
    #[test]
    fn a_segment_whose_offset_and_address_disagree_mod_a_page_is_copied_not_borrowed() {
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(1);
        // 0x2040 into the file, page offset 0: they disagree by 0x40.
        img.program_header(64, PT_LOAD, 0x2040, 0x2000, (0x20, 0x20));
        img.shown(120);
        let elf = parse_checked_elf_in(img.bytes(), 0x3000).unwrap();
        let file = image_of(3, &[0x2040, 0x205f]);
        let ph = elf.program_iter().next().unwrap();

        let (vmo, borrowed) = make_vmo_from_image(&elf, &file, ph).unwrap();
        assert!(!borrowed, "a misaligned segment must not borrow the image");
        let mut got = [0u8; 0x20];
        vmo.read(0, &mut got).unwrap();
        assert_eq!(got[0], 0x40, "the copy did not start at p_offset");
        assert_eq!(got[0x1f], 0x5f, "the copy did not end at p_offset+p_filesz");
    }

    /// A segment whose file bytes run past the end of the image is not a
    /// segment: borrowing it would hand the process pages the file never had.
    /// The borrow path falls back to a copy, and the copy refuses.
    #[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
    #[test]
    fn a_segment_that_runs_past_the_end_of_the_image_is_refused() {
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(1);
        // 0x2000 + 0x2000 = 0x4000, past a 0x3000-byte file.
        img.program_header(64, PT_LOAD, 0x2000, 0x2000, (0x2000, 0x2000));
        img.shown(120);
        let elf = parse_checked_elf_in(img.bytes(), 0x4000).unwrap();
        let file = image_of(3, &[]);
        let ph = elf.program_iter().next().unwrap();

        assert_eq!(
            make_vmo_from_image(&elf, &file, ph).err(),
            Some(ZxError::INVALID_ARGS),
        );
    }

    /// And one that ends on the image's last byte is still inside it. The
    /// bound is the end, not the last page boundary below it: a binary whose
    /// final segment reaches the end of the file is the common case, not an
    /// edge one.
    #[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
    #[test]
    fn a_segment_that_ends_on_the_images_last_byte_is_copied() {
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(1);
        // Misaligned on purpose, so this goes down the copy path: 0x2040 +
        // 0xfc0 = 0x3000, exactly the end of a 3-page file.
        img.program_header(64, PT_LOAD, 0x2040, 0x2000, (0xfc0, 0xfc0));
        img.shown(120);
        let elf = parse_checked_elf_in(img.bytes(), 0x3000).unwrap();
        let file = image_of(3, &[0x2040, 0x2fff]);
        let ph = elf.program_iter().next().unwrap();

        let (vmo, borrowed) = make_vmo_from_image(&elf, &file, ph).unwrap();
        assert!(!borrowed);
        let mut got = [0u8; 1];
        vmo.read(0xfbf, &mut got).unwrap();
        assert_eq!(got[0], 0xff, "the last byte of the file was not copied");
    }

    /// A segment larger than the copy buffer is copied in more than one go,
    /// and the second go starts where the first stopped. With one round the
    /// loop's bounds are all the same number, so nothing says which of them
    /// the copy counts by.
    #[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
    #[test]
    fn a_segment_bigger_than_the_copy_buffer_is_copied_whole() {
        const FILE_SZ: usize = 0x11000; // 68 KiB: one buffer and a bit
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(1);
        img.program_header(
            64,
            PT_LOAD,
            0x1040,
            0x1000,
            (FILE_SZ as u64, FILE_SZ as u64),
        );
        img.shown(120);
        let file_len = 0x1040 + FILE_SZ;
        let elf = parse_checked_elf_in(img.bytes(), file_len).unwrap();
        // The three bytes that say where each round started and stopped: the
        // first byte, the one just past the 64 KiB buffer, and the last.
        let marks = [0x1040, 0x1040 + 0x10000, 0x1040 + FILE_SZ - 1];
        let file = image_of(pages(file_len), &marks);
        let ph = elf.program_iter().next().unwrap();

        let (vmo, borrowed) = make_vmo_from_image(&elf, &file, ph).unwrap();
        assert!(!borrowed);
        for (i, &at) in marks.iter().enumerate() {
            let mut got = [0u8; 1];
            vmo.read(at - 0x1040, &mut got).unwrap();
            assert_eq!(
                got[0], at as u8,
                "mark {} ({:#x} into the file) was not copied",
                i, at,
            );
        }
    }

    /// When the head itself holds the segment's bytes the copy comes from the
    /// head, not from the file -- including when the segment ends on the
    /// head's very last byte. Here the two sources disagree, so the test says
    /// which one was read.
    #[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
    #[test]
    fn a_segment_the_head_holds_to_its_last_byte_is_copied_from_the_head() {
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(1);
        // The segment's bytes ARE the program header: 56 bytes at offset 64,
        // ending at 120, which is every byte the loader is shown. Its address
        // is page-aligned and its offset is not, so this takes the copy path.
        img.program_header(64, PT_LOAD, 64, 0x1000, (56, 56));
        img.shown(120);
        let elf = parse_checked_elf_in(img.bytes(), 0x2000).unwrap();
        // The file says something else at those bytes; the head must win.
        let file = image_of(2, &[64, 119]);
        let ph = elf.program_iter().next().unwrap();

        let (vmo, borrowed) = make_vmo_from_image(&elf, &file, ph).unwrap();
        assert!(!borrowed);
        let mut got = [0u8; 56];
        vmo.read(0, &mut got).unwrap();
        assert_eq!(
            &got[..],
            &img.bytes()[64..120],
            "the segment was read from the file, not from the head that holds it",
        );
    }

    #[test]
    fn a_program_header_entry_smaller_than_the_struct_the_parser_reads_is_refused() {
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(1);
        img.phentsize(55);
        img.shown(256);
        assert_eq!(check_elf_bounds(img.bytes()), refused());
    }

    #[test]
    fn no_program_headers_means_the_table_is_never_measured() {
        // With no entries to walk there is nothing to measure `e_phoff` and
        // `e_phentsize` against, and nothing reads them either.
        let mut img = Image::elf64();
        img.phoff(u64::MAX);
        img.phentsize(0xffff);
        img.phnum(0);
        assert_eq!(check_elf_bounds(img.bytes()), Ok(()));
    }

    #[test]
    fn a_program_header_table_whose_extent_wraps_is_refused() {
        let mut img = Image::elf64();
        img.phoff(u64::MAX - 63);
        img.phnum(1);
        assert_eq!(check_elf_bounds(img.bytes()), refused());
    }

    // ---- what each segment says about the file -----------------------------

    #[test]
    fn a_segment_whose_bytes_run_past_the_end_is_refused() {
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(1);
        img.program_header(64, PT_LOAD, 0, 0, (0x10000, 0x10000));
        img.shown(120);
        assert_eq!(check_elf_bounds(img.bytes()), refused());
    }

    #[test]
    fn a_segment_whose_offset_and_size_wrap_is_refused() {
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(1);
        img.program_header(64, PT_LOAD, u64::MAX, 0, (1, 1));
        img.shown(120);
        assert_eq!(check_elf_bounds(img.bytes()), refused());
    }

    #[test]
    fn a_segment_that_stores_no_bytes_may_sit_at_the_end_of_the_file() {
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(1);
        img.program_header(64, PT_LOAD, 120, 0, (0, 0x1000));
        img.shown(120);
        assert_eq!(check_elf_bounds(img.bytes()), Ok(()));
    }

    // ---- the section header table ------------------------------------------

    #[test]
    fn a_section_header_table_past_the_end_of_the_file_is_refused() {
        let mut img = Image::elf64();
        img.shoff(0x1000);
        img.shnum(1);
        assert_eq!(check_elf_bounds(img.bytes()), refused());
    }

    #[test]
    fn a_section_header_entry_smaller_than_the_struct_is_refused() {
        let mut img = Image::elf64();
        img.shoff(64);
        img.shnum(1);
        img.shentsize(63);
        img.shown(256);
        assert_eq!(check_elf_bounds(img.bytes()), refused());
    }

    #[test]
    fn no_sections_means_a_nonsense_entry_size_is_never_read() {
        // A 64-byte image whose `e_shentsize` is `0xffff` and whose `e_shnum`
        // is zero: there is no table, so there is nothing to bound.
        let mut img = Image::elf64();
        img.shoff(0);
        img.shentsize(0xffff);
        img.shnum(0);
        assert_eq!(check_elf_bounds(img.bytes()), Ok(()));
    }

    #[test]
    fn a_section_whose_bytes_run_past_the_end_is_refused() {
        let mut img = Image::elf64();
        img.shoff(64);
        img.shnum(1);
        img.section_header(64, 0, SHT_PROGBITS, 0, 0x10000);
        img.shown(128);
        assert_eq!(check_elf_bounds(img.bytes()), refused());
    }

    #[test]
    fn a_section_that_stores_no_bytes_is_not_measured_against_the_file() {
        // `.bss` describes memory, not the file: its size says nothing about
        // how many bytes are there.
        let mut img = Image::elf64();
        img.shoff(64);
        img.shnum(1);
        img.section_header(64, 0, SHT_NOBITS_U32, 0, u64::MAX);
        img.shown(128);
        assert_eq!(check_elf_bounds(img.bytes()), Ok(()));
    }

    #[test]
    fn a_section_that_stores_no_bytes_may_sit_past_the_end_of_the_file() {
        // The shape of every static Go binary: the linker puts `.noptrbss` at
        // a file offset beyond the image, because a section with no bytes in
        // the file has nothing to locate there. Linux never reads the section
        // table on `execve` at all; refusing this refused every Go program.
        let mut img = Image::elf64();
        img.shoff(64);
        img.shnum(1);
        img.section_header(64, 0, SHT_NOBITS_U32, 129, 0);
        img.shown(128);
        assert_eq!(check_elf_bounds(img.bytes()), Ok(()));
    }

    /// An image with three sections: the null one, the name table, and a
    /// `.text` of four bytes. `e_shstrndx` names the table.
    ///
    /// Names are `\0.shstrtab\0.text\0`, so `.shstrtab` is at offset 1 and
    /// `.text` at offset 11.
    fn three_sections() -> Image {
        let mut img = Image::elf64();
        img.shoff(64);
        img.shnum(3);
        img.shstrndx(1);
        img.section_header(64, 0, 0, 0, 0); // SHT_NULL
        img.section_header(128, 1, SHT_STRTAB, 256, 17);
        img.section_header(192, 11, SHT_PROGBITS, 273, 4);
        img.put(256, b"\0.shstrtab\0.text\0");
        img.put(273, b"\x90\x90\x90\xc3");
        img.shown(277);
        img
    }

    #[test]
    fn a_section_is_found_by_the_name_the_table_the_header_names_gives_it() {
        let img = three_sections();
        let elf = parse_checked_elf(img.bytes()).unwrap();
        let text = find_section(&elf, ".text").expect(".text");
        assert_eq!(text.offset(), 273);
        assert_eq!(section_bytes(&elf, &text), b"\x90\x90\x90\xc3");
        assert!(find_section(&elf, ".data").is_none());
        // A prefix of a real name is not that name.
        assert!(find_section(&elf, ".tex").is_none());
    }

    #[test]
    fn a_name_table_the_header_points_outside_the_file_leaves_every_name_empty() {
        let mut img = three_sections();
        img.shstrndx(3); // one past the last section
        let elf = parse_checked_elf(img.bytes()).unwrap();
        assert!(section_names(&elf).is_empty());
        assert!(find_section(&elf, ".text").is_none());
    }

    #[test]
    fn a_section_that_stores_no_bytes_hands_back_none_whatever_its_offset_says() {
        let mut img = three_sections();
        // Retype `.text` as `.bss`: its offset and size still say where four
        // bytes are, and there are none.
        img.section_header(192, 11, SHT_NOBITS_U32, 273, 4);
        let elf = parse_checked_elf(img.bytes()).unwrap();
        let text = find_section(&elf, ".text").expect(".text");
        assert!(section_bytes(&elf, &text).is_empty());
    }

    #[test]
    fn a_section_count_above_the_reserved_indices_stops_where_the_parser_asserts() {
        let mut img = Image::elf64();
        img.shoff(64);
        img.shnum(0xffff);
        img.shown(256);
        // Not `parse_checked_elf`: a table of 65535 entries does not fit in
        // this file, and this bound is the one that holds for the files that
        // were never bounds-checked at all.
        assert_eq!(check_elf_bounds(img.bytes()), refused());
        let elf = ElfFile::new(img.bytes()).unwrap();
        assert_eq!(section_count(&elf), SHN_LORESERVE);
        assert_eq!(elf.header.pt2.sh_count(), 0xffff);
        // `elf.section_header(SHN_LORESERVE)` is the `assert!` this stands in
        // front of. What it does with an index BELOW the reserve and outside
        // the file is [`check_elf_bounds`]'s business, not this bound's.
        assert!(section_at(&elf, SHN_LORESERVE).is_none());
    }

    // ---- the address each header is read at --------------------------------

    #[test]
    fn a_program_header_table_at_an_odd_offset_is_refused() {
        let mut img = Image::elf64();
        img.phoff(65);
        img.phnum(1);
        img.shown(256);
        assert_eq!(check_elf_bounds(img.bytes()), refused());
    }

    #[test]
    fn a_64_bit_program_header_table_four_bytes_off_is_refused() {
        // Four-byte alignment is enough for a 32-bit header and not for a
        // 64-bit one, so this is the offset that tells the two rules apart.
        let mut img = Image::elf64();
        img.phoff(68);
        img.phnum(1);
        img.shown(256);
        assert_eq!(check_elf_bounds(img.bytes()), refused());
    }

    #[test]
    fn a_program_header_stride_that_leaves_the_second_entry_askew_is_refused() {
        // 57 is large enough for the struct the parser reads, so the size
        // check passes and entry 0 lands where it belongs; entry 1 does not.
        let mut img = Image::elf64();
        img.phoff(64);
        img.phentsize(57);
        img.phnum(2);
        img.shown(256);
        assert_eq!(check_elf_bounds(img.bytes()), refused());
        // The same stride with a single entry has no second entry to misplace,
        // but the rule is per entry and entry 0 is where it should be.
        img.phnum(1);
        assert_eq!(check_elf_bounds(img.bytes()), Ok(()));
    }

    #[test]
    fn a_section_header_table_at_an_odd_offset_is_refused() {
        let mut img = Image::elf64();
        img.shoff(65);
        img.shnum(1);
        img.shown(256);
        assert_eq!(check_elf_bounds(img.bytes()), refused());
    }

    #[test]
    fn a_section_header_stride_that_leaves_the_second_entry_askew_is_refused() {
        let mut img = Image::elf64();
        img.shoff(64);
        img.shentsize(65);
        img.shnum(2);
        img.shown(256);
        assert_eq!(check_elf_bounds(img.bytes()), refused());
    }

    #[test]
    fn an_image_the_allocator_left_at_an_odd_address_is_refused() {
        // The image's own address anchors every header the parser reads, and
        // the header's second half is one of them.
        assert_eq!(check_elf_bounds(Image::elf64_at(1).bytes()), refused());
        assert_eq!(check_elf_bounds(Image::elf64_at(8).bytes()), Ok(()));
    }

    #[test]
    fn a_32_bit_image_needs_four_byte_alignment_and_no_more() {
        assert_eq!(check_elf_bounds(Image::elf32_at(4).bytes()), Ok(()));
        assert_eq!(check_elf_bounds(Image::elf32_at(2).bytes()), refused());
        // ... where a 64-bit image at the same address is refused.
        assert_eq!(check_elf_bounds(Image::elf64_at(4).bytes()), refused());
    }

    #[test]
    fn a_32_bit_table_four_bytes_off_is_accepted_where_a_64_bit_one_is_not() {
        let mut img = Image::elf32_at(0);
        img.phoff(56);
        img.phnum(1);
        img.shown(256);
        assert_eq!(check_elf_bounds(img.bytes()), Ok(()));
        img.phoff(54);
        assert_eq!(check_elf_bounds(img.bytes()), refused());
    }

    // ---- how many pages a segment takes ------------------------------------

    #[test]
    fn a_segment_spans_the_pages_from_its_first_page_to_its_last() {
        assert_eq!(segment_pages(0, 0), Ok(0));
        assert_eq!(segment_pages(1, 0), Ok(1));
        assert_eq!(segment_pages(PAGE_SIZE as u64, 0), Ok(1));
        assert_eq!(segment_pages(PAGE_SIZE as u64 + 1, 0), Ok(2));
        // The bytes below `virtual_addr` in its first page count too.
        assert_eq!(segment_pages(1, PAGE_SIZE - 1), Ok(1));
        assert_eq!(segment_pages(2, PAGE_SIZE - 1), Ok(2));
    }

    #[test]
    fn a_segment_bigger_than_the_address_space_is_refused() {
        assert_eq!(
            segment_pages(USER_ASPACE_SIZE + 1, 0),
            Err(ZxError::INVALID_ARGS)
        );
        assert_eq!(
            segment_pages(USER_ASPACE_SIZE, 1),
            Err(ZxError::INVALID_ARGS)
        );
    }

    #[test]
    fn the_largest_segment_the_address_space_holds_is_not_refused() {
        let pages = segment_pages(USER_ASPACE_SIZE, 0).unwrap();
        assert_eq!(pages, USER_ASPACE_SIZE as usize / PAGE_SIZE);
    }

    #[test]
    fn a_size_and_page_offset_that_wrap_are_refused() {
        assert_eq!(segment_pages(u64::MAX, 1), Err(ZxError::INVALID_ARGS));
    }

    // ---- how far an image reaches ------------------------------------------

    #[test]
    fn an_image_reaches_the_page_after_its_last_byte() {
        assert_eq!(segment_end_pages(0, 0), 0);
        assert_eq!(segment_end_pages(0, 1), 1);
        assert_eq!(segment_end_pages(PAGE_SIZE as u64, 0), 1);
        assert_eq!(segment_end_pages(PAGE_SIZE as u64, 1), 2);
    }

    #[test]
    fn an_end_that_does_not_fit_still_names_a_byte_count_that_does() {
        // The whole point of saturating here rather than in `pages()`: the
        // caller turns this back into bytes, and that must not overflow.
        let pages = segment_end_pages(u64::MAX, u64::MAX);
        assert_eq!(pages, usize::MAX / PAGE_SIZE);
        assert!(pages.checked_mul(PAGE_SIZE).is_some());
        assert_eq!(segment_end_pages(u64::MAX, 0), usize::MAX / PAGE_SIZE);
        // One byte over the top is the sum that wraps to nothing: an image
        // reported as zero pages long is an allocation that succeeds.
        assert_eq!(segment_end_pages(u64::MAX, 1), usize::MAX / PAGE_SIZE);
    }

    // ---- a name in a string table ------------------------------------------

    #[test]
    fn a_name_is_the_bytes_before_the_nul() {
        assert_eq!(str_at(b"\0.text\0.data\0", 1), Some(".text"));
        assert_eq!(str_at(b"\0.text\0.data\0", 7), Some(".data"));
    }

    #[test]
    fn an_offset_landing_on_the_nul_is_the_empty_name() {
        assert_eq!(str_at(b"\0.text\0", 0), Some(""));
    }

    #[test]
    fn a_table_with_no_nul_has_no_name() {
        // `zero::read_str` panics with "No null byte in input" here.
        assert_eq!(str_at(b".text", 0), None);
    }

    #[test]
    fn an_offset_past_the_end_of_the_table_has_no_name() {
        // The last byte of the table is its terminator, so the name that
        // starts there is the empty one; one byte further there is no table
        // left to scan, and past that there is no offset either.
        assert_eq!(str_at(b"\0.text\0", 6), Some(""));
        assert_eq!(str_at(b"\0.text\0", 7), None);
        assert_eq!(str_at(b"\0.text\0", 8), None);
        assert_eq!(str_at(b"", 0), None);
    }

    #[test]
    fn a_name_that_is_not_utf8_is_no_name() {
        // `zero::read_str` panics with "Non-utf8 string" here.
        assert_eq!(str_at(b"\xff\xfe\0", 0), None);
    }

    // ---- what the loader makes of a whole image ----------------------------

    #[test]
    fn an_interpreter_path_is_the_bytes_before_its_nul() {
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(1);
        img.program_header(64, PT_INTERP, 0x80, 0, (16, 16));
        img.put(0x80, b"/lib/ld-musl.so\0");
        img.shown(0x90);
        let elf = parse_checked_elf(img.bytes()).unwrap();
        assert_eq!(elf.get_interpreter(), Ok("/lib/ld-musl.so"));
    }

    #[test]
    fn an_interpreter_path_without_a_nul_is_refused() {
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(1);
        img.program_header(64, PT_INTERP, 0x80, 0, (16, 16));
        img.put(0x80, b"/lib/ld-musl.so!");
        img.shown(0x90);
        let elf = parse_checked_elf(img.bytes()).unwrap();
        assert!(elf.get_interpreter().is_err());
    }

    #[test]
    fn an_image_with_no_interpreter_has_none() {
        let img = one_load_segment(0x20_0000);
        let elf = parse_checked_elf(img.bytes()).unwrap();
        assert!(elf.get_interpreter().is_err());
    }

    #[test]
    fn the_phdr_address_is_taken_from_the_phdr_segment_when_there_is_one() {
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(1);
        img.program_header(64, PT_PHDR, 64, 0x40_0040, (56, 56));
        img.shown(256);
        let elf = parse_checked_elf(img.bytes()).unwrap();
        assert_eq!(elf.get_phdr_vaddr(), Some(0x40_0040));
    }

    #[test]
    fn the_phdr_address_is_inferred_from_the_segment_at_the_start_of_the_file() {
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(1);
        img.program_header(64, PT_LOAD, 0, 0x40_0000, (256, 256));
        img.shown(256);
        let elf = parse_checked_elf(img.bytes()).unwrap();
        assert_eq!(elf.get_phdr_vaddr(), Some(0x40_0000 + 64));
    }

    #[test]
    fn an_inferred_phdr_address_that_does_not_fit_is_no_address() {
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(1);
        img.program_header(64, PT_LOAD, 0, u64::MAX, (256, 256));
        img.shown(256);
        let elf = parse_checked_elf(img.bytes()).unwrap();
        assert_eq!(elf.get_phdr_vaddr(), None);
    }

    #[test]
    fn an_image_with_no_segment_at_the_start_of_the_file_has_no_phdr_address() {
        let img = one_load_segment(0x20_0000);
        let elf = parse_checked_elf(img.bytes()).unwrap();
        assert_eq!(elf.get_phdr_vaddr(), None);
    }

    #[test]
    fn the_image_size_is_the_end_of_its_highest_segment() {
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(2);
        img.program_header(64, PT_LOAD, 0, 0, (0x80, 0x80));
        img.program_header(120, PT_LOAD, 0x80, 0x2000, (16, 0x30));
        img.shown(256);
        let elf = parse_checked_elf(img.bytes()).unwrap();
        assert_eq!(elf.load_segment_size(), 0x3000);
    }

    #[test]
    fn a_segment_that_ends_past_the_address_space_does_not_wrap_to_a_small_image() {
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(1);
        img.program_header(64, PT_LOAD, 0, u64::MAX - 0xfff, (0, u64::MAX));
        img.shown(256);
        let elf = parse_checked_elf(img.bytes()).unwrap();
        assert_eq!(elf.load_segment_size(), usize::MAX / PAGE_SIZE * PAGE_SIZE);
    }

    #[test]
    fn an_image_with_no_load_segment_maps_nothing() {
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(1);
        img.program_header(64, PT_INTERP, 0x80, 0, (1, 1));
        img.put(0x80, b"\0");
        img.shown(0x90);
        let elf = parse_checked_elf(img.bytes()).unwrap();
        let vmar = VmAddressRegion::new_root();
        assert_eq!(vmar.load_from_elf(&elf).err(), Some(ZxError::INVALID_ARGS));
    }

    #[test]
    fn a_segment_type_the_parser_does_not_know_is_skipped_rather_than_unwrapped() {
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(2);
        img.program_header(64, PT_UNKNOWN, 0xc0, 0x20_0000, (16, 16));
        img.program_header(120, PT_LOAD, 0xc0, 0x30_0000, (16, 16));
        img.put(0xc0, b"0123456789abcdef");
        img.shown(0xd0);
        let elf = parse_checked_elf(img.bytes()).unwrap();
        let vmar = VmAddressRegion::new_root();
        let vmo = vmar.load_from_elf(&elf).unwrap();
        // The unknown segment was skipped, so the VMO handed back is the one
        // the `PT_LOAD` asked for -- and nothing was mapped at its address.
        assert_eq!(vmo.len(), PAGE_SIZE);
        assert!(vmar.find_mapping(vmar.addr() + 0x30_0000).is_some());
        assert!(vmar.find_mapping(vmar.addr() + 0x20_0000).is_none());
    }

    #[test]
    fn a_load_segment_is_mapped_at_its_own_page_with_its_bytes_in_place() {
        let img = one_load_segment(0x20_0040);
        let elf = parse_checked_elf(img.bytes()).unwrap();
        let vmar = VmAddressRegion::new_root();
        let vmo = vmar.load_from_elf(&elf).unwrap();
        assert_eq!(vmo.len(), PAGE_SIZE);
        let mut buf = [0u8; 16];
        vmo.read(0x40, &mut buf).unwrap();
        assert_eq!(&buf, b"0123456789abcdef");
        // `p_vaddr` is an offset into the address space, which does not start
        // at zero when every process gets its own window out of the host's.
        assert!(vmar.find_mapping(vmar.addr() + 0x20_0000).is_some());
    }

    #[test]
    fn load_from_elf_image_borrows_segment_bytes_without_a_second_copy() {
        // ELF requires p_offset ≡ p_vaddr (mod PAGE_SIZE); the helper
        // `one_load_segment` deliberately does not, so build an aligned image.
        // Keep payload past the program header (at 64, 56 bytes) so `put`
        // does not overwrite the PH itself.
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(1);
        img.program_header(64, PT_LOAD, 0x80, 0x20_0080, (16, 16));
        img.put(0x80, b"0123456789abcdef");
        img.shown(0x90);
        let bytes = img.bytes();
        let image = VmObject::new_paged(pages(bytes.len().max(PAGE_SIZE)));
        image.write(0, bytes).unwrap();
        let elf = parse_checked_elf(bytes).unwrap();
        let vmar = VmAddressRegion::new_root();
        let vmo = vmar.load_from_elf_image(&elf, &image).unwrap();
        assert_eq!(vmo.len(), PAGE_SIZE);
        let mut buf = [0u8; 16];
        vmo.read(0x80, &mut buf).unwrap();
        assert_eq!(&buf, b"0123456789abcdef");
        assert!(vmo.is_borrower());
        assert!(vmar.find_mapping(vmar.addr() + 0x20_0000).is_some());
    }

    /// `padzero`: the bytes past `p_filesz` in a segment's last file page are
    /// where `.bss` begins, and they must read as ZERO -- not as whatever the
    /// file happens to hold next. A borrowing load resolves an uncommitted
    /// page straight out of the shared exec image, so the zeroing has to copy
    /// the page up. It did not, and every process on the machine read file
    /// garbage where its zero-initialised globals belong: busybox died in
    /// musl's `__init_tls` before `main`, which took the whole boot down.
    #[test]
    fn a_borrowed_segment_reads_zero_past_the_end_of_its_file_bytes() {
        // One LOAD: 16 file bytes at vaddr 0x200080, 0x400 bytes in memory, so
        // the bytes from 0x90 to the end of the page are BSS. The image holds
        // 0xEE right after them -- what the old code leaked through.
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(1);
        img.program_header(64, PT_LOAD, 0x80, 0x20_0080, (16, 0x400));
        img.put(0x80, b"0123456789abcdef");
        img.put(0x90, &[0xEE; 64]);
        img.shown(0xd0);
        let bytes = img.bytes();
        let image = VmObject::new_paged(pages(bytes.len().max(PAGE_SIZE)));
        image.write(0, bytes).unwrap();
        let elf = parse_checked_elf(bytes).unwrap();
        let vmar = VmAddressRegion::new_root();
        let vmo = vmar.load_from_elf_image(&elf, &image).unwrap();

        let mut file_bytes = [0u8; 16];
        vmo.read(0x80, &mut file_bytes).unwrap();
        assert_eq!(&file_bytes, b"0123456789abcdef", "the file bytes moved");

        let mut bss = [0u8; 64];
        vmo.read(0x90, &mut bss).unwrap();
        assert_eq!(bss, [0u8; 64], "the image's bytes leaked into the BSS");

        // The shared image itself must not have been zeroed: it is the exec
        // cache, and every later load of the same file reads it.
        let mut from_image = [0u8; 64];
        image.read(0x90, &mut from_image).unwrap();
        assert_eq!(from_image, [0xEE; 64], "the shared exec image was written");
    }

    #[test]
    fn load_from_elf_image_copies_writable_segments_instead_of_borrowing() {
        // PF_RW data segment: must be a private copy, not a borrower of the
        // shared image (that path corrupted busybox globals → SIGSEGV @ 0x2a).
        const PF_RW: u32 = 4 | 2; // PF_R | PF_W
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(1);
        img.put32(64, PT_LOAD);
        img.put32(64 + 4, PF_RW);
        img.put64(64 + 8, 0x80); // p_offset
        img.put64(64 + 16, 0x20_0080); // p_vaddr
        img.put64(64 + 24, 0x20_0080);
        img.put64(64 + 32, 16); // filesz
        img.put64(64 + 40, 16); // memsz
        img.put64(64 + 48, 0x1000);
        img.put(0x80, b"0123456789abcdef");
        img.shown(0x90);
        let bytes = img.bytes();
        let image = VmObject::new_paged(pages(bytes.len().max(PAGE_SIZE)));
        image.write(0, bytes).unwrap();
        let elf = parse_checked_elf(bytes).unwrap();
        let vmar = VmAddressRegion::new_root();
        let vmo = vmar.load_from_elf_image(&elf, &image).unwrap();
        assert!(
            !vmo.is_borrower(),
            "writable LOAD must not borrow the image"
        );
        let mut buf = [0u8; 16];
        vmo.read(0x80, &mut buf).unwrap();
        assert_eq!(&buf, b"0123456789abcdef");
    }

    /// The busybox ash crash at boot: `initvar` → `hashvar(NULL)`.
    ///
    /// Ash keeps its builtin variables' `name=value` pointers in `.rodata`
    /// (`varinit_data`). After a borrow-load those bytes must still be the
    /// file's, not demand-zero: a truncated exec image left them as NULL and
    /// every `/bin/sh` died on the first `movzbl (%rax)` of `hashvar`.
    ///
    /// The string and the pointer to it are **located** in the binary at hand,
    /// not spelled out. They were written down once as `0x57b160` / `0x5a729e`,
    /// against the Alpine static build this tree used to ship; the rootfs is
    /// built from Ubuntu packages now, so both addresses moved and the test
    /// failed on its first `assert_eq!` --- with bytes of the new busybox
    /// where it expected `IFS= \t\n`. Nobody saw it stop matching because it
    /// returns early where there is no built rootfs, which is every CI shard
    /// that does not build one.
    #[test]
    fn busybox_ash_varinit_data_survives_a_borrow_load() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../rootfs/x86_64/bin/busybox");
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(_) => return, // tree without a built rootfs (some CI shards)
        };
        if bytes.len() < 0x18_0000 || &bytes[..4] != b"\x7fELF" {
            return;
        }
        let elf = parse_checked_elf(&bytes).unwrap();
        // The LOAD that carries the ELF header is the one at file offset 0,
        // and its vaddr is this image's base: inside it, a file offset is a
        // virtual address minus that base.
        let first = elf
            .program_iter()
            .find(|ph| ph.get_type() == Ok(Type::Load) && ph.offset() == 0)
            .expect("busybox must have a LOAD at offset 0");
        let base = first.virtual_addr();
        const IFS: &[u8] = b"IFS= \t\n";
        let Some(ifs_off) = bytes.windows(IFS.len()).position(|w| w == IFS) else {
            return; // a busybox built without ash has no varinit_data
        };
        let ifs_va = base + ifs_off as u64;
        // `varinit_data[0].var_text`: the aligned 8-byte word that holds that
        // address. There is exactly one thing to look for here, which is why
        // the search is for the pointer and not for the table.
        let Some(ptr_off) = (0..bytes.len() - 8).step_by(8).find(|&off| {
            let mut word = [0u8; 8];
            word.copy_from_slice(&bytes[off..off + 8]);
            u64::from_le_bytes(word) == ifs_va
        }) else {
            return;
        };
        let ptr_va = base + ptr_off as u64;

        // Match `read_as_vmo`: content_size = file size, backing rounded up.
        let image = VmObject::new_paged_with_options(false, false, bytes.len()).unwrap();
        image.write(0, &bytes).unwrap();
        let vmar = VmAddressRegion::new_root();
        let seg = vmar.load_from_elf_image(&elf, &image).unwrap();
        assert!(
            seg.is_borrower(),
            "RX LOAD of busybox must borrow the image"
        );

        // Through the segment VMO, which is the first LOAD's, when that is
        // where the pointer lives. The reads through the mapping below are the
        // same claim and hold wherever it lives, so a busybox that puts its
        // `.rodata` in another segment skips this one instead of failing it.
        if ptr_off as u64 >= first.offset()
            && ptr_off as u64 + 8 <= first.offset() + first.file_size()
        {
            let mut got = [0u8; 8];
            seg.read(ptr_off, &mut got).unwrap();
            assert_eq!(
                u64::from_le_bytes(got),
                ifs_va,
                "varinit_data[0].var_text must still point at IFS= after borrow-load"
            );
        }
        // Through the user mapping (aspace-separate: root base is non-zero).
        let mut got2 = [0u8; 8];
        vmar.read_memory(vmar.addr() + ptr_va as usize, &mut got2)
            .unwrap();
        assert_eq!(u64::from_le_bytes(got2), ifs_va);
        let mut ifs = [0u8; 7];
        vmar.read_memory(vmar.addr() + ifs_va as usize, &mut ifs)
            .unwrap();
        assert_eq!(&ifs, IFS);
    }

    #[test]
    fn a_segment_with_more_bytes_in_the_file_than_in_memory_is_refused() {
        // `p_filesz > p_memsz` sizes the VMO for the memory image and then
        // writes the file image into it.
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(1);
        img.program_header(64, PT_LOAD, 0x80, 0x20_0000, (16, 0));
        img.put(0x80, b"0123456789abcdef");
        img.shown(0x90);
        let elf = parse_checked_elf(img.bytes()).unwrap();
        let vmar = VmAddressRegion::new_root();
        assert!(vmar.load_from_elf(&elf).is_err());
    }

    // ---- the dynamic-linking half ------------------------------------------
    //
    // Everything above is about the bounds of an image. These are about what
    // `relocate` and its helpers do with one that passed them: the path every
    // dynamically linked program takes, because the loader relocates the ELF
    // interpreter itself.

    /// `SHT_SYMTAB`, `SHT_RELA` and `SHT_DYNSYM`: the three section types the
    /// relocation half asks the parser for by name.
    const SHT_SYMTAB: u32 = 2;
    const SHT_RELA: u32 = 4;
    const SHT_DYNSYM: u32 = 11;

    /// A relocation type no arm names, so that a test can hand the loader one
    /// it must skip. The four it DOES name now come from module scope: this
    /// module used to carry its own copies of those four literals, which
    /// agreed with production's by luck and let `R_X86_64_64` be renumbered
    /// with every test still passing.
    const R_X86_64_TPOFF64: u32 = 18;

    /// One entry of a 64-bit symbol or relocation table.
    const ENTRY: usize = 24;

    /// Where the pieces of a relocation image sit. Every one is a multiple of
    /// eight, because `section_data` refuses a symbol or relocation table the
    /// file put at an odd address -- and [`Buffer`] is aligned to eight so
    /// that these offsets are the only thing deciding it.
    const SH_TABLE: usize = 64;
    const NAMES_AT: usize = 384;
    const STRINGS_AT: usize = 456;
    const SYMBOLS_AT: usize = 472;

    /// The section-name table of every image built here: one entry per name
    /// the loader looks for, so one table serves every test.
    const NAMES: &[u8] = b"\0.shstrtab\0.dynstr\0.dynsym\0.rela.dyn\0.rela.plt\0.strtab\0.symtab\0";
    /// The string table the symbols below are named out of. Both names are
    /// terminated: `str_at` has no name for a table that does not terminate,
    /// which is the panicking read it stands in for.
    const STRINGS: &[u8] = b"\0one\0two\0";
    const N_SHSTRTAB: u32 = 1;
    const N_DYNSTR: u32 = 11;
    const N_DYNSYM: u32 = 19;
    const N_RELA_DYN: u32 = 27;
    const N_RELA_PLT: u32 = 37;
    const N_STRTAB: u32 = 47;
    const N_SYMTAB: u32 = 55;

    /// One symbol: its name's offset in the string table, its section index,
    /// its value. A section index of zero is an undefined symbol.
    type Sym = (u32, u16, u64);
    /// One relocation: where it writes, which symbol it names, its type, its
    /// addend.
    type Rela = (u64, u32, u32, i64);

    /// An image carrying a string table, a symbol table and one relocation
    /// section: all `relocate` reads.
    ///
    /// `sym_name` and `rela_name` pick which names the two tables go under, so
    /// one builder makes a `.dynsym`/`.rela.dyn` image, a `.rela.plt` one, and
    /// the `.strtab`/`.symtab` pair `get_symbol_address` reads instead. The
    /// two `*_type` arguments are the `sh_type` the file claims, which is what
    /// `section_data` checks its answer against.
    #[allow(clippy::too_many_arguments)]
    fn tables_image(
        str_name: u32,
        sym_name: u32,
        sym_type: u32,
        syms: &[Sym],
        rela_name: u32,
        rela_type: u32,
        relas: &[Rela],
    ) -> Image {
        let mut img = Image::elf64();
        img.shoff(SH_TABLE as u64);
        img.shnum(5);
        img.shstrndx(1);
        let rela_at = SYMBOLS_AT + syms.len() * ENTRY;
        img.section_header(SH_TABLE, 0, 0, 0, 0); // SHT_NULL
        img.section_header(
            SH_TABLE + 64,
            N_SHSTRTAB,
            SHT_STRTAB,
            NAMES_AT as u64,
            NAMES.len() as u64,
        );
        img.section_header(
            SH_TABLE + 128,
            str_name,
            SHT_STRTAB,
            STRINGS_AT as u64,
            STRINGS.len() as u64,
        );
        img.section_header(
            SH_TABLE + 192,
            sym_name,
            sym_type,
            SYMBOLS_AT as u64,
            (syms.len() * ENTRY) as u64,
        );
        img.section_header(
            SH_TABLE + 256,
            rela_name,
            rela_type,
            rela_at as u64,
            (relas.len() * ENTRY) as u64,
        );
        img.put(NAMES_AT, NAMES);
        img.put(STRINGS_AT, STRINGS);
        for (i, &(name, shndx, value)) in syms.iter().enumerate() {
            img.symbol(SYMBOLS_AT + i * ENTRY, name, shndx, value);
        }
        for (i, &(offset, sym, ty, addend)) in relas.iter().enumerate() {
            img.relocation(rela_at + i * ENTRY, offset, sym, ty, addend);
        }
        img.shown(rela_at + relas.len() * ENTRY);
        img
    }

    /// The common case: a `.dynsym` and a `.rela.dyn`, both of the type they
    /// claim to be.
    fn reloc_image(syms: &[Sym], relas: &[Rela]) -> Image {
        tables_image(
            N_DYNSTR, N_DYNSYM, SHT_DYNSYM, syms, N_RELA_DYN, SHT_RELA, relas,
        )
    }

    /// A root address space with one writable page at its own start, which is
    /// where the relocations below write: every `r_offset` here is an offset
    /// into that page.
    fn vmar_with_a_page() -> Arc<VmAddressRegion> {
        let vmar = VmAddressRegion::new_root();
        vmar.map_at(
            0,
            VmObject::new_paged(1),
            0,
            PAGE_SIZE,
            MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER,
        )
        .expect("the page the relocations write to could not be mapped");
        vmar
    }

    /// The word at `offset` into that page.
    fn word_at(vmar: &Arc<VmAddressRegion>, offset: usize) -> usize {
        let mut bytes = [0u8; core::mem::size_of::<usize>()];
        vmar.read_memory(vmar.addr() + offset, &mut bytes)
            .expect("the page the relocation wrote to could not be read");
        usize::from_ne_bytes(bytes)
    }

    #[test]
    fn a_symbol_relocation_writes_the_symbol_s_address_plus_its_addend() {
        // `S + A`: three symbols, so the index is read rather than assumed,
        // and an odd number of them -- a table of 24-byte entries divides by
        // 16 as well whenever the count is even.
        let img = reloc_image(
            &[(1, 1, 0x10), (1, 1, 0x40), (5, 1, 0x80)],
            &[(0x18, 1, R_X86_64_GLOB_DAT, 0x08)],
        );
        let elf = parse_checked_elf(img.bytes()).unwrap();
        let vmar = vmar_with_a_page();

        elf.relocate(vmar.clone(), &vmar).unwrap();

        assert_eq!(word_at(&vmar, 0x18), vmar.addr() + 0x40 + 0x08);
    }

    #[test]
    fn a_base_relative_relocation_writes_the_base_plus_the_addend() {
        // `B + A`, which names no symbol: a `.dynsym` need not even be there.
        let img = reloc_image(&[], &[(0x20, 0, R_X86_64_RELATIVE, 0x100)]);
        let elf = parse_checked_elf(img.bytes()).unwrap();
        let vmar = vmar_with_a_page();

        elf.relocate(vmar.clone(), &vmar).unwrap();

        assert_eq!(word_at(&vmar, 0x20), vmar.addr() + 0x100);
    }

    #[test]
    fn a_relocation_writes_a_whole_word_and_not_half_of_one() {
        // The value is an address in the process's own address space, so its
        // upper half is the half that says which process. A four-byte write
        // leaves the other four as they were.
        let img = reloc_image(&[], &[(0x28, 0, R_X86_64_RELATIVE, 0)]);
        let elf = parse_checked_elf(img.bytes()).unwrap();
        let vmar = vmar_with_a_page();
        assert!(
            vmar.addr() >> 32 != 0,
            "this test needs a base whose upper half is not zero: {:#x}",
            vmar.addr()
        );

        elf.relocate(vmar.clone(), &vmar).unwrap();

        assert_eq!(word_at(&vmar, 0x28), vmar.addr());
    }

    #[test]
    fn the_relocations_of_the_procedure_linkage_table_are_applied_too() {
        // `.rela.plt` holds the JUMP_SLOT entries that back the PLT. Reading
        // only `.rela.dyn` leaves every call going through an unrelocated
        // stub, which lands on a low address and faults with Invalid Opcode.
        let img = tables_image(
            N_DYNSTR,
            N_DYNSYM,
            SHT_DYNSYM,
            &[(1, 1, 0x60)],
            N_RELA_PLT,
            SHT_RELA,
            &[(0x30, 0, R_X86_64_JUMP_SLOT, 0)],
        );
        let elf = parse_checked_elf(img.bytes()).unwrap();
        let vmar = vmar_with_a_page();

        elf.relocate(vmar.clone(), &vmar).unwrap();

        assert_eq!(word_at(&vmar, 0x30), vmar.addr() + 0x60);
    }

    #[test]
    fn a_symbol_index_outside_the_symbol_table_is_skipped() {
        // The index is a `u32` the file chose, and indexing the slice with it
        // panicked the kernel on any entry naming a symbol past the end.
        let img = reloc_image(&[(1, 1, 0x40)], &[(0x18, 7, R_X86_64_JUMP_SLOT, 0)]);
        let elf = parse_checked_elf(img.bytes()).unwrap();
        let vmar = vmar_with_a_page();

        elf.relocate(vmar.clone(), &vmar).unwrap();

        assert_eq!(
            word_at(&vmar, 0x18),
            0,
            "a relocation naming a symbol that is not there still wrote"
        );
    }

    #[test]
    fn an_undefined_symbol_is_left_to_the_dynamic_linker_in_user_space() {
        // `shndx == 0` is a symbol this loader has no address for. Writing
        // one would put the image's own base where a real address belongs.
        let img = reloc_image(&[(1, 0, 0x40)], &[(0x18, 0, R_X86_64_64, 0x08)]);
        let elf = parse_checked_elf(img.bytes()).unwrap();
        let vmar = vmar_with_a_page();

        elf.relocate(vmar.clone(), &vmar).unwrap();

        assert_eq!(word_at(&vmar, 0x18), 0, "an undefined symbol was resolved");
    }

    #[test]
    fn a_relocation_type_no_arm_names_is_skipped_rather_than_unimplemented() {
        // A TLS relocation, which this loader does not apply. It used to be
        // an `unimplemented!()`, so one user program took the kernel down.
        let img = reloc_image(&[(1, 1, 0x40)], &[(0x18, 0, R_X86_64_TPOFF64, 0)]);
        let elf = parse_checked_elf(img.bytes()).unwrap();
        let vmar = vmar_with_a_page();

        elf.relocate(vmar.clone(), &vmar).unwrap();

        assert_eq!(word_at(&vmar, 0x18), 0);
    }

    #[test]
    fn a_relocation_whose_target_is_outside_the_address_space_is_refused() {
        // `base + r_offset` was an unchecked add reached once per entry. In
        // debug that panicked from `execve`; in release it wrapped, and the
        // wrapped address could land inside another mapping of the same
        // process, so the relocation wrote a word where it was never meant to.
        let img = reloc_image(&[], &[(u64::MAX - 0x10, 0, R_X86_64_RELATIVE, 0)]);
        let elf = parse_checked_elf(img.bytes()).unwrap();
        let vmar = vmar_with_a_page();

        assert_eq!(
            elf.relocate(vmar.clone(), &vmar),
            Err("relocation target outside the address space")
        );
    }

    #[test]
    fn a_relocation_that_straddles_the_end_of_its_mapping_writes_what_fits() {
        // The one-entry mapping cache answers "not mine" for a write that
        // starts inside a mapping and ends outside it, and the clamped write
        // through the whole address space is what is left to do it.
        let img = reloc_image(&[], &[((PAGE_SIZE - 4) as u64, 0, R_X86_64_RELATIVE, 0x11)]);
        let elf = parse_checked_elf(img.bytes()).unwrap();
        let vmar = vmar_with_a_page();

        elf.relocate(vmar.clone(), &vmar).unwrap();

        let mut tail = [0u8; 4];
        vmar.read_memory(vmar.addr() + PAGE_SIZE - 4, &mut tail)
            .unwrap();
        let want = (vmar.addr() + 0x11).to_ne_bytes();
        assert_eq!(&tail, &want[..4], "the part that fits was not written");
    }

    #[test]
    fn an_image_with_no_relocation_section_is_refused() {
        // Both names, not just the first: the caller takes an error here as
        // "nothing to relocate".
        let img = three_sections();
        let elf = parse_checked_elf(img.bytes()).unwrap();
        let vmar = vmar_with_a_page();

        assert_eq!(
            elf.relocate(vmar.clone(), &vmar),
            Err(".rela.dyn not found")
        );
    }

    #[test]
    fn a_relocation_section_whose_bytes_do_not_divide_into_entries_is_refused() {
        // 24 bytes per entry. `zero::read_array` ASSERTS that the section
        // divides exactly, so a section one entry short of whole panicked the
        // kernel -- and 32 bytes divides by eight, which is the alignment,
        // and by nothing else that matters.
        let mut img = reloc_image(&[], &[(0x20, 0, R_X86_64_RELATIVE, 0x100)]);
        img.section_header(SH_TABLE + 256, N_RELA_DYN, SHT_RELA, SYMBOLS_AT as u64, 32);
        img.shown(SYMBOLS_AT + 32);
        let elf = parse_checked_elf(img.bytes()).unwrap();
        let vmar = vmar_with_a_page();

        assert_eq!(
            elf.relocate(vmar.clone(), &vmar),
            Err("corrupted relocation section")
        );
    }

    #[test]
    fn a_relocation_section_the_file_put_at_an_odd_address_is_refused() {
        // `slice::from_raw_parts` on a misaligned address is undefined
        // behaviour however whole the entries are, and the debug build's
        // check for it does not unwind: the machine aborts where a kernel
        // cannot even say what happened.
        let mut img = reloc_image(&[], &[(0x20, 0, R_X86_64_RELATIVE, 0x100)]);
        img.section_header(
            SH_TABLE + 256,
            N_RELA_DYN,
            SHT_RELA,
            (SYMBOLS_AT + 4) as u64,
            ENTRY as u64,
        );
        img.shown(SYMBOLS_AT + 4 + ENTRY);
        let elf = parse_checked_elf(img.bytes()).unwrap();
        let vmar = vmar_with_a_page();

        assert_eq!(
            elf.relocate(vmar.clone(), &vmar),
            Err("corrupted relocation section")
        );
    }

    #[test]
    fn an_image_with_no_dynamic_symbol_table_has_none() {
        let img = three_sections();
        let elf = parse_checked_elf(img.bytes()).unwrap();

        assert_eq!(elf.dynsym().err(), Some(".dynsym not found"));
    }

    #[test]
    fn the_dynamic_symbol_table_is_the_section_of_that_name_read_as_symbols() {
        let img = reloc_image(&[(1, 1, 0x10), (5, 1, 0x40), (1, 2, 0x80)], &[]);
        let elf = parse_checked_elf(img.bytes()).unwrap();

        let syms = elf.dynsym().expect("the .dynsym of this image is whole");

        assert_eq!(syms.len(), 3);
        assert_eq!(syms[1].value(), 0x40);
        assert_eq!(syms[2].shndx(), 2);
    }

    #[test]
    fn a_dynamic_symbol_table_of_the_wrong_type_is_corrupted_rather_than_read() {
        // `sh_type` is what the parser dispatches on, so a `.dynsym` the file
        // calls a string table is handed back as one -- and asking for it by
        // name is what keeps the parser from being asked at all.
        let img = tables_image(
            N_DYNSTR,
            N_DYNSYM,
            SHT_STRTAB,
            &[(1, 1, 0x40)],
            N_RELA_DYN,
            SHT_RELA,
            &[],
        );
        let elf = parse_checked_elf(img.bytes()).unwrap();

        assert_eq!(elf.dynsym().err(), Some("corrupted .dynsym"));
    }

    #[test]
    fn a_symbol_is_found_by_its_name_in_the_static_symbol_table() {
        let img = tables_image(
            N_STRTAB,
            N_SYMTAB,
            SHT_SYMTAB,
            &[(1, 1, 0x10), (5, 1, 0x40)],
            N_RELA_DYN,
            SHT_RELA,
            &[],
        );
        let elf = parse_checked_elf(img.bytes()).unwrap();

        assert_eq!(elf.get_symbol_address("two"), Some(0x40));
        assert_eq!(elf.get_symbol_address("one"), Some(0x10));
        assert_eq!(elf.get_symbol_address("three"), None);
    }

    #[test]
    fn the_dynamic_symbol_table_is_not_where_a_static_symbol_is_looked_up() {
        // `.dynsym` and `.symtab` are different sections with the same shape,
        // and the names they index live in different string tables.
        let img = reloc_image(&[(1, 1, 0x10)], &[]);
        let elf = parse_checked_elf(img.bytes()).unwrap();

        assert_eq!(elf.get_symbol_address("one"), None);
    }

    /// The `p_flags` of the one segment of an image, as page flags.
    fn segment_flags(pf: u32) -> MMUFlags {
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(1);
        img.program_header(64, PT_LOAD, 0x80, 0x20_0000, (16, 16));
        img.put32(64 + 4, pf);
        img.put(0x80, b"0123456789abcdef");
        img.shown(0x90);
        let elf = parse_checked_elf(img.bytes()).unwrap();
        elf.program_iter()
            .next()
            .expect("the image has one segment")
            .flags()
            .to_mmu_flags()
    }

    #[test]
    fn each_segment_permission_becomes_the_page_permission_of_its_own_name() {
        // `PF_R`, `PF_W` and `PF_X` are bits 2, 1 and 0 of `p_flags`. Giving
        // a read-only segment execute permission is the difference between a
        // page fault and running whatever the file put there.
        assert_eq!(segment_flags(4), MMUFlags::USER | MMUFlags::READ);
        assert_eq!(segment_flags(2), MMUFlags::USER | MMUFlags::WRITE);
        assert_eq!(segment_flags(1), MMUFlags::USER | MMUFlags::EXECUTE);
        assert_eq!(
            segment_flags(4 | 2),
            MMUFlags::USER | MMUFlags::READ | MMUFlags::WRITE
        );
    }

    #[test]
    fn every_segment_of_an_image_is_mapped_for_the_process_and_not_the_kernel() {
        // A segment that asks for nothing still belongs to the process: a
        // mapping without `USER` is one the program it was loaded for cannot
        // touch.
        assert_eq!(segment_flags(0), MMUFlags::USER);
    }

    #[test]
    fn an_image_with_no_load_segment_has_no_size() {
        // The size is what the caller carves the image's VMAR out of, so a
        // page for an image that maps nothing is address space nothing can
        // use -- and this is the sum that used to wrap before `pages()`.
        let img = Image::elf64();
        let elf = parse_checked_elf(img.bytes()).unwrap();

        assert_eq!(elf.load_segment_size(), 0);
    }

    #[test]
    fn a_second_relocation_into_the_same_mapping_goes_through_the_cache() {
        // `Vmar::write_memory` re-resolves the mapping with a linear scan of
        // the VMAR on every call, and a PIE binary carries thousands of
        // entries into one or two mappings, so the first write keeps its
        // mapping and every later one asks that mapping first. Two entries in
        // one page is the smallest image that takes the cached path at all.
        let img = reloc_image(
            &[],
            &[
                (0x40, 0, R_X86_64_RELATIVE, 0x11),
                (0x48, 0, R_X86_64_RELATIVE, 0x22),
            ],
        );
        let elf = parse_checked_elf(img.bytes()).unwrap();
        let vmar = vmar_with_a_page();

        elf.relocate(vmar.clone(), &vmar).unwrap();

        assert_eq!(word_at(&vmar, 0x40), vmar.addr() + 0x11);
        assert_eq!(word_at(&vmar, 0x48), vmar.addr() + 0x22);
    }

    /// A header whose numbers do not fit in an address: `p_filesz` one page
    /// short of the whole address space, and a `p_offset` so high that the
    /// first byte past the segment has no address at all. Saturating is what
    /// turns both into "past the end of the image", which falls back to the
    /// copy path and is refused there; an add that wraps turns them into a
    /// small window that passes every bound and hands the process a borrower
    /// over bytes the file never had.
    ///
    /// A file says these numbers, so a file can say these numbers.
    #[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
    #[test]
    fn a_segment_whose_numbers_do_not_fit_in_an_address_is_refused() {
        // `p_filesz` wraps when the page offset is added to it. The page
        // offset must not be zero, or there is nothing to add.
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(1);
        img.program_header(64, PT_LOAD, 0x2040, 0x2040, (u64::MAX, 0x1000));
        img.shown(120);
        let elf = ElfFile::new(img.bytes()).unwrap();
        let file = image_of(3, &[]);
        let ph = elf.program_iter().next().unwrap();
        assert_eq!(
            make_vmo_from_image(&elf, &file, ph).err(),
            Some(ZxError::INVALID_ARGS),
            "a file size that wraps when the page offset is added to it"
        );

        // And `p_offset` so high that the end of the segment wraps.
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(1);
        img.program_header(64, PT_LOAD, 0xffff_ffff_ffff_f000, 0, (0x2000, 0x2000));
        img.shown(120);
        let elf = ElfFile::new(img.bytes()).unwrap();
        let ph = elf.program_iter().next().unwrap();
        assert_eq!(
            make_vmo_from_image(&elf, &file, ph).err(),
            Some(ZxError::INVALID_ARGS),
            "an offset whose segment ends past the end of the address space"
        );
    }

    /// The zeroing of the last file page (Linux `padzero`) stops at the end
    /// of the OBJECT, not at the end of the file page: a segment whose
    /// `p_filesz` reaches past its `p_memsz` has nowhere to put those bytes,
    /// and zeroing where they would have been is a write past the end of a
    /// one-page object -- which fails the whole `execve`, for a tail that is
    /// not mapped in the first place.
    #[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
    #[test]
    fn the_tail_of_a_borrowed_page_is_zeroed_only_as_far_as_the_object_reaches() {
        let mut img = Image::elf64();
        img.phoff(64);
        img.phnum(1);
        // One page of memory, a page and a half of file bytes behind it.
        img.program_header(64, PT_LOAD, 0x1000, 0x1000, (0x1800, 0x1000));
        img.shown(120);
        let elf = ElfFile::new(img.bytes()).unwrap();
        let file = image_of(3, &[0x1000, 0x1fff]);
        let ph = elf.program_iter().next().unwrap();

        let (vmo, borrowed) = make_vmo_from_image(&elf, &file, ph).expect("borrowed");
        assert!(borrowed, "the segment lines up, so it borrows the image");
        assert_eq!(vmo.len(), PAGE_SIZE, "one page of memory is one page");
        // And what it does show is the file's own bytes.
        let mut got = [0u8; 1];
        vmo.read(0, &mut got).unwrap();
        assert_eq!(got[0], 0x00, "the first byte of the segment");
        vmo.read(0xfff, &mut got).unwrap();
        assert_eq!(got[0], 0xff, "the last byte the object reaches");
    }
}

#[cfg(test)]
mod reloc_type_tests {
    //! The ten relocation numbers, which used to live inside `relocate`'s
    //! body where nothing could name them.
    //!
    //! Only three of them were pinned, and only as a side effect of the write
    //! each one makes; the five belonging to aarch64 and riscv64 were numbers
    //! nothing here could check by running anything, and this host cannot
    //! boot either arch. Every number below is written out from `elf/elf.h`,
    //! and every call passes the raw number rather than the constant, so that
    //! two of them swapping places is a failure and not a rename.
    //!
    //! What is NOT tested here is that no two of the ten share a number, and
    //! on purpose: all ten appear as patterns of one `match` in `reloc_kind`,
    //! so a collision is an unreachable pattern, and this crate denies
    //! warnings. Mutating `R_RISCV_64` to 3 does not fail a test, it fails to
    //! compile -- a stronger guarantee than any assertion could give, and one
    //! that would be worth replacing with a test only if that `match` ever
    //! became a chain of `if`s.

    use super::*;

    /// `R_X86_64_64` is the one that shows why a test can be insensitive by
    /// construction: the only test that fed the loader type 1 asserts that
    /// NOTHING was written (an undefined symbol is left to the dynamic
    /// linker), and a type classified as unknown also writes nothing. A test
    /// that asserts an absence cannot pin the number that chose the branch.
    #[test]
    fn the_relocation_types_are_the_numbers_glibc_elf_h_gives() {
        for (name, actual, expected) in [
            ("R_X86_64_64", R_X86_64_64, 1),
            ("R_RISCV_64", R_RISCV_64, 2),
            ("R_RISCV_RELATIVE", R_RISCV_RELATIVE, 3),
            ("R_RISCV_JUMP_SLOT", R_RISCV_JUMP_SLOT, 5),
            ("R_AARCH64_ABS64", R_AARCH64_ABS64, 257),
            ("R_X86_64_GLOB_DAT", R_X86_64_GLOB_DAT, 6),
            ("R_X86_64_JUMP_SLOT", R_X86_64_JUMP_SLOT, 7),
            ("R_X86_64_RELATIVE", R_X86_64_RELATIVE, 8),
            ("R_X86_64_IRELATIVE", R_X86_64_IRELATIVE, 37),
            ("R_AARCH64_GLOB_DAT", R_AARCH64_GLOB_DAT, 1025),
            ("R_AARCH64_JUMP_SLOT", R_AARCH64_JUMP_SLOT, 1026),
            ("R_AARCH64_RELATIVE", R_AARCH64_RELATIVE, 1027),
        ] {
            assert_eq!(actual, expected, "{}", name);
        }
    }

    // Relocation types are processor-specific (ELF gABI, "Relocation"): the
    // same number means a different relocation on each machine, so a type is
    // only ever classified together with the image's `e_machine`.
    const X86_64: Machine = Machine::X86_64;
    const AARCH64: Machine = Machine::AArch64;
    const RISCV: Machine = Machine::Other(EM_RISCV);

    #[test]
    fn every_symbol_resolving_type_is_classified_as_one() {
        // x86_64 (AMD64 psABI table 4.10): direct 64-bit, GOT entry, PLT
        // entry. riscv64 (psABI): direct 64-bit and PLT entry. aarch64 (ELF
        // for the Arm 64-bit Architecture): ABS64, GOT entry, PLT entry.
        for (machine, ty) in [
            (X86_64, 1u32),
            (X86_64, 6),
            (X86_64, 7),
            (RISCV, 2),
            (RISCV, 5),
            (AARCH64, 257),
            (AARCH64, 1025),
            (AARCH64, 1026),
        ] {
            assert_eq!(
                reloc_kind(machine, ty),
                RelocKind::Symbol,
                "{:?} type {}",
                machine,
                ty
            );
        }
    }

    /// The one that costs on an arch nobody here can boot: nearly every entry
    /// of a PIE binary's `.rela.dyn` is base-relative, so an arch dropped
    /// from this class does not fail loudly. It loads a binary whose every
    /// internal pointer is left unrelocated.
    #[test]
    fn every_base_relative_type_is_classified_as_one() {
        for (machine, ty) in [(X86_64, 8u32), (RISCV, 3), (AARCH64, 1027)] {
            assert_eq!(
                reloc_kind(machine, ty),
                RelocKind::BaseRelative,
                "{:?} type {}",
                machine,
                ty
            );
        }
    }

    #[test]
    fn the_ifunc_type_is_its_own_kind_and_neither_of_the_other_two() {
        // Writing `B + A` for one would put the ADDRESS OF THE RESOLVER in
        // the GOT slot instead of what the resolver returns, so every call
        // through that slot would re-enter the resolver as if it were the
        // function it selects.
        assert_eq!(reloc_kind(X86_64, 37), RelocKind::Irelative);
        // 37 is only IRELATIVE on x86_64; elsewhere it is something else.
        assert_eq!(reloc_kind(RISCV, 37), RelocKind::Unknown);
        assert_eq!(reloc_kind(AARCH64, 37), RelocKind::Unknown);
    }

    /// A type this loader does not apply must never be mistaken for one it
    /// does: the two classes it could fall into both WRITE A WORD, through an
    /// address the file chose.
    #[test]
    fn a_type_this_loader_does_not_apply_is_never_mistaken_for_one_it_does() {
        for (machine, ty) in [
            // 0 is `R_*_NONE` everywhere.
            (X86_64, 0u32),
            (RISCV, 0),
            (AARCH64, 0),
            // x86_64: 2 is R_X86_64_PC32 (32-bit, S + A - P) and 3 is
            // R_X86_64_GOT32 -- the riscv64 numbers for 64 and RELATIVE,
            // which wrote an absolute 64-bit word over a 32-bit field.
            // 4, 5, 18, 36 and 38 are PLT32, COPY, TPOFF64, TLSDESC and
            // RELATIVE64.
            (X86_64, 2),
            (X86_64, 3),
            (X86_64, 4),
            (X86_64, 5),
            (X86_64, 18),
            (X86_64, 36),
            (X86_64, 38),
            // 257 is ABS64 on aarch64 only, and the aarch64 numbers are
            // nothing on the other two.
            (X86_64, 257),
            (RISCV, 257),
            (X86_64, 1025),
            (RISCV, 1027),
            // riscv64 and aarch64 do not have the x86_64 numbers.
            (RISCV, 1),
            (RISCV, 6),
            (RISCV, 8),
            (AARCH64, 1),
            (AARCH64, 7),
            (AARCH64, 8),
            (AARCH64, 1024),
            (AARCH64, 1028),
            // And a machine the loader does not know relocates nothing.
            (Machine::X86, 1),
            (Machine::X86, 8),
        ] {
            assert_eq!(
                reloc_kind(machine, ty),
                RelocKind::Unknown,
                "{:?} type {}",
                machine,
                ty
            );
        }
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
mod irelative_sentinel_tests {
    use super::*;

    /// The sentinel is not null, and it lives in the first page.
    ///
    /// Both halves are load-bearing and neither is visible from the function
    /// that uses them: it resolves relocations by *executing* user code, so
    /// there is no test to write against the function itself. Null would let
    /// a resolver's own NULL-derived bug look like a clean return; a sentinel
    /// outside the first page can fall inside a mapped image, and then no
    /// resolver ever faults and the whole batch is abandoned on the first
    /// entry -- the IFUNC path silently never working again, which is the
    /// symptom this code exists to cure.
    #[test]
    fn the_sentinel_is_not_null_and_sits_in_the_page_no_image_covers() {
        assert_ne!(
            IRELATIVE_SENTINEL_RETURN, 0,
            "a resolver that jumps through a null pointer must not look like a clean return"
        );
        assert!(
            IRELATIVE_SENTINEL_RETURN < PAGE_SIZE,
            "the first page is the one page no image is mapped over"
        );
        assert_eq!(IRELATIVE_SENTINEL_RETURN, 0x8);
    }

    /// A clean return is this address AND an instruction fetch, both.
    #[test]
    fn a_clean_return_is_the_exact_address_and_an_instruction_fetch() {
        assert!(is_irelative_sentinel_return(
            IRELATIVE_SENTINEL_RETURN,
            MMUFlags::EXECUTE
        ));
        // The real fault carries the rest of the access bits too.
        assert!(is_irelative_sentinel_return(
            IRELATIVE_SENTINEL_RETURN,
            MMUFlags::READ | MMUFlags::EXECUTE | MMUFlags::USER
        ));
    }

    /// A fault next door to the sentinel is a crash, not a return.
    ///
    /// A resolver that jumps through a small bogus value lands near zero, not
    /// on the sentinel. Read as a return, its RAX -- whatever it happened to
    /// hold -- goes into a live GOT slot, and the next call through that slot
    /// jumps to it.
    #[test]
    fn a_fault_at_a_neighbouring_address_is_not_a_return() {
        // `wrapping_sub` so that this test, and not the compiler, is what
        // reports a sentinel moved to zero: `0 - 1` is a const-evaluation
        // overflow, and a build that fails names the arithmetic here instead
        // of the invariant above.
        for vaddr in [
            0,
            1,
            IRELATIVE_SENTINEL_RETURN.wrapping_sub(1),
            IRELATIVE_SENTINEL_RETURN + 1,
            PAGE_SIZE,
            usize::MAX,
        ] {
            assert!(
                !is_irelative_sentinel_return(vaddr, MMUFlags::EXECUTE),
                "{:#x} is not the sentinel",
                vaddr
            );
        }
    }

    /// A resolver that DEREFERENCED the sentinel has not returned either.
    #[test]
    fn a_read_or_a_write_of_the_sentinel_is_not_a_return() {
        for flags in [
            MMUFlags::empty(),
            MMUFlags::READ,
            MMUFlags::WRITE,
            MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER,
        ] {
            assert!(
                !is_irelative_sentinel_return(IRELATIVE_SENTINEL_RETURN, flags),
                "a {:?} fault is the resolver touching the address, not returning to it",
                flags
            );
        }
    }

    /// The sentinel is seeded in the last word that fits inside the page.
    ///
    /// `ret` reads the word AT the stack pointer, so it has to be a word that
    /// is actually inside the scratch page. Seeded at the top instead, the
    /// eight bytes written are the ones after the page.
    #[test]
    fn the_sentinel_is_seeded_in_the_last_word_that_fits_in_the_page() {
        let word = core::mem::size_of::<usize>();
        for scratch in [0x1000, 0x4000, 0x7fff_ffff_f000] {
            let sp = irelative_scratch_sp(scratch);
            assert!(sp >= scratch, "inside the page, not before it");
            assert!(
                sp + word <= scratch + PAGE_SIZE,
                "the whole word has to fit inside the page"
            );
            assert_eq!(
                sp + word,
                scratch + PAGE_SIZE,
                "and it is the LAST word that fits, so a push has room below it"
            );
            assert_eq!(sp % word, 0, "a word-aligned stack pointer");
        }
    }
}
