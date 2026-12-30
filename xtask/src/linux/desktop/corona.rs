//! The `corona` look, the default since Moebius asked for every `lunar*`
//! program to wear Corona (2026-12-29): `tecno`'s instrument panel in the
//! palette `lunacolor` computes from `tools/lunacolor/corona.claves`.
//!
//! **No colour in this file is written by hand.** The window frame, the
//! terminal palette and the GTK stylesheet are `tecno`'s (see
//! [`super::tecno`]) recoloured ROLE BY ROLE: every hex that names a role in
//! `tecno` (its ground, its plate, its hairline, its accent...) is replaced
//! by the colour Corona computes for that same role. So the two looks keep
//! one shape, and a change to one clave in `corona.claves` moves the panel
//! (`PAL_CORONA` in `tools/lunarbar`), the wallpaper, LunUI and the window
//! frame together, because all of them read `lunacolor`.
//!
//! The roles Corona has no colour of its own for take the palette's meaning
//! rather than a new hue, as `INK_CORONA` does in `tools/lunarbar`: success
//! is the accent (the idle end of the load scale), and `tecno`'s gold becomes
//! `AVISO` where it says "warning" (GTK's warning colour) but the accent where
//! it marks focus (a pressed button, the window Alt+Tab will raise): in
//! Corona amber is only for warnings, see [`FOCO`].

use std::{fs, path::Path};

use lunacolor::corona as c;

/// `#rrggbb`, lowercase, as the themes write it.
fn hex(rgb: lunacolor::Rgb) -> String {
    format!("#{:02x}{:02x}{:02x}", rgb.r, rgb.g, rgb.b)
}

/// The `tecno` hex of each role and Corona's colour for it.
fn roles() -> Vec<(&'static str, lunacolor::Rgb)> {
    let mezcla = |a, b, t| lunacolor::mezclar(a, b, t);
    vec![
        // The darkest tier, text on a filled accent plate.
        ("#04070d", c::FONDO),
        ("#060b14", c::FONDO),
        // Menu rows: between the ground and the plate.
        ("#080e1a", mezcla(c::FONDO, c::PLACA, 0.5)),
        ("#0a1423", c::PLACA),
        ("#0c2a3a", c::SELECCION),
        // A pressed button: between the plate and the selection.
        ("#10233a", mezcla(c::PLACA, c::SELECCION, 0.5)),
        ("#1d3550", c::BORDE),
        ("#38e1ff", c::ACENTO),
        ("#3a5878", c::APAGADO),
        ("#6ee7a8", c::ACENTO),
        ("#8aa4c2", c::TEXTO_TENUE),
        ("#e6f1ff", c::TEXTO),
        ("#f2c14e", c::AVISO),
        ("#ff8a5c", c::PELIGRO),
        // The close button under the pointer: danger lifted a third of the
        // way to the text.
        ("#ffab88", mezcla(c::PELIGRO, c::TEXTO, 1.0 / 3.0)),
    ]
}

/// The frame keys where `tecno`'s gold marks focus rather than a warning.
/// In Corona they take the accent, like the selected option everywhere else.
const FOCO: [&str; 2] = [
    "window.active.button.pressed.image.color",
    "osd.window-switcher.preview.border.color",
];

/// `text` with every `tecno` role hex replaced by Corona's colour for it, in
/// either case. One pass, so a colour already replaced cannot be matched a
/// second time by a later role.
pub(super) fn recolour(text: &str) -> String {
    let roles = roles();
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    'outer: while !rest.is_empty() {
        if rest.len() >= 7 {
            for (from, to) in &roles {
                if rest[..7].eq_ignore_ascii_case(from) {
                    out.push_str(&hex(*to));
                    rest = &rest[7..];
                    continue 'outer;
                }
            }
        }
        // foot writes its colours without the `#`.
        if rest.len() >= 6 && out.ends_with('=') {
            for (from, to) in &roles {
                if rest[..6].eq_ignore_ascii_case(&from[1..]) {
                    out.push_str(&hex(*to)[1..]);
                    rest = &rest[6..];
                    continue 'outer;
                }
            }
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    out
}

/// The window theme, the terminal palette and the GTK stylesheet of
/// `corona`, and -- since it is the default -- the `foot.ini` and `gtk.css`
/// a fresh session starts in. Runs after `tecno::install`, whose defaults it
/// replaces.
pub(super) fn install(rootfs: &Path) {
    write_theme(rootfs);
    write_foot(rootfs);
    write_gtk(rootfs);
}

/// `Corona-Dark`: `Tecno-Dark` recoloured, with the same cell buttons.
fn write_theme(rootfs: &Path) {
    let dir = rootfs.join("usr/share/themes/Corona-Dark/openbox-3");
    let _ = fs::create_dir_all(&dir);
    let rc = recolour(super::tecno::THEMERC).replacen(
        "# Eclipse OS - tecno: instrument-panel colours for labwc/openbox.",
        "# Eclipse OS - corona: tecno's frame in the palette lunacolor computes\n\
         # from corona.claves (written by xtask/src/linux/desktop/corona.rs).",
        1,
    );
    let rc: String = rc
        .lines()
        .map(|l| match l.split_once(':') {
            Some((k, _)) if FOCO.contains(&k.trim()) => format!("{k}: {}\n", hex(c::ACENTO)),
            _ => format!("{l}\n"),
        })
        .collect();
    fs::write(dir.join("themerc"), rc).unwrap();
    for name in super::rejilla::BOTONES {
        fs::write(dir.join(format!("{name}.xbm")), super::rejilla::xbm(name)).unwrap();
    }
}

/// `foot.corona.ini`, and `foot.ini` too: the default look's.
fn write_foot(rootfs: &Path) {
    let dir = rootfs.join("root/.config/foot");
    let _ = fs::create_dir_all(&dir);
    let ini = super::foot_ini(&recolour(super::tecno::FOOT_TECNO));
    fs::write(dir.join("foot.corona.ini"), &ini).unwrap();
    fs::write(dir.join("foot.ini"), &ini).unwrap();
}

/// `gtk.corona.css` for GTK 3 and 4, and `gtk.css` too: the default look's.
fn write_gtk(rootfs: &Path) {
    for (ver, colours) in [
        ("gtk-3.0", super::tecno::GTK3_COLOURS),
        ("gtk-4.0", super::tecno::GTK4_COLOURS),
    ] {
        let dir = rootfs.join("root/.config").join(ver);
        let _ = fs::create_dir_all(&dir);
        let css = recolour(&format!("{colours}{}", super::tecno::GTK_COMMON)).replace(
            "tecno look for GTK",
            "corona look for GTK (tecno's, recoloured)",
        );
        fs::write(dir.join("gtk.corona.css"), &css).unwrap();
        fs::write(dir.join("gtk.css"), &css).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rootfs(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "eclipse-corona-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        super::super::tecno::install(&dir);
        install(&dir);
        dir
    }

    /// The `#rrggbb` (or foot's bare `rrggbb`) colours in a text.
    fn hexes(text: &str) -> Vec<String> {
        let mut v = Vec::new();
        let b = text.as_bytes();
        for i in 0..b.len() {
            let start = b[i] == b'#' || (b[i] == b'=' && i + 7 <= b.len());
            if !start || i + 7 > b.len() {
                continue;
            }
            let h = &text[i + 1..i + 7];
            let ends = b.get(i + 7).map_or(true, |c| !c.is_ascii_hexdigit());
            if ends && h.chars().all(|c| c.is_ascii_hexdigit()) {
                v.push(h.to_ascii_lowercase());
            }
        }
        v
    }

    #[test]
    fn no_tecno_role_colour_survives_in_the_corona_files() {
        let root = rootfs("roles");
        let files = [
            "usr/share/themes/Corona-Dark/openbox-3/themerc",
            "root/.config/foot/foot.corona.ini",
            "root/.config/gtk-3.0/gtk.corona.css",
            "root/.config/gtk-4.0/gtk.corona.css",
        ];
        for f in files {
            let text = fs::read_to_string(root.join(f)).expect(f);
            for (from, _) in roles() {
                // The accent is the one colour both looks share on purpose.
                if from == "#38e1ff" {
                    continue;
                }
                assert!(
                    !hexes(&text).contains(&from[1..].to_string()),
                    "{f}: tecno's {from} is still there"
                );
            }
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_frame_names_coronas_computed_colours() {
        let root = rootfs("frame");
        let rc = fs::read_to_string(root.join("usr/share/themes/Corona-Dark/openbox-3/themerc"))
            .unwrap();
        assert!(rc.contains(&format!("window.active.border.color: {}", hex(c::ACENTO))));
        assert!(rc.contains(&format!("window.active.title.bg.color: {}", hex(c::PLACA))));
        assert!(rc.contains(&format!(
            "window.inactive.title.bg.color: {}",
            hex(c::FONDO)
        )));
        assert!(rc.contains(&format!("window.inactive.border.color: {}", hex(c::BORDE))));
        assert!(rc.contains(&format!(
            "window.active.button.close.unpressed.image.color: {}",
            hex(c::PELIGRO)
        )));
        for k in FOCO {
            assert!(rc.contains(&format!("{k}: {}", hex(c::ACENTO))), "{k}");
        }
        assert!(
            !rc.contains(&hex(c::AVISO)),
            "amber in the frame is not a warning"
        );
        // Same shape as tecno's: one line for each of its lines.
        assert_eq!(
            rc.lines().count(),
            super::super::tecno::THEMERC.lines().count() + 1
        );
        for name in super::super::rejilla::BOTONES {
            assert!(root
                .join(format!("usr/share/themes/Corona-Dark/openbox-3/{name}.xbm"))
                .exists());
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_fresh_session_starts_in_corona() {
        let root = rootfs("default");
        let foot = fs::read_to_string(root.join("root/.config/foot/foot.ini")).unwrap();
        assert!(
            foot.contains(&format!("background={}", &hex(c::FONDO)[1..])),
            "{foot}"
        );
        assert_eq!(
            foot,
            fs::read_to_string(root.join("root/.config/foot/foot.corona.ini")).unwrap()
        );
        for v in ["gtk-3.0", "gtk-4.0"] {
            let css = fs::read_to_string(root.join(format!("root/.config/{v}/gtk.css"))).unwrap();
            assert_eq!(
                css,
                fs::read_to_string(root.join(format!("root/.config/{v}/gtk.corona.css"))).unwrap()
            );
            assert!(css.contains(&hex(c::PLACA)), "{v}");
        }
        // tecno's own files are still there to switch back to.
        assert!(root.join("root/.config/foot/foot.tecno.ini").exists());
        assert!(root
            .join("usr/share/themes/Tecno-Dark/openbox-3/themerc")
            .exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn recolouring_is_one_pass_and_leaves_other_colours_alone() {
        assert_eq!(recolour("#060B14"), hex(c::FONDO));
        assert_eq!(recolour("x=060b14"), format!("x={}", &hex(c::FONDO)[1..]));
        assert_eq!(recolour("#123456 #000000"), "#123456 #000000");
        // A word that merely contains the digits is not a colour.
        assert_eq!(recolour("a060b14"), "a060b14");
    }
}
