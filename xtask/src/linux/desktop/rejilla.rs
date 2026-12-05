//! The window grid and the window buttons, COMPUTED from a few claves instead
//! of written by hand (the "base" mockup Moebius chose on 2026-12-05,
//! `eclipse-look/combinado-1-base.png`).
//!
//! **Grid.** Every measure is a multiple of [`REJILLA`] (4 px): the gap
//! between snapped windows is two of them. The screen is [`COLUMNAS`]
//! columns; the master window takes `round(COLUMNAS · φ)` of them (7 of 12)
//! and the stack the rest, split in two. labwc gets this as `<core><gap>`
//! and `<regions>` in `rc.xml`, in percentages, so it holds on any screen;
//! Ctrl+Super+arrows snap a window into them.
//!
//! **Buttons.** Each button is a set of cells on a 5x5 lattice: a cell is
//! [`CELDA`] px with a [`HUECO`] px gap, the same cell as the bar's meters,
//! so a step is 3 px and five of them fill the 16x16 XBM labwc reads, with a
//! one-pixel margin. The glyph is the cells that are on; the XBM is written
//! from them, so changing the cell or the lattice redraws every button.

/// The grid unit, px.
pub(super) const REJILLA: u32 = 4;
/// Columns of the screen.
pub(super) const COLUMNAS: u32 = 12;
/// The golden ratio's short side, φ − 1.
pub(super) const PHI: f64 = 0.618;

/// Gap between snapped windows and the screen edge: two grid units.
pub(super) fn hueco() -> u32 {
    2 * REJILLA
}

/// Columns of the master window: round(columns · φ).
pub(super) fn maestro_cols() -> u32 {
    (COLUMNAS as f64 * PHI).round() as u32
}

/// `(name, x%, y%, w%, h%)` of every region.
pub(super) fn regiones() -> Vec<(&'static str, u32, u32, u32, u32)> {
    let m = (100.0 * maestro_cols() as f64 / COLUMNAS as f64).round() as u32;
    let p = 100 - m;
    vec![
        ("maestro", 0, 0, m, 100),
        ("pila", m, 0, p, 100),
        ("pila-arriba", m, 0, p, 50),
        ("pila-abajo", m, 50, p, 50),
    ]
}

/// The `<regions>` block of rc.xml.
pub(super) fn regiones_xml() -> String {
    let mut s = String::from("  <regions>\n");
    for (n, x, y, w, h) in regiones() {
        s += &format!(
            "    <region name=\"{n}\" x=\"{x}%\" y=\"{y}%\" width=\"{w}%\" height=\"{h}%\" />\n"
        );
    }
    s + "  </regions>\n"
}

/// The keys that snap into the regions.
pub(super) fn teclas_xml() -> String {
    [("C-W-Left", "maestro"), ("C-W-Right", "pila"), ("C-W-Up", "pila-arriba"), ("C-W-Down", "pila-abajo")]
        .iter()
        .map(|(k, r)| {
            format!("    <keybind key=\"{k}\"><action name=\"SnapToRegion\"><region>{r}</region></action></keybind>\n")
        })
        .collect()
}

// ------------------------------------------------------------------ buttons

/// Side of a cell, px.
pub(super) const CELDA: u32 = 2;
/// Gap between cells, px.
pub(super) const HUECO: u32 = 1;
/// Cells per side of the lattice.
pub(super) const LADO: u32 = 5;
/// Side of the XBM labwc draws 1:1.
pub(super) const XBM: u32 = 16;

/// The cells `(column, row)` that are on in each button.
pub(super) fn glifo(name: &str) -> Vec<(u32, u32)> {
    let all = (0..LADO).flat_map(|j| (0..LADO).map(move |i| (i, j)));
    let n = LADO - 1;
    match name {
        // A row of cells at the bottom: the window goes down.
        "iconify" => (0..LADO).map(|i| (i, n)).collect(),
        // The lattice's frame.
        "max" => all
            .filter(|&(i, j)| i == 0 || j == 0 || i == n || j == n)
            .collect(),
        // A smaller frame low-left and the corner of one behind it.
        "max_toggled" => all
            .filter(|&(i, j)| {
                let front = i < n && j > 0 && (i == 0 || j == 1 || i == n - 1 || j == n);
                let back = (j == 0 && i > 0) || (i == n && j < n);
                front || back
            })
            .collect(),
        // The two diagonals.
        "close" => all.filter(|&(i, j)| i == j || i + j == n).collect(),
        // A row at the top: the window rolls up into its title.
        "shade" => (0..LADO).map(|i| (i, 0)).collect(),
        _ => Vec::new(),
    }
}

/// The 16x16 pixels of a button, row-major.
pub(super) fn pixeles(name: &str) -> Vec<bool> {
    let paso = CELDA + HUECO;
    let margen = (XBM - (LADO * paso - HUECO)) / 2;
    let mut px = vec![false; (XBM * XBM) as usize];
    for (i, j) in glifo(name) {
        for dy in 0..CELDA {
            for dx in 0..CELDA {
                let (x, y) = (margen + i * paso + dx, margen + j * paso + dy);
                px[(y * XBM + x) as usize] = true;
            }
        }
    }
    px
}

/// The XBM text of a button: rows of two bytes, the leftmost pixel in the
/// low bit, as X11 bitmaps are.
pub(super) fn xbm(name: &str) -> String {
    let px = pixeles(name);
    let mut bytes = Vec::new();
    for row in px.chunks(XBM as usize) {
        for byte in row.chunks(8) {
            let b = byte
                .iter()
                .enumerate()
                .fold(0u8, |b, (k, &on)| b | ((on as u8) << k));
            bytes.push(format!("0x{b:02x}"));
        }
    }
    let lines: Vec<String> = bytes
        .chunks(8)
        .map(|c| format!("   {}", c.join(", ")))
        .collect();
    format!(
        "#define {name}_width {XBM}\n#define {name}_height {XBM}\nstatic unsigned char {name}_bits[] = {{\n{} }};\n",
        lines.join(",\n")
    )
}

/// The buttons the tecno theme ships.
pub(super) const BOTONES: [&str; 5] = ["iconify", "max", "max_toggled", "close", "shade"];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_grid_is_twelve_columns_and_phi_of_them_for_the_master() {
        assert_eq!(hueco(), 8);
        assert_eq!(maestro_cols(), 7);
        let r = regiones();
        assert_eq!(r[0], ("maestro", 0, 0, 58, 100));
        // The stack starts where the master ends and the two fill the width.
        assert_eq!(r[1].1, r[0].3);
        assert_eq!(r[0].3 + r[1].3, 100);
        assert_eq!(r[2].4 + r[3].4, 100);
        let x = regiones_xml();
        assert!(x.contains(
            "<region name=\"pila-abajo\" x=\"58%\" y=\"50%\" width=\"42%\" height=\"50%\" />"
        ));
        for (n, ..) in r {
            assert!(
                teclas_xml().contains(&format!("<region>{n}</region>")),
                "{n} has no key"
            );
        }
    }

    #[test]
    fn five_cells_and_their_gaps_fill_the_button_with_a_pixel_to_spare() {
        assert_eq!(LADO * (CELDA + HUECO) - HUECO, XBM - 2);
        // The frame of `max` touches pixel 1 and pixel 14 on both axes.
        let px = pixeles("max");
        assert!(px[(XBM + 1) as usize] && px[(14 * XBM + 14) as usize]);
        assert!(!px[0] && !px[(XBM * XBM - 1) as usize]);
    }

    #[test]
    fn every_lit_pixel_belongs_to_a_cell_and_every_button_is_its_own() {
        let paso = CELDA + HUECO;
        let mut seen = Vec::new();
        for b in BOTONES {
            let px = pixeles(b);
            assert!(px.iter().any(|&p| p), "{b} is empty");
            for (k, &on) in px.iter().enumerate() {
                let (x, y) = (k as u32 % XBM, k as u32 / XBM);
                if on {
                    // Inside the margin, and never on a gap column or row.
                    assert!(
                        (1..XBM - 1).contains(&x) && (1..XBM - 1).contains(&y),
                        "{b} {x},{y}"
                    );
                    assert!(
                        (x - 1) % paso < CELDA && (y - 1) % paso < CELDA,
                        "{b} {x},{y} is in a gap"
                    );
                }
            }
            assert!(!seen.contains(&px), "{b} looks like another button");
            seen.push(px);
        }
    }

    #[test]
    fn the_xbm_is_sixteen_rows_of_two_bytes_low_bit_first() {
        let x = xbm("shade");
        assert!(x.starts_with("#define shade_width 16\n#define shade_height 16\n"));
        let body = x.split('{').nth(1).unwrap();
        let bytes: Vec<&str> = body
            .split(',')
            .map(|s| s.trim().trim_end_matches("};").trim())
            .collect();
        assert_eq!(bytes.len(), 32);
        // Row 0 is the margin; rows 1 and 2 are the top cells: pixels
        // 1,2 4,5 7,8 10,11 13,14 → 0b1011_0110 0b0110_1101.
        assert_eq!(
            &bytes[..6],
            ["0x00", "0x00", "0xb6", "0x6d", "0xb6", "0x6d"]
        );
    }
}
