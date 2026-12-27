//! The numbers a scene shows — all of them taken by Helios, none by the model.
//!
//! A scene names a series; this is what fills it in. The split matters for the
//! one thing Helios is for: if the model could write the frame rate into the
//! scene, a "frame rate meter" would be a picture of a number, and the first
//! time it read 240 nobody could tell whether the machine was fast or the
//! model was optimistic. So the model draws the dial and Helios reads the
//! needle.
//!
//! Timing is `CLOCK_MONOTONIC` through [`Instant`], and the frame rate is the
//! average over the last second rather than the reciprocal of the last frame:
//! one long frame among sixty short ones is a stutter, not a drop to 12 FPS,
//! and a dial that swings to 12 on every scheduler hiccup is unreadable. The
//! per-frame cost is reported separately as `ms`, which is where a single long
//! frame does show.

use std::time::Instant;

use crate::helios::escena::{Lectura, Serie};

/// A ring of the last `n` samples of one series.
#[derive(Clone, Debug)]
pub struct Anillo {
    datos: Vec<f32>,
    /// Where the next sample goes.
    cabeza: usize,
    /// How many of `datos` have been written, up to its length.
    vistos: usize,
}

impl Anillo {
    pub fn new(n: usize) -> Anillo {
        Anillo {
            datos: vec![0.0; n.max(1)],
            cabeza: 0,
            vistos: 0,
        }
    }

    pub fn push(&mut self, v: f32) {
        let n = self.datos.len();
        self.datos[self.cabeza] = v;
        self.cabeza = (self.cabeza + 1) % n;
        self.vistos = (self.vistos + 1).min(n);
    }

    /// The samples, oldest first — the order a trace is drawn in.
    ///
    /// Before the ring has filled it returns only what has been written, so a
    /// graph that has just opened draws the three samples it has instead of
    /// 117 zeros and a cliff.
    pub fn serie(&self) -> Vec<f32> {
        let n = self.datos.len();
        if self.vistos < n {
            return self.datos[..self.vistos].to_vec();
        }
        let mut v = Vec::with_capacity(n);
        v.extend_from_slice(&self.datos[self.cabeza..]);
        v.extend_from_slice(&self.datos[..self.cabeza]);
        v
    }

    pub fn len(&self) -> usize {
        self.vistos
    }

    pub fn is_empty(&self) -> bool {
        self.vistos == 0
    }
}

/// What Helios knows about how the scene is running.
pub struct Medidas {
    abierta: Instant,
    ultimo: Instant,
    /// Seconds since the window opened, as of the frame being drawn.
    ///
    /// A field and not a reading of the clock, so every element of one frame
    /// is drawn at the SAME instant: a dial and the text under it that
    /// disagreed by half a millisecond would be a frame nobody could explain.
    /// It is also what `simular` writes, which is how `--dump` renders frame
    /// 37 of an animation with no window and no compositor.
    reloj: f32,
    /// Frames since the window of the average began.
    cuadros: u32,
    ventana: Instant,
    fps: f32,
    ms: f32,
    cpu: f32,
    mem: f32,
    /// One ring per series, as long as the longest graph asked for.
    anillos: Vec<(Serie, Anillo)>,
    /// `(busy, total)` of the previous /proc/stat read.
    stat_previo: Option<(u64, u64)>,
}

impl Medidas {
    /// `muestras` is how much history to keep, which the scene's longest
    /// graph decides.
    pub fn new(muestras: usize) -> Medidas {
        let ahora = Instant::now();
        Medidas {
            abierta: ahora,
            ultimo: ahora,
            reloj: 0.0,
            cuadros: 0,
            ventana: ahora,
            fps: 0.0,
            ms: 0.0,
            cpu: 0.0,
            mem: 0.0,
            anillos: Serie::ALL
                .iter()
                .map(|s| (*s, Anillo::new(muestras)))
                .collect(),
            stat_previo: None,
        }
    }

    /// Seconds since the window opened, which is what every animation is a
    /// function of. Fixed for the whole of one frame.
    pub fn t(&self) -> f32 {
        self.reloj
    }

    /// Call once per frame, before drawing it.
    ///
    /// `lee_maquina` says whether to go to /proc for CPU and memory. That is
    /// two file reads, which is nothing next to a frame but is still pointless
    /// sixty times a second for numbers that move once a second, so the caller
    /// passes `true` about once a second.
    pub fn cuadro(&mut self, lee_maquina: bool) {
        let ahora = Instant::now();
        let ms = (ahora - self.ultimo).as_secs_f32() * 1000.0;
        self.ultimo = ahora;
        self.cuadros += 1;
        let ventana = (ahora - self.ventana).as_secs_f32();
        let fps = if ventana >= 0.5 {
            let f = self.cuadros as f32 / ventana;
            self.cuadros = 0;
            self.ventana = ahora;
            Some(f)
        } else {
            None
        };
        let t = (ahora - self.abierta).as_secs_f32();
        self.muestrear(t, ms, fps, lee_maquina);
    }

    /// Fill in the measurements as if the scene had been running for
    /// `segundos` at `fps` frames a second, and leave the clock there.
    ///
    /// This is for `--dump`: a graph drawn with no history is a flat line, and
    /// a scene whose clock never moved shows frame zero of its animation
    /// whatever instant was asked for. Nothing on screen uses it.
    pub fn simular(&mut self, segundos: f32, fps: f32) {
        let fps = fps.max(1.0);
        let paso = 1.0 / fps;
        let n = ((segundos.max(0.0) * fps) as u32).min(100_000);
        for i in 0..=n {
            self.muestrear(i as f32 * paso, paso * 1000.0, Some(fps), false);
        }
    }

    /// One frame's worth of measurements, whatever supplied them.
    ///
    /// Visible to the crate so that the painter's tests can build a run that
    /// is not one steady rate -- `simular` only makes those, and a bar whose
    /// scale follows the highest reading has nothing to show on a flat one.
    pub(crate) fn muestrear(&mut self, t: f32, ms: f32, fps: Option<f32>, lee_maquina: bool) {
        self.reloj = t;
        self.ms = ms;
        if let Some(f) = fps {
            self.fps = f;
        }
        if lee_maquina {
            if let Some(c) = cpu_por_ciento(&mut self.stat_previo) {
                self.cpu = c;
            }
            if let Some(m) = mem_por_ciento() {
                self.mem = m;
            }
        }
        let (fps, ms, t, cpu, mem) = (self.fps, self.ms, self.reloj, self.cpu, self.mem);
        for (s, a) in self.anillos.iter_mut() {
            a.push(match s {
                Serie::Fps => fps,
                Serie::Ms => ms,
                Serie::T => t,
                Serie::Cpu => cpu,
                Serie::Mem => mem,
            });
        }
    }

    /// The current value of one series.
    pub fn valor(&self, s: Serie) -> f32 {
        match s {
            Serie::Fps => self.fps,
            Serie::Ms => self.ms,
            Serie::T => self.t(),
            Serie::Cpu => self.cpu,
            Serie::Mem => self.mem,
        }
    }

    /// The last `n` samples of one series, oldest first.
    pub fn historia(&self, s: Serie, n: usize) -> Vec<f32> {
        let Some((_, a)) = self.anillos.iter().find(|(k, _)| *k == s) else {
            return Vec::new();
        };
        let v = a.serie();
        if v.len() <= n {
            return v;
        }
        v[v.len() - n..].to_vec()
    }

    /// How a measurement is written in a scene's text: whole frames per
    /// second, one decimal for a millisecond count, because the difference
    /// between 16.7 ms and 17 ms is the whole question.
    pub fn escrito(&self, s: Serie) -> String {
        Medidas::formato(s, self.valor(s))
    }

    /// How a series is written, whichever of its readings it is.
    fn formato(s: Serie, v: f32) -> String {
        match s {
            Serie::Fps => format!("{v:.0}"),
            Serie::Ms => format!("{v:.1}"),
            Serie::T => format!("{v:.1}"),
            Serie::Cpu | Serie::Mem => format!("{v:.0}"),
        }
    }

    /// The highest or the lowest this series has read in the window kept.
    ///
    /// Over what was actually sampled, not over the ring's empty slots: a
    /// meter that has run for two seconds must not report a minimum of zero
    /// just because it has room for six hundred samples.
    pub fn extremo(&self, s: Serie, cual: Lectura) -> f32 {
        let v = self.historia(s, usize::MAX);
        let ahora = self.valor(s);
        let paso = |a: f32, b: f32| match cual {
            Lectura::Maximo => a.max(b),
            Lectura::Minimo => a.min(b),
            Lectura::Ahora => b,
        };
        v.iter().copied().fold(ahora, paso)
    }

    /// One reading of one series, as a scene writes it.
    pub fn escrito_de(&self, s: Serie, cual: Lectura) -> String {
        let v = match cual {
            Lectura::Ahora => self.valor(s),
            _ => self.extremo(s, cual),
        };
        Medidas::formato(s, v)
    }

    /// Replace every `{serie}`, `{serie_max}` and `{serie_min}` in a scene's
    /// text with its measurement.
    pub fn rellena(&self, s: &str) -> String {
        if !s.contains('{') {
            return s.to_string();
        }
        let mut out = s.to_string();
        for se in Serie::ALL {
            for (n, cual) in
                se.huecos()
                    .iter()
                    .zip([Lectura::Ahora, Lectura::Maximo, Lectura::Minimo])
            {
                let hueco = format!("{{{n}}}");
                if out.contains(&hueco) {
                    out = out.replace(&hueco, &self.escrito_de(*se, cual));
                }
            }
        }
        out
    }
}

/// This machine's CPU use since the previous call, from /proc/stat.
///
/// The first call has nothing to compare against and returns `None`, which is
/// why the dial reads 0 for its first second rather than reading the machine's
/// whole uptime average and then jumping.
pub fn cpu_por_ciento(previo: &mut Option<(u64, u64)>) -> Option<f32> {
    let s = std::fs::read_to_string("/proc/stat").ok()?;
    let linea = s.lines().next()?;
    let campos: Vec<u64> = linea
        .split_whitespace()
        .skip(1)
        .filter_map(|c| c.parse::<u64>().ok())
        .collect();
    if campos.len() < 4 {
        return None;
    }
    let total: u64 = campos.iter().sum();
    // user + nice + system + irq + softirq + steal, i.e. everything but idle
    // and iowait, which are fields 3 and 4.
    let ocioso = campos[3] + campos.get(4).copied().unwrap_or(0);
    let ocupado = total.saturating_sub(ocioso);
    let anterior = previo.replace((ocupado, total));
    let (o0, t0) = anterior?;
    let dt = total.saturating_sub(t0);
    if dt == 0 {
        return None;
    }
    Some((ocupado.saturating_sub(o0) as f32 / dt as f32 * 100.0).clamp(0.0, 100.0))
}

/// This machine's memory use, from /proc/meminfo.
pub fn mem_por_ciento() -> Option<f32> {
    let s = std::fs::read_to_string("/proc/meminfo").ok()?;
    let mut total = 0u64;
    let mut disp = 0u64;
    for l in s.lines() {
        let (clave, resto) = l.split_once(':')?;
        let kb = resto.split_whitespace().next()?.parse::<u64>().ok();
        match clave {
            "MemTotal" => total = kb?,
            "MemAvailable" => disp = kb?,
            _ => continue,
        }
        if total != 0 && disp != 0 {
            break;
        }
    }
    if total == 0 {
        return None;
    }
    Some(((total.saturating_sub(disp)) as f32 / total as f32 * 100.0).clamp(0.0, 100.0))
}

#[cfg(test)]
#[path = "medidas_tests.rs"]
mod tests;
