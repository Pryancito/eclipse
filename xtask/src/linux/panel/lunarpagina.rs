//! lunarpagina (`tools/lunarpagina`): pages written as files (LunUI's XAML),
//! each opened in its own window. Its build and install live here, next to
//! the panel that opens it, and out of `linux/mod.rs` (at its size ceiling).
//! The panel writes its pages and its wrapper (`eclipse-pagina`).

use super::super::mtime::{eclipse_i18n_mtime, lunartext_mtime, newest_mtime_under};
use super::super::{optional_status, LinuxRootfs};
use crate::PROJECT_DIR;
use os_xtask_utils::{dir, CommandExt, Ext};
use std::fs;
use std::path::{Path, PathBuf};

impl LinuxRootfs {
    /// Build lunarpagina when its sources are newer, and copy it into `bin`.
    /// Called from `install_lunar_tools`.
    pub(in crate::linux) fn install_lunarpagina(&self, bin: &Path) {
        let lunarpagina = self.lunarpagina();
        if lunarpagina.is_file() {
            let _ = dir::rm(bin.join("lunarpagina"));
            fs::copy(&lunarpagina, bin.join("lunarpagina")).unwrap();
        } else {
            eprintln!("warning: lunarpagina not built; the panel's LunUI page will not open");
        }
    }

    /// Cross-compile lunarpagina (`tools/lunarpagina`, Rust on LunUI) as a
    /// static musl binary and return its path. It opens a page written as a
    /// XAML file (`usr/share/eclipse/paginas`, see `panel::write_panel`) in
    /// its own window; the control panel opens it from "Sistema". It is the
    /// first LunUI program in the image, so its first build compiles FerroUI
    /// (several minutes); after that it only rebuilds when a source changes.
    /// Best-effort: without it the panel's entry fails to open and nothing
    /// else changes.
    fn lunarpagina(&self) -> PathBuf {
        let tools = PROJECT_DIR.join("tools");
        let dir = tools.join("lunarpagina");
        let triple = self.musl_rust_triple();
        let executable = dir
            .join("target")
            .join(triple)
            .join("release")
            .join("lunarpagina");
        let newest_src = [
            newest_mtime_under(&dir.join("src")),
            newest_mtime_under(&tools.join("lunui").join("src")),
            newest_mtime_under(&tools.join("lunacolor").join("src")),
            newest_mtime_under(&tools.join("lunarbar").join("src")),
            lunartext_mtime(),
            eclipse_i18n_mtime(),
        ]
        .into_iter()
        .chain(
            [
                dir.join("Cargo.toml"),
                tools.join("lunui").join("Cargo.toml"),
            ]
            .iter()
            .map(|m| fs::metadata(m).ok().and_then(|m| m.modified().ok())),
        )
        .flatten()
        .max();
        if let (Ok(bin_meta), Some(src_mtime)) = (fs::metadata(&executable), newest_src) {
            if let Ok(bin_mtime) = bin_meta.modified() {
                if bin_mtime >= src_mtime && self.cached_for_target(&executable) {
                    return executable;
                }
            }
        }

        println!("Compiling lunarpagina (Rust, LunUI, {triple})...");
        let _ = optional_status(
            Ext::new("rustup").arg("target").arg("add").arg(triple),
            "install rustup so the musl target can be added",
        );
        let mut cargo = Ext::new("cargo");
        cargo
            .current_dir(&dir)
            .arg("build")
            .arg("--release")
            .arg("--target")
            .arg(triple);
        for (k, v) in self.cross_build_env() {
            cargo.env(k, v);
        }
        if !cargo.status().success() {
            eprintln!("warning: lunarpagina build failed; the panel's LunUI page will not open");
        }
        executable
    }
}
