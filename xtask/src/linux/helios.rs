//! Helios in the image: its two binaries, its wrapper and its service.
//!
//! A module of its own and not three more blocks in `mod.rs`, which is at its
//! line ceiling (`cargo test -p xtask tamano`) and where everything about one
//! feature would be three hundred lines apart.
//!
//! Helios is the desktop that composes what you ask it for: Super+H opens a
//! box, you write a word, and a model on this machine's own card composes the
//! window that shows it. Two programs, because the expensive half is shared:
//! `heliosd` holds the model, the queue in front of the card and the cache of
//! scenes, and `helios` is the Wayland client. See
//! `tools/lunarbar/src/helios/mod.rs`.
//!
//! Nothing here is needed to have a desktop. Without the binaries the key does
//! nothing and the rest of the session is exactly as it was, which is why the
//! install warns rather than failing the build.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use os_xtask_utils::dir;

use crate::PROJECT_DIR;

/// The names `tools/lunarbar` builds Helios under.
const BINARIOS: [&str; 2] = ["helios", "heliosd"];

/// Where `cargo build --release --target <triple>` leaves them.
///
/// Their paths live here and not in `LunarTools` so that everything about
/// Helios is in one file; `mod.rs` is at its line ceiling, and two more
/// fields threaded through a struct, two literals and a destructuring is
/// twelve lines of plumbing for two paths that are a `join` away.
pub fn binarios(triple: &str) -> [PathBuf; 2] {
    let out = PROJECT_DIR
        .join("tools")
        .join("lunarbar")
        .join("target")
        .join(triple)
        .join("release");
    BINARIOS.map(|n| out.join(n))
}

/// Whether both are built and newer than the sources.
///
/// Part of `lunar_tools`' staleness check: a tree built before Helios existed
/// has an up-to-date lunarbar and no Helios at all, and without this that
/// counts as current and the image ships without it -- which is exactly what
/// happened the day lunarfile arrived.
pub fn al_dia(triple: &str, src_mtime: SystemTime) -> bool {
    binarios(triple).iter().all(|p| {
        fs::metadata(p)
            .and_then(|m| m.modified())
            .is_ok_and(|m| m >= src_mtime)
    })
}

/// Copy `helios` and `heliosd` into the image.
pub fn install(bin: &Path, triple: &str) {
    for (origen, nombre) in binarios(triple).iter().zip(BINARIOS) {
        if origen.is_file() {
            let _ = dir::rm(bin.join(nombre));
            fs::copy(origen, bin.join(nombre)).unwrap();
        } else {
            eprintln!("warning: {nombre} not built; Super+H will do nothing");
        }
    }
}

/// `/usr/local/bin/eclipse-helios`: what the service execs.
///
/// A wrapper and not the binary, like every other service in the image: it is
/// where the log goes, and where a missing binary becomes one line in a file
/// instead of an `execve` that fails once per backoff for the whole boot with
/// the reason nowhere.
///
/// It does NOT wait for Wayland. The server talks to ollama and to a Unix
/// socket and has no surface at all; only the client needs a compositor, and
/// the client is started by the key.
pub fn write_wrapper(localbin: &Path) {
    fs::write(
        localbin.join("eclipse-helios"),
        "#!/bin/sh\n\
         # Eclipse OS: Helios' server for eclipse-init.\n\
         # It holds the model, the queue in front of the card and the cache of\n\
         # scenes; `helios` (Super+H) is the client that asks it for one.\n\
         LOG=/tmp/heliosd.log\n\
         exec >>\"$LOG\" 2>&1\n\
         command -v heliosd >/dev/null 2>&1 || { echo 'eclipse-helios: heliosd missing'; sleep 5; exit 127; }\n\
         # --precarga asks ollama to load the model on a thread of its own, so\n\
         # the desktop never waits for it and the first word pays whatever is\n\
         # left of the load.\n\
         exec heliosd --precarga\n"
            .as_bytes(),
    )
    .unwrap();
}

/// `heliosd.service`.
///
/// `respawn`, so a model that takes the server down with it is a server that
/// comes back rather than a key that silently stops working. `after = labwc`
/// and `desktop = labwc` because that is when somebody might press the key,
/// not because it needs a compositor.
pub fn write_service(svc_dir: &Path) {
    fs::write(
        svc_dir.join("heliosd.service"),
        b"# Helios' server: the model, the queue and the cache of scenes. See eclipse-helios.\n\
          exec = /usr/local/bin/eclipse-helios\n\
          type = respawn\n\
          after = labwc\n\
          desktop = labwc\n",
    )
    .unwrap();
}
