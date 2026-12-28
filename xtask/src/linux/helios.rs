//! Helios in the image: its crate, its two binaries, its wrapper and its
//! service.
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
//! `tools/helios/src/lib.rs`.
//!
//! Nothing here is needed to have a desktop. Without the binaries the key does
//! nothing and the rest of the session is exactly as it was, which is why the
//! install warns rather than failing the build.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use os_xtask_utils::{dir, CommandExt, Ext};

use crate::PROJECT_DIR;

/// Where Helios' crate lives.
fn crate_dir() -> PathBuf {
    PROJECT_DIR.join("tools").join("helios")
}

/// The names `tools/helios` builds.
const BINARIOS: [&str; 2] = ["helios", "heliosd"];

/// Where `cargo build --release --target <triple>` leaves them.
///
/// Their paths live here and not in `LunarTools` so that everything about
/// Helios is in one file; `mod.rs` is at its line ceiling, and two more
/// fields threaded through a struct, two literals and a destructuring is
/// twelve lines of plumbing for two paths that are a `join` away.
pub fn binarios(triple: &str) -> [PathBuf; 2] {
    let out = salida(triple);
    BINARIOS.map(|n| out.join(n))
}

/// The newest source Helios is built from.
///
/// Its own crate AND lunarbar's `src/`, because the drawing stack, the
/// Wayland client and the fonts come from there: a change to `draw.rs` is a
/// change to how a scene looks, and without this line the image would ship
/// the old painter against the new bar.
pub fn fuente_mtime() -> Option<SystemTime> {
    [
        super::newest_mtime_under(&crate_dir().join("src")),
        fs::metadata(crate_dir().join("Cargo.toml"))
            .ok()
            .and_then(|m| m.modified().ok()),
    ]
    .into_iter()
    .flatten()
    .max()
}

/// Where the DYNAMIC client is built, and when there is one.
///
/// `helios` is the only tool in `tools/` that is not a static musl binary,
/// and that is not a packaging preference: **wgpu reaches Vulkan through
/// `dlopen("libvulkan.so.1")`, and a static musl binary has no dlopen** --
/// measured, it answers «Dynamic loading not supported» and that is the end
/// of it. So the client that paints is built for the gnu triple and linked
/// dynamically, against the glibc the image already carries
/// (`xorg.rs` copies `lib64` and `lib/x86_64-linux-gnu` into the live root).
/// `heliosd` draws nothing and stays static musl.
///
/// Only for the architecture this machine IS. Linking a dynamic glibc binary
/// for another one needs a glibc cross toolchain, and the musl cross the tree
/// downloads is not it. For any other architecture the static musl client
/// ships instead and paints on the CPU with tiny-skia, exactly as it did
/// before wgpu: the key keeps working, the scenes keep appearing.
pub fn triple_cliente(arch: &str) -> Option<&'static str> {
    if arch != std::env::consts::ARCH {
        return None;
    }
    match arch {
        "x86_64" => Some("x86_64-unknown-linux-gnu"),
        "aarch64" => Some("aarch64-unknown-linux-gnu"),
        _ => None,
    }
}

/// The dynamic client's path under that triple.
pub fn cliente(triple: &str) -> PathBuf {
    salida(triple).join("helios")
}

/// Where the compositor is left, for the same gnu triple as the client.
///
/// `heliosc` cannot be the static musl binary either, and for the same kind
/// of reason: with `--features sesion` it links libseat, libinput, libdrm
/// and libudev, which are C.
pub fn compositor(triple: &str) -> PathBuf {
    salida(triple).join("heliosc")
}

/// `tools/helios/target/<triple>/release`.
fn salida(triple: &str) -> PathBuf {
    crate_dir().join("target").join(triple).join("release")
}

/// Build Helios: the server static, the client dynamic and with wgpu.
///
/// TWO `cargo build`s, which is the whole reason Helios is a crate of its own
/// and not two more binaries of `lunarbar`: they do not share a triple, and
/// the `gpu` feature cannot be on in the static one. Best-effort, like every
/// other build here -- what is missing becomes a warning and a desktop whose
/// Super+H does less, never a build that fails.
///
/// `env` is the caller's `cross_build_env`: static, non-PIE and the cross
/// linker. It goes to the MUSL build only. The client must not see it, since
/// those flags link exactly the one way wgpu cannot work.
pub fn construye(arch: &str, triple: &str, env: &[(String, String)]) {
    println!("Compiling heliosd (Rust, {triple})...");
    let mut cargo = Ext::new("cargo");
    cargo
        .current_dir(crate_dir())
        .arg("build")
        .arg("--release")
        .arg("--bin")
        .arg("heliosd")
        .arg("--target")
        .arg(triple);
    for (k, v) in env {
        cargo.env(k, v);
    }
    if !cargo.status().success() {
        eprintln!("warning: heliosd failed to build; Super+H will have nobody to ask");
    }

    let Some(gnu) = triple_cliente(arch) else {
        // Another architecture: the static client ships and paints on the
        // CPU, which is what it did before wgpu.
        construye_estatico(triple, env);
        return;
    };
    // `heliosc`: the nested compositor AND Helios' own session. Best-effort
    // like the rest: an image without it is an image whose `desktop=helios`
    // falls back to labwc on its own, which is exactly what the wrapper is
    // there for.
    println!("Compiling heliosc (Rust, {gnu})...");
    let compositor_ok = Ext::new("cargo")
        .current_dir(crate_dir())
        .arg("build")
        .arg("--release")
        .arg("--bin")
        .arg("heliosc")
        .arg("--features")
        .arg("sesion")
        .arg("--target")
        .arg(gnu)
        .status()
        .success();
    if !compositor_ok {
        eprintln!("warning: heliosc failed to build; «desktop=helios» will fall back to labwc");
    }

    println!("Compiling helios with the GPU painter (Rust, {gnu})...");
    let status = Ext::new("cargo")
        .current_dir(crate_dir())
        .arg("build")
        .arg("--release")
        .arg("--bin")
        .arg("helios")
        .arg("--features")
        .arg("gpu")
        .arg("--target")
        .arg(gnu)
        .status();
    if !status.success() {
        eprintln!("warning: helios with wgpu failed to build; falling back to the static client");
        construye_estatico(triple, env);
    }
}

/// The client as every other tool is built: static, musl, CPU painter.
fn construye_estatico(triple: &str, env: &[(String, String)]) {
    let mut cargo = Ext::new("cargo");
    cargo
        .current_dir(crate_dir())
        .arg("build")
        .arg("--release")
        .arg("--bin")
        .arg("helios")
        .arg("--target")
        .arg(triple);
    for (k, v) in env {
        cargo.env(k, v);
    }
    if !cargo.status().success() {
        eprintln!("warning: helios not built; Super+H will do nothing");
    }
}

/// Whether both are built and newer than the sources.
///
/// Part of `lunar_tools`' staleness check: a tree built before Helios existed
/// has an up-to-date lunarbar and no Helios at all, and without this that
/// counts as current and the image ships without it -- which is exactly what
/// happened the day lunarfile arrived.
pub fn al_dia(triple: &str, arch: &str, src_mtime: SystemTime) -> bool {
    // Helios' own sources count as well as the caller's: `src_mtime` is
    // lunarbar's, and a scene format changed here would otherwise never be
    // rebuilt.
    let src_mtime = fuente_mtime().map_or(src_mtime, |m| m.max(src_mtime));
    // The dynamic client counts too where there is one: with only the musl
    // pair checked, a tree whose GPU client is a day old looks current and
    // the image ships the old painter.
    let mut esperados = binarios(triple).to_vec();
    if let Some(t) = triple_cliente(arch) {
        esperados.push(cliente(t));
    }
    esperados.iter().all(|p| {
        fs::metadata(p)
            .and_then(|m| m.modified())
            .is_ok_and(|m| m >= src_mtime)
    })
}

/// Which two files are copied: the dynamic client over the static one when
/// it was built, and `heliosd` from musl whatever happens.
///
/// Apart from [`install`] because this is the decision, and a decision that
/// is wrong in the quiet direction -- the server taken from the gnu triple --
/// would put a second dynamic binary in the image for no reason at all.
fn elige(musl: [PathBuf; 2], gnu: Option<PathBuf>) -> [PathBuf; 2] {
    let [cliente_musl, servidor] = musl;
    [gnu.unwrap_or(cliente_musl), servidor]
}

/// Copy `helios` and `heliosd` into the image.
pub fn install(bin: &Path, triple: &str, arch: &str) {
    // The GPU client when there is one built, the static one when there is
    // not: an image whose wgpu build failed still gets a Helios that paints.
    let gnu = triple_cliente(arch).map(cliente).filter(|p| p.is_file());
    copia(bin, elige(binarios(triple), gnu));
    // The compositor, when it was built.
    copia_el_compositor(bin, triple_cliente(arch).map(compositor));
}

/// Copy `heliosc` into the image, if it was built.
///
/// Apart from [`copia`] because it is NOT one of [`BINARIOS`]: it has no
/// static half to fall back to, and an image without it is a working image
/// whose `desktop=helios` hands the screen back to labwc by itself. So a
/// missing one is a line, never a failure.
///
/// Returns whether it copied, for the test.
fn copia_el_compositor(bin: &Path, origen: Option<PathBuf>) -> bool {
    match origen.filter(|p| p.is_file()) {
        Some(c) => {
            let _ = dir::rm(bin.join("heliosc"));
            fs::copy(&c, bin.join("heliosc")).is_ok()
        }
        None => {
            eprintln!("warning: heliosc not built; «desktop=helios» will fall back to labwc");
            false
        }
    }
}

/// The copy itself, over paths the caller chose.
fn copia(bin: &Path, origenes: [PathBuf; 2]) {
    for (origen, nombre) in origenes.iter().zip(BINARIOS) {
        if origen.is_file() {
            let _ = dir::rm(bin.join(nombre));
            fs::copy(origen, bin.join(nombre)).unwrap();
        } else {
            // Half a Helios is still better than a build that fails: the key
            // does less and the rest of the desktop is exactly as it was.
            eprintln!("warning: {nombre} not built; Super+H will do less");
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

/// The session wrapper: Helios as Eclipse's compositor, with labwc underneath
/// as a net.
///
/// **This wrapper is the whole safety of the feature.** A compositor that
/// does not come up leaves Moebius' everyday machine with no screen, and he
/// is the only one who can test it. So it does not merely start Helios: it
/// waits for Helios to say it has PAINTED (`/run/helios-vivo`, written by the
/// session itself after its first frame), and if that has not happened within
/// a few seconds -- Helios died, Helios hung, or Helios came up and never
/// drew -- it kills it and `exec`s labwc in its place. Dying is the easy
/// case; hanging is the one that would have cost him a reboot into a black
/// screen.
pub fn write_session_wrapper(localbin: &Path) {
    fs::write(
        localbin.join("eclipse-helios-sesion"),
        "#!/bin/sh\n\
         # Eclipse OS: the Helios session (desktop=helios), with labwc as the\n\
         # net underneath. See xtask/src/linux/helios.rs.\n\
         #\n\
         # HELIOS_RAIZ and HELIOS_VIVO are not settings for anybody to use:\n\
         # they are what lets the xtask RUN this script in a test box with a\n\
         # fake heliosc and a fake labwc. A net nobody exercises is not a net.\n\
         RAIZ=\"${HELIOS_RAIZ:-}\"\n\
         LOG=\"$RAIZ/tmp/helios-sesion.log\"\n\
         VIVO=\"${HELIOS_VIVO:-$RAIZ/run/helios-vivo}\"\n\
         export HELIOS_VIVO=\"$VIVO\"\n\
         : > \"$LOG\" 2>/dev/null || LOG=/dev/null\n\
         rm -f \"$VIVO\" 2>/dev/null || true\n\
         # Fall back to labwc, saying why. `exec`: labwc BECOMES this service,\n\
         # so init's respawn watches the compositor that is actually running.\n\
         caer() {\n\
         \x20 echo \"eclipse-helios-sesion: $1; arranco labwc en su lugar\" >>\"$LOG\"\n\
         \x20 if [ -n \"${HELIOS_PID:-}\" ]; then kill -9 \"$HELIOS_PID\" 2>/dev/null; fi\n\
         \x20 if [ -x \"$RAIZ/usr/local/bin/labwc\" ]; then exec \"$RAIZ/usr/local/bin/labwc\"; fi\n\
         \x20 if command -v labwc >/dev/null 2>&1; then exec labwc; fi\n\
         \x20 echo 'eclipse-helios-sesion: tampoco hay labwc' >>\"$LOG\"\n\
         \x20 sleep 5\n\
         \x20 exit 127\n\
         }\n\
         command -v heliosc >/dev/null 2>&1 || caer 'no hay heliosc en esta imagen'\n\
         heliosc --sesion >>\"$LOG\" 2>&1 &\n\
         HELIOS_PID=$!\n\
         # Ten seconds, looked at twice a second: enough for a cold modeset on\n\
         # his two 2060, short enough that a black screen is not a wait he has\n\
         # to sit through wondering whether it is coming back. The mark is\n\
         # written by Helios AFTER its first frame, so this covers the three\n\
         # ways it can fail: it died, it hung, or it came up and never drew.\n\
         n=0\n\
         while [ \"$n\" -lt 20 ]; do\n\
         \x20 if [ -e \"$VIVO\" ]; then break; fi\n\
         \x20 kill -0 \"$HELIOS_PID\" 2>/dev/null || caer 'Helios murio antes de pintar'\n\
         \x20 sleep 0.5\n\
         \x20 n=$((n + 1))\n\
         done\n\
         [ -e \"$VIVO\" ] || caer 'Helios no llego a pintar en 10 s'\n\
         echo 'eclipse-helios-sesion: Helios pinta; la sesion es suya' >>\"$LOG\"\n\
         # From here the service IS Helios. However it ends -- Ctrl+Alt+\n\
         # Backspace or a crash -- the screen goes to labwc, not to a Helios\n\
         # started again on top of whatever just ended it. A shutdown is the\n\
         # one end that is not that: it stops both.\n\
         trap 'kill \"$HELIOS_PID\" 2>/dev/null; exit 143' TERM INT\n\
         wait \"$HELIOS_PID\"\n\
         rc=$?\n\
         trap - TERM INT\n\
         rm -f \"$VIVO\" 2>/dev/null || true\n\
         HELIOS_PID=\n\
         caer \"la sesion de Helios termino ($rc)\"\n"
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
          desktop = labwc,helios\n",
    )
    .unwrap();

    // The Helios session itself. `after`/`requires`/`wait_*` are labwc's,
    // because what they wait for is the hardware, not the compositor: seatd
    // open, /dev/input settled (without udev, libinput scans the input nodes
    // exactly once, so starting between the keyboard and the mouse leaves the
    // late one dead for the whole session).
    fs::write(
        svc_dir.join("helios-sesion.service"),
        b"# Helios as Eclipse's compositor (desktop=helios), with labwc as the net.\n\
          exec = /usr/local/bin/eclipse-helios-sesion\n\
          type = respawn\n\
          after = seatd dbus\n\
          requires = seatd\n\
          wait_socket = /run/seatd.sock\n\
          wait_path = /dev/input\n\
          desktop = helios\n\
          log = /tmp/helios-sesion.log\n",
    )
    .unwrap();
}

#[cfg(test)]
#[path = "helios_tests.rs"]
mod tests;
