//! The image `execve` runs, taken the way Linux takes it.
//!
//! `execve` used to read the whole file into a private VMO before the program
//! ran a single instruction (`read_as_vmo`): 16 KiB at a time, one request
//! after another, through the served file system and the served disk. For a
//! 100 MB program that is ~6,400 round trips (3.1 s of a 3.5 s start in QEMU),
//! and above `ELF_VMO_CACHE_FILE_MAX` (64 MiB) every launch paid it again.
//!
//! Linux reads the headers and maps the file: a page of it is read when the
//! program first touches it, from the page cache that `mmap` and `read(2)`
//! share. A dynamically linked program here is now run the same way: the
//! image is the file's page cache ([`crate::fs::exec_cache_vmo`]), the loader
//! parses a copy of the headers alone ([`Head`]), and the read-only segments
//! borrow the cache's pages lazily (`load_from_elf_image_ext`).
//!
//! What stays on the old path: static programs (the loader relocates a
//! static-pie from its section table, which the head does not carry), `#!`
//! scripts, 32-bit images, libos (whose loader patches `rcore_syscall_entry`
//! from the symbol table), and every program when the boot option
//! `EXECLAZY=0` is given.

use {
    super::exec_stats::{self, Fallback},
    crate::error::LxResult,
    crate::fs::exec_content::{self, ContentKey},
    crate::fs::INodeExt,
    alloc::{sync::Arc, vec, vec::Vec},
    core::convert::{TryFrom, TryInto},
    core::sync::atomic::{AtomicBool, Ordering},
    rcore_fs::vfs::{FileType, INode},
    zircon_object::{object::KernelObject, vm::VmObject},
};

/// Whether `execve` may run a program from its page cache (`EXECLAZY=0`
/// turns it off).
static LAZY: AtomicBool = AtomicBool::new(true);

/// Turn running programs from the page cache on or off (`EXECLAZY`).
pub fn set_lazy_exec(on: bool) {
    LAZY.store(on, Ordering::Relaxed);
}

/// Whether `execve` runs programs from the page cache.
pub fn lazy_exec() -> bool {
    LAZY.load(Ordering::Relaxed)
}

/// The most bytes of headers a program may need read before it runs: the
/// ELF header, the program headers and the `PT_INTERP` / `PT_NOTE` contents,
/// which a linker puts in the first page. A file that places them further
/// in takes the old path.
const HEAD_MAX: usize = 256 * 1024;

const EHDR64: usize = 64;
const PHENT64: usize = 56;
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const PT_INTERP: u32 = 3;
const PT_NOTE: u32 = 4;
/// `e_phnum` of a file whose real count lives in section 0.
const PN_XNUM: usize = 0xffff;

/// The image an `execve` is about to run.
pub struct ExecImage {
    /// The file's bytes: its page cache, or a private copy of the whole file.
    pub vmo: Arc<VmObject>,
    /// The file's size: the page cache is longer, to the end of its last page.
    pub len: usize,
    /// What hunter keeps its verdicts under: the private copy's object id, or
    /// the token of the page cache's bytes (see `fs::exec_content`); 0 (none)
    /// while the page cache gives no token.
    pub image_id: u64,
    /// The token's terms, to be checked again once hunter has read the bytes.
    pub(super) content: Option<(ContentKey, (usize, usize))>,
    /// The headers the loader parses, when the image is the page cache.
    pub(super) head: Option<Head>,
}

impl ExecImage {
    /// The image of `inode`, found at `path`.
    pub fn of(inode: &Arc<dyn INode>, path: &str) -> LxResult<Self> {
        let why = if lazy_exec() && !kernel_hal::LIBOS {
            match Self::from_page_cache(inode, path) {
                Ok(image) => {
                    exec_stats::note_lazy(image.len);
                    return Ok(image);
                }
                Err(why) => why,
            }
        } else {
            Fallback::Off
        };
        let vmo = inode.read_as_vmo_cached()?;
        exec_stats::note_whole(vmo.content_size(), why);
        Ok(Self {
            len: vmo.content_size(),
            image_id: vmo.id(),
            vmo,
            content: None,
            head: None,
        })
    }

    /// Hunter's appraisal of the image, under `names`. A verdict on the page
    /// cache is kept only if its bytes stood still while they were read: if
    /// a write ran meanwhile, or a `MAP_SHARED` mapping was handed out, it
    /// is forgotten again, and the next `execve` reads them all once more.
    pub fn appraise(&self, names: &[&str]) -> bool {
        let ok =
            crate::fs::hunter_config::appraise_bytes(names, &self.vmo, self.image_id, self.len);
        if let Some((key, cache)) = &self.content {
            if !key.still_holds(|| crate::fs::may_be_shared(*cache)) {
                hunter::forget_image(key.token);
            }
        }
        ok
    }

    /// Whether the program runs from the file's page cache.
    pub fn is_lazy(&self) -> bool {
        self.head.is_some()
    }

    pub(super) fn from_page_cache(inode: &Arc<dyn INode>, path: &str) -> Result<Self, Fallback> {
        let md = inode.metadata().map_err(|_| Fallback::NotFile)?;
        if md.type_ != FileType::File || md.size == 0 {
            return Err(Fallback::NotFile);
        }
        let vmo = crate::fs::exec_cache_vmo(inode, path, md.size).ok_or(Fallback::NoCache)?;
        // The token first: the headers read below are bytes it stands for.
        let cache = crate::fs::exec_cache_key(&**inode, &md);
        let content = exec_content::key_of(&md, vmo.id(), || crate::fs::may_be_shared(cache))
            .map(|key| (key, cache));
        let head = Head::read(&vmo, md.size).ok_or_else(|| why_no_head(&vmo, md.size))?;
        Ok(Self {
            vmo,
            len: md.size,
            image_id: content.as_ref().map_or(0, |(key, _)| key.token),
            content,
            head: Some(head),
        })
    }
}

/// Why [`Head::read`] refused the `file_len`-byte file in `vmo`: asked only
/// once it has, for the `exec images` line.
fn why_no_head(vmo: &VmObject, file_len: usize) -> Fallback {
    let mut ehdr = [0u8; EHDR64];
    if file_len < EHDR64 || vmo.read(0, &mut ehdr).is_err() {
        return Fallback::NotElf64;
    }
    let Some((phoff, phnum)) = elf64_program_table(&ehdr) else {
        return Fallback::NotElf64;
    };
    let mut table = vec![0u8; phnum * PHENT64];
    if vmo.read(phoff, &mut table).is_err() {
        return Fallback::Headers;
    }
    let has_interp = table
        .as_chunks::<PHENT64>()
        .0
        .iter()
        .any(|e| u32::from_le_bytes([e[0], e[1], e[2], e[3]]) == PT_INTERP);
    if has_interp {
        Fallback::Headers
    } else {
        Fallback::Static
    }
}

/// A copy of the start of an ELF file, as far as its last header the loader
/// reads, with the section table taken out (`e_shoff`, `e_shnum` and
/// `e_shstrndx` zero): sections are the end of the file, and a dynamically
/// linked program needs none of them to be mapped.
pub(super) struct Head {
    /// `u64`s so the bytes are aligned for the parser's header structs.
    words: Vec<u64>,
    len: usize,
}

impl Head {
    /// The header bytes.
    pub(super) fn bytes(&self) -> &[u8] {
        // SAFETY: `words` holds at least `len` bytes, initialised, and the
        // slice borrows `self`.
        unsafe { core::slice::from_raw_parts(self.words.as_ptr() as *const u8, self.len) }
    }

    /// The head of the `file_len`-byte file in `vmo`, or `None` when the file
    /// is not a 64-bit little-endian ELF with a `PT_INTERP`, or when what the
    /// loader reads of it is not all within [`HEAD_MAX`] and the file.
    pub(super) fn read(vmo: &VmObject, file_len: usize) -> Option<Self> {
        if file_len < EHDR64 {
            return None;
        }
        let mut ehdr = [0u8; EHDR64];
        vmo.read(0, &mut ehdr).ok()?;
        let (phoff, phnum) = elf64_program_table(&ehdr)?;
        let ph_end = phoff.checked_add(phnum * PHENT64)?;
        if ph_end > file_len.min(HEAD_MAX) {
            return None;
        }
        let mut table = vec![0u8; phnum * PHENT64];
        vmo.read(phoff, &mut table).ok()?;
        let (end, interp) = head_end(&table, ph_end, file_len)?;
        let mut words = vec![0u64; end.div_ceil(8)];
        {
            // SAFETY: `words` holds `end.div_ceil(8) * 8 >= end` bytes.
            let bytes =
                unsafe { core::slice::from_raw_parts_mut(words.as_mut_ptr() as *mut u8, end) };
            vmo.read(0, bytes).ok()?;
            // Read again, the header could have changed under us: it must be
            // the one the table was found with.
            if bytes[..EHDR64] != ehdr || bytes[phoff..ph_end] != table[..] {
                return None;
            }
            if !bytes[interp.0..interp.1].contains(&0) {
                return None;
            }
            strip_sections(bytes);
        }
        Some(Self { words, len: end })
    }
}

/// Where the program header table of a 64-bit little-endian ELF header is:
/// `(e_phoff, e_phnum)`.
fn elf64_program_table(ehdr: &[u8; EHDR64]) -> Option<(usize, usize)> {
    if ehdr[..4] != *b"\x7fELF" || ehdr[4] != ELFCLASS64 || ehdr[5] != ELFDATA2LSB {
        return None;
    }
    let phoff = usize::try_from(u64::from_le_bytes(ehdr[32..40].try_into().ok()?)).ok()?;
    let phentsize = u16::from_le_bytes([ehdr[54], ehdr[55]]) as usize;
    let phnum = u16::from_le_bytes([ehdr[56], ehdr[57]]) as usize;
    if phentsize != PHENT64 || phnum == 0 || phnum == PN_XNUM {
        return None;
    }
    Some((phoff, phnum))
}

/// How much of the file the loader reads, given its program header `table`
/// ending at `ph_end`: up to the end of the last `PT_INTERP` or `PT_NOTE`,
/// and where the `PT_INTERP` is (`start..end`). `None` with no `PT_INTERP`
/// (a static program), or a range past the file or [`HEAD_MAX`].
fn head_end(table: &[u8], ph_end: usize, file_len: usize) -> Option<(usize, (usize, usize))> {
    let mut end = ph_end.max(EHDR64);
    let mut interp = None;
    for entry in table.as_chunks::<PHENT64>().0 {
        let ty = u32::from_le_bytes(entry[0..4].try_into().ok()?);
        if ty != PT_INTERP && ty != PT_NOTE {
            continue;
        }
        let off = usize::try_from(u64::from_le_bytes(entry[8..16].try_into().ok()?)).ok()?;
        let size = usize::try_from(u64::from_le_bytes(entry[32..40].try_into().ok()?)).ok()?;
        let stop = off.checked_add(size)?;
        if stop > file_len || stop > HEAD_MAX {
            return None;
        }
        end = end.max(stop);
        if ty == PT_INTERP {
            interp = Some((off, stop));
        }
    }
    Some((end, interp?))
}

/// Take the section table out of a 64-bit ELF header.
fn strip_sections(bytes: &mut [u8]) {
    bytes[40..48].fill(0); // e_shoff
    bytes[60..64].fill(0); // e_shnum, e_shstrndx
}

#[cfg(test)]
mod tests {
    use super::*;

    fn phdr(ty: u32, off: u64, size: u64) -> [u8; PHENT64] {
        let mut e = [0u8; PHENT64];
        e[0..4].copy_from_slice(&ty.to_le_bytes());
        e[8..16].copy_from_slice(&off.to_le_bytes());
        e[32..40].copy_from_slice(&size.to_le_bytes());
        e
    }

    /// An ELF of `len` bytes whose program headers are `phdrs`, at 64, and
    /// whose section table claims to sit at its end.
    fn image(len: usize, phdrs: &[[u8; PHENT64]]) -> Vec<u8> {
        let mut f = vec![0u8; len];
        f[..4].copy_from_slice(b"\x7fELF");
        f[4] = ELFCLASS64;
        f[5] = ELFDATA2LSB;
        f[32..40].copy_from_slice(&64u64.to_le_bytes());
        f[40..48].copy_from_slice(&((len - 64) as u64).to_le_bytes());
        f[54..56].copy_from_slice(&(PHENT64 as u16).to_le_bytes());
        f[56..58].copy_from_slice(&(phdrs.len() as u16).to_le_bytes());
        f[60..62].copy_from_slice(&1u16.to_le_bytes());
        for (i, p) in phdrs.iter().enumerate() {
            f[64 + i * PHENT64..64 + (i + 1) * PHENT64].copy_from_slice(p);
        }
        f
    }

    fn vmo_of(bytes: &[u8]) -> Arc<VmObject> {
        let vmo = VmObject::new_paged(bytes.len().div_ceil(4096));
        vmo.write(0, bytes).unwrap();
        vmo
    }

    #[test]
    fn a_dynamic_program_is_read_as_far_as_its_interpreter_and_no_further() {
        let mut f = image(
            1 << 20,
            &[phdr(1, 0, 1 << 20), phdr(PT_INTERP, 0x200, 0x1c)],
        );
        f[0x200..0x21b].copy_from_slice(b"/lib64/ld-linux-x86-64.so.2");
        let head = Head::read(&vmo_of(&f), f.len()).expect("a head");
        let bytes = head.bytes();
        assert_eq!(bytes.len(), 0x21c);
        assert_eq!(&bytes[0x200..0x21b], b"/lib64/ld-linux-x86-64.so.2");
        // The section table is gone, and nothing else changed.
        assert_eq!(&bytes[40..48], &[0; 8]);
        assert_eq!(&bytes[60..64], &[0; 4]);
        assert_eq!(&bytes[64..0x200], &f[64..0x200]);
        assert_eq!(bytes.as_ptr() as usize % 8, 0);
    }

    #[test]
    fn a_note_counts_as_part_of_the_head() {
        let mut f = image(
            1 << 16,
            &[phdr(PT_INTERP, 0x200, 4), phdr(PT_NOTE, 0x300, 0x20)],
        );
        f[0x200..0x204].copy_from_slice(b"/x\0\0");
        assert_eq!(
            Head::read(&vmo_of(&f), f.len()).unwrap().bytes().len(),
            0x320
        );
    }

    #[test]
    fn a_static_program_takes_the_old_path() {
        let f = image(1 << 16, &[phdr(1, 0, 1 << 16)]);
        assert!(Head::read(&vmo_of(&f), f.len()).is_none());
    }

    #[test]
    fn an_interpreter_with_no_terminator_takes_the_old_path() {
        let mut f = image(1 << 16, &[phdr(PT_INTERP, 0x200, 4)]);
        f[0x200..0x204].copy_from_slice(b"/abc");
        assert!(Head::read(&vmo_of(&f), f.len()).is_none());
    }

    #[test]
    fn headers_past_the_file_or_the_limit_take_the_old_path() {
        let f = image(1 << 16, &[phdr(PT_INTERP, 0xfff0, 0x20)]);
        assert!(Head::read(&vmo_of(&f), f.len()).is_none());
        let f = image(HEAD_MAX + 8192, &[phdr(PT_INTERP, HEAD_MAX as u64, 4)]);
        assert!(Head::read(&vmo_of(&f), f.len()).is_none());
    }

    #[test]
    fn not_a_64_bit_elf_takes_the_old_path() {
        let mut f = image(1 << 16, &[phdr(PT_INTERP, 0x200, 4)]);
        f[0x200..0x204].copy_from_slice(b"/x\0\0");
        f[4] = 1;
        assert!(Head::read(&vmo_of(&f), f.len()).is_none());
        assert!(Head::read(&vmo_of(b"#!/bin/sh\n"), 10).is_none());
    }
}
