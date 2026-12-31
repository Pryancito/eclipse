//! lunargaleria (`tools/lunargaleria`): the LunUI gallery, every control of
//! the library with a live example and its code beside it. Its build, its
//! examples (`/usr/share/eclipse/galeria`) and its launcher entry live here,
//! next to lunarpagina, the other LunUI program in the image.

use super::super::mtime::{eclipse_i18n_mtime, lunartext_mtime, newest_mtime_under};
use super::super::{optional_status, LinuxRootfs};
use crate::PROJECT_DIR;
use os_xtask_utils::{dir, CommandExt, Ext};
use std::fs;
use std::path::{Path, PathBuf};

/// Where the gallery finds its examples (`lunargaleria::DIR_DE_SERIE`).
const GALERIA_DIR: &str = "usr/share/eclipse/galeria";

impl LinuxRootfs {
    /// Build lunargaleria when its sources are newer, and copy it into `bin`.
    /// Called from `install_lunar_tools`.
    pub(in crate::linux) fn install_lunargaleria(&self, bin: &Path) {
        let galeria = self.lunargaleria();
        if galeria.is_file() {
            let _ = dir::rm(bin.join("lunargaleria"));
            fs::copy(&galeria, bin.join("lunargaleria")).unwrap();
        } else {
            eprintln!("warning: lunargaleria not built; the LunUI gallery will not open");
        }
    }

    /// Cross-compile lunargaleria as a static musl binary and return its
    /// path. Best-effort, like lunarpagina: without it the launcher entry
    /// fails to open and nothing else changes.
    fn lunargaleria(&self) -> PathBuf {
        let tools = PROJECT_DIR.join("tools");
        let dir = tools.join("lunargaleria");
        let triple = self.musl_rust_triple();
        let executable = dir
            .join("target")
            .join(triple)
            .join("release")
            .join("lunargaleria");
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

        println!("Compiling lunargaleria (Rust, LunUI, {triple})...");
        let _ = optional_status(
            Ext::new("rustup").arg("target").arg("add").arg(triple),
            "install rustup so the musl target can be added",
        );
        let mut cargo = Ext::new("cargo");
        cargo
            .current_dir(&dir)
            .arg("build")
            .arg("--release")
            .arg("--bin")
            .arg("lunargaleria")
            .arg("--target")
            .arg(triple);
        for (k, v) in self.cross_build_env() {
            cargo.env(k, v);
        }
        if !cargo.status().success() {
            eprintln!("warning: lunargaleria build failed; the LunUI gallery will not open");
        }
        executable
    }
}

/// The examples, as they are (a control is a folder: its `ficha`, its
/// `ejemplo.xaml` and its data), and the launcher entry. Stale folders from
/// an older image go first: a control removed from the tree must not linger.
pub(super) fn write_galeria(rootfs: &Path) {
    let from = PROJECT_DIR.join("tools/lunargaleria/ejemplos");
    let to = rootfs.join(GALERIA_DIR);
    let _ = fs::remove_dir_all(&to);
    let Ok(carpetas) = fs::read_dir(&from) else {
        eprintln!(
            "warning: {} missing; the LunUI gallery has no examples",
            from.display()
        );
        return;
    };
    for c in carpetas.flatten() {
        let destino = to.join(c.file_name());
        let _ = fs::create_dir_all(&destino);
        if let Ok(ficheros) = fs::read_dir(c.path()) {
            for f in ficheros.flatten() {
                if f.path().is_file() {
                    fs::copy(f.path(), destino.join(f.file_name())).unwrap();
                }
            }
        }
    }

    let apps = rootfs.join("root/.local/share/applications");
    let _ = fs::create_dir_all(&apps);
    fs::write(
        apps.join("lunargaleria.desktop"),
        "[Desktop Entry]\n\
         Version=1.0\n\
         Type=Application\n\
         Name=LunUI gallery\n\
         Name[es]=Galería de LunUI\n\
         GenericName=Widget gallery\n\
         Comment=Every LunUI control with a live example and its code\n\
         Comment[es]=Cada control de LunUI con un ejemplo vivo y su código\n\
         Exec=/usr/local/bin/eclipse-galeria\n\
         TryExec=/usr/local/bin/eclipse-galeria\n\
         Terminal=false\n\
         Icon=applications-development\n\
         Categories=Development;GUIDesigner;\n\
         Keywords=lunui;galeria;gallery;controles;widgets;xaml;\n\
         StartupNotify=false\n",
    )
    .unwrap();
    write_wrapper(&rootfs.join("usr/local/bin"));
}

/// `/usr/local/bin/eclipse-galeria`: what the launcher entry runs. A wrapper
/// and not the binary, like `eclipse-pagina` for lunarpagina: the gallery is
/// built best-effort, and a fixed path that always exists says so on stderr
/// instead of leaving a menu row that does nothing.
fn write_wrapper(localbin: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::create_dir_all(localbin);
    let script = localbin.join("eclipse-galeria");
    fs::write(
        &script,
        b"#!/bin/sh\n\
          # Eclipse OS: the LunUI gallery, every control with a live example.\n\
          # Examples: /usr/share/eclipse/galeria.\n\
          if command -v lunargaleria >/dev/null 2>&1; then\n\
          \x20 exec lunargaleria \"$@\"\n\
          fi\n\
          echo 'eclipse-galeria: this image has no lunargaleria' >&2\n\
          exit 1\n",
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
}
