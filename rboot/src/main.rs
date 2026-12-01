//! Simple ELF OS Loader on UEFI
//!
//! 1. Load config from "\EFI\Boot\rboot.conf"
//! 2. Load kernel ELF file
//! 3. Map ELF segments to virtual memory
//! 4. Map kernel stack and all physical memory
//! 5. Exit boot and jump to ELF entry

#![no_std]
#![no_main]
#![feature(abi_x86_interrupt)]

#[macro_use]
extern crate alloc;

#[macro_use]
extern crate log;

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::arch::asm;
use log::warn;
use rboot::config::{self, Resolution};
use rboot::{
    cmdline, esp, fb, frames, logo, measure, page_table, progress, video, BootInfo,
    BootMeasurements, GopReport, GraphicInfo,
};
use uefi::proto::console::gop::{GraphicsOutput, ModeInfo, PixelFormat};
use uefi::proto::loaded_image::LoadedImage;
use uefi::proto::media::file::*;
use uefi::proto::media::fs::SimpleFileSystem;
use uefi::proto::unsafe_protocol;
use uefi::table::boot::*;
use uefi::table::cfg::{ACPI2_GUID, SMBIOS_GUID};
use uefi::{cstr16, prelude::*, CStr16};
use x86_64::registers::control::*;
use x86_64::structures::paging::*;
use x86_64::{PhysAddr, VirtAddr};
use xmas_elf::ElfFile;

mod idt;
mod libc_shim;
mod marks;

const CONFIG_PATH: &str = "\\EFI\\Boot\\rboot.conf";

/// Paint a boot progress mark and timestamp it.
///
/// Every mark in `efi_main` goes through here rather than calling
/// [`progress::bar`] directly, so the loader half of the boot timeline costs no
/// call site of its own and cannot drift out of step with the bar (see
/// [`marks`]). The intermediate bars that `load_file_progress` paints while a
/// file streams in deliberately do NOT come through here: they are fractions of
/// one mark, not marks.
fn step(gi: &GraphicInfo, progress: u32) {
    marks::mark(progress);
    progress::bar(gi.mode, gi.fb_addr, progress);
}

#[entry]
fn efi_main(image: Handle, mut st: SystemTable<Boot>) -> Status {
    // Asegura que `BootServices::image_handle()` sea correcto (lo usa ExitBootServices internamente).
    unsafe { st.boot_services().set_image_handle(image) };
    uefi_services::init(&mut st).expect("failed to initialize utilities");

    //info!("bootloader is running");
    let bs = st.boot_services();
    let (config, config_bytes) = {
        let mut file = open_file(bs, CONFIG_PATH);
        let buf: &'static [u8] = load_file(bs, &mut file);
        (config::Config::parse(buf), buf)
    };
    // What this boot measured, for hunter's measured boot (see
    // `rboot::measure`). The config first: it is what decides everything
    // else, `measure=` included.
    let mut measurements = BootMeasurements::empty();
    if config.measure.kernel() {
        measurements.magic = rboot::MEASURE_MAGIC;
        measurements.config = measure::of(config_bytes);
        measurements.cmdline = measure::of(config.cmdline.as_bytes());
    }

    if let Some(level) = cmdline::parse_log_level(config.cmdline) {
        log::set_max_level(level);
    }
    info!("rboot: start (log={:?})", log::max_level());

    // Snapshot cmdline flags before ExitBootServices: `config` lives on the stack
    // and must not be read after firmware reclaims that memory.

    let acpi2_addr = st
        .config_table()
        .iter()
        .find(|entry| entry.guid == ACPI2_GUID)
        .expect("failed to find ACPI 2 RSDP")
        .address;
    debug!("acpi2 rsdp: {:?}", acpi2_addr);

    let (graphic_info, edid, edid_size, gop_report) = init_graphic(bs, config.resolution);
    // Boot progress is continuous across rboot (0..50) and kernel (50..100).
    if cmdline::has_flag(config.cmdline, "FB_ROT180") {
        fb::set_rot180(true);
    }
    if cmdline::has_flag(config.cmdline, "FB_MIRROR_X") {
        fb::set_mirror_x(true);
    }
    // Draw splash logo immediately after GOP init (this also clears screen to white).
    logo::draw_centered(graphic_info.mode, graphic_info.fb_addr);
    step(&graphic_info, 0);
    debug!("rboot config: {:#x?}", config);
    step(&graphic_info, 5);

    let smbios_addr = st
        .config_table()
        .iter()
        .find(|entry| entry.guid == SMBIOS_GUID)
        .expect("failed to find SMBIOS")
        .address;
    debug!("smbios: {:?}", smbios_addr);

    let elf = {
        let mut file = open_file(bs, config.kernel_path);
        let buf = load_file_progress(
            bs,
            &mut file,
            Some((graphic_info.mode, graphic_info.fb_addr, 5, 15)),
            None,
        );
        // The file as read, before anything is mapped out of it: the same
        // bytes `sha256sum` gives for `kernel_path` on the ESP.
        if config.measure.kernel() {
            measurements.kernel = measure::of(buf);
        }
        ElfFile::new(buf).expect("failed to parse ELF")
    };
    step(&graphic_info, 15);
    debug!(
        "kernel elf loaded: entry={:#x}",
        elf.header.pt2.entry_point()
    );
    unsafe {
        ENTRY = elf.header.pt2.entry_point() as usize;
    }

    // The initramfs is by far the largest file rboot touches (the whole
    // Eclipse rootfs, hundreds of MB): give it the 15..44 stretch of the bar
    // so a slow medium (VirtualBox's EFI FAT driver reads at ~1-2 MB/s) shows
    // steady movement instead of sitting "frozen at 15%" for minutes.
    let (initramfs_addr, initramfs_size) = if let Some(path) = config.initramfs {
        let mut file = open_file(bs, path);
        // Hashed as it is read, chunk by chunk, so `measure=all` spends its
        // seconds under a moving bar instead of after it.
        let mut hasher = config.measure.initramfs().then(measure::start);
        let buf = load_file_progress(
            bs,
            &mut file,
            Some((graphic_info.mode, graphic_info.fb_addr, 15, 44)),
            hasher.as_mut(),
        );
        if let Some(h) = hasher {
            measurements.initramfs = measure::finish(h, buf.len());
        }
        debug!(
            "initramfs loaded: addr={:#x} size={:#x}",
            buf.as_ptr() as u64,
            buf.len()
        );
        (buf.as_ptr() as u64, buf.len() as u64)
    } else {
        (0, 0)
    };
    step(&graphic_info, 45);

    let max_mmap_size = st.boot_services().memory_map_size().map_size;
    // `u64` words, so the descriptors read out of it after ExitBootServices
    // are aligned (`rboot::memmap::collect` refuses a misaligned one).
    let mmap_words = Box::leak(vec![0u64; (max_mmap_size * 2).div_ceil(8)].into_boxed_slice());
    // SAFETY: the same leaked allocation, viewed as bytes.
    let mmap_storage: &'static mut [u8] = unsafe {
        core::slice::from_raw_parts_mut(mmap_words.as_mut_ptr().cast::<u8>(), mmap_words.len() * 8)
    };
    let max_phys_addr = {
        let mmap = st
            .boot_services()
            .memory_map(mmap_storage)
            .expect("failed to get memory map");
        mmap.entries()
            .map(|m| m.phys_start + m.page_count * 0x1000)
            .max()
            .unwrap()
            .max(0x1_0000_0000) // include IOAPIC MMIO area
            // Ensure the GOP framebuffer is always within the mapped range.
            // On most systems the framebuffer is listed in the UEFI memory map,
            // but on some firmware/GPU combinations the framebuffer BAR can sit
            // above the highest RAM entry.  Without this the kernel's
            // phys_to_virt(fb_addr) would translate to an unmapped virtual
            // address and triple-fault in early_fb_console::try_init().
            .max(graphic_info.fb_addr + graphic_info.fb_size)
            // Ensure initramfs is always within the mapped range too. Some firmware
            // allocates LOADER_DATA at high physical addresses that are above the
            // highest conventional RAM entry in the memory map we iterated.
            .max(initramfs_addr + initramfs_size)
    };

    let mut page_table = current_page_table();
    unsafe {
        Cr0::update(|f| f.remove(Cr0Flags::WRITE_PROTECT));
        // On real hardware UEFI has already set EFER.NXE before we run, so
        // NO_EXECUTE bits we write into page-table entries are enforced.
        // Keep NXE enabled while running under firmware page tables. Some
        // UEFI mappings may already use NX bits and clearing NXE can fault
        // immediately on real hardware.
        Efer::update(|f| f.insert(EferFlags::NO_EXECUTE_ENABLE));
    }
    let mut allocator = UEFIFrameAllocator {
        bs,
        arena: frames::Arena::new(),
    };
    let mut machine = page_table::Firmware {
        mapper: &mut page_table,
        allocator: &mut allocator,
    };
    debug!("mapping elf segments...");
    page_table::map_elf(&elf, &mut machine).expect("failed to map ELF");
    debug!("mapping kernel stack...");
    page_table::map_stack(
        config.kernel_stack_address,
        config.kernel_stack_size,
        &mut machine,
    )
    .expect("failed to map stack");
    // Mark 46 lands here, not after the memory-map walk above (0.7 ms, which
    // nothing was ever going to hide): the point of splitting 46 from 47 is to
    // tell the kernel image's own mappings apart from the physmap's, because
    // for most of this project's life they were one 7-second number.
    step(&graphic_info, 46);
    debug!("mapping physical memory...");
    // The physmap goes in 2 MiB pages, which took the longest step of the boot
    // from 6.98 s down to a rounding error. Two ranges have to keep 4 KiB
    // leaves, and the first one is not optional: the kernel retypes the boot
    // framebuffer's physmap entries to write-combining after the PCI scan
    // (`kernel_hal`'s `pat::enable_framebuffer_wc`), it can only do that to a
    // 4 KiB leaf, and a framebuffer left write-back measured 300 FPS against
    // 2000 in glxgears on real hardware. `PHYSMAP4K` on the cmdline asks for
    // 4 KiB everywhere, which is exactly what the loader did before.
    let fb_fine = (
        graphic_info.fb_addr,
        graphic_info.fb_addr + graphic_info.fb_size,
    );
    let fine: &[(u64, u64)] = if cmdline::has_flag(config.cmdline, "PHYSMAP4K") {
        &[(0, u64::MAX)]
    } else {
        core::slice::from_ref(&fb_fine)
    };
    page_table::map_physical_memory(
        config.physical_memory_offset,
        max_phys_addr,
        fine,
        &mut machine,
    )
    .expect("failed to map physical memory");
    step(&graphic_info, 47);
    debug!("sanity checks before ExitBootServices...");

    // Sanity checks while Boot Services are still alive.
    // If these fault on real hardware, the firmware is much more likely to show a dump.
    let stacktop = config.stack_top();
    step(&graphic_info, 47);
    unsafe {
        // 1) Confirm the entry virtual address is mapped & readable.
        let entry_va = ENTRY as *const u8;
        let _first_byte = core::ptr::read_volatile(entry_va);
        // 2) Confirm the stack top page is mapped & writable.
        let sp_probe = (stacktop - 8) as *mut u64;
        core::ptr::write_volatile(sp_probe, 0);
    }
    step(&graphic_info, 48);
    unsafe {
        Cr0::update(|f| f.insert(Cr0Flags::WRITE_PROTECT));
    }

    //info!("exit boot services");

    // Sized for the whole `mmap_storage` buffer while the allocator still
    // works: the list is filled after ExitBootServices, where a `Vec` that had
    // to grow would reallocate through dead firmware. See `rboot::memmap`.
    let mut memory_map = Vec::with_capacity(rboot::memmap::capacity_for(mmap_storage.len()));
    // Pre-allocate BootInfo on the heap while boot services are still available.
    // We'll fill it with the real memory map after ExitBootServices.
    let mut bootinfo_box = Box::new(BootInfo {
        memory_map: Vec::new(),
        physical_memory_offset: config.physical_memory_offset,
        graphic_info,
        acpi2_rsdp_addr: acpi2_addr as u64,
        smbios_addr: smbios_addr as u64,
        initramfs_addr,
        initramfs_size,
        cmdline: config.cmdline,
        edid,
        edid_size,
        // Filled in below, once the marks around `ExitBootServices` are in.
        loader_marks: [0; rboot::LOADER_MARKS],
        gop: gop_report,
        measurements,
    });

    // On some real machines, ExitBootServices can be the point where things go wrong.
    // Update the bar just before attempting it so we can pinpoint the hang visually.
    step(&graphic_info, 48);
    debug!("calling ExitBootServices (raw)...");
    let (map_size, desc_size) = exit_boot_services_raw(&mut st, image, mmap_storage);
    step(&graphic_info, 49);
    debug!("ExitBootServices ok, collecting memory map...");

    // Reinterpret the raw memory map buffer as `MemoryDescriptor` entries,
    // into the `Vec` sized above: this allocates nothing.
    // SAFETY-relevant: `mmap_storage` is leaked, so the references are 'static.
    let mmap_storage: &'static [u8] = mmap_storage;
    rboot::memmap::collect(mmap_storage, map_size, desc_size, &mut memory_map);
    step(&graphic_info, 49);

    bootinfo_box.memory_map = memory_map;
    // Hand-off point to the kernel. Painted BEFORE the leak, because the marks
    // have to be copied into the struct while it is still ours to write and this
    // is the last mark anyone can act on: 51% is only the tiny IDT the handoff
    // installs, and the kernel's own 52% bounds it from the other side.
    step(&graphic_info, 50);
    // `taken()` allocates nothing, which matters here -- boot services are gone.
    bootinfo_box.loader_marks = marks::taken();
    let bootinfo: &'static BootInfo = Box::leak(bootinfo_box);

    unsafe {
        debug!("jumping to kernel entry...");
        // If we see 51% but not the kernel marker (52%), the hang is inside the
        // handoff asm / very first instruction fetch. Always install a tiny IDT
        // so a #PF/#GP paints 99% instead of freezing the last rboot frame.
        step(&graphic_info, 51);
        idt::init(graphic_info.mode, graphic_info.fb_addr);
        jump_to_entry(bootinfo, stacktop);
    }
}

fn exit_boot_services_raw(
    st: &mut SystemTable<Boot>,
    image: Handle,
    mmap_storage: &mut [u8],
) -> (usize, usize) {
    // Avoid `SystemTable::exit_boot_services` because it resets the machine on failure
    // without printing the underlying Status.
    //
    // Instead, call `GetMemoryMap` and `ExitBootServices` via the raw table pointers
    // and retry a couple of times.
    let st_raw = st.as_ptr() as *mut uefi_raw::table::system::SystemTable;
    let bs_raw = unsafe { &mut *(*st_raw).boot_services };

    let mut last = Status::ABORTED;
    for _ in 0..2 {
        let mut map_size = mmap_storage.len();
        let mut map_key: usize = 0;
        let mut desc_size: usize = 0;
        let mut desc_ver: u32 = 0;

        let status = unsafe {
            (bs_raw.get_memory_map)(
                &mut map_size,
                mmap_storage.as_mut_ptr().cast(),
                &mut map_key,
                &mut desc_size,
                &mut desc_ver,
            )
        };
        if status != Status::SUCCESS {
            last = status;
            continue;
        }

        let status = unsafe { (bs_raw.exit_boot_services)(image.as_ptr(), map_key) };
        if status == Status::SUCCESS {
            return (map_size, desc_size);
        }
        last = status;
    }

    panic!("ExitBootServices failed: {:?}", last);
}

/// How many names a failed open may print from the directory that should
/// have held the file. This panic lands on a screen with no scrollback.
const MAX_LISTED: usize = 16;

/// Open a file off the ESP, or die saying exactly which one was missing.
///
/// This used to be `.expect("failed to open file")`, and that was the whole
/// report: a bare `NOT_FOUND` on a screen with not one path on it, from a
/// loader that opens three different files (`rboot.conf`, the kernel ELF and
/// the initramfs) and would not say which of the three it was. Since the
/// answer is almost always "it is called something else" or "that copy never
/// reached the disk", the panic now carries the path that was asked for *and*
/// what the directory that should have held it actually contains.
fn open_file(bs: &BootServices, path: &str) -> RegularFile {
    let handle = match try_open(bs, path) {
        Ok(handle) => handle,
        Err(status) => panic!(
            "failed to open {}: {:?}; {}",
            path,
            status,
            list_dir(bs, esp::parent_dir(path))
        ),
    };
    match handle.into_type().expect("failed to into_type") {
        FileType::Regular(regular) => regular,
        FileType::Dir(_) => panic!("{} is a directory, not a file", path),
    }
}

/// The volume rboot was loaded from, which is the one its three files live on.
///
/// `get_handle_for_protocol` returns the FIRST handle in the system that
/// speaks `SimpleFileSystem`, and that is a different volume as soon as the
/// machine has more than one. A PC that boots the ISO almost always does: the
/// internal disk's ESP is there too, and so is the ISO's own appended ESP
/// partition when the image was written to a USB stick. When the firmware
/// enumerated one of those first, rboot read ITS `\EFI\Boot` and died with
///
///     failed to open \EFI\Boot\rboot.conf: NOT_FOUND;
///     \EFI\Boot holds: BootX64.efi (897536 B)
///
/// -- the other system's fallback loader, on a volume rboot never booted
/// from. It never showed in QEMU because the usual run has exactly one FAT
/// volume in the machine, so first and own were the same handle.
///
/// `LoadedImage::device()` is the handle the firmware loaded `BootX64.efi`
/// off, so asking it is the whole fix. It is an `Option` in the protocol, and
/// the fallback is the old behaviour: on a machine with one volume it is the
/// right answer anyway, and on a machine with several there is nothing better
/// to guess.
fn boot_volume_handle(bs: &BootServices) -> Handle {
    let image = bs.image_handle();
    let loaded = unsafe {
        bs.open_protocol::<LoadedImage>(
            OpenProtocolParams {
                handle: image,
                agent: image,
                controller: None,
            },
            // GET_PROTOCOL and not exclusive: the firmware itself holds this
            // protocol open on the image handle, and taking it away from the
            // loader that is still running us is not worth a config file.
            OpenProtocolAttributes::GetProtocol,
        )
    };
    if let Some(device) = loaded.ok().and_then(|li| li.device()) {
        return device;
    }
    bs.get_handle_for_protocol::<SimpleFileSystem>()
        .expect("failed to get FileSystem handle")
}

/// Open the root of the boot volume.
///
/// The filesystem `ScopedProtocol` is dropped on return, exactly as
/// `open_file` has always done: the handle it opened stays valid.
fn open_volume(bs: &BootServices) -> Directory {
    let fs_handle = boot_volume_handle(bs);
    let mut fs = bs
        .open_protocol_exclusive::<SimpleFileSystem>(fs_handle)
        .expect("failed to open FileSystem protocol");
    fs.open_volume().expect("failed to open volume")
}

/// `root.open(path)` with the raw `Status` as its error, so the caller that
/// panics can print it.
fn try_open(bs: &BootServices, path: &str) -> Result<FileHandle, Status> {
    let mut root = open_volume(bs);
    let mut buf = [0u16; 256];
    // A path that does not fit in UCS-2 (or holds an impossible character)
    // is not a missing file: it is a mistyped line of `rboot.conf`, and it
    // gets named as such instead of dying without saying which one.
    let path = CStr16::from_str_with_buf(path, &mut buf).map_err(|_| Status::INVALID_PARAMETER)?;
    root.open(path, FileMode::Read, FileAttribute::empty())
        .map_err(|e| e.status())
}

/// What `dir` actually holds, to go with a failed open.
///
/// It never fails: if the directory itself cannot be opened, that *is* the
/// answer (the copy never landed, or the mounted ESP is not the one you
/// think it is).
fn list_dir(bs: &BootServices, dir: &str) -> alloc::string::String {
    use core::fmt::Write;

    // `FileInfo` requires 8-byte alignment and `read_entry` asserts on it,
    // so the buffer cannot be a plain `[u8; N]`.
    #[repr(align(8))]
    struct Aligned([u8; 512]);

    let mut out = alloc::string::String::new();
    let mut root = open_volume(bs);
    let mut opened;
    let dir_handle: &mut Directory = if dir == "\\" {
        &mut root
    } else {
        let mut buf = [0u16; 256];
        let Ok(path) = CStr16::from_str_with_buf(dir, &mut buf) else {
            return out;
        };
        match root.open(path, FileMode::Read, FileAttribute::empty()) {
            Ok(handle) => match handle.into_type() {
                Ok(FileType::Dir(d)) => {
                    opened = d;
                    &mut opened
                }
                _ => {
                    let _ = write!(out, "{} is not a directory", dir);
                    return out;
                }
            },
            Err(e) => {
                let _ = write!(out, "{} is not there either: {:?}", dir, e.status());
                return out;
            }
        }
    };

    let _ = write!(out, "{} holds:", dir);
    let mut buf = Aligned([0u8; 512]);
    let mut listed = 0usize;
    loop {
        match dir_handle.read_entry(&mut buf.0) {
            Ok(None) => break,
            Ok(Some(info)) => {
                let name = info.file_name();
                if name == cstr16!(".") || name == cstr16!("..") {
                    continue;
                }
                if listed == MAX_LISTED {
                    let _ = write!(out, " ...");
                    break;
                }
                let _ = write!(out, " {} ({} B)", name, info.file_size());
                listed += 1;
            }
            // A name that does not fit the buffer leaves the directory
            // un-advanced, so stop here: half a listing says plenty.
            Err(_) => {
                let _ = write!(out, " ...");
                break;
            }
        }
    }
    if listed == 0 {
        let _ = write!(out, " nothing");
    }
    out
}

fn load_file(bs: &BootServices, file: &mut RegularFile) -> &'static mut [u8] {
    load_file_progress(bs, file, None, None)
}

/// Load a file in bounded chunks, optionally advancing the boot progress bar
/// across `(mode, fb_addr, from_pct, to_pct)` proportionally to bytes read.
///
/// The single giant `EFI_FILE_PROTOCOL.Read()` this replaces was fine on
/// OVMF/real firmware but is a trap on VirtualBox's EFI: its FAT driver
/// serves large reads glacially (minutes for a few hundred MB), and huge
/// single reads are where its known large-file bugs live -- the boot sat
/// "frozen" at the 15% mark for the whole initramfs load with no feedback.
/// Chunking keeps every firmware inside its comfort zone and lets the bar
/// move, so a slow medium looks slow instead of hung, and a genuine failure
/// panics with the failing offset instead of silently wedging.
///
/// `hasher`, when given, is fed every chunk as it lands (see `rboot::measure`).
fn load_file_progress(
    bs: &BootServices,
    file: &mut RegularFile,
    progress: Option<(ModeInfo, u64, u32, u32)>,
    mut hasher: Option<&mut sha2::Sha256>,
) -> &'static mut [u8] {
    /// 8 MiB: large enough to stream at full speed on real firmware, small
    /// enough that even VirtualBox's EFI returns each call promptly.
    const CHUNK: usize = 8 * 1024 * 1024;
    let mut info_buf = [0u8; 0x100];
    let info = file
        .get_info::<FileInfo>(&mut info_buf)
        .expect("failed to get file info");
    let file_size = info.file_size() as usize;
    let pages = file_size / 0x1000 + 1;
    let mem_start = bs
        .allocate_pages(AllocateType::AnyPages, MemoryType::LOADER_DATA, pages)
        .expect("failed to allocate pages");
    let buf = unsafe { core::slice::from_raw_parts_mut(mem_start as *mut u8, pages * 0x1000) };
    let mut done = 0usize;
    while done < file_size {
        let end = (done + CHUNK).min(file_size);
        let n = match file.read(&mut buf[done..end]) {
            Ok(n) => n,
            Err(e) => panic!("failed to read file at offset {:#x}: {:?}", done, e),
        };
        if n == 0 {
            // Firmware reported EOF earlier than FileInfo promised: keep what
            // we got rather than spinning forever on zero-byte reads.
            break;
        }
        if let Some(h) = hasher.as_deref_mut() {
            sha2::Digest::update(h, &buf[done..done + n]);
        }
        done += n;
        if let Some((mode, fb_addr, from, to)) = progress {
            let pct = from + ((to - from) as usize * done / file_size) as u32;
            progress::bar(mode, fb_addr, pct.min(to));
        }
    }
    &mut buf[..done]
}

/// Whether the firmware exposes a valid EDID on this handle, i.e. the monitor
/// is plugged into *this* GPU's connector.
///
/// Only the header is checked, and deliberately: a block whose checksum is
/// bad still means a sink answered on the DDC line, which is the question
/// here. Picking the panel's timing out of it is [`read_active_edid`]'s job
/// and has a stricter bar.
fn handle_has_edid(bs: &BootServices, h: Handle) -> bool {
    let has = |size: u32, ptr: *const u8| -> bool {
        if ptr.is_null() || size == 0 {
            return false;
        }
        let n = (size as usize).min(128);
        let mut buf = [0u8; 128];
        unsafe { core::ptr::copy_nonoverlapping(ptr, buf.as_mut_ptr(), n) };
        video::edid_header_ok(&buf[..n])
    };
    if let Ok(p) = bs.open_protocol_exclusive::<EdidActiveProtocol>(h) {
        if has(p.size_of_edid, p.edid) {
            return true;
        }
    }
    if let Ok(p) = bs.open_protocol_exclusive::<EdidDiscoveredProtocol>(h) {
        if has(p.size_of_edid, p.edid) {
            return true;
        }
    }
    false
}

/// The GOP to boot with: its handle, its index in the firmware's list, how
/// many handles there are, how many of them are distinct graphics cards, and
/// whether a display is attached to the one chosen.
///
/// On systems with multiple GPUs (e.g. dual NVIDIA RTX) UEFI exposes one GOP
/// handle per GPU and `locate_protocol` returns an arbitrary one, which may
/// be the card with nothing plugged into it. The choice between them is
/// [`video::pick_gop`]: the card the monitor is attached to first, largest
/// framebuffer only as a tie-break.
fn find_active_gop(bs: &BootServices) -> Option<(Handle, usize, usize, usize, bool)> {
    let handles = bs
        .locate_handle_buffer(SearchType::from_proto::<GraphicsOutput>())
        .ok()?;

    let mut gops: Vec<video::Gop> = Vec::with_capacity(handles.len());
    for &h in handles.iter() {
        let mut g = video::Gop::new(false, false, 0, 0);
        if let Ok(mut gop) = bs.open_protocol_exclusive::<GraphicsOutput>(h) {
            // BltOnly means there is no direct framebuffer.
            if gop.current_mode_info().pixel_format() != PixelFormat::BltOnly {
                let mut fb = gop.frame_buffer();
                g.direct = true;
                g.fb_size = fb.size();
                g.fb_addr = fb.as_mut_ptr() as u64;
            }
        }
        // After the GOP handle is closed again: one protocol at a time on a
        // handle a console driver may also be holding.
        if g.direct {
            g.has_edid = handle_has_edid(bs, h);
        }
        gops.push(g);
    }
    let i = video::pick_gop(&gops)?;
    Some((
        handles[i],
        i,
        handles.len(),
        video::distinct_cards(&gops),
        gops[i].has_edid,
    ))
}

fn init_graphic(
    bs: &BootServices,
    resolution: Resolution,
) -> (GraphicInfo, [u8; 128], u32, GopReport) {
    let mut report = GopReport::empty();
    report.asked_kind = match resolution {
        Resolution::Keep => rboot::GOP_ASKED_KEEP,
        Resolution::Auto => rboot::GOP_ASKED_AUTO,
        Resolution::Exact(w, h) => {
            report.asked_width = w as u32;
            report.asked_height = h as u32;
            rboot::GOP_ASKED_EXACT
        }
    };
    let gop_handle = match find_active_gop(bs) {
        Some((h, index, count, cards, has_edid)) => {
            report.gop_index = index as u32;
            report.gop_count = count as u32;
            report.card_count = cards as u32;
            report.gop_has_edid = has_edid;
            h
        }
        None => {
            // Every handle was `BltOnly` (or there are none to enumerate):
            // take whatever `locate_protocol` hands back. Recorded as one
            // handle because that is all this path knows about.
            report.gop_count = 1;
            report.card_count = 1;
            bs.get_handle_for_protocol::<GraphicsOutput>()
                .expect("failed to find GraphicsOutput handle")
        }
    };
    let mut gop = bs
        .open_protocol_exclusive::<GraphicsOutput>(gop_handle)
        .expect("failed to open GraphicsOutput protocol");

    // EDID first: `Resolution::Auto` picks its target from it.
    let (edid, edid_size) = read_active_edid(bs, gop_handle);

    // What the firmware offers, and which of those `resolution=` asks for.
    // The policy itself lives in `rboot::video` so it can be tested without a
    // GOP; `gop.modes()` is a stable enumeration of `query_mode(0..max_mode)`,
    // so the index it returns is the index we set.
    let modes: Vec<video::Mode> = gop
        .modes(bs)
        .map(|m| {
            let (w, h) = m.info().resolution();
            video::Mode::new(w, h, fb::is_direct(m.info().pixel_format()))
        })
        .collect();
    let preferred = video::edid_preferred_resolution(&edid, edid_size);
    report.offered_len = modes.len() as u32;
    for (slot, m) in report
        .offered
        .iter_mut()
        .zip(modes.iter().take(rboot::GOP_OFFERED_MAX))
    {
        *slot = rboot::OfferedMode {
            width: m.width.min(u16::MAX as usize) as u16,
            height: m.height.min(u16::MAX as usize) as u16,
            direct: m.direct,
        };
    }
    if let Some((w, h)) = preferred {
        report.edid_width = w as u32;
        report.edid_height = h as u32;
    }
    match video::choose_mode(resolution, preferred, &modes).and_then(|i| gop.modes(bs).nth(i)) {
        Some(mode) => {
            report.set_called = true;
            // A firmware may refuse to set a mode it listed. That is not worth
            // a panic: a panic here is a machine that does not boot because of
            // one line in rboot.conf, and it happens before the splash so the
            // message is wiped off the screen anyway. Keep the current mode.
            if let Err(e) = gop.set_mode(&mode) {
                // `error!` and not `warn!`: the shipped `cmdline=LOG=error`
                // discards everything below it, and this is the one line that
                // says the machine is NOT in the mode rboot.conf asked for.
                error!(
                    "firmware refused graphic mode {:?} ({:?}); keeping current {:?}",
                    mode.info().resolution(),
                    e.status(),
                    gop.current_mode_info().resolution()
                );
            } else {
                report.set_ok = true;
            }
        }
        None => {
            if resolution != Resolution::Keep {
                // The offered list is the answer to "why did my resolution= do
                // nothing": `Exact` only sets a mode the firmware enumerates.
                // `error!` for the same reason as above -- a `resolution=`
                // that did nothing has to be visible at the shipped log level.
                error!(
                    "no graphic mode matches {:?} (edid says {:?}); keeping current {:?}. firmware offers {:?}",
                    resolution,
                    preferred,
                    gop.current_mode_info().resolution(),
                    modes.as_slice()
                );
            }
        }
    }
    // `GraphicsOutput::frame_buffer()` asserts the current mode is not
    // `BltOnly` (uefi 0.26), so ask before touching it: a firmware that only
    // offers `BltOnly` modes has no linear framebuffer, and that must boot
    // without one rather than panic in the loader. Zero is exactly what the
    // kernel reads as "no framebuffer from bootloader", and every drawing
    // entry point here already refuses a null base.
    let mode = gop.current_mode_info();
    let (fb_addr, fb_size) = if fb::is_direct(mode.pixel_format()) {
        let mut fb = gop.frame_buffer();
        (fb.as_mut_ptr() as u64, fb.size() as u64)
    } else {
        warn!(
            "graphic mode {:?} has no linear framebuffer ({:?}); booting without one",
            mode.resolution(),
            mode.pixel_format()
        );
        (0, 0)
    };
    let info = GraphicInfo {
        mode,
        fb_addr,
        fb_size,
    };
    let (fw, fh) = mode.resolution();
    report.final_width = fw as u32;
    report.final_height = fh as u32;
    (info, edid, edid_size, report)
}

/// `EFI_EDID_ACTIVE_PROTOCOL` — the raw EDID of the currently-active display,
/// as read by the firmware at power-on to set the GOP mode (UEFI 2.x §12.9).
/// The console monitor hangs off the GPU that drives the GOP, so this is the
/// user's real panel EDID — obtained without any GPU display bring-up.
#[repr(C)]
#[unsafe_protocol("bd8c1056-9f36-44ec-92a8-a6337f817986")]
struct EdidActiveProtocol {
    size_of_edid: u32,
    edid: *const u8,
}

/// `EFI_EDID_DISCOVERED_PROTOCOL` — EDID as read over DDC, exposed by some
/// firmwares even when the active protocol is absent. Same layout.
#[repr(C)]
#[unsafe_protocol("1c0c34f6-d380-41fa-a049-8ad06c1a66aa")]
struct EdidDiscoveredProtocol {
    size_of_edid: u32,
    edid: *const u8,
}

/// Read the active display's EDID (first 128-byte block). Tries the GOP
/// handle first (where the active-display EDID normally lives), then a global
/// lookup, then the discovered-EDID protocol. Returns `([0; 128], 0)` when no
/// EDID is available.
fn read_active_edid(bs: &BootServices, gop_handle: uefi::Handle) -> ([u8; 128], u32) {
    // Copy one source's bytes into a fresh buffer; returns (buf, len).
    let read_one = |size: u32, ptr: *const u8| -> ([u8; 128], u32) {
        let mut buf = [0u8; 128];
        let n = (size as usize).min(128);
        if ptr.is_null() || n == 0 {
            return (buf, 0);
        }
        unsafe { core::ptr::copy_nonoverlapping(ptr, buf.as_mut_ptr(), n) };
        (buf, n as u32)
    };

    // All candidate sources, in order of preference. Some firmwares populate
    // the DISCOVERED protocol (raw DDC read) but leave ACTIVE empty, or expose
    // the protocol on a child handle rather than the GOP handle -- so gather
    // every candidate and pick the first with a valid EDID header.
    let mut first_nonempty: Option<([u8; 128], u32)> = None;
    let mut consider = |buf: [u8; 128], n: u32| -> Option<([u8; 128], u32)> {
        if n == 0 {
            return None;
        }
        if video::edid_header_ok(&buf[..n.min(128) as usize]) {
            return Some((buf, n));
        }
        if first_nonempty.is_none() {
            first_nonempty = Some((buf, n));
        }
        None
    };

    if let Ok(p) = bs.open_protocol_exclusive::<EdidActiveProtocol>(gop_handle) {
        let (b, n) = read_one(p.size_of_edid, p.edid);
        if let Some(v) = consider(b, n) {
            return v;
        }
    }
    if let Ok(h) = bs.get_handle_for_protocol::<EdidActiveProtocol>() {
        if let Ok(p) = bs.open_protocol_exclusive::<EdidActiveProtocol>(h) {
            let (b, n) = read_one(p.size_of_edid, p.edid);
            if let Some(v) = consider(b, n) {
                return v;
            }
        }
    }
    if let Ok(p) = bs.open_protocol_exclusive::<EdidDiscoveredProtocol>(gop_handle) {
        let (b, n) = read_one(p.size_of_edid, p.edid);
        if let Some(v) = consider(b, n) {
            return v;
        }
    }
    if let Ok(h) = bs.get_handle_for_protocol::<EdidDiscoveredProtocol>() {
        if let Ok(p) = bs.open_protocol_exclusive::<EdidDiscoveredProtocol>(h) {
            let (b, n) = read_one(p.size_of_edid, p.edid);
            if let Some(v) = consider(b, n) {
                return v;
            }
        }
    }
    // No source had a valid header; hand back the first non-empty capture (if
    // any) so /proc can dump it for diagnosis.
    first_nonempty.unwrap_or(([0u8; 128], 0))
}

fn current_page_table() -> OffsetPageTable<'static> {
    let p4_table_addr = Cr3::read().0.start_address().as_u64();
    let p4_table = unsafe { &mut *(p4_table_addr as *mut PageTable) };
    unsafe { OffsetPageTable::new(p4_table, VirtAddr::new(0)) }
}

/// Frames for the page tables and for the kernel's `.bss`, taken from the
/// firmware a few megabytes at a time rather than a page at a time. See
/// `rboot::frames` for why, and for what it costs.
struct UEFIFrameAllocator<'a> {
    bs: &'a BootServices,
    arena: frames::Arena,
}

unsafe impl FrameAllocator<Size4KiB> for UEFIFrameAllocator<'_> {
    fn allocate_frame(&mut self) -> Option<PhysFrame> {
        let bs = self.bs;
        let addr = self.arena.frame(|pages| {
            bs.allocate_pages(
                AllocateType::AnyPages,
                MemoryType::LOADER_DATA,
                pages as usize,
            )
            .ok()
        })?;
        Some(PhysFrame::containing_address(PhysAddr::new(addr)))
    }
}

unsafe fn jump_to_entry(bootinfo: *const BootInfo, stacktop: u64) -> ! {
    asm!(
        // Rust/x86_64 assumes DF=0 for string ops.
        "cld",
        // After ExitBootServices the firmware IDT/handlers are no longer valid.
        // Ensure we don't take any interrupt before the kernel installs its own IDT.
        "cli",
        // Clean frame pointer for a predictable initial state.
        "xor rbp, rbp",
        // NOTE: Avoid touching CET MSRs here. On many real machines, writing
        // IA32_S_CET/IA32_U_CET without explicit support triggers #GP in firmware
        // context. If CET/IBT turns out to be required, we should gate it behind
        // CPUID feature detection.
        // Set stack and call kernel entry with SysV ABI:
        // - RDI = bootinfo
        // - RSP 16-byte aligned before `call`
        // Use `jmp` with ABI-correct stack alignment (rsp%16==8 at entry).
        "mov rsp, {stacktop}",
        "sub rsp, 8",
        "jmp {entry}",
        stacktop = in(reg) stacktop,
        entry   = in(reg) ENTRY,
        in("rdi") bootinfo,
        options(noreturn),
    );
}

static mut ENTRY: usize = 0;
