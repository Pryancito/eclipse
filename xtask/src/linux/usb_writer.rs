//! `/bin/popsicle` and the `eclipse-usb-writer` wrapper: writing an ISO
//! image to a USB stick, which this system had no way to do (see
//! `tools/popsicle`, a fork of pop-os/popsicle). Own file for the size
//! ceiling of `linux/mod.rs`.

use super::LinuxRootfs;
use crate::PROJECT_DIR;
use os_xtask_utils::{dir, CommandExt, Ext};
use std::{
    fs,
    path::{Path, PathBuf},
};

use super::{newest_mtime_under, optional_status};

impl LinuxRootfs {
    /// Cross-compile the USB image writer (`tools/popsicle`, a fork of
    /// pop-os/popsicle) as a static musl binary and return the path of its
    /// command line. Best-effort, like every other tool here: on failure the
    /// path does not exist and the wrapper says so instead of the image
    /// failing to build.
    ///
    /// Only `popsicle_cli` is built: upstream's other member is a COSMIC
    /// (libcosmic/wgpu) application that also talks to udisks2 over the
    /// system bus, and neither is in this image.
    pub(super) fn popsicle(&self) -> PathBuf {
        let dir = PROJECT_DIR.join("tools").join("popsicle");
        let triple = self.musl_rust_triple();
        let executable = dir
            .join("target")
            .join(triple)
            .join("release")
            .join("popsicle");
        // Rebuilt when its own sources, the command line's or a translation
        // are newer than the binary: the `.ftl` files are embedded in it
        // (rust-embed), so a wording change is a source change here too.
        let newest_src = [
            newest_mtime_under(&dir.join("src")),
            newest_mtime_under(&dir.join("cli")),
            newest_mtime_under(&dir.join("i18n")),
        ]
        .into_iter()
        .flatten()
        .max();
        if let (Ok(bin_meta), Some(src_mtime)) = (fs::metadata(&executable), newest_src) {
            if let Ok(bin_mtime) = bin_meta.modified() {
                if bin_mtime >= src_mtime && self.cached_for_target(&executable) {
                    return executable;
                }
            }
        }

        println!("Compiling popsicle (Rust, {triple})...");
        let _ = optional_status(
            Ext::new("rustup").arg("target").arg("add").arg(triple),
            "install rustup so the musl target can be added",
        );
        let mut cargo = Ext::new("cargo");
        cargo
            .current_dir(&dir)
            .arg("build")
            .arg("--release")
            .arg("--package")
            .arg("popsicle_cli")
            .arg("--target")
            .arg(triple);
        for (k, v) in self.cross_build_env() {
            cargo.env(k, v);
        }
        let status = cargo.status();
        if !status.success() {
            eprintln!("warning: popsicle build failed; there is no USB image writer in the image");
        }
        executable
    }

    /// The USB image writer: `/bin/popsicle` (built above) and the
    /// `/usr/local/bin/eclipse-usb-writer` wrapper the menu entry and a
    /// person at a prompt go through.
    ///
    /// In every variant, not only the desktop: an installer medium is
    /// exactly where someone writes the next one, and the minimal root is
    /// what the QEMU image of x86_64 is made of.
    ///
    /// Best-effort: a failed build leaves no binary and the wrapper says so
    /// (and says where to look), instead of an image that does not build.
    pub(super) fn install_usb_writer(&self, rootfs: &Path) {
        use std::os::unix::fs::PermissionsExt;

        let bin = rootfs.join("bin");
        let _ = fs::create_dir_all(&bin);
        let popsicle = self.popsicle();
        if popsicle.is_file() {
            let dst = bin.join("popsicle");
            let _ = dir::rm(&dst);
            fs::copy(&popsicle, &dst).unwrap();
            fs::set_permissions(&dst, fs::Permissions::from_mode(0o755)).unwrap();
        } else {
            eprintln!("warning: popsicle not built; eclipse-usb-writer will have nothing to run");
        }

        // The wrapper is copied on EVERY build, like hunterctl: it is the
        // thing that knows how the writer is called, and a rootfs kept from
        // an older build would otherwise keep the old one forever.
        let localbin = rootfs.join("usr/local/bin");
        let _ = fs::create_dir_all(&localbin);
        let wrapper = localbin.join("eclipse-usb-writer");
        let _ = dir::rm(&wrapper);
        fs::copy(
            PROJECT_DIR.join("tools/popsicle/eclipse-usb-writer"),
            &wrapper,
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use crate::PROJECT_DIR;
    use std::fs;

    /// The wrapper the menu entry names is a POSIX shell script that runs
    /// the binary this module installs, and says where it is when the build
    /// did not leave one. Its text is copied into the image verbatim, so
    /// this is the only place that checks it.
    #[test]
    fn el_envoltorio_del_grabador_nombra_al_binario() {
        let script =
            fs::read_to_string(PROJECT_DIR.join("tools/popsicle/eclipse-usb-writer")).unwrap();
        assert!(script.starts_with("#!/bin/sh\n"), "{}", &script[..40]);
        assert!(script.contains("WRITER=/bin/popsicle"), "{script}");
        // The two options that make this a writer and not a `dd`: what is
        // mounted goes away first, and what was written is read back.
        assert!(script.contains("exec \"$WRITER\" -u -c"), "{script}");
        // The stick is found by asking the kernel, not by guessing at a
        // name: `removable` is what `/sys/block` answers 1 for a USB disk
        // (see linux-object/src/fs/sysfs.rs).
        assert!(script.contains("/sys/block"), "{script}");
        assert!(script.contains("removable"), "{script}");
    }

    /// Both paths the writer travels on are in `LIVE_KEEP`: without that,
    /// the live root -- which is what the QEMU image of x86_64 and every
    /// installer medium are made of -- would carry neither the binary nor
    /// the wrapper, and nothing anywhere would say so.
    #[test]
    fn el_grabador_viaja_en_la_raiz_live() {
        assert!(crate::linux::image::live_keep_covers("bin/popsicle"));
        assert!(crate::linux::image::live_keep_covers(
            "usr/local/bin/eclipse-usb-writer"
        ));
    }

    /// The desktop entry names the wrapper and does NOT ask for a terminal:
    /// what it opens on a desktop is `lunarburner`'s window. The questions
    /// the text path asks still need a keyboard, so the wrapper opens a
    /// terminal itself when it has none --- which is the line checked here
    /// too, because without it `Terminal=false` would send both questions
    /// nowhere.
    #[test]
    fn la_entrada_de_menu_abre_la_ventana_y_el_texto_se_busca_terminal() {
        let source = fs::read_to_string(PROJECT_DIR.join("xtask/src/linux/desktop.rs")).unwrap();
        let entry = source
            .split("fn write_usb_writer_desktop_entry")
            .nth(1)
            .expect("the entry is written here");
        let entry = &entry[..entry.find("\n}\n").expect("the end of the function")];
        assert!(
            entry.contains("Exec=/usr/local/bin/eclipse-usb-writer"),
            "{entry}"
        );
        assert!(
            entry.contains("TryExec=/usr/local/bin/eclipse-usb-writer"),
            "{entry}"
        );
        assert!(entry.contains("Terminal=false"), "{entry}");

        let wrapper =
            fs::read_to_string(PROJECT_DIR.join("tools/popsicle/eclipse-usb-writer")).unwrap();
        assert!(
            wrapper.contains("exec lunarburner"),
            "the wrapper never opens the window: {wrapper}"
        );
        assert!(
            wrapper.contains("[ ! -t 0 ] && [ -x /usr/local/bin/eclipse-terminal ]"),
            "the text path has no terminal to ask in: {wrapper}"
        );
        // The list says WHICH stick each row is, from the two files the
        // kernel answers for a disk. Without them the choice is between
        // `sdb` and `sdc`, which is not a choice a person can make.
        for file in ["device/vendor", "device/model"] {
            assert!(
                wrapper.contains(file),
                "the text list never names the stick ({file}): {wrapper}"
            );
        }
    }
}
