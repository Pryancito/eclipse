//! `execve` of a dynamically linked program from its page cache
//! ([`ExecImage`] with a [`Head`](super::exec_image::Head)), end to end
//! through [`LinuxElfLoader::load_image`].
//!
//! Every other exec test in this crate runs under libos, where
//! [`ExecImage::of`] takes the old path (`read_as_vmo`): until these tests the
//! path that every dynamic program on real hardware takes was covered only
//! by its header parser. The image here is laid out as Ubuntu's linkers lay a
//! program out: the read-only segment's last file page also holds the start
//! of the writable one (`vulkaninfo`: `.rodata` ends at 0x9d341 and the RW
//! segment starts at 0x9d648, in the same page).

use super::*;
use rcore_fs::vfs::{FileSystem, FileType};

/// Bytes of the program's code (in the read-only segment).
const CODE: u8 = 0xa1;
/// What the file holds between the end of the read-only segment and the start
/// of the writable one: must never be seen through either mapping.
const GAP: u8 = 0xee;
/// Bytes of the program's `.data`.
const DATA: u8 = 0xda;

/// Where the read-only segment's file bytes end and the writable one's
/// begin: both in the file's second page.
const RO_END: usize = 0x1100;
const RW_AT: usize = 0x1800;
const RW_FILE: usize = 0x100;
const RW_MEM: usize = 0x200;

/// The program, a `/ld` for it, and the file system that holds both.
struct World {
    fs: Arc<rcore_fs_ramfs::RamFS>,
    prog: Arc<dyn INode>,
    base: usize,
}

/// The page-cache registry is the process's: a reclaim test empties it.
fn registry() -> lock::MutexGuard<'static, ()> {
    crate::fs::REGISTRY_TEST_LOCK.lock()
}

fn world() -> World {
    let fs = rcore_fs_ramfs::RamFS::new();
    let root = fs.root_inode();

    // The interpreter: one R+X page of `nop`s at 0.
    let mut ld = Elf::new()
        .phdr(Phdr {
            p_type: 1,
            flags: 0b101,
            offset: 0,
            virtual_addr: 0,
            file_size: (EHDR_SIZE + PHDR_SIZE) as u64,
            mem_size: 0x1000,
            ..Default::default()
        })
        .build();
    ld[16] = 3; // ET_DYN, as every ld.so is
    root.create("ld", FileType::File, 0o755)
        .unwrap()
        .write_at(0, &ld)
        .unwrap();

    let base = own_window();
    let mut elf = Elf::new();
    let interp = payload_at(3) + elf.blob(b"/ld\0");
    let mut bytes = elf
        .phdr(Phdr {
            p_type: 1,
            flags: 0b101, // R+X: borrowed from the page cache
            offset: 0,
            virtual_addr: base as u64,
            file_size: RO_END as u64,
            mem_size: RO_END as u64,
            ..Default::default()
        })
        .phdr(Phdr {
            p_type: 1,
            flags: 0b110, // R+W: a private copy
            offset: RW_AT as u64,
            virtual_addr: (base + 0x1000 + RW_AT) as u64,
            file_size: RW_FILE as u64,
            mem_size: RW_MEM as u64,
            ..Default::default()
        })
        .phdr(Phdr {
            p_type: 3, // PT_INTERP
            offset: interp,
            file_size: 4,
            mem_size: 4,
            ..Default::default()
        })
        .build();
    let head = bytes.len();
    bytes.resize(RW_AT + RW_FILE, 0);
    bytes[head..RO_END].fill(CODE);
    bytes[RO_END..RW_AT].fill(GAP);
    bytes[RW_AT..].fill(DATA);
    let prog = root.create("prog", FileType::File, 0o755).unwrap();
    prog.write_at(0, &bytes).unwrap();
    World { fs, prog, base }
}

/// The image `execve` takes from the page cache, and the loader's answer.
fn exec(w: &World) -> (Arc<VmAddressRegion>, ExecImage) {
    let len = w.prog.metadata().unwrap().size;
    let vmo = crate::fs::exec_cache_vmo(&w.prog, "/prog", len).expect("a page cache");
    let head = exec_image::Head::read(&vmo, len).expect("a dynamic program's head");
    let image = ExecImage {
        vmo,
        len,
        image_id: 0,
        content: None,
        head: Some(head),
    };
    let vmar = VmAddressRegion::new_root();
    let loader = LinuxElfLoader {
        syscall_entry: 0,
        stack_pages: 1,
        root_inode: w.fs.root_inode(),
        interp_lookup: None,
        identity: Default::default(),
    };
    loader
        .load_image(
            &vmar,
            &image,
            vec!["prog".into()],
            Vec::new(),
            "/prog".into(),
        )
        .expect("the program loads from its page cache");
    (vmar, image)
}

fn read(vmar: &VmAddressRegion, at: usize, len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    vmar.read_memory(at, &mut buf).unwrap();
    buf
}

fn all(bytes: &[u8], value: u8) -> bool {
    bytes.iter().all(|&b| b == value)
}

/// The program sees its file: its code where its read-only segment says,
/// zeros past that segment's file bytes in the page they share with the
/// writable one, and its `.data` then `.bss` there.
#[test]
fn a_program_run_from_its_page_cache_sees_its_file() {
    let _g = registry();
    let w = world();
    let (vmar, image) = exec(&w);
    assert!(image.is_lazy());
    let base = w.base;
    assert!(all(&read(&vmar, base + 0x200, RO_END - 0x200), CODE));
    assert!(
        all(&read(&vmar, base + RO_END, 0x1000 - (RO_END % 0x1000)), 0),
        "the file's bytes past the read-only segment leaked into its last page"
    );
    let data = base + 0x1000 + RW_AT;
    assert!(all(&read(&vmar, data, RW_FILE), DATA), "the .data moved");
    assert!(all(&read(&vmar, data + RW_FILE, RW_MEM - RW_FILE), 0));
}

/// Zeroing the end of the read-only segment's last page is the program's
/// own business: the page cache, which every later exec, `mmap` and `read`
/// of the file share, keeps the file's bytes -- the writable segment's
/// among them, which the next exec copies out of it.
#[test]
fn running_a_program_leaves_its_page_cache_as_the_file_is() {
    let _g = registry();
    let w = world();
    let (_vmar, image) = exec(&w);
    let mut cache = vec![0u8; RW_AT + RW_FILE];
    image.vmo.read(0, &mut cache).unwrap();
    let mut file = vec![0u8; RW_AT + RW_FILE];
    w.prog.read_at(0, &mut file).unwrap();
    assert_eq!(cache, file, "the exec wrote into the page cache");
}

/// The second exec of a program runs from the cache the first one filled,
/// and sees the same program. (One at a time: under libos two root VMARs
/// asking for the same address are one host mapping.)
#[test]
fn every_exec_of_a_program_sees_the_same_bytes() {
    let _g = registry();
    let w = world();
    let (first, a) = exec(&w);
    let data = w.base + 0x1000 + RW_AT;
    let regions = [
        (w.base + 0x200, RO_END - 0x200),
        (w.base + RO_END, 0x100),
        (data, RW_MEM),
    ];
    let seen: Vec<Vec<u8>> = regions
        .iter()
        .map(|&(at, len)| read(&first, at, len))
        .collect();
    drop(first);
    let (second, b) = exec(&w);
    assert!(Arc::ptr_eq(&a.vmo, &b.vmo), "the page cache was not shared");
    for (&(at, len), seen) in regions.iter().zip(&seen) {
        assert_eq!(&read(&second, at, len), seen);
    }
}

/// A program the first exec started with writes to its own `.data` and
/// `.bss`; the next exec of the file starts clean.
#[test]
fn what_one_run_writes_is_not_the_next_ones() {
    let _g = registry();
    let w = world();
    let (first, _) = exec(&w);
    let data = w.base + 0x1000 + RW_AT;
    first.write_memory(data, &[0x55; RW_MEM]).unwrap();
    drop(first);
    let (second, image) = exec(&w);
    assert!(all(&read(&second, data, RW_FILE), DATA));
    assert!(all(&read(&second, data + RW_FILE, RW_MEM - RW_FILE), 0));
    let mut cache = vec![0u8; RW_FILE];
    image.vmo.read(RW_AT, &mut cache).unwrap();
    assert!(all(&cache, DATA), "a run's store reached the page cache");
}

/// A program rewritten in place (`cp` over it, a linker writing its output)
/// runs as the file is now, not as the cache last saw it.
#[test]
fn a_rewritten_program_runs_as_it_is_now() {
    let _g = registry();
    let w = world();
    let (first, _) = exec(&w);
    drop(first);
    // What `write(2)` does: the file, then its page cache.
    let new_code = [0xc3u8; 0x100];
    w.prog.write_at(0x300, &new_code).unwrap();
    crate::fs::cache_overlay_write(&w.prog, 0x300, &new_code);
    let (second, _) = exec(&w);
    assert!(all(&read(&second, w.base + 0x300, 0x100), 0xc3));
}

/// What hunter read of the image, through a counting reader.
fn scans(image: &ExecImage, names: &[&str]) -> (bool, bool, usize) {
    let mut read = 0usize;
    let mut through = |off: usize, buf: &mut [u8]| {
        read += buf.len();
        image.vmo.read(off, buf).is_ok()
    };
    let integrity = hunter::check_exec_integrity(names, image.image_id, image.len, &mut through);
    let av = hunter::check_exec_av(names, image.image_id, image.len, &mut through);
    (integrity, av, read)
}

/// Hunter's verdicts on a program run from its page cache: kept for the same
/// bytes, so a second `execve` reads nothing, and never for changed ones. A
/// write, or a `MAP_SHARED` mapping of the file, sends it back to reading
/// every byte, and a pinned digest or a signature still refuses the program.
#[test]
fn hunter_keeps_a_verdict_only_while_the_bytes_stand_still() {
    use hunter::{integrity, policy, Mode};
    let g = registry();
    let w = world();
    let names = ["/exec-content-test/prog"];
    // A signature no other file has, and the program's digest pinned.
    let marker = b"exec-content-test: not this program";
    let hex: alloc::string::String = marker.iter().map(|b| alloc::format!("{:02x}", b)).collect();
    let sig = hunter::av::parse_signature(&alloc::format!("bytes:{}:Test.ExecContent", hex))
        .unwrap()
        .unwrap();
    hunter::av::add_signature(sig.clone());
    let len = w.prog.metadata().unwrap().size;
    let clean = ExecImage::from_page_cache(&w.prog, names[0]).ok().unwrap();
    let digest = integrity::sha256_image(len, &mut |o, b| clean.vmo.read(o, b).is_ok()).unwrap();
    let (pin, _) = integrity::parse_sums_line(&alloc::format!(
        "{}  {}",
        integrity::Pin::Sha256(digest).to_hex(),
        names[0]
    ))
    .unwrap()
    .unwrap();
    integrity::add_exec_hash(names[0], pin);
    policy::set_integrity_mode(Mode::Enforce);
    policy::set_av_mode(Mode::Enforce);

    assert_ne!(clean.image_id, 0, "an unchanged page cache has a token");
    assert_eq!(scans(&clean, &names), (true, true, 2 * len));
    let again = ExecImage::from_page_cache(&w.prog, names[0]).ok().unwrap();
    assert_eq!(again.image_id, clean.image_id);
    assert_eq!(
        scans(&again, &names),
        (true, true, 0),
        "the same bytes are not read again"
    );

    // `write(2)` puts the signature in: a new token, read whole, refused.
    let at = RO_END - marker.len();
    w.prog.write_at(at, marker).unwrap();
    crate::fs::cache_overlay_write(&w.prog, at, marker);
    let changed = ExecImage::from_page_cache(&w.prog, names[0]).ok().unwrap();
    assert_ne!(changed.image_id, clean.image_id);
    assert!(
        !changed.appraise(&names),
        "a changed program is appraised again"
    );
    assert_eq!(
        scans(&changed, &names).0,
        false,
        "the pinned digest no longer matches"
    );

    // A store through a `MAP_SHARED` mapping: no token for as long as that
    // cache lives, so every exec reads it all.
    drop((clean, again, changed));
    drop(g);
    let (_mapping, held) = crate::fs::store_through_mapping(&w.prog, at, &[0u8; 1]);
    drop(held);
    let shared = ExecImage::from_page_cache(&w.prog, names[0]).ok().unwrap();
    assert_eq!(shared.image_id, 0);
    let (_, _, read) = scans(&shared, &names);
    assert!(read >= len);

    hunter::av::remove_signature(&sig);
    policy::set_av_mode(Mode::Report);
    policy::set_integrity_mode(Mode::Report);
}

/// A static-pie, laid out as `world`'s program is but with no `PT_INTERP`,
/// relocated by the loader from a `.rela.dyn` that sits, with the section
/// table, at the end of the file: one `R_X86_64_RELATIVE` into `.data`, one
/// into the read-only segment (a text relocation), and a section the loader
/// never reads (`.junk`) in between.
fn static_pie() -> (Arc<rcore_fs_ramfs::RamFS>, Arc<dyn INode>, Vec<u8>) {
    const RELA_AT: usize = 0x1900;
    const NAMES_AT: usize = 0x1a00;
    const JUNK_AT: usize = 0x1a80;
    const TABLE_AT: usize = 0x1b00;
    let names = b"\0.rela.dyn\0.shstrtab\0.junk\0";
    let mut f = Elf::new()
        .phdr(Phdr {
            p_type: 1,
            flags: 0b101,
            offset: 0,
            virtual_addr: 0,
            file_size: RO_END as u64,
            mem_size: RO_END as u64,
            ..Default::default()
        })
        .phdr(Phdr {
            p_type: 1,
            flags: 0b110,
            offset: RW_AT as u64,
            virtual_addr: (0x1000 + RW_AT) as u64,
            file_size: RW_FILE as u64,
            mem_size: RW_MEM as u64,
            ..Default::default()
        })
        .build();
    f[16] = 3; // ET_DYN
               // No section table up front: it goes at the end, as linkers put it.
    f[40..48].fill(0);
    f[60..64].fill(0);
    let head = f.len();
    f.resize(TABLE_AT + 4 * SHDR_SIZE, 0);
    f[head..RO_END].fill(CODE);
    f[RO_END..RW_AT].fill(GAP);
    f[RW_AT..RW_AT + RW_FILE].fill(DATA);
    let rela = |r_offset: u64, addend: u64| {
        let mut e = [0u8; 24];
        e[0..8].copy_from_slice(&r_offset.to_le_bytes());
        e[8..16].copy_from_slice(&8u64.to_le_bytes()); // R_X86_64_RELATIVE
        e[16..24].copy_from_slice(&addend.to_le_bytes());
        e
    };
    f[RELA_AT..RELA_AT + 24].copy_from_slice(&rela((0x1000 + RW_AT + 0x10) as u64, 0x4242));
    f[RELA_AT + 24..RELA_AT + 48].copy_from_slice(&rela(0x400, 0x1234));
    f[NAMES_AT..NAMES_AT + names.len()].copy_from_slice(names);
    f[JUNK_AT..JUNK_AT + 8].copy_from_slice(b"junkjunk");
    let shdr = |name: u32, ty: u32, off: usize, size: usize| {
        let mut e = [0u8; SHDR_SIZE];
        e[0..4].copy_from_slice(&name.to_le_bytes());
        e[4..8].copy_from_slice(&ty.to_le_bytes());
        e[24..32].copy_from_slice(&(off as u64).to_le_bytes());
        e[32..40].copy_from_slice(&(size as u64).to_le_bytes());
        e[56..64].copy_from_slice(&24u64.to_le_bytes()); // sh_entsize
        e
    };
    let table = [
        [0u8; SHDR_SIZE],
        shdr(1, 4, RELA_AT, 48),            // .rela.dyn, SHT_RELA
        shdr(11, 3, NAMES_AT, names.len()), // .shstrtab, SHT_STRTAB
        shdr(21, 1, JUNK_AT, 8),            // .junk, SHT_PROGBITS
    ];
    for (i, e) in table.iter().enumerate() {
        f[TABLE_AT + i * SHDR_SIZE..TABLE_AT + (i + 1) * SHDR_SIZE].copy_from_slice(e);
    }
    f[40..48].copy_from_slice(&(TABLE_AT as u64).to_le_bytes());
    f[58..60].copy_from_slice(&(SHDR_SIZE as u16).to_le_bytes());
    f[60..62].copy_from_slice(&4u16.to_le_bytes());
    f[62..64].copy_from_slice(&2u16.to_le_bytes());

    let fs = rcore_fs_ramfs::RamFS::new();
    let prog = fs
        .root_inode()
        .create("sprog", FileType::File, 0o755)
        .unwrap();
    prog.write_at(0, &f).unwrap();
    (fs, prog, f)
}

/// Load `image`, and what the program sees of both its segments.
fn load_static(fs: &Arc<rcore_fs_ramfs::RamFS>, image: &ExecImage) -> Vec<u8> {
    let vmar = VmAddressRegion::new_root();
    let loader = LinuxElfLoader {
        syscall_entry: 0,
        stack_pages: 1,
        root_inode: fs.root_inode(),
        interp_lookup: None,
        identity: Default::default(),
    };
    let loaded = loader
        .load_image(
            &vmar,
            image,
            vec!["sprog".into()],
            Vec::new(),
            "/sprog".into(),
        )
        .expect("the static program loads");
    let base = loaded.6.start_code;
    let mut seen = read(&vmar, base, 0x1000 + RO_END);
    seen.extend(read(&vmar, base + 0x1000 + RW_AT, RW_MEM));
    seen
}

/// A static program runs from its page cache relocated exactly as the old
/// path, which copied the whole file, relocates it; and neither relocation
/// reaches the page cache, the read-only segment's one included.
#[test]
fn a_static_program_runs_from_its_page_cache_relocated_as_before() {
    let _g = registry();
    let (fs, prog, file) = static_pie();
    let lazy = ExecImage::from_page_cache(&prog, "/sprog")
        .ok()
        .expect("a lazy image");
    assert!(lazy.is_lazy());
    let relocs = lazy
        .head
        .as_ref()
        .unwrap()
        .relocs()
        .expect("the relocation sections");
    assert!(relocs.len() < file.len());
    let from_cache = load_static(&fs, &lazy);

    let whole = ExecImage::whole_for_test(&prog);
    assert!(!whole.is_lazy());
    let from_copy = load_static(&fs, &whole);
    assert_eq!(
        from_cache, from_copy,
        "the two paths load different programs"
    );
    // The relocations were applied (and are not the file's bytes).
    let rw = 0x1000 + RO_END;
    assert_ne!(
        &from_cache[rw + 0x10..rw + 0x18],
        &file[RW_AT + 0x10..RW_AT + 0x18]
    );
    assert_ne!(&from_cache[0x400..0x408], &file[0x400..0x408]);

    let mut cache = vec![0u8; file.len()];
    lazy.vmo.read(0, &mut cache).unwrap();
    assert_eq!(cache, file, "a relocation was written into the page cache");
}

/// The sections the loader does not relocate from are not copied, and none
/// of the copy is taken for a segment's bytes: the headers the segments are
/// mapped from have no section table at all.
#[test]
fn a_static_programs_head_carries_only_its_relocation_sections() {
    let _g = registry();
    let (_fs, prog, _) = static_pie();
    let image = ExecImage::from_page_cache(&prog, "/sprog").ok().unwrap();
    let head = image.head.as_ref().unwrap();
    assert!(
        head.bytes()[40..48].iter().all(|&b| b == 0),
        "e_shoff left in the head"
    );
    let relocs = head.relocs().unwrap();
    assert!(!relocs.windows(8).any(|w| w == b"junkjunk"));
    assert!(relocs.windows(10).any(|w| w == b".rela.dyn\0"));
}
