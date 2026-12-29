//! `/usr/local/bin/eclipse-fondo`: where the desktop background comes from.
//!
//! Its own file, like [`super::look`]: `desktop.rs` was 210 lines under the
//! 4000-line ceiling when this arrived, and a script costs more than that.
//!
//! Until now the background was never a setting: lunarbg draws it by
//! procedure and the LOOK decided which scene (`tecno` an instrument panel,
//! every other look the cosmic night). So "put a photo on" had nowhere to be
//! written down. This is that one place, and it is ONE key -- the origin of
//! the background -- so that LunUI's `corona` can be another value of the
//! same key later instead of a second, competing setting.
//!
//! The default stays `tema`, which is exactly what the image does today: a
//! machine whose `/etc/eclipse/wallpaper` says nothing, or says something
//! this script would not have written, behaves as it always did.

use std::{fs, path::Path};

/// `/usr/local/bin/eclipse-fondo`: read or set the background origin in
/// `/etc/eclipse/wallpaper`, the file `lunarbg` reads on start.
///
/// Four forms, the same four `lunarbg`'s `fondo::de_valor` understands:
///   * `tema` -- the procedural scene the look picks (what the image ships);
///   * `color:#rrggbb` -- a flat colour;
///   * `imagen:/ruta/al.png` -- a PNG, by absolute path;
///   * `corona` -- Corona, the live eclipse whose corona grows with the
///     machine's real load. Exactly what the agreement with the LunUI thread
///     said it would be: another value of this key, not another mechanism.
///
/// Why a script at all, when writing one line into one file is a one-liner:
/// because LunarAI must not write `/etc/eclipse` itself. It picks an action
/// from a closed list and the ACTION runs this, which is also what applies
/// the change to the running session -- `lunarbg` reads the file once at
/// start, so the switch restarts it and `eclipse-init` respawns it at once,
/// exactly as `eclipse-look` does for a look.
pub(super) fn write_eclipse_fondo(rootfs: &Path) {
    let localbin = rootfs.join("usr/local/bin");
    let _ = fs::create_dir_all(&localbin);
    let script = localbin.join("eclipse-fondo");
    fs::write(
        &script,
        b"#!/bin/sh\n\
          # Eclipse OS: where the desktop background comes from (tema = the\n\
          # procedural scene the look picks, color:#rrggbb = a flat colour,\n\
          # imagen:/ruta = a PNG, corona = the live eclipse that grows with\n\
          # the machine's load). Read by lunarbg on start.\n\
          CONF=/etc/eclipse/wallpaper\n\
          LOG=\"${HOME:-/root}/.eclipse-fondo.log\"\n\
          \n\
          # Shape only: an `imagen:` whose file has gone is still what the\n\
          # machine is set to, and lunarbg already falls back to the theme\n\
          # scene and says why. Only SETTING one checks that it is there.\n\
          forma_ok() {\n\
          \x20 case \"$1\" in\n\
          \x20 tema|corona) return 0 ;;\n\
          \x20 color:\"#\"[0-9a-fA-F][0-9a-fA-F][0-9a-fA-F][0-9a-fA-F][0-9a-fA-F][0-9a-fA-F])\n\
          \x20   return 0 ;;\n\
          \x20 imagen:/?*) return 0 ;;\n\
          \x20 *) return 1 ;;\n\
          \x20 esac\n\
          }\n\
          \n\
          # First value wins, same rule as lunarbg's reader; comments and\n\
          # blank lines skipped. Only the ends are trimmed, never the middle:\n\
          # a path may carry a space, unlike a look or a layout.\n\
          file_origen() {\n\
          \x20 [ -r \"$CONF\" ] || return\n\
          \x20 awk '\n\
          \x20   { sub(/\\r$/, \"\") }\n\
          \x20   /^[[:space:]]*#/ { next }\n\
          \x20   /^[[:space:]]*origen[[:space:]]*=/ {\n\
          \x20     sub(/^[^=]*=/, \"\")\n\
          \x20     sub(/^[[:space:]]+/, \"\"); sub(/[[:space:]]+$/, \"\")\n\
          \x20     print; exit\n\
          \x20   }\n\
          \x20 ' \"$CONF\"\n\
          }\n\
          \n\
          current() {\n\
          \x20 f=$(file_origen)\n\
          \x20 if forma_ok \"$f\"; then echo \"$f\"; return; fi\n\
          \x20 echo tema\n\
          }\n\
          \n\
          apply() {\n\
          \x20 mkdir -p /etc/eclipse\n\
          \x20 echo \"origen=$1\" > \"$CONF\"\n\
          # lunarbg reads CONF once, on start: eclipse-init respawns it with\n\
          # the new background immediately. The panel does not read it.\n\
          \x20 pkill -x lunarbg 2>/dev/null || true\n\
          \x20 echo \"[$(date '+%H:%M:%S')] origen=$1\" >>\"$LOG\"\n\
          }\n\
          \n\
          usage() {\n\
          \x20 echo \"usage: eclipse-fondo [tema|corona|color:#rrggbb|imagen:/ruta.png]\" >&2\n\
          \x20 exit 2\n\
          }\n\
          \n\
          case \"${1:-}\" in\n\
          '' ) current; exit 0 ;;\n\
          -h|--help) usage ;;\n\
          *)\n\
          \x20 forma_ok \"$1\" || usage\n\
          \x20 case \"$1\" in\n\
          \x20 imagen:/?*)\n\
          \x20   f=${1#imagen:}\n\
          \x20   if [ ! -f \"$f\" ]; then\n\
          \x20     echo \"eclipse-fondo: no such image: $f\" >&2\n\
          \x20     exit 1\n\
          \x20   fi\n\
          \x20   ;;\n\
          \x20 esac\n\
          \x20 apply \"$1\"\n\
          \x20 echo \"$1\"\n\
          \x20 ;;\n\
          esac\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let etc = rootfs.join("etc/eclipse");
    let _ = fs::create_dir_all(&etc);
    // The default IS what the image does today, written down so the setting
    // can be found by reading /etc/eclipse like every other one.
    fs::write(etc.join("wallpaper"), b"origen=tema\n").unwrap();
}

#[cfg(test)]
#[path = "fondo_tests.rs"]
mod tests;
