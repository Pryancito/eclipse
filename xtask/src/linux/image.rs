use crate::{commands::wget, Arch, PROJECT_DIR};
use os_xtask_utils::{dir, CommandExt, Qemu, Tar};
use std::{fs, path::Path};

/// ESP / primera partición (EFI). Debe coincidir con `PART1_SIZE_MIB` en
/// install-eclipse y `ESP_IMG_SIZE_MB` en el Makefile.
const EFI_PARTITION_BYTES: usize = 1024 * 1024 * 1024;

/// FAT32 ESP: siempre [`EFI_PARTITION_BYTES`]. Falla en build si los payloads
/// no caben. The bootstrap initramfs on the ESP is lean (LIVE_KEEP + GSP
/// firmware only — no desktop/LLVM), so 1 GiB is ample headroom for kernel
/// updates; it is not a dumping ground for `usr/lib`.
fn efi_fat_size_for(initramfs_bytes: u64, zcore_bytes: u64, boot_bytes: u64) -> usize {
    let payload = initramfs_bytes + zcore_bytes + boot_bytes;
    const FAT_METADATA_SLACK: u64 = 4 * 1024 * 1024;
    let max_payload = EFI_PARTITION_BYTES as u64 - FAT_METADATA_SLACK;
    assert!(
        payload <= max_payload,
        "EFI payloads ({} MiB) exceed the {} MiB the {} MiB ESP can hold \
         ({} MiB of it is FAT metadata slack) by {} MiB; \
         strip zcore or raise PART1_SIZE_MIB",
        payload.div_ceil(1024 * 1024),
        max_payload / (1024 * 1024),
        EFI_PARTITION_BYTES / (1024 * 1024),
        FAT_METADATA_SLACK / (1024 * 1024),
        (payload - max_payload).div_ceil(1024 * 1024),
    );
    EFI_PARTITION_BYTES
}

/// Runs `tools/gen_ksyms.py` over a freshly linked kernel so its reserved
/// `.ksyms` section carries the real symbol table instead of the 0xff filler
/// the linker leaves there.
///
/// The script patches the section in place -- the reservation is fixed-size, so
/// nothing shifts and no relink is needed -- and is deliberately best-effort:
/// it exits 0 with a warning when `nm`/`objcopy` are missing or the kernel has
/// no `.ksyms` reservation. A kernel without the table still boots and still
/// reports; it just prints bare addresses. So a failure here is reported and
/// the image build carries on, which is also what `zCore/Makefile` does with
/// its `|| true`.
fn patch_ksyms(kernel_elf: &Path) {
    let script = PROJECT_DIR.join("tools/gen_ksyms.py");
    if !script.is_file() {
        eprintln!(
            "warning: {} is missing; the installed ESP's kernel keeps bare addresses in crash reports",
            script.display()
        );
        return;
    }
    println!("Patching .ksyms into {}...", kernel_elf.display());
    match std::process::Command::new("python3")
        .arg(&script)
        .arg(kernel_elf)
        .status()
    {
        Ok(s) if s.success() => {}
        Ok(s) => eprintln!(
            "warning: gen_ksyms.py exited with {s}; the installed ESP's kernel keeps bare addresses in crash reports"
        ),
        Err(e) => eprintln!(
            "warning: could not run gen_ksyms.py ({e}); the installed ESP's kernel keeps bare addresses in crash reports"
        ),
    }
}

/// Where the stripped copy goes: beside the kernel, like the `zcore.bin` that
/// `BuildConfig::bin` writes.
///
/// It must never come out equal to its input. objcopy with the same path for
/// input and output truncates the file it is reading, so the build tree's own
/// kernel -- the one the addr2line crash-hunt workflow needs, and the one
/// `zCore/Makefile` strips its own ESP copy from afterwards -- would be
/// destroyed by the image build, which is not a failure that announces itself.
fn esp_kernel_path(kernel_elf: &Path) -> std::path::PathBuf {
    kernel_elf.with_extension("esp.elf")
}

/// Strips debug info off a copy of the kernel for the ESP the installer writes
/// to disk, returning the path to copy into `efi.img`.
///
/// `zCore/Makefile` already does this for the ESP the ISO boots from, and says
/// why: rboot reads the WHOLE kernel file through the UEFI FAT driver at
/// 50-200 MB/s, so the debug info is not free weight sitting on disk, it is
/// read on every boot. On the current tree the installed kernel is 192 MB of
/// which 163 MiB is `.debug_*` -- between 1 and 4 seconds of every boot of the
/// installed system, forever, to load bytes nothing on that machine reads.
///
/// `--strip-debug`, not `--strip-all`: it keeps `.symtab`, and it keeps the
/// `.ksyms` table `patch_ksyms` just wrote, so a crash report on the installed
/// system still names functions. What goes is DWARF -- line numbers and
/// variables for a debugger, which needs the full ELF from the build tree
/// anyway, and that one stays untouched at `target/x86_64/release/zcore`.
///
/// Returns the unstripped path when no objcopy is available: the same
/// fallback, and the same notice, as the Makefile's.
fn strip_kernel_for_esp(kernel_elf: &Path) -> std::path::PathBuf {
    let stripped = esp_kernel_path(kernel_elf);
    for tool in ["rust-objcopy", "objcopy"] {
        let status = std::process::Command::new(tool)
            .arg("--strip-debug")
            .arg(kernel_elf)
            .arg(&stripped)
            .status();
        match status {
            Ok(s) if s.success() => {
                println!(
                    "Stripped kernel for the installed ESP with {tool}: {} -> {} MiB",
                    fs::metadata(kernel_elf)
                        .map(|m| m.len() / (1024 * 1024))
                        .unwrap_or(0),
                    fs::metadata(&stripped)
                        .map(|m| m.len() / (1024 * 1024))
                        .unwrap_or(0),
                );
                return stripped;
            }
            // Tool present but unhappy: say so and try the next one. A
            // half-written output would be worse than the fat ELF.
            Ok(s) => {
                let _ = fs::remove_file(&stripped);
                eprintln!("warning: {tool} --strip-debug exited with {s}");
            }
            Err(_) => {}
        }
    }
    eprintln!(
        "warning: no objcopy found; the installed ESP gets the unstripped kernel (slower rboot load on every boot)"
    );
    kernel_elf.to_path_buf()
}

/// Filesystem of the installed system's ROOT and HOME images: EclipseFS
/// unless the build is run with `ECLIPSE_ROOTFS_FS=btrfs`. Its name is also the
/// payloads' extension (`rootfs.btrfs.gz`, `rootfs.eclipsefs.gz`) and the
/// type in fstab, and the installer picks the filesystem from which payload
/// the medium carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiskFs {
    Btrfs,
    EclipseFs,
}

impl DiskFs {
    pub(crate) const ALL: [DiskFs; 2] = [DiskFs::Btrfs, DiskFs::EclipseFs];

    pub(crate) fn from_env() -> Self {
        match std::env::var("ECLIPSE_ROOTFS_FS").as_deref() {
            Err(_) | Ok("") | Ok("eclipsefs") => DiskFs::EclipseFs,
            Ok("btrfs") => DiskFs::Btrfs,
            Ok(other) => panic!("ECLIPSE_ROOTFS_FS={other}: se esperaba eclipsefs o btrfs"),
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            DiskFs::Btrfs => "btrfs",
            DiskFs::EclipseFs => "eclipsefs",
        }
    }

    fn make_image(self, image: &Path, size: u64, label: &str, rootdir: Option<&Path>) {
        match self {
            DiskFs::Btrfs => super::btrfs_image::make_btrfs_image(image, size, label, rootdir),
            DiskFs::EclipseFs => {
                super::eclipsefs_image::make_eclipsefs_image(image, size, label, rootdir)
            }
        }
    }
}

/// Installer payloads staged under the rootfs `/boot` for the live installer,
/// for disk images of filesystem `fs`.
fn boot_payloads(fs: DiskFs) -> [String; 3] {
    [
        String::from("efi.img.gz"),
        format!("rootfs.{}.gz", fs.name()),
        format!("home.{}.gz", fs.name()),
    ]
}

/// Every payload any build may have staged, to clear them all.
fn all_boot_payloads() -> Vec<String> {
    let mut all: Vec<String> = DiskFs::ALL.into_iter().flat_map(boot_payloads).collect();
    all.sort();
    all.dedup();
    all
}

/// Recursively sum the size (in bytes) of regular files under `path`.
fn dir_size(path: &Path) -> u64 {
    let mut total = 0;
    // A directory this cannot read used to be worth zero, silently, and every
    // image size below is computed from this number: the image then comes out
    // too small and `fuse` panics with `NoDeviceSpace`, a message that names
    // neither the directory nor the size.
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(e) => {
            eprintln!(
                "warning: not counting {} towards the image size: {e}",
                path.display()
            );
            return 0;
        }
    };
    {
        for entry in entries.flatten() {
            let p = entry.path();
            let md = match fs::symlink_metadata(&p) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if md.file_type().is_dir() {
                total += dir_size(&p);
            } else {
                total += md.len();
            }
        }
    }
    total
}

/// Bytes SFS will actually spend on the tree at `path`, which is what an SFS
/// image has to hold.
///
/// **Not** the sum of the file lengths -- that is what [`dir_size`] answers, and
/// sizing an SFS image from it is the bug this replaces. SFS spends a whole
/// block on each inode and then `ceil(len / BLKSIZE)` blocks on the contents, so
/// a tree of 3000 one-byte files is 3 KB of content and 24 MiB of image. The
/// percentage headroom below cannot cover the difference, because it is
/// proportional to BYTES while the shortfall is proportional to ENTRIES.
///
/// Measured on a tree of one 900 KiB file plus N symlinks:
/// `live_image_size(dir_size(..))` answered 17 MiB at N=1000 and 18 MiB at
/// N=5000 -- it barely moves -- and `fuse` panicked with `NoDeviceSpace` from
/// N=3000 on. Through this function the same tree sizes to 26 MiB and 61 MiB,
/// and every N fits.
fn sfs_payload_bytes(path: &Path) -> u64 {
    sfs_payload_blocks(path) * rcore_fs_sfs::BLKSIZE as u64
}

/// Blocks for the tree rooted at `path`, including the block for `path`'s own
/// inode. A symlink is charged like a file, because SFS stores its target in a
/// data block.
fn sfs_payload_blocks(path: &Path) -> u64 {
    const BLOCK: u64 = rcore_fs_sfs::BLKSIZE as u64;
    let mut blocks = 1;
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(e) => {
            eprintln!(
                "warning: not counting {} towards the image size: {e}",
                path.display()
            );
            return blocks;
        }
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let md = match fs::symlink_metadata(&p) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if md.file_type().is_dir() {
            blocks += sfs_payload_blocks(&p);
        } else {
            blocks += 1 + md.len().div_ceil(BLOCK);
        }
    }
    blocks
}

/// Round up to whole MiB, with `num/den` fractional headroom plus a `floor_mib`
/// absolute floor, for FS metadata (inode table, block bitmap, directories).
fn padded_image_size(payload_bytes: u64, num: u64, den: u64, floor_mib: u64) -> u64 {
    let with_slack = payload_bytes + payload_bytes * num / den + floor_mib * 1024 * 1024;
    let mib = with_slack.div_ceil(1024 * 1024);
    mib * 1024 * 1024
}

/// La RAM del invitado de riscv64, en MiB: el `-m` de `zCore/Makefile`.
const RISCV64_GUEST_MIB: u64 = 2048;

/// Lo que `image()` le añade a la imagen despues de hacerla.
const IMAGE_EXTRA_MIB: u64 = 5;

/// Lo mas grande que puede ser la imagen de los arcos que la llevan DENTRO de
/// la RAM del invitado.
///
/// `zCore/Makefile` arranca riscv64 con `-initrd $(USER_IMG)`: la imagen se
/// carga en la memoria del invitado, asi que su tamaño tiene un techo duro.
/// aarch64 la monta por virtio-blk y no lo tiene.
fn ram_resident_image_limit(arch: &str) -> Option<u64> {
    match arch {
        "riscv64" => Some(initrd_room_mib(RISCV64_GUEST_MIB) * 1024 * 1024),
        _ => None,
    }
}

/// Los MiB que QEMU deja para el `-initrd` en una maquina riscv64 `virt` de
/// `guest_mib` MiB, que NO son todos los de la maquina (`hw/riscv/boot.c`).
///
/// La imagen empieza a media RAM o a una distancia fija del nucleo, lo que sea
/// menos, y el arbol de dispositivos va detras, en los 2 MiB del final. Hay dos
/// repartos y el sitio tiene que bastar en ambos:
///   - QEMU 8.2 (Ubuntu 24.04) la pone a 128 MiB, pero no deja el arbol mas
///     alla del tercer GiB de direcciones, que es el primero de RAM;
///   - QEMU 10 (el del CI desde que `ubuntu-latest` es 26.04) la pone a
///     512 MiB y deja el arbol al final de la RAM.
///
/// Con 1 GiB, el cambio de una a otra dejo el sitio de 892 en 508 MiB, y la
/// misma imagen que arrancaba paso a no arrancar.
fn initrd_room_mib(guest_mib: u64) -> u64 {
    const KERNEL_AT: u64 = 2;
    const DTB: u64 = 2;
    let room = |initrd_at: u64, dtb_top: u64| {
        (dtb_top - DTB).saturating_sub(KERNEL_AT + initrd_at.min(guest_mib / 2))
    };
    room(128, guest_mib.min(1024)).min(room(512, guest_mib))
}

/// El aviso cuando la imagen no va a caber en la RAM del invitado, si procede.
///
/// Sin esto, pasarse del techo no se ve en la compilacion: sale mucho despues y
/// en boca de QEMU, como «Some ROM regions are overlapping» o «No enough memory
/// to place DTB after kernel/initrd», y un «QEMU exited during startup with
/// status 2» que no nombra ni el fichero ni su tamaño. Media hora de rastreo
/// por una linea que el build podia haber dicho.
fn ram_resident_warning(arch: &str, sfs_bytes: u64) -> Option<String> {
    let limit = ram_resident_image_limit(arch)?;
    let image = sfs_bytes + IMAGE_EXTRA_MIB * 1024 * 1024;
    (image > limit).then(|| {
        format!(
            "la imagen de {arch} son {} MiB y QEMU la carga como `-initrd` dentro de la RAM \
             del invitado, donde caben {} MiB: no va a arrancar (dira «No enough memory to \
             place DTB» o «Some ROM regions are overlapping» y se ira con estado 2). Lo que \
             la engorda es casi siempre el cierre de apk del escritorio; ver \
             apk_closure_fits_image en linux/mod.rs",
            image.div_ceil(1024 * 1024),
            limit / (1024 * 1024),
        )
    })
}

/// SFS image size for an initramfs holding `payload_bytes` (≈40% headroom).
fn sfs_size_for(payload_bytes: u64) -> usize {
    padded_image_size(payload_bytes, 2, 5, 24) as usize
}

/// SFS size for the *live* image (minimal root + installer payloads). The whole
/// SFS is loaded into RAM at boot, and the image is read-mostly (the installer
/// streams the gz payloads straight to the target disk), so it uses tight
/// headroom — 12.5% + 16 MiB — to avoid wasting RAM on the embedded payloads.
fn live_image_size(payload_bytes: u64) -> usize {
    padded_image_size(payload_bytes, 1, 8, 16) as usize
}

/// SFS size for the *QEMU* live image. Same tree as the ISO's plus the whole
/// desktop (`xorg::copy_into_live`), and -- unlike the installer media -- it is
/// the root a browser session actually WRITES to: `HOME=/root` is on it, so
/// Firefox's profile (startup cache, places.sqlite, session store), the
/// fontconfig caches and the wrapper logs all land here. With the lean
/// headroom (12.5 % plus 16 MiB) lunarbar showed `disk 95%` one minute after
/// boot and the image was full two minutes into Firefox (`unused_blocks: 0`).
/// 256 MiB of absolute floor covers a profile several times over; it costs
/// that much RAM once, since the SFS is loaded whole at boot (`-m 4G` on
/// x86_64).
fn qemu_live_image_size(payload_bytes: u64) -> usize {
    padded_image_size(payload_bytes, 1, 8, 256) as usize
}

/// The largest file FAT32 can hold is 4 GiB minus one byte, and the QEMU live
/// image travels to rboot as `\EFI\zCore\initramfs.img` on the FAT32 ESP
/// (`zCore/Makefile`, `build_esp_img`). Whole MiB, like every other size here.
const FAT32_MAX_IMAGE: u64 = 4095 * 1024 * 1024;

/// The least headroom the QEMU live image is still worth booting with, when
/// [`FAT32_MAX_IMAGE`] eats into the usual one: the boot itself writes logs,
/// caches and `/root` rc files to it.
const QEMU_LIVE_MIN_HEADROOM: u64 = 64 * 1024 * 1024;

/// [`qemu_live_image_size`], held under [`FAT32_MAX_IMAGE`].
///
/// A desktop live root of about 3.4 GiB came out at exactly 4096 MiB. mcopy
/// says `File "initramfs.img" too big` and still exits 0 (so the ESP build
/// carried on), and the boot ended in rboot with `failed to read file at
/// offset 0x0: VOLUME_CORRUPTED` -- a message that names neither the file
/// nor its size. A payload that fits with less headroom gets less headroom;
/// one that does not fit at all is an error here, at build time, with the
/// sizes in it.
fn qemu_live_image_size_on_fat32(payload_bytes: u64) -> Result<usize, String> {
    let wanted = qemu_live_image_size(payload_bytes) as u64;
    if wanted <= FAT32_MAX_IMAGE {
        return Ok(wanted as usize);
    }
    if payload_bytes + QEMU_LIVE_MIN_HEADROOM <= FAT32_MAX_IMAGE {
        return Ok(FAT32_MAX_IMAGE as usize);
    }
    Err(format!(
        "the QEMU live image would be {} MiB ({} MiB of payload), and the ESP is \
         FAT32, whose files stop at 4 GiB - 1 byte: rboot could not load it. \
         It fits under {} MiB of payload",
        wanted / (1024 * 1024),
        payload_bytes.div_ceil(1024 * 1024),
        (FAT32_MAX_IMAGE - QEMU_LIVE_MIN_HEADROOM) / (1024 * 1024),
    ))
}

/// The largest entries under `dir`, two levels deep, biggest first: what to
/// look at when an image does not fit.
fn largest_entries(dir: &Path, n: usize) -> Vec<(u64, String)> {
    let mut all = Vec::new();
    let Ok(top) = fs::read_dir(dir) else {
        return all;
    };
    for entry in top.flatten() {
        let p = entry.path();
        let is_dir = fs::symlink_metadata(&p)
            .map(|m| m.is_dir())
            .unwrap_or(false);
        let mut pushed = false;
        if is_dir {
            if let Ok(sub) = fs::read_dir(&p) {
                for e in sub.flatten() {
                    let q = e.path();
                    let bytes = sfs_payload_bytes_of(&q);
                    let rel = q.strip_prefix(dir).unwrap_or(&q).display().to_string();
                    all.push((bytes, rel));
                    pushed = true;
                }
            }
        }
        if !pushed {
            let rel = p.strip_prefix(dir).unwrap_or(&p).display().to_string();
            all.push((sfs_payload_bytes_of(&p), rel));
        }
    }
    all.sort_by_key(|e| std::cmp::Reverse(e.0));
    all.truncate(n);
    all
}

/// [`sfs_payload_bytes`] of one entry, a file or a directory.
fn sfs_payload_bytes_of(p: &Path) -> u64 {
    match fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => sfs_payload_bytes(p),
        Ok(m) => {
            (1 + m.len().div_ceil(rcore_fs_sfs::BLKSIZE as u64)) * rcore_fs_sfs::BLKSIZE as u64
        }
        Err(_) => 0,
    }
}

/// Largest regular file copied into the minimal live root. Acts as a safety net:
/// a stray huge file (e.g. a `libLLVM.so` dropped into `/lib`) is left out so it
/// can't bloat the RAM-resident initramfs. Every installer essential (busybox,
/// apk, e2fsprogs, musl, install-eclipse, CA bundle) is comfortably under this.
const LIVE_FILE_CAP: u64 = 16 * 1024 * 1024;

/// Paths copied verbatim from the full rootfs into the minimal live root.
/// Everything else (X fonts in `usr/share/fonts`, libc-test, `perf`/`libLLVM`,
/// and any other heavy or user-added component) is intentionally omitted: it
/// ships in `rootfs.btrfs.gz` and runs from the btrfs disk on the installed
/// system, which pivots root onto it.
/// The out-of-tree libc suite (`cargo libc-test`), copied into the QEMU live
/// root and into nothing else.
///
/// It is deliberately absent from [`LIVE_KEEP`]: the EFI bootstrap initramfs
/// and the ISO installer SFS are loaded whole into RAM, and a test suite has
/// no business in either. But on x86_64 -- and only on x86_64 -- the image
/// `make qemu`/`make justrun` boots is built from that same lean root
/// (`fuse(&live_root, ..)` in step 6 below), while every other architecture
/// packs the full rootfs (`fuse(self.path(), ..)`). So `/libc-test` was
/// missing from the only image the `Linux Libc Test Baremetal (x86_64)` job
/// ever boots.
///
/// That did not show up as a red. The harness types the case's path at the
/// guest shell and classifies the output by substring; its failure patterns
/// are "failed", "ERROR", "Error", "panicked", "Hangup" and "Unknown signal",
/// and `sh: /libc-test/src/math/log.exe: not found` (status 127) matches none
/// of them -- so all 476 cases of `tests/testcases/linux_libc_test/
/// x86_64_qemu.txt` reported OK without one of them having run.
///
/// Measured in QEMU on 2026-11-05 against `d42bc22`: at the guest prompt,
/// `ls /libc-test/src` answers "No such file or directory".
///
/// Copied after the two lean images are frozen, so neither grows by it, and
/// through [`copy_tree_capped`] like everything else, so the 16 MiB file cap
/// still applies.
const LIVE_TEST_SUITE: &str = "libc-test";

const LIVE_KEEP: [&str; 9] = [
    "bin",              // busybox + applets + install-eclipse + e2fsprogs + net tools + rc-*
    "lib",              // ld-musl + libeclipse_dns + apk db + OpenRC /lib/rc helpers (capped)
    "etc", // fstab, profile, ssl certs, apk repo, machine-id, X11, OpenRC (init.d/conf.d/runlevels/rc.conf)
    "var", // apk dbs (small)
    "sbin", // openrc-init / openrc / rc-* + /sbin/init -> openrc-init (INIT)
    "root", // root's home / rc files (capped)
    "usr/sbin", // openssl -> ssl_client wrapper
    "usr/share/udhcpc", // DHCP dispatcher scripts
    // Eclipse's own wrappers/helpers written by xtask desktop.rs:
    // eclipse-terminal, eclipse-firefox, labwc wrapper, eclipse-x11-prepare.
    // Without this the QEMU/live session lacks the X/XFCE first-boot cache
    // step and every desktop launcher that goes through a wrapper.
    "usr/local/bin",
];

/// Whether `rel` (a path relative to the root, no leading slash) travels in
/// the live/installer root, i.e. whether it is under a [`LIVE_KEEP`] entry.
///
/// The installer's `--mode upgrade` refreshes Eclipse's own files in the
/// installed root by copying them from its OWN root, which is this list and
/// nothing else. A path that falls out of `LIVE_KEEP` makes that refresh copy
/// nothing, with no error anywhere: see
/// `installer_upgrade_tests::la_actualizacion_solo_renueva_rutas_que_el_medio_lleva`.
#[cfg(test)]
pub(crate) fn live_keep_covers(rel: &str) -> bool {
    let rel = rel.trim_start_matches('/');
    LIVE_KEEP.iter().any(|keep| {
        rel == *keep
            || (rel.len() > keep.len()
                && rel.starts_with(keep)
                && rel.as_bytes()[keep.len()] == b'/')
    })
}

/// The services whose row ships in `etc` and whose program does not: taken out
/// of the live/installer root after [`build_live_rootfs`] has copied it.
///
/// `etc` is in [`LIVE_KEEP`] and is copied WHOLE from the full rootfs, so the
/// RAM-resident roots inherit `/etc/eclipse/services` as a desktop image wrote
/// it. `usr/bin` is in no list at all: the apk closure that carries
/// `pulseaudio` stays in `rootfs.btrfs.gz`. So the ISO installer booted a row
/// whose `exec` wrapper answers `eclipse-pulseaudio: pulseaudio not
/// installed`, `sleep 8`, `exit 127` -- twenty times, 162 seconds of an
/// installer's console, on every single boot of the medium, with nothing an
/// installer could do about it.
///
/// Dropped from the live root and not from the full one: the installed system
/// gets the desktop and its sound server from the btrfs payload, and the QEMU
/// live image gets the row back with the desktop stack it is given
/// ([`restore_dropped_services`]), so this takes the chime's sound server from
/// no image that has one.
const LIVE_DROP_SERVICES: [&str; 1] = ["pulseaudio"];

/// Where a service row lives inside a rootfs.
fn service_file(root: &Path, name: &str) -> std::path::PathBuf {
    root.join("etc/eclipse/services")
        .join(format!("{name}.service"))
}

/// Remove [`LIVE_DROP_SERVICES`] from `live`, the root that is frozen into the
/// ESP bootstrap initramfs and the ISO installer SFS.
fn drop_services_from_live_root(live: &Path) {
    for name in LIVE_DROP_SERVICES {
        let path = service_file(live, name);
        if path.is_file() && fs::remove_file(&path).is_ok() {
            println!("  live-rootfs: dropped {name}.service (its program is not in LIVE_KEEP)");
        }
    }
}

/// Put [`LIVE_DROP_SERVICES`] back into `live` from `full`, for the QEMU live
/// image only -- the one image built from this root that also gets `usr/bin`,
/// and therefore the only one where the row can start.
fn restore_dropped_services(full: &Path, live: &Path) {
    for name in LIVE_DROP_SERVICES {
        let src = service_file(full, name);
        if !src.is_file() {
            continue;
        }
        let dst = service_file(live, name);
        if let Some(parent) = dst.parent() {
            let _ = fs::create_dir_all(parent);
        }
        match fs::copy(&src, &dst) {
            Ok(_) => println!("  live-rootfs: {name}.service back for the QEMU live image"),
            Err(e) => eprintln!("warning: could not restore {name}.service: {e}"),
        }
    }
}

/// Recursively copy `src` into `dst`, preserving symlinks (busybox applets are
/// symlinks to `busybox`) and permissions. Regular files larger than
/// [`LIVE_FILE_CAP`] are skipped. A missing `src` is a no-op.
fn copy_tree_capped(src: &Path, dst: &Path) {
    let md = match fs::symlink_metadata(src) {
        Ok(m) => m,
        Err(_) => return,
    };
    if md.file_type().is_symlink() {
        let target = fs::read_link(src).unwrap();
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let _ = fs::remove_dir_all(dst);
        let _ = fs::remove_file(dst);
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, dst).unwrap();
        return;
    }
    if md.is_dir() {
        fs::create_dir_all(dst).unwrap();
        for entry in fs::read_dir(src).unwrap().flatten() {
            copy_tree_capped(&entry.path(), &dst.join(entry.file_name()));
        }
        return;
    }
    if md.len() > LIVE_FILE_CAP {
        println!(
            "  live-rootfs: skipping large file {} ({} MiB)",
            src.display(),
            md.len() / (1024 * 1024)
        );
        return;
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let _ = fs::remove_file(dst);
    fs::copy(src, dst).unwrap();
}

/// Add [`LIVE_TEST_SUITE`] to `live` if the full rootfs carries it.
///
/// A rootfs built without `cargo libc-test` simply has no such directory, and
/// then this is a no-op: the suite is not something a desktop image needs.
fn copy_test_suite_into_live(full: &Path, live: &Path) {
    let src = full.join(LIVE_TEST_SUITE);
    if !src.is_dir() {
        return;
    }
    println!(
        "  live-rootfs: adding {LIVE_TEST_SUITE} ({} MiB) for the baremetal test job",
        sfs_payload_bytes(&src) / (1024 * 1024)
    );
    copy_tree_capped(&src, &live.join(LIVE_TEST_SUITE));
}

/// Build the *minimal live/installer* root at `out` from the full `full` rootfs.
/// Only the [`LIVE_KEEP`] paths are copied; empty mount points are created so
/// boot-time fstab processing and `/dev`, `/proc`, `/sys` have somewhere to
/// attach. The installer payloads are staged into `out/boot` by the caller.
fn build_live_rootfs(full: &Path, out: &Path) {
    clear_dir(out);
    fs::create_dir_all(out).unwrap();
    for rel in LIVE_KEEP {
        copy_tree_capped(&full.join(rel), &out.join(rel));
    }
    keep_drivers_uncapped(full, out);
    for d in [
        "proc", "sys", "dev", "tmp", "run", "home", "boot", "boot/efi",
        // Xorg fatally aborts if /var/log is missing when it opens Xorg.0.log.
        "var/log",
    ] {
        let _ = fs::create_dir_all(out.join(d));
    }
}

/// Remove `dir` and everything under it, or stop the build saying why.
///
/// The live root is rebuilt from scratch on every image, and the previous
/// build left in it the installer payloads (`boot/rootfs.*.gz`,
/// `boot/efi.img.gz`) and the QEMU desktop (`usr`). A removal that failed was
/// ignored, so all of it went into the next bootstrap initramfs: 1713 MiB on
/// an ESP that holds 1020, and the build stopped at `efi_fat_size_for` with
/// "strip zcore or raise PART1_SIZE_MIB", which named neither the leftovers
/// nor the removal that had failed. Building inside Eclipse is where it was
/// seen.
fn clear_dir(dir: &Path) {
    match fs::remove_dir_all(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        // What will not go can still be moved out of the way: the build
        // goes on with an empty tree, and what was left is in a sibling for
        // whoever wants to look at it. Seen building inside Eclipse, where
        // the removal ended in ENOTEMPTY (os error 39).
        Err(e) if move_aside(dir).is_some() => {
            let aside = move_aside_name(dir);
            eprintln!(
                "warning: no se pudo vaciar {}: {e}; lo que quedaba esta ahora en {} \
                 (borralo cuando quieras)",
                dir.display(),
                aside.display()
            );
        }
        Err(e) => panic!(
            "no se pudo vaciar {} para reconstruirlo: {e}. Lo que queda dentro de una \
             compilacion anterior acabaria en la imagen; borralo a mano (`rm -rf`) y vuelve \
             a lanzar la compilacion",
            dir.display()
        ),
    }
    assert!(
        fs::symlink_metadata(dir).is_err(),
        "{} sigue existiendo despues de borrarlo: lo que queda dentro acabaria en la imagen",
        dir.display()
    );
}

/// Where [`move_aside`] puts `dir`: a sibling named after it and this process.
fn move_aside_name(dir: &Path) -> std::path::PathBuf {
    let name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    dir.with_file_name(format!("{name}.stale-{}", std::process::id()))
}

/// Rename `dir` to [`move_aside_name`], so a fresh one can be made in its place.
fn move_aside(dir: &Path) -> Option<()> {
    fs::rename(dir, move_aside_name(dir)).ok()
}

/// The drivers that run as processes, in `/bin`, by the start of their name.
const LIVE_DRIVER_PREFIX: &str = "udrv-";

/// Put back in the live root the drivers [`copy_tree_capped`] left out for
/// being over [`LIVE_FILE_CAP`] (`udrv-nvidia`, with NVIDIA's RM inside, is
/// right at it).
///
/// `install-eclipse --mode upgrade` renews the installed root's drivers from
/// its own `/bin` (`REFRESH_PROGRAMS` in `tools/install-eclipse/upgrade.h`):
/// a driver the medium does not carry stays the one of the day the machine
/// was installed, beside the new kernel the same upgrade put on the ESP. A
/// driver is not a stray heavy file; like the GSP firmware, it is the one
/// kind of big file that has to be here.
fn keep_drivers_uncapped(full: &Path, out: &Path) {
    let Ok(entries) = fs::read_dir(full.join("bin")) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let dst = out.join("bin").join(name);
        let is_file = fs::symlink_metadata(entry.path()).is_ok_and(|m| m.is_file());
        if !name.starts_with(LIVE_DRIVER_PREFIX) || !is_file || dst.exists() {
            continue;
        }
        match fs::copy(entry.path(), &dst) {
            Ok(n) => println!(
                "  live-rootfs: kept driver {name} ({} MiB) over the cap, for upgrades",
                n / (1024 * 1024)
            ),
            Err(e) => eprintln!("warning: could not copy {name} into the live root: {e}"),
        }
    }
}

impl super::LinuxRootfs {
    /// 生成镜像。
    pub fn image(&self) {
        // What is being built, on the log's first line. The two variants write
        // files of similar names for half an hour each; without this, a log
        // pasted into a thread does not say which one it came from.
        println!(
            "=== Eclipse image: {arch}, {variant} variant (rootfs {rootfs}) ===",
            arch = self.0.name(),
            variant = self.variant().name(),
            rootfs = self.path().display(),
        );
        // 递归 rootfs
        self.make(false);

        // Y mirarla antes de empaquetarla. Los tres fallos que dejaron una ISO
        // de arm64 sin PID 1 y con apk mudo eran avisos en medio de media hora
        // de salida; esto los convierte en un fallo de construccion. Ver
        // `verify.rs`, y `ECLIPSE_ALLOW_INCOMPLETE_ROOTFS=1` para saltarlo.
        self.verify();

        // For x86_64, build the installer images first
        if let Arch::X86_64 = self.0 {
            // The EFI image is assembled with external tools. Check for them
            // before the eight minutes of compiling below, because a missing
            // one surfaces as a bare unwrap on the spawn:
            //   called `Result::unwrap()` on an `Err` value:
            //   Os { code: 2, kind: NotFound, message: "No such file or directory" }
            // naming neither the tool nor the package it comes from. Same
            // checks, and the same advice, as the `iso` target in the root
            // Makefile. Only this arch builds an EFI image, which is why
            // aarch64 and riscv64 never needed them.
            let [mkfs_vfat, mmd, mcopy] = [
                ("mkfs.vfat", "dosfstools"),
                ("mmd", "mtools"),
                ("mcopy", "mtools"),
            ]
            .map(|(tool, package)| find_host_tool(tool, package));

            let rootfs_path = self.path();
            let boot_dir = rootfs_path.join("boot");
            fs::create_dir_all(&boot_dir).unwrap();

            // Real NVIDIA GSP-RM firmware for the vendored driver (see
            // nvidia-rm-sys) -- into the FULL rootfs only, never the
            // minimal live/installer root built below (LIVE_KEEP omits
            // lib/firmware entirely).
            super::nvidia_firmware::install(&rootfs_path);
            // NVIDIA's own userspace (nvidia-smi, NVML, libcuda) and the glibc
            // it runs on, for /dev/nvidiactl, unless ECLIPSE_NVIDIA_USERSPACE=0.
            // Off also takes out what an earlier build put here, since the
            // rootfs is never cleared.
            if super::nvidia_userspace::wanted() {
                super::nvidia_userspace::install(&rootfs_path);
            } else {
                super::nvidia_userspace::remove(&rootfs_path, "ECLIPSE_NVIDIA_USERSPACE is off");
            }

            // Remove any installer payloads left over from a previous (possibly
            // failed) build. `make(false)` never clears the rootfs, so without
            // this the base initramfs / rootfs.btrfs below would be polluted
            // with stale efi.img.gz / *.btrfs.gz and overflow their images.
            for name in all_boot_payloads() {
                let _ = fs::remove_file(boot_dir.join(name));
            }

            // Minimal root for the RAM-resident SFS images. The EFI bootstrap
            // (installed ESP) and the ISO installer initramfs are snapshotted
            // *before* the desktop stack is copied in: Mesa/LLVM/fonts stay in
            // `rootfs.btrfs.gz` (and, later, the QEMU live SFS). They must not
            // land in `\EFI\zCore\initramfs.img` or the ISO El Torito ESP.
            let live_root = self.artifact_dir("live-rootfs");
            println!("Building minimal live/installer root...");
            build_live_rootfs(&rootfs_path, &live_root);
            // `etc` came over whole, including rows for programs that did not:
            // see `LIVE_DROP_SERVICES`. Here, before the two lean images are
            // frozen below.
            drop_services_from_live_root(&live_root);

            // The vendored NVIDIA driver reads gsp.bin at boot from the
            // initramfs (zCore/src/main.rs load_nvidia_gsp_firmware, right
            // after mounting the SFS root) -- BEFORE the full btrfs rootfs is
            // pivoted in. build_live_rootfs above copies `lib` but
            // copy_tree_capped drops gsp.bin for exceeding LIVE_FILE_CAP
            // (16 MiB < ~23 MiB), so the initramfs would lack it and
            // kgspInitRm could never run (confirmed on real hardware:
            // "lookup(/lib/firmware/nvidia/gsp/gsp.bin) failed: EntryNotFound"
            // at boot even though the mounted btrfs root has it). Install it
            // straight into the live root, uncapped, so it ships in the RAM
            // initramfs; sfs_size_for(sfs_payload_bytes(&live_root)) below sizes
            // the image to fit. This is the one heavy file deliberately kept
            // in the bootstrap initramfs -- the GPU needs its firmware at
            // bring-up time, not after root pivot. Copy the blob already
            // installed into the full rootfs (line above) rather than
            // re-fetching it.
            {
                let fw_rel = "lib/firmware/nvidia/gsp/gsp.bin";
                let fw_src = rootfs_path.join(fw_rel);
                if fw_src.is_file() {
                    let fw_dst = live_root.join(fw_rel);
                    if let Some(parent) = fw_dst.parent() {
                        fs::create_dir_all(parent).unwrap();
                    }
                    match fs::copy(&fw_src, &fw_dst) {
                        Ok(n) => println!(
                            "  live-rootfs: kept NVIDIA GSP firmware ({} MiB) for boot-time load",
                            n / (1024 * 1024)
                        ),
                        Err(e) => {
                            eprintln!("warning: could not copy GSP firmware into live root: {e}")
                        }
                    }
                }
            }

            // 1. Build bootloader (rboot)
            println!("Building bootloader (rboot)...");
            let rboot_dir = PROJECT_DIR.join("rboot");
            let status = std::process::Command::new("make")
                .arg("build")
                .current_dir(&rboot_dir)
                .status()
                .unwrap();
            assert!(status.success(), "Failed to build bootloader");

            // 2. Build kernel (zcore)
            println!("Building zCore kernel...");
            let build_config = crate::build::BuildConfig::from_args(crate::build::BuildArgs {
                machine: "virt-x86_64".to_string(),
                debug: false,
            });
            build_config.invoke(os_xtask_utils::Cargo::build);

            // Patch the in-kernel symbol table into the image we are about to
            // bake into `efi.img`, the ESP the installer writes to disk.
            //
            // `zCore/Makefile`'s own `kernel` target does this right after its
            // `cargo build`, so the ISO's live kernel has the table. This build
            // does not go through that target, and `make iso` runs `image`
            // BEFORE `esp-for-variant`: the bytes copied into `efi.img` below
            // were the ones cargo had just linked, with `.ksyms` still at its
            // 0xff reservation filler. The installed system therefore booted a
            // kernel whose crash reports printed bare addresses, while the
            // live kernel on the same ISO named functions -- and nothing said
            // so, because an unpatched kernel boots and reports perfectly, it
            // just reports worse. Patch here too, before the copy.
            //
            // Best-effort, exactly like the Makefile's `|| true`: a missing
            // python3 or a kernel without the `.ksyms` reservation must not
            // fail the image build, which is why the script's own exit code
            // is only reported, never asserted on.
            patch_ksyms(&PROJECT_DIR.join("target/x86_64/release/zcore"));

            // 3. Bootstrap initramfs for the installed ESP. Snapshot NOW, while
            // live_root is still LIVE_KEEP + GSP only — no desktop, no LLVM,
            // no installer payloads. The installed system boots this only to
            // pivot onto btrfs. Written to a dedicated file so the later live
            // SFS can own zCore/x86_64.img (what `make qemu` copies to the ESP).
            let bootstrap_size = sfs_size_for(sfs_payload_bytes(&live_root));
            println!(
                "Building bootstrap initramfs.img ({} MiB, no desktop stack)...",
                bootstrap_size / (1024 * 1024)
            );
            let initramfs_img = self.artifact("initramfs", "img");
            fuse(&live_root, &initramfs_img, bootstrap_size);

            let rboot_efi = rboot_dir.join("target/x86_64-unknown-uefi/release/rboot.efi");
            let rboot_conf = PROJECT_DIR.join("zCore/rboot.conf");
            // The STRIPPED copy goes on the installed ESP; the full ELF stays
            // in the build tree for addr2line. Sized and copied from here on,
            // so `efi_fat_size_for` below measures what actually gets written.
            let zcore_elf = strip_kernel_for_esp(&PROJECT_DIR.join("target/x86_64/release/zcore"));

            // 4. Build efi.img (FAT32)
            let initramfs_len = fs::metadata(&initramfs_img).unwrap().len();
            let zcore_len = fs::metadata(&zcore_elf).unwrap().len();
            let boot_len =
                fs::metadata(&rboot_efi).unwrap().len() + fs::metadata(&rboot_conf).unwrap().len();
            let efi_fat_bytes = efi_fat_size_for(initramfs_len, zcore_len, boot_len);
            println!(
                "Building efi.img ({} MiB)...",
                efi_fat_bytes / (1024 * 1024)
            );
            let efi_img = self.artifact("efi", "img");
            let _ = fs::remove_file(&efi_img);

            let file = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&efi_img)
                .unwrap();
            file.set_len(efi_fat_bytes as u64).unwrap();
            drop(file);

            let status = std::process::Command::new(&mkfs_vfat)
                .arg("-F")
                .arg("32")
                .arg(&efi_img)
                .status()
                .unwrap();
            assert!(status.success(), "Failed to format efi.img");

            let status = std::process::Command::new(&mmd)
                .arg("-i")
                .arg(&efi_img)
                .arg("::/EFI")
                .arg("::/EFI/Boot")
                .arg("::/EFI/zCore")
                .status()
                .unwrap();
            assert!(status.success(), "Failed to create EFI directories");

            let status = std::process::Command::new(&mcopy)
                .arg("-i")
                .arg(&efi_img)
                .arg(&rboot_efi)
                .arg("::/EFI/Boot/BootX64.efi")
                .status()
                .unwrap();
            assert!(status.success(), "Failed to copy BootX64.efi");

            let status = std::process::Command::new(&mcopy)
                .arg("-i")
                .arg(&efi_img)
                .arg(&rboot_conf)
                .arg("::/EFI/Boot/rboot.conf")
                .status()
                .unwrap();
            assert!(status.success(), "Failed to copy rboot.conf");

            let status = std::process::Command::new(&mcopy)
                .arg("-i")
                .arg(&efi_img)
                .arg(&zcore_elf)
                .arg("::/EFI/zCore/zcore.elf")
                .status()
                .unwrap();
            assert!(status.success(), "Failed to copy zcore.elf");

            let status = std::process::Command::new(&mcopy)
                .arg("-i")
                .arg(&efi_img)
                .arg(&initramfs_img)
                .arg("::/EFI/zCore/initramfs.img")
                .status()
                .unwrap();
            assert!(status.success(), "Failed to copy initramfs.img");

            println!("Compressing efi.img -> efi.img.gz...");
            let target_efi_gz = self.artifact("efi", "img.gz");
            let status = std::process::Command::new("gzip")
                .arg("-c")
                .arg(&efi_img)
                .stdout(fs::File::create(&target_efi_gz).unwrap())
                .status()
                .unwrap();
            assert!(status.success(), "Failed to compress efi.img");

            // NOTE: the payloads (efi.img.gz / rootfs.btrfs.gz / home.btrfs.gz)
            // are staged into the minimal live root's `/boot` only *after*
            // rootfs.btrfs is built (step 5c), so the full rootfs used for the
            // target root image below stays clean and does not contain the
            // installer's own payloads. The desktop copy into live_root happens
            // *after* the ISO installer SFS is fused, so Mesa never lands in
            // the ISO initramfs.

            // 5. Build the ROOT image (btrfs, or EclipseFS with
            // ECLIPSE_ROOTFS_FS=eclipsefs) from the FULL rootfs (the installed
            // system's real root, reached by pivot). Size it to the actual
            // rootfs with generous headroom.
            let disk_fs = DiskFs::from_env();
            let ext = disk_fs.name();
            println!("Building rootfs.{ext}...");
            let root_img = self.artifact("rootfs", ext);
            let rootfs_img_size = std::cmp::max(
                96 * 1024 * 1024u64,
                padded_image_size(dir_size(&rootfs_path), 3, 5, 32),
            );
            disk_fs.make_image(&root_img, rootfs_img_size, "ECLIPSE", Some(&rootfs_path));

            println!("Compressing rootfs.{ext} -> rootfs.{ext}.gz...");
            let target_root_gz = self.artifact("rootfs", &format!("{ext}.gz"));
            let status = std::process::Command::new("gzip")
                .arg("-c")
                .arg(&root_img)
                .stdout(fs::File::create(&target_root_gz).unwrap())
                .status()
                .unwrap();
            assert!(status.success(), "Failed to compress rootfs.{ext}");

            // 5b. Empty template used by the installer to format HOME
            // (written raw onto the partition; the kernel auto-expands it).
            println!("Building home.{ext} template...");
            let home_img = self.artifact("home", ext);
            disk_fs.make_image(&home_img, 32 * 1024 * 1024, "HOME", None);
            let target_home_gz = self.artifact("home", &format!("{ext}.gz"));
            let status = std::process::Command::new("gzip")
                .arg("-c")
                .arg(&home_img)
                .stdout(fs::File::create(&target_home_gz).unwrap())
                .status()
                .unwrap();
            assert!(status.success(), "Failed to compress home.{ext}");

            // 5c. Stage the payloads in the MINIMAL live root's /boot so the
            // live installer (which runs from this very initramfs) can find
            // them. They go into live_root — never the full rootfs — so the
            // ROOT image above is not polluted with the installer's own
            // payloads.
            let live_boot = live_root.join("boot");
            fs::create_dir_all(&live_boot).unwrap();
            for name in all_boot_payloads() {
                let _ = fs::remove_file(live_boot.join(&name));
                let _ = fs::remove_file(live_boot.join(format!("{name}.sha256")));
            }
            fs::copy(&target_efi_gz, live_boot.join("efi.img.gz")).unwrap();
            fs::copy(&target_root_gz, live_boot.join(format!("rootfs.{ext}.gz"))).unwrap();
            fs::copy(&target_home_gz, live_boot.join(format!("home.{ext}.gz"))).unwrap();

            // The installer checks each payload against `<name>.sha256`
            // before it writes a byte to the disk. Nobody ever wrote those
            // files, so every install printed "No existe
            // boot/efi.img.gz.sha256; se omite verificación SHA-256 previa"
            // and then wrote a payload it had not looked at. They are hashed
            // here, from the very copies that ship.
            for name in boot_payloads(disk_fs) {
                let payload = live_boot.join(&name);
                println!("Hashing {name}...");
                crate::sha256::write_sidecar(&payload)
                    .unwrap_or_else(|e| panic!("Failed to write {name}.sha256: {e}"));
            }

            // 5d. ISO installer SFS: LIVE_KEEP + GSP + payloads, no desktop.
            // `make iso` copies this to the El Torito ESP as initramfs.img so
            // the live session is console + install-eclipse; the desktop is
            // only inside rootfs.btrfs.gz (written to disk by the installer).
            let iso_size = live_image_size(sfs_payload_bytes(&live_root));
            println!(
                "Building ISO installer initramfs ({} MiB, no desktop stack)...",
                iso_size / (1024 * 1024)
            );
            let iso_initramfs = self.artifact("iso-initramfs", "img");
            fuse(&live_root, &iso_initramfs, iso_size);

            // Desktop stack belongs in the QEMU live initramfs only, never in
            // the EFI bootstrap or the ISO installer SFS just frozen above.
            // usr/bin + usr/lib (Mesa, libLLVM, fonts, icons) are omitted by
            // LIVE_KEEP; QEMU boots this tree without pivoting, so `startx`
            // still needs them here. Disable with ECLIPSE_XORG_LIVE=0 for a
            // lean QEMU image too.
            // `minimal` has none of those trees in its rootfs, so the copy
            // would be a noisy no-op: it would warn about missing ICU data,
            // glycin loaders and fonts on an image whose whole point is not
            // having them. And the minimal live image has to STAY lean -- no
            // Mesa even if an earlier desktop build left something behind.
            if self.variant().has_desktop() {
                super::xorg::copy_into_live(&rootfs_path, &live_root);
                // usr/bin is here now, so the rows dropped above have their
                // programs again -- in this image and in no other.
                restore_dropped_services(&rootfs_path, &live_root);
                // That copies usr/lib and usr/bin whole, NVIDIA's userspace
                // with them, and QEMU has no NVIDIA GPU for it: libcuda and
                // its PTX JIT alone are 130 MiB of RAM initramfs. Official
                // Ollama CUDA runners are ~3 GiB — same story.
                super::nvidia_userspace::remove(&live_root, "QEMU has no NVIDIA GPU");
                super::ollama_cuda::remove(&live_root, "QEMU has no NVIDIA GPU");
            } else {
                println!("minimal variant: not copying the desktop into the live root");
            }

            // The libc suite, when this rootfs carries one. Here and not in
            // `LIVE_KEEP`, so the two images frozen above stay lean: see
            // `LIVE_TEST_SUITE` for what its absence cost.
            copy_test_suite_into_live(&rootfs_path, &live_root);

            // 6. QEMU live SFS: installer payloads + desktop. Not written to
            // the installed ESP or the ISO — those carry the lean images from
            // steps 3 and 5d.
            let live_payload = sfs_payload_bytes(&live_root);
            let live_size = match qemu_live_image_size_on_fat32(live_payload) {
                Ok(size) => size,
                Err(why) => {
                    let mut msg = format!("{why}. Largest entries of the live root:");
                    for (bytes, rel) in largest_entries(&live_root, 12) {
                        msg.push_str(&format!("\n  {:>6} MiB  {rel}", bytes / (1024 * 1024)));
                    }
                    panic!("{msg}");
                }
            };
            if (live_size as u64) < qemu_live_image_size(live_payload) as u64 {
                println!(
                    "warning: the QEMU live image is held at {} MiB, the most a FAT32 \
                     file can be, instead of {} MiB: {} MiB free for the session",
                    live_size / (1024 * 1024),
                    qemu_live_image_size(live_payload) / (1024 * 1024),
                    (live_size as u64 - live_payload) / (1024 * 1024),
                );
            }
            println!(
                "Building QEMU live image ({} MiB)...",
                live_size / (1024 * 1024)
            );
            let image = self.live_image();
            fuse(&live_root, &image, live_size);

            println!("Build completed successfully!");
            return;
        }

        // 镜像路径
        let inner = PROJECT_DIR.join("zCore");
        let image = self.live_image();
        // aarch64 还需要下载 firmware
        if let Arch::Aarch64 = self.0 {
            const URL: &str = "https://github.com/Luchangcheng2333/rayboot/releases/download/2.0.0/aarch64_firmware.tar.gz";
            let aarch64_tar = self.0.origin().join("Aarch64_firmware.zip");
            wget(URL, &aarch64_tar);

            let fw_dir = self.0.target().join("firmware");
            dir::clear(&fw_dir).unwrap();
            Tar::xf(&aarch64_tar, Some(&fw_dir)).invoke();

            let boot_dir = inner.join("disk").join("EFI").join("Boot");
            dir::clear(&boot_dir).unwrap();
            // El cargador sale de `rayboot/` (en el repo): deja un stub en EL2
            // para que el núcleo pueda usar la virtualización (KVM). Si no se
            // puede compilar, se usa el precompilado 2.0.0, que arranca igual
            // pero baja a EL1 sin stub: el núcleo dice entonces que no tiene EL2.
            let loader = build_rayboot(&self.0.target().join("rayboot"))
                .unwrap_or_else(|| fw_dir.join("aarch64_uefi.efi"));
            fs::copy(loader, boot_dir.join("bootaa64.efi")).unwrap();
            fs::copy(fw_dir.join("Boot.json"), boot_dir.join("Boot.json")).unwrap();
        }
        // 生成镜像
        let sfs_size = sfs_size_for(sfs_payload_bytes(&self.path()));
        if let Some(aviso) = ram_resident_warning(self.0.name(), sfs_size as u64) {
            eprintln!("warning: {aviso}");
        }
        fuse(self.path(), &image, sfs_size);
        // 扩充一些额外空间，供某些测试使用
        Qemu::img()
            .arg("resize")
            .args(["-f", "raw"])
            .arg(image)
            .arg(format!("+{IMAGE_EXTRA_MIB}M"))
            .invoke();
    }
}

/// Compila el cargador UEFI de aarch64 desde `rayboot/` con su propio
/// toolchain (`rayboot/rust-toolchain`). Devuelve la ruta del `.efi`, o `None`
/// (con un aviso) si la compilación falla.
fn build_rayboot(target_dir: &Path) -> Option<std::path::PathBuf> {
    let src = PROJECT_DIR.join("rayboot");
    let mut cmd = std::process::Command::new("cargo");
    cmd.current_dir(&src)
        // Las variables del cargo de fuera fijarían su toolchain y sus flags.
        .env_remove("RUSTUP_TOOLCHAIN")
        .env_remove("RUSTC")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env("KERNEL", "aarch64")
        .args(["build", "--release", "--bin", "aarch64_uefi"])
        .args(["--target", "aarch64-unknown-uefi"])
        .args(["--features", "uefi_bin arm64 virt"])
        .arg("-Zbuild-std=core,compiler_builtins,alloc")
        .arg("-Zbuild-std-features=compiler-builtins-mem")
        .arg("--target-dir")
        .arg(target_dir);
    match cmd.status() {
        Ok(st) if st.success() => {
            let efi = target_dir
                .join("aarch64-unknown-uefi")
                .join("release")
                .join("aarch64_uefi.efi");
            efi.exists().then_some(efi)
        }
        other => {
            eprintln!(
                "warning: rayboot could not be built ({other:?}); using the prebuilt \
                 loader, which gives the kernel no EL2 (no KVM on aarch64)"
            );
            None
        }
    }
}

/// DEBUG: repackear solo el initramfs SFS desde rootfs/x86_64 sin reconstruir
/// nada más. `cargo test -p xtask -- --ignored --nocapture dbg_repack_initramfs`.
///
/// `REPACK_ROOTFS` y `REPACK_IMAGE` cambian el árbol de origen y la imagen de
/// destino: `scripts/live-web/build.sh` empaqueta así el rootfs recortado de la
/// demo en el navegador.
///
/// `#[ignore]`: this is a developer helper, not a test. It needs a rootfs
/// that only `cargo rootfs` produces, so under plain `cargo test` (CI, a
/// fresh checkout) it failed with "No such file or directory" and turned the
/// whole workspace test run red.
#[test]
#[ignore = "debug helper: needs rootfs/x86_64 built by `cargo rootfs`; run with --ignored"]
fn dbg_repack_initramfs() {
    let rootfs = std::env::var("REPACK_ROOTFS")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| PROJECT_DIR.join("rootfs").join("x86_64"));
    let image = std::env::var("REPACK_IMAGE")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| PROJECT_DIR.join("zCore").join("x86_64.img"));
    // Size dynamically like the production images do — the old fixed 80 MiB
    // made this helper useless the moment the rootfs grew past it.
    let size = sfs_size_for(sfs_payload_bytes(&rootfs));
    eprintln!(
        "repack {} ({} MiB) -> {} ({} MiB image)",
        rootfs.display(),
        dir_size(&rootfs) / (1024 * 1024),
        image.display(),
        size / (1024 * 1024),
    );
    fuse(&rootfs, &image, size);
    eprintln!("repack done");
}

/// 制作镜像。
fn fuse(dir: impl AsRef<Path>, image: impl AsRef<Path>, fs_size: usize) {
    use rcore_fs::vfs::FileSystem;
    use rcore_fs_sfs::SimpleFileSystem;
    use std::sync::{Arc, Mutex};

    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(image)
        .expect("failed to open image");
    file.set_len(fs_size as u64)
        .expect("failed to set image size");
    let fs = SimpleFileSystem::create(Arc::new(Mutex::new(file)), fs_size)
        .expect("failed to create sfs");
    let owners = home_owners(dir.as_ref());
    let root = fs.root_inode();
    set_owner(&*root, dir.as_ref(), Path::new(""), &owners).expect("failed to own the root");
    zip_dir(dir.as_ref(), Path::new(""), root, &owners).expect("failed to zip fs");
}

/// The homes under `/home` of the rootfs's own users (`etc/passwd`, uid 1000
/// and up), each with the uid and gid that own it in the image.
fn home_owners(rootfs: &Path) -> Vec<(std::path::PathBuf, u32, u32)> {
    let passwd = fs::read_to_string(rootfs.join("etc/passwd")).unwrap_or_default();
    parse_home_owners(&passwd)
}

fn parse_home_owners(passwd: &str) -> Vec<(std::path::PathBuf, u32, u32)> {
    passwd
        .lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split(':').collect();
            let (uid, gid) = (
                f.get(2)?.parse::<u32>().ok()?,
                f.get(3)?.parse::<u32>().ok()?,
            );
            let home = f.get(5)?.strip_prefix("/home/")?;
            (uid >= 1000 && uid != 65534 && !home.is_empty() && !home.contains(".."))
                .then(|| (Path::new("home").join(home), uid, gid))
        })
        .collect()
}

/// The mode, uid and gid `rel` (a path inside the rootfs, `""` for its root)
/// gets in the image: the host's permission bits, owned by root, except a
/// user's home, which is that user's, and `tmp`/`var/tmp`, which are 1777
/// whatever the build host made them.
fn image_owner(
    rel: &Path,
    host_mode: u32,
    owners: &[(std::path::PathBuf, u32, u32)],
) -> (u32, u32, u32) {
    let mode = if rel == Path::new("tmp") || rel == Path::new("var/tmp") {
        0o1777
    } else {
        host_mode & 0o7777
    };
    let (uid, gid) = owners
        .iter()
        .find(|(home, _, _)| rel.starts_with(home))
        .map_or((0, 0), |&(_, uid, gid)| (uid, gid));
    (mode, uid, gid)
}

fn set_owner(
    inode: &dyn rcore_fs::vfs::INode,
    host: &Path,
    rel: &Path,
    owners: &[(std::path::PathBuf, u32, u32)],
) -> rcore_fs::vfs::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let host_mode = fs::symlink_metadata(host)
        .map(|m| m.mode())
        .unwrap_or(0o755);
    let (mode, uid, gid) = image_owner(rel, host_mode, owners);
    let mut m = inode.metadata()?;
    m.mode = mode as u16;
    m.uid = uid as usize;
    m.gid = gid as usize;
    inode.set_metadata(&m)
}

/// `rcore_fs_fuse::zip::zip_dir`, keeping each file's permission bits and
/// giving users their homes. The upstream one creates every inode 0664 and
/// the SFS used to keep no mode at all, so the live root was 0777 root from
/// end to end: `chmod 600` a private log and anybody could read it.
fn zip_dir(
    host: &Path,
    rel: &Path,
    inode: std::sync::Arc<dyn rcore_fs::vfs::INode>,
    owners: &[(std::path::PathBuf, u32, u32)],
) -> Result<(), Box<dyn std::error::Error>> {
    use rcore_fs::vfs::FileType;
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    for entry in fs::read_dir(host)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_str().ok_or("a name that is not UTF-8")?;
        let path = entry.path();
        let rel = rel.join(name);
        let type_ = entry.file_type()?;
        if type_.is_file() {
            let child = inode.create(name, FileType::File, 0o644)?;
            let mut file = fs::File::open(&path)?;
            child.resize(file.metadata()?.len() as usize)?;
            let mut buf = vec![0u8; 1 << 16];
            let mut offset = 0usize;
            loop {
                let len = file.read(&mut buf)?;
                if len == 0 {
                    break;
                }
                child.write_at(offset, &buf[..len])?;
                offset += len;
            }
            set_owner(&*child, &path, &rel, owners)?;
        } else if type_.is_dir() {
            let child = inode.create(name, FileType::Dir, 0o755)?;
            set_owner(&*child, &path, &rel, owners)?;
            zip_dir(&path, &rel, child, owners)?;
        } else if type_.is_symlink() {
            let target = fs::read_link(&path)?;
            let child = inode.create(name, FileType::SymLink, 0o777)?;
            let data = target.as_os_str().as_bytes();
            child.resize(data.len())?;
            child.write_at(0, data)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod image_size_tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;
    const BLOCK: u64 = rcore_fs_sfs::BLKSIZE as u64;

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "eclipse-image-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The whole point of sizing from blocks: an SFS image must hold what SFS
    /// actually spends, and a tree can be almost all metadata. Sized from the
    /// sum of the file lengths, a tree of one 900 KiB file plus 3000 symlinks
    /// came out at 18 MiB and `fuse` died with `NoDeviceSpace` -- a panic that
    /// names neither the size nor the tree. This is the case, fused for real.
    #[test]
    fn an_entry_heavy_tree_gets_an_image_that_actually_fits() {
        let dir = scratch("entry-heavy");
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("busybox"), vec![0u8; 900 * 1024]).unwrap();
        for i in 0..3000 {
            std::os::unix::fs::symlink("busybox", bin.join(format!("applet{i}"))).unwrap();
        }

        let content = dir_size(&dir);
        let sized = live_image_size(sfs_payload_bytes(&dir));
        assert!(
            sized as u64 > content * 20,
            "3001 entries of {content} B of content need far more image than content: got {sized}"
        );
        // The image goes outside the tree: fuse creates it with set_len, so an
        // image inside the tree would be zipped into itself.
        let img = scratch("entry-heavy-img").join("live.img");
        fuse(&dir, &img, sized);
        assert!(fs::metadata(&img).unwrap().len() == sized as u64);
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(img.parent().unwrap());
    }

    /// The live root keeps the build's permission bits, gives each user their
    /// home and makes the temporary directories sticky. It used to read 0777
    /// root everywhere, which made `chmod 600` of a private log meaningless.
    #[test]
    fn the_image_keeps_modes_and_gives_users_their_homes() {
        use rcore_fs::vfs::FileSystem;
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("modes");
        fs::create_dir_all(dir.join("etc")).unwrap();
        fs::create_dir_all(dir.join("home/moebius/.config")).unwrap();
        fs::create_dir_all(dir.join("var/tmp")).unwrap();
        fs::create_dir_all(dir.join("bin")).unwrap();
        fs::write(
            dir.join("etc/passwd"),
            "root:x:0:0::/root:/bin/sh\nnobody:x:65534:65534::/home/nobody:/bin/false\n\
             moebius:x:1000:1000::/home/moebius:/bin/sh\n",
        )
        .unwrap();
        fs::write(dir.join("etc/shadow"), b"root:!:1::::::\n").unwrap();
        fs::set_permissions(dir.join("etc/shadow"), fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(dir.join("bin/busybox"), b"x").unwrap();
        fs::set_permissions(dir.join("bin/busybox"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(dir.join("home/moebius/.config/x"), b"x").unwrap();
        fs::set_permissions(dir.join("var/tmp"), fs::Permissions::from_mode(0o755)).unwrap();

        let img = scratch("modes-img").join("live.img");
        fuse(&dir, &img, live_image_size(sfs_payload_bytes(&dir)));
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&img)
            .unwrap();
        let sfs =
            rcore_fs_sfs::SimpleFileSystem::open(std::sync::Arc::new(std::sync::Mutex::new(file)))
                .unwrap();
        let root = sfs.root_inode();
        let at = |p: &str| {
            let m = root.lookup(p).unwrap().metadata().unwrap();
            (m.mode as u32, m.uid as u32, m.gid as u32)
        };
        assert_eq!(at("etc/shadow"), (0o600, 0, 0));
        assert_eq!(at("bin/busybox"), (0o755, 0, 0));
        assert_eq!(at("home/moebius").1, 1000);
        assert_eq!(at("home/moebius/.config/x").1, 1000);
        assert_eq!(at("home/moebius/.config/x").2, 1000);
        assert_eq!(at("home").1, 0, "only the home itself is the user's");
        assert_eq!(at("var/tmp").0, 0o1777);
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(img.parent().unwrap());
    }

    #[test]
    fn only_real_users_homes_are_given_away() {
        let owners = parse_home_owners(
            "root:x:0:0::/root:/bin/sh\n\
             daemon:x:2:2::/home/daemon:/bin/false\n\
             nobody:x:65534:65534::/home/nobody:/bin/false\n\
             evil:x:1001:1001::/home/../etc:/bin/sh\n\
             broken line\n\
             ana:x:1002:100::/home/ana:/bin/sh\n",
        );
        assert_eq!(
            owners,
            vec![(std::path::PathBuf::from("home/ana"), 1002, 100)]
        );
    }

    /// A one-byte file is one byte of content and TWO blocks of image: one for
    /// its inode and one for the byte. That factor of 8192 is the whole gap
    /// between the two questions, and the percentage headroom cannot close it
    /// because it is proportional to the content.
    #[test]
    fn a_one_byte_file_costs_two_blocks_and_not_one_byte() {
        let dir = scratch("one-byte");
        fs::write(dir.join("f"), b"x").unwrap();

        assert_eq!(dir_size(&dir), 1);
        // the directory's own inode, the file's inode, the file's one block
        assert_eq!(sfs_payload_bytes(&dir), 3 * BLOCK);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A symlink is charged like a file, because SFS keeps its target in a data
    /// block -- and `bin/` is hundreds of applet symlinks, which is exactly the
    /// tree that used to be under-counted into an image that would not hold it.
    #[test]
    fn a_symlink_is_charged_like_a_file() {
        let dir = scratch("symlink-cost");
        fs::write(dir.join("busybox"), b"x").unwrap();
        std::os::unix::fs::symlink("busybox", dir.join("ls")).unwrap();

        // directory inode + busybox (inode + block) + ls (inode + block)
        assert_eq!(sfs_payload_bytes(&dir), 5 * BLOCK);
        let _ = fs::remove_dir_all(&dir);
    }

    /// An empty directory is not free, and a tree of empty directories is not
    /// worth zero: every inode is a block. `build_live_rootfs` creates nine
    /// empty mount points on purpose, so this is not a hypothetical shape.
    #[test]
    fn an_empty_directory_still_costs_its_own_inode() {
        let dir = scratch("empty");
        assert_eq!(dir_size(&dir), 0);
        assert_eq!(sfs_payload_bytes(&dir), BLOCK);

        for d in ["proc", "sys", "dev"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        assert_eq!(dir_size(&dir), 0);
        assert_eq!(sfs_payload_bytes(&dir), 4 * BLOCK);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Contents are charged by whole blocks, so one byte over a block boundary
    /// costs another whole block. Rounding the other way would under-size every
    /// image by a block per file.
    #[test]
    fn contents_are_charged_by_whole_blocks() {
        let dir = scratch("blocks");
        for (len, want_data_blocks) in [(0u64, 0u64), (1, 1), (BLOCK, 1), (BLOCK + 1, 2)] {
            let f = dir.join("f");
            fs::write(&f, vec![0u8; len as usize]).unwrap();
            assert_eq!(
                sfs_payload_bytes(&dir),
                (2 + want_data_blocks) * BLOCK,
                "a file of {len} bytes"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// Whatever the payload, the answer is a whole number of MiB: the image is
    /// created with `set_len` and handed to SFS, and a partial MiB is a size no
    /// tool downstream (`qemu-img resize`, the ESP layout, the installer's
    /// partition arithmetic) expects.
    #[test]
    fn every_size_is_a_whole_number_of_mib() {
        for payload in [0u64, 1, 1023, MIB - 1, MIB, MIB + 1, 700 * MIB + 3] {
            for size in [
                sfs_size_for(payload) as u64,
                live_image_size(payload) as u64,
                qemu_live_image_size(payload) as u64,
            ] {
                assert_eq!(size % MIB, 0, "{size} for a payload of {payload}");
                assert!(size >= payload, "{size} cannot hold {payload}");
            }
        }
    }

    /// The rounding to whole MiB has to go UP. Rounding down would quietly eat
    /// up to a MiB of the headroom that was just computed, and the headroom is
    /// the only thing standing between the payload and `NoDeviceSpace`.
    #[test]
    fn the_rounding_goes_up_and_never_eats_the_headroom() {
        for payload in [1u64, 1023, MIB - 1, MIB + 1, 3 * MIB + 7, 700 * MIB + 3] {
            for (num, den, floor) in [(2u64, 5u64, 24u64), (1, 8, 16), (1, 8, 256)] {
                let asked = payload + payload * num / den + floor * MIB;
                let got = padded_image_size(payload, num, den, floor);
                assert!(
                    got >= asked,
                    "padded_image_size({payload}, {num}, {den}, {floor}) gave {got}, \
                     which is below the {asked} it was asked for"
                );
                assert!(
                    got - asked < MIB,
                    "it rounded up by more than a MiB: {got} vs {asked}"
                );
            }
        }
    }

    /// The three floors are load-bearing and each one is there for a reason the
    /// comments record. The 256 MiB of the QEMU image is the one that was paid
    /// for: with the lean 16 MiB floor the image filled two minutes into
    /// Firefox, because `HOME=/root` lives on it and the profile, the fontconfig
    /// caches and the wrapper logs all land there.
    #[test]
    fn the_floors_are_the_ones_the_comments_promise() {
        assert_eq!(
            sfs_size_for(0) as u64,
            24 * MIB,
            "bootstrap initramfs floor"
        );
        assert_eq!(live_image_size(0) as u64, 16 * MIB, "ISO installer floor");
        assert_eq!(
            qemu_live_image_size(0) as u64,
            256 * MIB,
            "the QEMU live image is the root a browser session writes to"
        );
    }

    /// The QEMU live image rides on a FAT32 ESP: never 4 GiB or more, which is
    /// what reached rboot as `VOLUME_CORRUPTED` at offset 0.
    #[test]
    fn the_qemu_live_image_always_fits_in_a_fat32_file() {
        const FAT32_MAX_FILE: u64 = (1 << 32) - 1;
        // Small payloads keep the usual headroom.
        assert_eq!(
            qemu_live_image_size_on_fat32(800 * MIB).unwrap(),
            qemu_live_image_size(800 * MIB)
        );
        // The payload that came out at exactly 4096 MiB, and its neighbours.
        for payload in [3413 * MIB, 3414 * MIB, 3500 * MIB, 4031 * MIB] {
            let size = qemu_live_image_size_on_fat32(payload).unwrap() as u64;
            assert!(size <= FAT32_MAX_FILE, "{size} for {payload}");
            assert!(
                size >= payload + 64 * MIB,
                "{size} leaves no room for {payload}"
            );
            assert_eq!(size % MIB, 0);
        }
        // Too big even with the least headroom: an error that says so.
        let err = qemu_live_image_size_on_fat32(4032 * MIB).unwrap_err();
        assert!(err.contains("FAT32"), "{err}");
    }

    /// And so are the percentages: 40% for the bootstrap initramfs, 12.5% for
    /// the two live images, which is what their comments say they trade RAM for.
    #[test]
    fn the_headroom_percentages_are_the_ones_the_comments_promise() {
        let payload = 800 * MIB;
        assert_eq!(
            sfs_size_for(payload) as u64,
            payload + payload * 2 / 5 + 24 * MIB
        );
        assert_eq!(
            live_image_size(payload) as u64,
            payload + payload / 8 + 16 * MIB
        );
        assert_eq!(
            qemu_live_image_size(payload) as u64,
            payload + payload / 8 + 256 * MIB
        );
    }

    /// objcopy reading and writing one path truncates it, so the stripped copy
    /// must land somewhere else than the kernel it is made from. If these ever
    /// came out equal, `cargo image` would strip the build tree's kernel in
    /// place and take the full-ELF addr2line workflow with it, silently.
    #[test]
    fn the_stripped_esp_kernel_never_lands_on_the_kernel_it_came_from() {
        for input in [
            "target/x86_64/release/zcore",
            "/abs/target/x86_64/release/zcore",
            "zcore.elf",
            "weird.name.zcore",
        ] {
            let input = std::path::Path::new(input);
            let out = super::esp_kernel_path(input);
            assert_ne!(
                out,
                input,
                "esp_kernel_path({}) returned its own input; objcopy would truncate it",
                input.display()
            );
            assert_eq!(
                out.parent(),
                input.parent(),
                "the stripped copy belongs beside the kernel"
            );
        }
    }

    /// `patch_ksyms` degrades to a warning when the script is not there, which
    /// is the right call at build time -- a kernel with no symbol table still
    /// boots. But it means a rename or a move of `tools/gen_ksyms.py` would
    /// quietly take the installed system's crash reports back to bare
    /// addresses, with one warning line in a build log nobody reads. The path
    /// is written out in two places (here and `zCore/Makefile`'s `kernel`
    /// target), so pin it.
    #[test]
    fn the_ksyms_script_is_where_patch_ksyms_looks_for_it() {
        let script = super::PROJECT_DIR.join("tools/gen_ksyms.py");
        assert!(
            script.is_file(),
            "patch_ksyms() looks for {}, and without it the kernel baked into \
             efi.img keeps bare addresses in its crash reports",
            script.display()
        );
    }

    /// The ESP is a fixed size, so the only thing this function can do when the
    /// payloads do not fit is stop the build with a message someone can act on.
    /// It used to report the PARTITION size where it meant the payload limit, so
    /// it could say "1022 MiB do not fit in the 1024 MiB ESP" -- which reads
    /// like a contradiction, in the one message that only ever appears when a
    /// build has already failed.
    #[test]
    #[should_panic(expected = "exceed the 1020 MiB the 1024 MiB ESP can hold")]
    fn the_esp_message_names_the_payload_limit_and_not_the_partition_size() {
        efi_fat_size_for(EFI_PARTITION_BYTES as u64, 0, 0);
    }

    /// And the boundary is where the slack says it is: the last byte that fits
    /// is accepted, the next one stops the build.
    #[test]
    fn the_esp_accepts_exactly_what_the_slack_leaves() {
        let max = EFI_PARTITION_BYTES as u64 - 4 * MIB;
        assert_eq!(efi_fat_size_for(max, 0, 0), EFI_PARTITION_BYTES);
        assert_eq!(
            efi_fat_size_for(max - 1, 1, 0),
            EFI_PARTITION_BYTES,
            "the three payloads are summed, not checked one by one"
        );
        assert!(std::panic::catch_unwind(|| efi_fat_size_for(max, 1, 0)).is_err());
    }

    /// `build_live_rootfs` decides what the RAM-resident installer root holds.
    /// Anything outside `LIVE_KEEP` ships in `rootfs.btrfs.gz` instead and must
    /// NOT be copied -- that is what keeps Mesa, the fonts and libLLVM out of an
    /// image that is loaded whole into memory at boot.
    #[test]
    fn the_live_root_keeps_only_what_live_keep_names() {
        let full = scratch("live-full");
        let out = scratch("live-out");
        for rel in ["bin", "usr/lib", "usr/share/fonts", "usr/bin"] {
            fs::create_dir_all(full.join(rel)).unwrap();
        }
        fs::write(full.join("bin/busybox"), b"busybox").unwrap();
        fs::write(full.join("usr/lib/libLLVM.so"), b"heavy").unwrap();
        fs::write(full.join("usr/share/fonts/DejaVu.ttf"), b"font").unwrap();
        fs::write(full.join("usr/bin/firefox"), b"browser").unwrap();

        build_live_rootfs(&full, &out);

        assert!(out.join("bin/busybox").is_file(), "busybox is an essential");
        for gone in [
            "usr/lib/libLLVM.so",
            "usr/share/fonts/DejaVu.ttf",
            "usr/bin/firefox",
        ] {
            assert!(
                !out.join(gone).exists(),
                "{gone} is not in LIVE_KEEP and would be loaded into RAM at boot"
            );
        }
        // The mount points have to exist for boot-time fstab processing, and
        // /var/log because Xorg aborts when it cannot open Xorg.0.log.
        for d in [
            "proc", "sys", "dev", "tmp", "run", "home", "boot", "boot/efi", "var/log",
        ] {
            assert!(out.join(d).is_dir(), "missing mount point {d}");
        }
        let _ = fs::remove_dir_all(&full);
        let _ = fs::remove_dir_all(&out);
    }

    /// The ISO installer and the ESP bootstrap do not carry a service whose
    /// program they do not carry, and the QEMU live image -- built from the
    /// same root, after `usr/bin` is copied into it -- does.
    ///
    /// `etc` is copied whole, so the lean roots inherited
    /// `pulseaudio.service` from a desktop rootfs while `usr/bin/pulseaudio`
    /// stayed in `rootfs.btrfs.gz`: `eclipse-pulseaudio: pulseaudio not
    /// installed`, `exit 127`, twenty times, on every boot of an install
    /// medium. See [`LIVE_DROP_SERVICES`].
    #[test]
    fn a_service_whose_program_is_not_in_live_keep_is_dropped_from_the_lean_roots() {
        let full = scratch("drop-full");
        let out = scratch("drop-out");
        fs::create_dir_all(full.join("etc/eclipse/services")).unwrap();
        for name in ["pulseaudio", "boot-sound"] {
            fs::write(
                service_file(&full, name),
                b"exec = /usr/local/bin/x
",
            )
            .unwrap();
        }

        build_live_rootfs(&full, &out);
        assert!(
            service_file(&out, "pulseaudio").is_file(),
            "`etc` is in LIVE_KEEP, so the row arrives with it: that is the whole problem"
        );

        drop_services_from_live_root(&out);
        assert!(
            !service_file(&out, "pulseaudio").exists(),
            "the ISO installer would respawn a binary it does not carry"
        );
        assert!(
            service_file(&out, "boot-sound").is_file(),
            "only LIVE_DROP_SERVICES goes: /usr/local/bin IS in LIVE_KEEP"
        );

        // And the QEMU live image, which does get usr/bin, gets it back.
        restore_dropped_services(&full, &out);
        assert!(
            service_file(&out, "pulseaudio").is_file(),
            "the QEMU live image has pulseaudio and lost its service"
        );

        let _ = fs::remove_dir_all(&full);
        let _ = fs::remove_dir_all(&out);
    }

    /// Nothing to drop is not an error: the minimal variant writes no such
    /// row in the first place, and a rootfs with no service table at all
    /// (an architecture whose init did not land) must not stop an image
    /// build in either function.
    #[test]
    fn dropping_and_restoring_a_row_that_is_not_there_is_a_no_op() {
        let full = scratch("drop-none-full");
        let out = scratch("drop-none-out");
        fs::create_dir_all(&full).unwrap();
        fs::create_dir_all(&out).unwrap();
        drop_services_from_live_root(&out);
        restore_dropped_services(&full, &out);
        assert!(!service_file(&out, "pulseaudio").exists());
        let _ = fs::remove_dir_all(&full);
        let _ = fs::remove_dir_all(&out);
    }

    /// The libc suite reaches the QEMU live root, and only through
    /// `copy_test_suite_into_live` -- never through `build_live_rootfs`, whose
    /// output is also frozen into the ESP bootstrap and the ISO installer.
    ///
    /// This is the check the x86_64 `Linux Libc Test Baremetal` job did not
    /// have: with `/libc-test` absent from the image, the harness read `sh:
    /// ...: not found` as a pass and all 476 cases reported OK without
    /// running. See [`LIVE_TEST_SUITE`].
    #[test]
    fn the_libc_suite_reaches_the_qemu_root_and_not_the_lean_ones() {
        let full = scratch("suite-full");
        let out = scratch("suite-out");
        fs::create_dir_all(full.join("bin")).unwrap();
        fs::create_dir_all(full.join("libc-test/src/math")).unwrap();
        fs::write(full.join("bin/busybox"), b"busybox").unwrap();
        fs::write(full.join("libc-test/src/math/log.exe"), b"elf").unwrap();

        // The lean root -- what the ESP bootstrap and the ISO installer are
        // built from -- must NOT carry it.
        build_live_rootfs(&full, &out);
        assert!(
            !out.join("libc-test").exists(),
            "the suite would be loaded into RAM at boot from the ESP initramfs"
        );

        // The QEMU image's root, built from that same tree one step later,
        // must.
        copy_test_suite_into_live(&full, &out);
        assert!(
            out.join("libc-test/src/math/log.exe").is_file(),
            "the baremetal job boots this image and finds no case to run"
        );

        // A rootfs built without `cargo libc-test` is not an error.
        let bare = scratch("suite-bare");
        let bare_out = scratch("suite-bare-out");
        fs::create_dir_all(&bare).unwrap();
        fs::create_dir_all(&bare_out).unwrap();
        copy_test_suite_into_live(&bare, &bare_out);
        assert!(!bare_out.join("libc-test").exists());

        for d in [&full, &out, &bare, &bare_out] {
            let _ = fs::remove_dir_all(d);
        }
    }

    /// Applet links must arrive as LINKS. Copying the target instead would put
    /// one busybox per applet into an image that is loaded whole into RAM --
    /// hundreds of copies of the same 900 KiB binary.
    #[test]
    fn a_symlink_arrives_as_a_symlink_and_not_as_a_copy() {
        let full = scratch("live-links-full");
        let out = scratch("live-links-out");
        fs::create_dir_all(full.join("bin")).unwrap();
        fs::write(full.join("bin/busybox"), vec![0u8; 4096]).unwrap();
        std::os::unix::fs::symlink("busybox", full.join("bin/ls")).unwrap();

        build_live_rootfs(&full, &out);

        let link = out.join("bin/ls");
        assert!(link.is_symlink(), "the applet link was copied, not linked");
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("busybox"));
        let _ = fs::remove_dir_all(&full);
        let _ = fs::remove_dir_all(&out);
    }

    /// The cap is the safety net against a stray heavy file bloating the
    /// RAM-resident image, and it applies to regular files only: a big file is
    /// left out, a small one comes through. (The GSP firmware is the one blob
    /// deliberately put back afterwards, uncapped, because the driver reads it
    /// before the real root is pivoted in.)
    #[test]
    fn a_file_over_the_cap_is_left_out() {
        let full = scratch("cap-full");
        let out = scratch("cap-out");
        fs::create_dir_all(full.join("bin")).unwrap();
        fs::write(full.join("bin/small"), vec![0u8; 1024]).unwrap();
        fs::write(full.join("bin/huge"), vec![0u8; LIVE_FILE_CAP as usize + 1]).unwrap();
        fs::write(full.join("bin/exactly"), vec![0u8; LIVE_FILE_CAP as usize]).unwrap();

        build_live_rootfs(&full, &out);

        assert!(out.join("bin/small").is_file());
        assert!(
            out.join("bin/exactly").is_file(),
            "the cap is a maximum, not an exclusive bound"
        );
        assert!(
            !out.join("bin/huge").exists(),
            "a file over the cap would be loaded into RAM at boot"
        );
        let _ = fs::remove_dir_all(&full);
        let _ = fs::remove_dir_all(&out);
    }

    /// A driver over the cap still goes in: the installer's upgrade renews
    /// the installed root's drivers from the live `/bin`, and one left out
    /// would stay old beside the new kernel. Nothing else of `/bin` does.
    #[test]
    fn a_driver_over_the_cap_is_kept_for_upgrades() {
        let full = scratch("cap-drv-full");
        let out = scratch("cap-drv-out");
        fs::create_dir_all(full.join("bin")).unwrap();
        fs::write(
            full.join("bin/udrv-big"),
            vec![1u8; LIVE_FILE_CAP as usize + 1],
        )
        .unwrap();
        fs::write(full.join("bin/udrv-small"), vec![2u8; 1024]).unwrap();
        fs::write(full.join("bin/huge"), vec![0u8; LIVE_FILE_CAP as usize + 1]).unwrap();

        build_live_rootfs(&full, &out);

        assert_eq!(
            fs::metadata(out.join("bin/udrv-big")).unwrap().len(),
            LIVE_FILE_CAP + 1
        );
        assert!(out.join("bin/udrv-small").is_file());
        assert!(!out.join("bin/huge").exists());
        let _ = fs::remove_dir_all(&full);
        let _ = fs::remove_dir_all(&out);
    }

    /// The installer looks these three payloads up by name in its own `/boot`,
    /// so the list the build stages and the list the installer reads have to
    /// agree, and a duplicate would mean one of them is never staged.
    #[test]
    fn the_boot_payloads_are_distinct_gz_names() {
        for disk_fs in DiskFs::ALL {
            let mut seen = std::collections::BTreeSet::new();
            for name in boot_payloads(disk_fs) {
                assert!(name.ends_with(".gz"), "{name} is written out compressed");
                assert!(!name.contains('/'), "{name} is staged flat into /boot");
                assert!(seen.insert(name.clone()), "{name} is listed twice");
            }
        }
        // The two filesystems share only the EFI image, and the clean-up
        // list has all five.
        assert_eq!(all_boot_payloads().len(), 5);
    }

    /// EclipseFS unless the build asks for btrfs, and a typo is an error,
    /// not a silent EclipseFS.
    #[test]
    fn the_disk_filesystem_is_eclipsefs_unless_asked_for() {
        assert_eq!(DiskFs::Btrfs.name(), "btrfs");
        assert_eq!(DiskFs::EclipseFs.name(), "eclipsefs");
        if std::env::var("ECLIPSE_ROOTFS_FS").is_err() {
            assert_eq!(DiskFs::from_env(), DiskFs::EclipseFs);
        }
    }

    /// `LIVE_KEEP` entries are relative paths joined onto both roots, so a
    /// leading slash would make the copy read and write the host's own
    /// directories instead of the two rootfs trees.
    #[test]
    fn the_live_keep_paths_are_relative_and_distinct() {
        let mut seen = std::collections::BTreeSet::new();
        for rel in LIVE_KEEP {
            assert!(seen.insert(rel), "{rel} is listed twice");
            assert!(
                Path::new(rel).is_relative(),
                "{rel} must be relative to the rootfs"
            );
        }
    }

    /// The number `key` is defined as, in the project file at `rel`. Crude on
    /// purpose: the first line that starts with the key, and every digit after
    /// it. Enough for a `?=` in a Makefile and a `#define … 1024ULL` in C, and
    /// it fails loudly rather than quietly when either moves.
    fn defined_number(rel: &str, key: &str) -> u64 {
        let text = fs::read_to_string(PROJECT_DIR.join(rel))
            .unwrap_or_else(|e| panic!("cannot read {rel}: {e}"));
        let line = text
            .lines()
            .map(str::trim)
            .find(|l| l.starts_with(key))
            .unwrap_or_else(|| panic!("{rel} no longer defines {key}"))
            .to_string();
        let digits: String = line[key.len()..]
            .chars()
            .take_while(|c| !c.is_ascii_alphabetic() || c.is_ascii_digit())
            .filter(char::is_ascii_digit)
            .collect();
        digits
            .parse()
            .unwrap_or_else(|_| panic!("{rel}: no number in {line:?}"))
    }

    /// One size written down in three places by hand, which the comment on
    /// `EFI_PARTITION_BYTES` asks the reader to keep in step and nothing
    /// checked: here, `ESP_IMG_SIZE_MB` in the Makefile, and `PART1_SIZE_MIB`
    /// in `install-eclipse.c`. Diverge, and the build writes an `efi.img` of
    /// one size while the installer lays down a partition of another; the
    /// installer catches it at the worst possible moment, mid-install, with
    /// "excede la particion EFI" and a suggestion to rebuild the live image.
    #[test]
    fn the_esp_is_the_same_size_everywhere_it_is_written_down() {
        let mib = EFI_PARTITION_BYTES as u64 / MIB;
        assert_eq!(
            defined_number("Makefile", "ESP_IMG_SIZE_MB"),
            mib,
            "the Makefile builds the efi.img that has to fit this partition"
        );
        assert_eq!(
            defined_number(
                "tools/install-eclipse/install-eclipse.c",
                "#define PART1_SIZE_MIB"
            ),
            mib,
            "the installer is what actually creates the partition"
        );
    }

    /// The installer opens these three by name in its own `/boot`, so the list
    /// the build stages and the paths the installer resolves are one fact in
    /// two files. Rename one here and the install stops with "no encuentro la
    /// imagen" on a medium that carries it.
    #[test]
    fn every_payload_the_build_stages_is_one_the_installer_opens() {
        let installer =
            fs::read_to_string(PROJECT_DIR.join("tools/install-eclipse/install-eclipse.c"))
                .unwrap();
        for name in DiskFs::ALL.into_iter().flat_map(boot_payloads) {
            assert!(
                installer.contains(&format!("/boot/{name}")),
                "the installer does not open /boot/{name}"
            );
        }
    }

    /// The THIRD payload is weighed like the other two. The sibling test above
    /// exercises the first and the second; this one is the `/boot` staging,
    /// which is the biggest of the three (the gz images the installer streams
    /// to disk) and the only one no test ever handed a number to. A payload the
    /// assert does not count is a payload that gets to overflow in silence,
    /// and the overflow is found mid-install, after the partition table is
    /// already on the disk.
    #[test]
    fn the_third_payload_is_weighed_like_the_other_two() {
        let max = EFI_PARTITION_BYTES as u64 - 4 * MIB;
        assert_eq!(efi_fat_size_for(0, 0, max), EFI_PARTITION_BYTES);
        assert!(
            std::panic::catch_unwind(|| efi_fat_size_for(0, 0, max + 1)).is_err(),
            "the boot payload alone has to be able to overflow the ESP"
        );
        assert!(
            std::panic::catch_unwind(|| efi_fat_size_for(max / 2, max / 2, max / 2)).is_err(),
            "and it is summed with the other two, not weighed against them"
        );
    }

    /// Image sizes come from BYTES, not from how many files those bytes are in.
    /// `dir_size` is the input to every size below it, and counting entries
    /// instead would make a tree of a few huge files size to nothing.
    #[test]
    fn the_byte_count_is_of_the_bytes_and_not_of_the_files() {
        let d = scratch("bytes-not-files");
        fs::create_dir_all(d.join("one")).unwrap();
        fs::create_dir_all(d.join("many")).unwrap();
        fs::write(d.join("one/big"), vec![0u8; 5000]).unwrap();
        for i in 0..5 {
            fs::write(d.join("many").join(format!("f{i}")), vec![0u8; 1000]).unwrap();
        }
        assert_eq!(dir_size(&d.join("one")), 5000);
        assert_eq!(
            dir_size(&d.join("many")),
            5000,
            "five files of a thousand bytes weigh what one of five thousand does"
        );
        let _ = fs::remove_dir_all(&d);
    }

    /// A tree that cannot be enumerated is worth no bytes -- it used to be
    /// worth zero silently, and every size here is computed from that number,
    /// so the image came out too small and `fuse` panicked with
    /// `NoDeviceSpace`, a message naming neither the directory nor the size.
    /// In BLOCKS it is not zero, though: whatever is there still has an inode,
    /// and under-counting an image is the failure this file exists to avoid.
    #[test]
    fn something_that_cannot_be_enumerated_still_costs_its_own_inode() {
        let d = scratch("unreadable");
        let not_a_dir = d.join("regular-file");
        fs::write(&not_a_dir, b"read_dir answers ENOTDIR here").unwrap();
        assert_eq!(dir_size(&not_a_dir), 0, "no bytes can be counted");
        assert_eq!(
            sfs_payload_blocks(&not_a_dir),
            1,
            "but SFS still spends a block, so the image must hold one"
        );
        let _ = fs::remove_dir_all(&d);
    }

    /// A link whose target does not resolve HERE is the normal case, not an
    /// edge one: these trees are staged rootfs directories, not chroots, so
    /// every absolute link in them points at a path on the build host. SFS
    /// charges it an inode and a block for the target string either way, and
    /// asking about what it points at instead charges nothing -- the
    /// under-count that ends in `NoDeviceSpace`.
    #[test]
    fn a_link_that_resolves_nowhere_is_charged_like_any_other() {
        let d = scratch("dangling");
        std::os::unix::fs::symlink("/usr/bin/busybox.real", d.join("ls")).unwrap();
        assert!(!d.join("ls").exists(), "the fixture needs the link broken");
        assert_eq!(
            sfs_payload_blocks(&d),
            3,
            "one block for the directory, one for the link's inode, one for its target"
        );
        let _ = fs::remove_dir_all(&d);
    }

    /// Sixteen MiB, because this image is loaded WHOLE into RAM at boot: the
    /// cap is not about disk, it is about how much of the guest's memory one
    /// stray file may take before it ever runs. Every installer essential
    /// (busybox, apk, e2fsprogs, musl, install-eclipse, the CA bundle) is
    /// comfortably under it, and a `libLLVM.so` is not.
    #[test]
    fn the_cap_is_sixteen_mib_of_someone_elses_memory() {
        assert_eq!(LIVE_FILE_CAP, 16 * MIB);
    }

    /// The nine paths are the live/installer system. Each line is a thing that
    /// stops working when the path is not copied, and `sbin` is the sharpest:
    /// `/sbin/init` is the symlink the kernel execs, so without it the live
    /// root boots to nothing at all. Everything NOT here is deliberately
    /// omitted and ships in `rootfs.btrfs.gz` instead.
    #[test]
    fn the_live_root_carries_every_path_the_installer_needs_to_run() {
        for (rel, what) in [
            (
                "bin",
                "busybox and its applets, install-eclipse, e2fsprogs, the net tools",
            ),
            (
                "sbin",
                "openrc-init and /sbin/init, which is what the kernel execs",
            ),
            (
                "lib",
                "ld-musl, without which not one of those binaries starts",
            ),
            (
                "etc",
                "fstab, the ssl certs, the apk repositories, the OpenRC runlevels",
            ),
            ("var", "the apk databases"),
            ("root", "root's home and its rc files"),
            ("usr/sbin", "the ssl_client wrapper openssl is symlinked to"),
            (
                "usr/share/udhcpc",
                "the DHCP dispatcher scripts that apply a lease",
            ),
            (
                "usr/local/bin",
                "Eclipse's own wrappers: every desktop launcher goes through one",
            ),
        ] {
            assert!(
                LIVE_KEEP.contains(&rel),
                "the live root would have no {rel}, so no {what}"
            );
        }
    }

    /// The live root is built from scratch every time. Built on top of the last
    /// one, a path dropped from `LIVE_KEEP` -- or a file deleted from the full
    /// rootfs -- stays in the image for as long as that directory survives, and
    /// `make image` stops being a function of the tree it is given.
    #[test]
    fn a_rebuilt_live_root_keeps_nothing_of_the_last_one() {
        let full = scratch("rebuild-full");
        let out = scratch("rebuild-out");
        fs::create_dir_all(full.join("bin")).unwrap();
        fs::write(full.join("bin/busybox"), b"busybox").unwrap();
        fs::create_dir_all(out.join("usr/lib")).unwrap();
        fs::write(out.join("usr/lib/libLLVM.so"), b"last time's heavy file").unwrap();

        build_live_rootfs(&full, &out);

        assert!(out.join("bin/busybox").is_file());
        assert!(
            !out.join("usr/lib/libLLVM.so").exists(),
            "the previous build's file is still in the image"
        );
        let _ = fs::remove_dir_all(&full);
        let _ = fs::remove_dir_all(&out);
    }

    /// A link has to be able to land where a file already is. `symlink` onto an
    /// existing path is EEXIST and this one unwraps, so the copy would not
    /// quietly keep the stale file -- it would abort the build. The caller
    /// clears the whole tree first, which is why nothing has hit it; the
    /// function's own contract is this one.
    #[test]
    fn a_link_lands_where_a_file_already_is() {
        let d = scratch("link-over");
        let src = d.join("src");
        let dst = d.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        std::os::unix::fs::symlink("busybox", src.join("ls")).unwrap();
        fs::write(dst.join("ls"), b"something else was here").unwrap();

        copy_tree_capped(&src, &dst);

        assert_eq!(fs::read_link(dst.join("ls")).unwrap(), Path::new("busybox"));
        let _ = fs::remove_dir_all(&d);
    }
}

#[cfg(test)]
mod ram_resident_tests {
    use super::{
        initrd_room_mib, ram_resident_image_limit, ram_resident_warning, IMAGE_EXTRA_MIB,
        RISCV64_GUEST_MIB,
    };

    const MIB: u64 = 1024 * 1024;

    #[test]
    fn solo_riscv64_tiene_techo_de_ram() {
        assert!(ram_resident_image_limit("riscv64").is_some());
        assert_eq!(ram_resident_image_limit("aarch64"), None);
        assert_eq!(ram_resident_image_limit("x86_64"), None);
    }

    /// El sitio es el que deja QEMU, no la RAM entera: con 1 GiB, el build daba
    /// por buena una imagen de 509 a 1024 MiB que luego no arrancaba.
    #[test]
    fn el_sitio_es_el_que_deja_qemu() {
        // QEMU 10: 1024 menos 512 hasta la imagen, 2 del nucleo y 2 del arbol.
        assert_eq!(initrd_room_mib(1024), 508);
        // Con 2 GiB manda QEMU 8.2, que no pasa el arbol del primer GiB.
        assert_eq!(initrd_room_mib(2048), 892);
        // Mas RAM no da mas sitio en ese QEMU.
        assert_eq!(initrd_room_mib(4096), 892);
        // Una maquina pequeña: la imagen va a media RAM.
        assert_eq!(initrd_room_mib(128), 60);
    }

    /// La RAM con la que se calcula es la que `make` le da a la maquina.
    #[test]
    fn la_ram_es_la_del_makefile() {
        let makefile = include_str!("../../../zCore/Makefile");
        let riscv = makefile
            .split("-cpu rv64")
            .nth(1)
            .expect("el bloque de riscv64 de zCore/Makefile");
        let m = riscv
            .lines()
            .find_map(|l| l.trim().strip_prefix("-m "))
            .expect("el -m de riscv64");
        let gib: u64 = m
            .trim_end_matches('\\')
            .trim()
            .strip_suffix('G')
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("-m en GiB: {m}"));
        assert_eq!(gib * 1024, RISCV64_GUEST_MIB);
    }

    /// El tamaño exacto que trajo el primer fallo: 1,32 GiB.
    #[test]
    fn la_imagen_que_no_arrancaba_avisa() {
        let aviso = ram_resident_warning("riscv64", (1352 - IMAGE_EXTRA_MIB) * MIB)
            .expect("1352 MiB no caben y el build tiene que decirlo");
        assert!(aviso.contains("1352"), "el aviso dice el tamaño: {aviso}");
        assert!(aviso.contains("892"), "y el techo: {aviso}");
        assert!(
            aviso.contains("apk_closure_fits_image"),
            "y a donde mirar: {aviso}"
        );
    }

    #[test]
    fn una_imagen_que_cabe_no_avisa() {
        assert!(ram_resident_warning("riscv64", 300 * MIB).is_none());
    }

    /// Justo en el techo cabe; un byte mas, no. Cuenta lo que se le añade a la
    /// imagen despues de hacerla.
    #[test]
    fn el_borde_esta_en_el_techo() {
        let borde = ram_resident_image_limit("riscv64").unwrap() - IMAGE_EXTRA_MIB * MIB;
        assert!(ram_resident_warning("riscv64", borde).is_none());
        assert!(ram_resident_warning("riscv64", borde + 1).is_some());
    }

    /// Un arco sin techo no avisa aunque la imagen sea enorme: la de aarch64
    /// va por virtio-blk y la ISO de escritorio pesa de verdad.
    #[test]
    fn aarch64_no_avisa_por_grande_que_sea() {
        assert!(ram_resident_warning("aarch64", 4096 * MIB).is_none());
    }
}

/// Finds a host tool for the EFI image, looking **beyond `PATH`**.
///
/// The `sbin` directories are not in a normal user's `PATH` on Debian, and
/// `mkfs.vfat` (dosfstools) lives in `/usr/sbin`. Checking only `PATH` told a
/// host that HAD the package installed that it was missing: observed
/// 2026-11-01, `make image` dying with ``missing `mkfs.vfat` (package:
/// dosfstools)`` right after it verified the rootfs, on a Debian where
/// `apt install dosfstools` answered "ya esta en su version mas reciente".
///
/// The tool is then invoked by the absolute path found here, so the lookup and
/// the call can never disagree. The root `Makefile` appends the same
/// directories to `PATH` for its own recipes.
fn find_host_tool(tool: &str, package: &str) -> std::path::PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(["/usr/local/sbin", "/usr/sbin", "/sbin"].map(std::path::PathBuf::from))
        .map(|dir| dir.join(tool))
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| {
            panic!(
                "missing `{tool}` (package: {package}); not in PATH nor in \
                 /usr/local/sbin, /usr/sbin or /sbin"
            )
        })
}

#[cfg(test)]
mod host_tool_tests {
    use super::find_host_tool;

    #[test]
    fn devuelve_la_ruta_absoluta_de_algo_que_si_esta() {
        let sh = find_host_tool("sh", "dash");
        assert!(sh.is_absolute(), "{sh:?} no es absoluta");
        assert!(sh.is_file(), "{sh:?} no existe");
    }

    /// El fallo que arregla: el mensaje tiene que nombrar el binario Y el
    /// paquete, y decir que tambien se han mirado los `sbin`.
    #[test]
    #[should_panic(expected = "missing `eclipse-no-such-tool` (package: ninguno)")]
    fn lo_que_no_esta_en_ningun_sitio_lo_dice_con_su_paquete() {
        find_host_tool("eclipse-no-such-tool", "ninguno");
    }
}
