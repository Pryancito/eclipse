//! `eshell --wayland`: another Eclipse's screen, over eshell's channel.
//!
//! The session's `ABRE` asks for mode 2 ([`super::sesion::MODO_PANTALLA`]);
//! the server runs `lunarpanel --eshell-pantalla` inside the other machine's
//! Wayland session ([`captura`]), with its stdin and stdout on the channel
//! as a command's are. What travels on that byte stream is this module's:
//! messages of a type byte, a length (u32, big endian) and their content.
//!
//! From the screen to the viewer: [`Mensaje::Salida`] (the output's size,
//! once and on every change), [`Mensaje::Zona`] (a rectangle that changed,
//! its BGRA pixels LZ4-compressed), [`Mensaje::Cuadro`] (a frame is whole).
//! From the viewer: the keymap, keys, modifiers, the pointer (in the
//! output's pixels), buttons, the wheel, and [`Mensaje::Listo`] when it has
//! drawn a frame: the screen sends the next one only then, so a slow
//! network gets fewer frames, never a queue that grows.
//!
//! The channel under it is eshell's: ML-KEM-1024, ML-DSA-87, AES-256-GCM.
//! Nothing here is cryptography.

use std::path::{Path, PathBuf};

pub mod captura;
pub mod visor;

/// The largest message: a whole 8K frame, compressed or not.
pub const MAX_MENSAJE: usize = 8192 * 8192 * 4 + 1024;
/// The largest output either end takes.
pub const MAX_LADO: u32 = 8192;
/// The largest keymap the viewer may send.
pub const MAX_KEYMAP: usize = 1 << 20;
/// The side of the squares two frames are compared in.
pub const TESELA: u32 = 64;
/// Changed rectangles in one frame, at most: past this, their union.
pub const MAX_ZONAS: usize = 64;

/// One message on the screen's byte stream.
#[derive(Clone, Debug, PartialEq)]
pub enum Mensaje {
    /// The output: its size in pixels and its name.
    Salida {
        ancho: u32,
        alto: u32,
        nombre: String,
    },
    /// A rectangle of the frame: BGRA, `w × h`, LZ4 with its size first.
    Zona {
        x: u32,
        y: u32,
        w: u32,
        h: u32,
        lz4: Vec<u8>,
    },
    /// The frame so far is whole: draw it.
    Cuadro,
    /// Something the viewer should show (how it captures, a failure).
    Aviso(String),
    /// The viewer's XKB keymap (text): its keys mean what they mean here.
    Teclado(String),
    /// An evdev key code, pressed or not.
    Tecla { codigo: u32, pulsada: bool },
    /// XKB modifier state.
    Mods {
        pulsados: u32,
        fijados: u32,
        bloqueados: u32,
        grupo: u32,
    },
    /// The pointer, in the output's pixels.
    Puntero { x: u32, y: u32 },
    /// A button (evdev code), pressed or not.
    Boton { codigo: u32, pulsado: bool },
    /// The wheel: axis 0 vertical, 1 horizontal; value in 1/256 px.
    Rueda { eje: u8, valor: i32 },
    /// The viewer drew a frame: the next one may come.
    Listo,
}

const SALIDA: u8 = 1;
const ZONA: u8 = 2;
const CUADRO: u8 = 3;
const AVISO: u8 = 4;
const TECLADO: u8 = 10;
const TECLA: u8 = 11;
const MODS: u8 = 12;
const PUNTERO: u8 = 13;
const BOTON: u8 = 14;
const RUEDA: u8 = 15;
const LISTO: u8 = 16;

fn u32_de(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?))
}

impl Mensaje {
    pub fn bytes(&self) -> Vec<u8> {
        let mut c = Vec::new();
        let u = |c: &mut Vec<u8>, v: u32| c.extend_from_slice(&v.to_be_bytes());
        let tipo = match self {
            Mensaje::Salida {
                ancho,
                alto,
                nombre,
            } => {
                u(&mut c, *ancho);
                u(&mut c, *alto);
                c.extend_from_slice(nombre.as_bytes());
                SALIDA
            }
            Mensaje::Zona { x, y, w, h, lz4 } => {
                for v in [*x, *y, *w, *h] {
                    u(&mut c, v);
                }
                c.extend_from_slice(lz4);
                ZONA
            }
            Mensaje::Cuadro => CUADRO,
            Mensaje::Aviso(t) => {
                c.extend_from_slice(t.as_bytes());
                AVISO
            }
            Mensaje::Teclado(t) => {
                c.extend_from_slice(t.as_bytes());
                TECLADO
            }
            Mensaje::Tecla { codigo, pulsada } => {
                u(&mut c, *codigo);
                c.push(*pulsada as u8);
                TECLA
            }
            Mensaje::Mods {
                pulsados,
                fijados,
                bloqueados,
                grupo,
            } => {
                for v in [*pulsados, *fijados, *bloqueados, *grupo] {
                    u(&mut c, v);
                }
                MODS
            }
            Mensaje::Puntero { x, y } => {
                u(&mut c, *x);
                u(&mut c, *y);
                PUNTERO
            }
            Mensaje::Boton { codigo, pulsado } => {
                u(&mut c, *codigo);
                c.push(*pulsado as u8);
                BOTON
            }
            Mensaje::Rueda { eje, valor } => {
                c.push(*eje);
                c.extend_from_slice(&valor.to_be_bytes());
                RUEDA
            }
            Mensaje::Listo => LISTO,
        };
        let mut b = Vec::with_capacity(5 + c.len());
        b.push(tipo);
        b.extend_from_slice(&(c.len() as u32).to_be_bytes());
        b.extend_from_slice(&c);
        b
    }

    /// One message from its type and content; `None` for anything malformed.
    fn de(tipo: u8, c: &[u8]) -> Option<Mensaje> {
        let texto = |c: &[u8]| String::from_utf8(c.to_vec()).ok();
        Some(match tipo {
            SALIDA => {
                let (ancho, alto) = (u32_de(c, 0)?, u32_de(c, 4)?);
                if ancho == 0
                    || alto == 0
                    || ancho > MAX_LADO
                    || alto > MAX_LADO
                    || c.len() > 8 + 64
                {
                    return None;
                }
                Mensaje::Salida {
                    ancho,
                    alto,
                    nombre: texto(&c[8..])?,
                }
            }
            ZONA => Mensaje::Zona {
                x: u32_de(c, 0)?,
                y: u32_de(c, 4)?,
                w: u32_de(c, 8)?,
                h: u32_de(c, 12)?,
                lz4: c.get(16..)?.to_vec(),
            },
            CUADRO if c.is_empty() => Mensaje::Cuadro,
            AVISO if c.len() <= 1024 => Mensaje::Aviso(texto(c)?),
            TECLADO if c.len() <= MAX_KEYMAP => Mensaje::Teclado(texto(c)?),
            TECLA if c.len() == 5 => Mensaje::Tecla {
                codigo: u32_de(c, 0)?,
                pulsada: c[4] != 0,
            },
            MODS if c.len() == 16 => Mensaje::Mods {
                pulsados: u32_de(c, 0)?,
                fijados: u32_de(c, 4)?,
                bloqueados: u32_de(c, 8)?,
                grupo: u32_de(c, 12)?,
            },
            PUNTERO if c.len() == 8 => Mensaje::Puntero {
                x: u32_de(c, 0)?,
                y: u32_de(c, 4)?,
            },
            BOTON if c.len() == 5 => Mensaje::Boton {
                codigo: u32_de(c, 0)?,
                pulsado: c[4] != 0,
            },
            RUEDA if c.len() == 5 && c[0] <= 1 => Mensaje::Rueda {
                eje: c[0],
                valor: i32::from_be_bytes(c[1..5].try_into().ok()?),
            },
            LISTO if c.is_empty() => Mensaje::Listo,
            _ => return None,
        })
    }
}

/// Bytes as they come off the channel, cut into messages.
#[derive(Default)]
pub struct Lector {
    buf: Vec<u8>,
}

impl Lector {
    pub fn mete(&mut self, b: &[u8]) {
        self.buf.extend_from_slice(b);
    }

    /// The next whole message, `Ok(None)` until one is, `Err` for a stream
    /// that cannot be read on (too long, unknown, malformed): the end.
    pub fn saca(&mut self) -> Result<Option<Mensaje>, String> {
        if self.buf.len() < 5 {
            return Ok(None);
        }
        let n = u32::from_be_bytes(self.buf[1..5].try_into().unwrap()) as usize;
        if n > MAX_MENSAJE {
            return Err(format!("mensaje de {n} bytes"));
        }
        if self.buf.len() < 5 + n {
            return Ok(None);
        }
        let m = Mensaje::de(self.buf[0], &self.buf[5..5 + n])
            .ok_or_else(|| format!("mensaje {} no válido", self.buf[0]));
        self.buf.drain(..5 + n);
        m.map(Some)
    }
}

// ── frames ───────────────────────────────────────────────────────────────────

/// A rectangle, in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    fn union(self, o: Rect) -> Rect {
        let (x0, y0) = (self.x.min(o.x), self.y.min(o.y));
        let (x1, y1) = (
            (self.x + self.w).max(o.x + o.w),
            (self.y + self.h).max(o.y + o.h),
        );
        Rect {
            x: x0,
            y: y0,
            w: x1 - x0,
            h: y1 - y0,
        }
    }

    /// Clipped to `w × h`; `None` when nothing is left.
    pub fn dentro(self, w: u32, h: u32) -> Option<Rect> {
        let x1 = self.x.saturating_add(self.w).min(w);
        let y1 = self.y.saturating_add(self.h).min(h);
        (self.x < x1 && self.y < y1).then(|| Rect {
            x: self.x,
            y: self.y,
            w: x1 - self.x,
            h: y1 - self.y,
        })
    }
}

/// What changed between `antes` and `ahora` (both BGRA, `w × h`, rows of
/// `w * 4`), looked for only inside `danos` (the compositor's damage; the
/// whole frame when it gives none): squares of [`TESELA`] compared, the
/// changed ones joined along each row of squares, at most [`MAX_ZONAS`].
pub fn cambios(antes: &[u8], ahora: &[u8], w: u32, h: u32, danos: &[Rect]) -> Vec<Rect> {
    let todo = [Rect { x: 0, y: 0, w, h }];
    let danos: Vec<Rect> = if danos.is_empty() {
        todo.to_vec()
    } else {
        danos.iter().filter_map(|d| d.dentro(w, h)).collect()
    };
    let (tw, th) = (w.div_ceil(TESELA), h.div_ceil(TESELA));
    let mut marca = vec![false; (tw * th) as usize];
    for d in &danos {
        for ty in d.y / TESELA..(d.y + d.h).div_ceil(TESELA) {
            for tx in d.x / TESELA..(d.x + d.w).div_ceil(TESELA) {
                marca[(ty * tw + tx) as usize] = true;
            }
        }
    }
    let fila = w as usize * 4;
    let mut out: Vec<Rect> = Vec::new();
    for ty in 0..th {
        let mut corrida: Option<Rect> = None;
        for tx in 0..tw {
            let t = Rect {
                x: tx * TESELA,
                y: ty * TESELA,
                w: TESELA,
                h: TESELA,
            }
            .dentro(w, h)
            .unwrap();
            let cambia = marca[(ty * tw + tx) as usize]
                && (t.y..t.y + t.h).any(|y| {
                    let o = y as usize * fila + t.x as usize * 4;
                    let n = t.w as usize * 4;
                    antes.get(o..o + n) != ahora.get(o..o + n)
                });
            match (cambia, corrida) {
                (true, Some(c)) => corrida = Some(c.union(t)),
                (true, None) => corrida = Some(t),
                (false, Some(c)) => {
                    out.push(c);
                    corrida = None;
                }
                (false, None) => {}
            }
        }
        out.extend(corrida);
    }
    if out.len() > MAX_ZONAS {
        let u = out.iter().copied().reduce(Rect::union).unwrap();
        out = vec![u];
    }
    out
}

/// The pixels of `r` in `cuadro` (BGRA, rows of `w * 4`), compressed.
pub fn zona(cuadro: &[u8], w: u32, r: Rect) -> Mensaje {
    let fila = w as usize * 4;
    let mut px = Vec::with_capacity(r.w as usize * r.h as usize * 4);
    for y in r.y..r.y + r.h {
        let o = y as usize * fila + r.x as usize * 4;
        px.extend_from_slice(&cuadro[o..o + r.w as usize * 4]);
    }
    Mensaje::Zona {
        x: r.x,
        y: r.y,
        w: r.w,
        h: r.h,
        lz4: lz4_flex::compress_prepend_size(&px),
    }
}

/// Puts a [`Mensaje::Zona`] into `cuadro` (`w × h`); `Err` for one that does
/// not fit or does not decompress to its size.
pub fn aplica(
    cuadro: &mut [u8],
    w: u32,
    h: u32,
    x: u32,
    y: u32,
    zw: u32,
    zh: u32,
    lz4: &[u8],
) -> Result<(), String> {
    let r = Rect { x, y, w: zw, h: zh };
    if r.dentro(w, h) != Some(r) {
        return Err(format!("zona fuera de la pantalla: {zw}×{zh} en {x},{y}"));
    }
    let n = zw as usize * zh as usize * 4;
    let dice = lz4
        .get(..4)
        .map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize);
    if dice != Some(n) {
        return Err("zona de tamaño equivocado".into());
    }
    let px = lz4_flex::decompress_size_prepended(lz4).map_err(|e| format!("zona: {e}"))?;
    if px.len() != n {
        return Err("zona de tamaño equivocado".into());
    }
    let fila = w as usize * 4;
    for (k, f) in px.chunks_exact(zw as usize * 4).enumerate() {
        let o = (y as usize + k) * fila + x as usize * 4;
        cuadro[o..o + f.len()].copy_from_slice(f);
    }
    Ok(())
}

// ── where the screen is ──────────────────────────────────────────────────────

/// Where the desktops' runtime directories are.
pub const RUNTIME: &str = "/run/user";

/// The Wayland socket of the desktop on this machine: `wayland-N` under a
/// runtime directory in `base` (`/run/user`), root's (`0`) first, then the
/// lowest number. `None` on a machine without one (the minimal edition, or
/// nobody logged in to the desktop).
pub fn socket(base: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::FileTypeExt;
    let mut dirs: Vec<(u32, PathBuf)> = std::fs::read_dir(base)
        .ok()?
        .flatten()
        .filter_map(|e| Some((e.file_name().to_str()?.parse::<u32>().ok()?, e.path())))
        .collect();
    dirs.sort();
    for (_, d) in dirs {
        let mut socks: Vec<(u32, PathBuf)> = std::fs::read_dir(&d)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_socket()))
            .filter_map(|e| {
                Some((
                    e.file_name()
                        .to_str()?
                        .strip_prefix("wayland-")?
                        .parse::<u32>()
                        .ok()?,
                    e.path(),
                ))
            })
            .collect();
        socks.sort();
        if let Some((_, s)) = socks.into_iter().next() {
            return Some(s);
        }
    }
    None
}

#[cfg(test)]
#[path = "pantalla_tests.rs"]
pub(crate) mod tests;
