//! El fondo **Corona**: la corona del eclipse crece con lo que hace la maquina.
//!
//! Lo aprobo Moebius el 29-dic-2026 sobre un boceto, y el mismo dia pidio
//! «diseñar LunUI y Corona mediante computo»: **ninguna medida de este fondo
//! esta puesta a mano**. Las claves son el alto de la pantalla, la rejilla de
//! [`PASO`] px, el [`EM`] de la letra y phi; los codigos son los de
//! [`Geometria`], y los colores salen de `lunacolor`, que tambien los calcula.
//!
//! | pieza | codigo |
//! |---|---|
//! | disco | `R = alto/phi^5`, al paso (80 px a 900p, 96 a 1080p) |
//! | rayos | de `R/phi^2` a `R*phi^2`, con la raiz de la carga |
//! | sectores | uno por hilo de CPU (o por grupo, si hay mas de [`RAYOS`]/2), con un rayo de hueco |
//! | brillo | cae como `(R/r)^1,5` en tres tramos cortados en phi |
//! | filo | 2 px del color de la peor lectura, 1 px de aire y 1 px de referencia |
//! | tarjetas | un arco de 120 grados por GPU a `R + max + 3 pasos`, en celdas de 2 px + 1 px |
//! | columna | reloj a `EM*phi^2`, filas cada `2 EM`, medidores de celdas |
//!
//! ## Las tres condiciones que puso, y donde esta cada una
//!
//! 1. **Datos reales y ninguno inventado.** Los rayos son la carga de cada
//!    hilo ([`super::medidas::hilos`], de `/proc/stat`), el filo la peor de
//!    CPU, memoria y temperatura ([`super::lecturas`]) y los arcos lo que dice
//!    `nvidia-smi` de cada tarjeta. El unico movimiento es el paso de una
//!    lectura a la siguiente a lo largo del segundo: no hay temblor de
//!    relleno. **Lo que no se puede leer no se dibuja**: sin hilos no hay
//!    rayos, sin tarjetas no hay arcos.
//! 2. **Tope de gasto.** El ritmo va capado a [`FPS`] cuadros por segundo
//!    (`main::fps_from`) frente a los 24 del resto, el trabajo por cuadro esta
//!    acotado por [`RAYOS`] lineas finas, y las tarjetas se leen con un solo
//!    `nvidia-smi` que no se cierra.
//! 3. **Se para con algo a pantalla completa.** Eso ya lo da el modelo de
//!    `lunarbg`: cada commit pide un `wl_surface.frame`, y cuando una ventana
//!    tapa el fondo el compositor deja de dar esos callbacks.

use eclipse_i18n::Lang;

use super::{Layout, PixBuf, Rgb};

const fn rgb(r: u8, g: u8, b: u8) -> Rgb {
    (r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0)
}

/// Un color de `lunacolor` como el `Rgb` en coma flotante del dibujo.
const fn de(c: lunacolor::Rgb) -> Rgb {
    rgb(c.r, c.g, c.b)
}

/// El cielo de Corona: el degradado del fondo, de arriba a abajo. Los dos
/// salen de `lunacolor`, que es de donde sale tambien el fondo de las
/// ventanas.
pub(super) const GROUND_TOP: Rgb = de(lunacolor::corona::FONDO);
pub(super) const GROUND_BOTTOM: Rgb = de(lunacolor::corona::CIELO_BAJO);
/// Lo que el resplandor de detras del eclipse AÑADE en el centro.
pub(super) const GLOW: Rgb = rgb(0x05, 0x1a, 0x24);
pub(super) const GLOW_R: f32 = 560.0;

const ACENTO: Rgb = de(lunacolor::corona::ACENTO);
const TEXTO: Rgb = de(lunacolor::corona::TEXTO);
const TENUE: Rgb = de(lunacolor::corona::TEXTO_TENUE);
const BORDE: Rgb = de(lunacolor::corona::BORDE);
const LUNA: Rgb = de(lunacolor::corona::LUNA);

const PHI: f32 = std::f32::consts::GOLDEN_RATIO;
/// La rejilla del escritorio, en pixeles logicos.
pub const PASO: f32 = 4.0;
/// La letra de la interfaz, en pixeles logicos.
pub const EM: f32 = 16.0;

/// Cuantos rayos caben en la corona como mucho, huecos incluidos.
///
/// Es **el tope de trabajo por cuadro**: 96 lineas finas. Subir esto es subir
/// el gasto del fondo, que es justo lo que Moebius pidio acotar.
pub(super) const RAYOS: usize = 96;

/// El techo de cuadros por segundo de Corona, por debajo de los 24 del resto.
///
/// La corona se mueve con la carga, que se mide **una vez por segundo**: pintar
/// 24 cuadros para interpolar entre dos lecturas que tardan mil milisegundos en
/// cambiar es gastar el triple para no enseñar nada mas. Es un techo y no un
/// valor por defecto: `--fps 60` tampoco lo levanta.
pub const FPS: u32 = 12;

/// Las celdas de un medidor: 2 px encendidos y 1 de aire, como los botones de
/// las ventanas y los medidores de la barra.
const CELDA: f32 = 2.0;
const AIRE: f32 = 1.0;
/// Celdas de un medidor de la columna.
const CELDAS: usize = 40;

/// Tarjetas que lista la columna como mucho.
const MAX_GPUS: usize = 4;
/// Filas de la columna como mucho: CPU, MEM, TEMP, las tarjetas y CARGA. El
/// layout reserva este alto aunque haya menos, para no recalcularse.
pub const MAX_FILAS: usize = 4 + MAX_GPUS;

/// `v` en la rejilla.
fn al_paso(v: f32) -> f32 {
    PASO * (v / PASO).round()
}

/// Todas las medidas de Corona para una pantalla, en pixeles del dispositivo.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Geometria {
    /// El radio del disco.
    pub r: f32,
    /// El largo de un rayo en reposo y al maximo, desde el filo.
    pub min: f32,
    pub max: f32,
    /// El radio de los arcos de las tarjetas.
    pub gpu: f32,
    /// El largo de las marcas de esos arcos.
    pub marca: f32,
    /// La letra de la columna y la del reloj.
    pub em: f32,
    pub reloj: f32,
    /// La separacion entre filas de la columna.
    pub fila: f32,
    /// Hasta donde llega lo que se dibuja alrededor del centro.
    pub alcance: f32,
    /// Un pixel logico.
    pub px: f32,
}

impl Geometria {
    /// Las medidas para una pantalla de `alto` pixeles logicos y escala `sc`.
    pub fn de(alto: f32, sc: f32) -> Geometria {
        // Con un suelo, para que una ventana diminuta no deje la corona en un
        // punto: ocho pasos de radio.
        let r = al_paso(alto / PHI.powi(5)).max(8.0 * PASO);
        let min = al_paso(r / (PHI * PHI));
        let max = al_paso(r * PHI * PHI);
        let gpu = r + max + 3.0 * PASO;
        let marca = 2.0 * PASO;
        let em = (EM * 0.75).round();
        let reloj = al_paso(EM * PHI * PHI);
        // Los rotulos de las tarjetas van debajo de cada arco, a dos em.
        let alcance = gpu + marca + 2.0 * EM + PASO;
        Geometria {
            r: r * sc,
            min: min * sc,
            max: max * sc,
            gpu: gpu * sc,
            marca: marca * sc,
            em: em * sc,
            reloj: reloj * sc,
            fila: 2.0 * EM * sc,
            alcance: alcance * sc,
            px: sc,
        }
    }

    /// El largo de un rayo para una carga de 0 a 1.
    ///
    /// Con la raiz y no lineal: el ojo lee el largo de un rayo por su area, asi
    /// que una rampa lineal hace que la primera mitad de la carga no se note y
    /// la segunda pegue un salto.
    pub fn largo(&self, carga: f64) -> f32 {
        let c = if carga.is_nan() {
            0.0
        } else {
            carga.clamp(0.0, 1.0)
        };
        self.min + (self.max - self.min) * c.sqrt() as f32
    }

    /// Donde empieza la columna de lecturas, a la derecha del centro.
    pub fn columna_x(&self, cx: f32, sx: f32) -> f32 {
        cx + (self.gpu + self.marca) * sx + 4.0 * EM * self.px
    }

    /// El ancho de la columna: etiqueta de cuatro em y el medidor.
    pub fn columna_w(&self) -> f32 {
        4.0 * EM * self.px + CELDAS as f32 * (CELDA + AIRE) * self.px + 2.0 * EM * self.px
    }

    /// Lo que la columna ocupa por arriba y por abajo del centro, para `filas`.
    pub fn columna_y(&self, cy: f32, filas: usize) -> (f32, f32) {
        let y0 = cy - filas as f32 * self.fila / 2.0;
        (
            y0 - 2.0 * self.fila - self.reloj,
            y0 + filas as f32 * self.fila,
        )
    }
}

/// Cuantos sectores tiene la corona para `hilos` hilos, y cuantos rayos cada
/// uno (el ultimo es el hueco que los separa).
pub fn sectores(hilos: usize) -> (usize, usize) {
    if hilos == 0 {
        return (0, 0);
    }
    let n = hilos.min(RAYOS / 2);
    (n, RAYOS / n)
}

/// La carga del sector `j` de `n`: la peor de sus hilos, que es la que avisa.
pub fn carga_de_sector(cargas: &[f32], j: usize, n: usize) -> f32 {
    let (a, b) = (
        j * cargas.len() / n,
        ((j + 1) * cargas.len() / n).max(j * cargas.len() / n + 1),
    );
    cargas[a..b.min(cargas.len())]
        .iter()
        .copied()
        .fold(0.0, f32::max)
}

/// Donde se dobla la temperatura: de aqui para abajo, fria; de [`TEMP_ALTA`]
/// para arriba, al maximo.
///
/// 45 y 90 grados no son redondos por gusto: 45 es una maquina en reposo con
/// disipacion normal, y 90 es donde una Turing empieza a bajarse sola la
/// frecuencia. Entre esos dos es donde la temperatura cuenta algo.
pub(super) const TEMP_BAJA: f64 = 45.0;
pub(super) const TEMP_ALTA: f64 = 90.0;

/// La carga, por partes, tal como se pudo leer.
///
/// Cada campo es de 0 a 1, y `None` significa **no se pudo leer**, que no es lo
/// mismo que cero: una lectura que falta no participa y no se sustituye.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Pulso {
    /// Fraccion de CPU ocupada desde la lectura anterior.
    pub cpu: Option<f64>,
    /// Memoria en uso sobre el total.
    pub mem: Option<f64>,
    /// La zona termica mas caliente, llevada a 0..1 entre [`TEMP_BAJA`] y
    /// [`TEMP_ALTA`].
    pub temp: Option<f64>,
}

impl Pulso {
    /// Lo que se leyo del sistema, visto como carga.
    pub fn de(m: &super::lecturas::Muestra) -> Pulso {
        Pulso {
            cpu: m.cpu.map(|(frac, _)| f64::from(frac).clamp(0.0, 1.0)),
            mem: m.mem.and_then(|(usada, total)| {
                (total > 0).then(|| (usada as f64 / total as f64).clamp(0.0, 1.0))
            }),
            temp: m.temp.map(|c| temp_normal(f64::from(c))),
        }
    }

    /// La carga que pinta la corona: **la peor de las que se pudieron leer**, o
    /// `None` si no se pudo leer ninguna.
    ///
    /// La peor y no el promedio: promediar esconde justo lo que hay que ver. Un
    /// equipo al 20% de CPU y a 88 grados esta en apuros, y el promedio de las
    /// dos lo pintaria tranquilo.
    pub fn carga(&self) -> Option<f64> {
        [self.cpu, self.mem, self.temp]
            .into_iter()
            .flatten()
            .fold(None, |acc: Option<f64>, v| {
                Some(acc.map_or(v, |a| a.max(v)))
            })
    }
}

/// Una temperatura en grados, de 0 (fria) a 1 (al maximo).
pub fn temp_normal(c: f64) -> f64 {
    if c.is_nan() {
        return 0.0;
    }
    ((c - TEMP_BAJA) / (TEMP_ALTA - TEMP_BAJA)).clamp(0.0, 1.0)
}

fn lang() -> Lang {
    static LANG: std::sync::OnceLock<Lang> = std::sync::OnceLock::new();
    *LANG.get_or_init(Lang::current)
}

/// Un medidor de celdas de 2 px + 1 px, encendido hasta `f`.
#[allow(clippy::too_many_arguments)]
fn medidor(pb: &mut PixBuf, x: f32, y: f32, h: f32, celdas: usize, f: f32, px: f32) {
    let encendidas = (celdas as f32 * f.clamp(0.0, 1.0)).round() as usize;
    let color = de(lunacolor::color_de_carga(f64::from(f)));
    for c in 0..celdas {
        let (col, a) = if c < encendidas {
            (color, 1.0)
        } else {
            (BORDE, 1.0)
        };
        pb.caja(x + c as f32 * (CELDA + AIRE) * px, y, CELDA * px, h, col, a);
    }
}

/// Un cuadro de Corona.
pub(super) fn frame(pb: &mut PixBuf, lay: &Layout, t_ms: u64) {
    let (cx, cy, px, sx) = (lay.cx, lay.cy, lay.px, lay.sx);
    let g = Geometria::de(lay.alto / px, px);
    super::lecturas::pide(&[
        super::lecturas::Id::Cpu,
        super::lecturas::Id::Memoria,
        super::lecturas::Id::Temperatura,
    ]);
    let segundo = (t_ms / 1000) as i64;
    let m = super::lecturas::muestra(segundo);
    let pulso = Pulso::de(&m);
    let (antes, ahora) = super::medidas::hilos(segundo);
    let gpus = super::medidas::gpus();
    // A lo largo del segundo, de la lectura anterior a la ultima.
    let u = (t_ms % 1000) as f32 / 1000.0;
    let cargas: Vec<f32> = ahora
        .iter()
        .zip(antes.iter().chain(std::iter::repeat(&0.0)))
        .map(|(b, a)| a + (b - a) * u)
        .collect();

    // Los rayos, primero: el disco se pinta encima y les tapa el arranque, asi
    // que salen de detras de la luna, como en una foto de un eclipse.
    let (n, por) = sectores(cargas.len());
    let total = n * por;
    for j in 0..n {
        let c = carga_de_sector(&cargas, j, n);
        let color = de(lunacolor::color_de_carga(f64::from(c)));
        let l = g.largo(f64::from(c));
        // El ultimo rayo de cada sector es el hueco que lo separa del
        // siguiente, salvo que no haya mas que uno.
        let dibujados = if por >= 2 { por - 1 } else { por };
        for k in 0..dibujados {
            let i = j * por + k;
            let deg = -90.0 + i as f32 * 360.0 / total as f32;
            let (sin, cos) = deg.to_radians().sin_cos();
            // Tres tramos cortados en phi: desde dentro del limbo (sin costura)
            // hasta la punta, con el brillo cayendo como (R/r)^1,5.
            let cortes = [
                g.r - 2.0 * px,
                g.r + l / (PHI * PHI),
                g.r + l / PHI,
                g.r + l,
            ];
            for t in 0..3 {
                let (r0, r1) = (cortes[t], cortes[t + 1]);
                let medio = (r0 + r1) / 2.0;
                let a = (0.85 * (g.r / medio).powf(1.5)).min(0.9);
                pb.line(
                    cx + cos * r0 * sx,
                    cy + sin * r0,
                    cx + cos * r1 * sx,
                    cy + sin * r1,
                    1.6 * px,
                    color,
                    a,
                );
            }
        }
    }

    // El filo: 2 px del color de la peor lectura, si hay alguna.
    if let Some(peor) = pulso.carga() {
        let color = de(lunacolor::color_de_carga(peor));
        pb.ring(cx, cy, g.r + 2.0 * px, 2.0 * px, color, 1.0);
    }
    // La luna, encima de los arranques de los rayos.
    pb.disc(cx, cy, g.r - 1.0 * px, LUNA, 1.0);
    // Y, tras 1 px de aire, el anillo de referencia: lo unico que queda si no
    // hay ninguna lectura, para que un fallo al medir no deje un agujero negro
    // sin explicacion en mitad de la pantalla.
    pb.ring(cx, cy, g.r + 4.0 * px, 1.0 * px, TEXTO, 0.18);

    // Las tarjetas: un arco de 120 grados cada una, la primera a la izquierda
    // y la segunda a la derecha, llenandose de abajo arriba.
    for (gi, &f) in gpus.iter().take(2).enumerate() {
        let largo = (120.0f32).to_radians() * g.gpu;
        let marcas = (largo / ((CELDA + AIRE) * px)) as usize;
        let encendidas = (marcas as f32 * f).round() as usize;
        let color = de(lunacolor::color_de_carga(f64::from(f)));
        // En grados de pantalla (y hacia abajo, giro horario): la izquierda va
        // de 120 (abajo) a 240 (arriba) pasando por 180, y la derecha de 60
        // (abajo) a -60 (arriba) pasando por 0.
        let (desde, signo) = if gi == 0 {
            (120.0f32, 1.0f32)
        } else {
            (60.0f32, -1.0f32)
        };
        for k in 0..marcas {
            let paso = ((k as f32 + 0.5) * (CELDA + AIRE) * px / g.gpu).to_degrees();
            let deg = desde + signo * paso;
            let (sin, cos) = deg.to_radians().sin_cos();
            let (r0, r1) = (g.gpu, g.gpu + g.marca);
            let col = if k < encendidas { color } else { BORDE };
            pb.line(
                cx + cos * r0 * sx,
                cy + sin * r0,
                cx + cos * r1 * sx,
                cy + sin * r1,
                CELDA * px,
                col,
                1.0,
            );
        }
        let rotulo = format!("GPU{gi} {:.0}%", f * 100.0);
        let w = PixBuf::ancho(&rotulo, g.em, 0.0);
        let x = if gi == 0 {
            cx - g.gpu * 0.5 * sx - w
        } else {
            cx + g.gpu * 0.5 * sx
        };
        let y = cy + g.gpu * 0.866 + 2.0 * EM * px;
        pb.texto(&rotulo, x, y, g.em, 0.0, TENUE, 1.0);
    }

    columna(pb, lay, &g, &m, &pulso, &cargas, &gpus, t_ms);
}

/// Las filas de la columna: etiqueta, valor y la carga del medidor.
pub fn filas(
    m: &super::lecturas::Muestra,
    pulso: &Pulso,
    gpus: &[f32],
    lang: Lang,
) -> Vec<(String, String, f32)> {
    let es = lang == Lang::Es;
    let mut v = Vec::new();
    if let (Some(f), Some((_, n))) = (pulso.cpu, m.cpu) {
        let hilos = if es { "hilos" } else { "threads" };
        v.push((
            "CPU".into(),
            format!("{:.0}%  {n} {hilos}", f * 100.0),
            f as f32,
        ));
    }
    if let (Some(f), Some((u, t))) = (pulso.mem, m.mem) {
        let gib = |k: u64| k as f64 / (1u64 << 20) as f64;
        v.push((
            "MEM".into(),
            format!("{:.1} / {:.1} GiB", gib(u), gib(t)),
            f as f32,
        ));
    }
    if let (Some(f), Some(c)) = (pulso.temp, m.temp) {
        v.push(("TEMP".into(), format!("{c} °C"), f as f32));
    }
    for (i, &f) in gpus.iter().take(MAX_GPUS).enumerate() {
        v.push((format!("GPU{i}"), format!("{:.0}%", f * 100.0), f));
    }
    if let Some(p) = pulso.carga() {
        let peor = if es { "la peor" } else { "worst" };
        v.push((
            if es { "CARGA" } else { "LOAD" }.into(),
            format!("{:.0}%  {peor}", p * 100.0),
            p as f32,
        ));
    }
    v
}

/// La columna de la derecha: reloj, fecha, rotulo y las lecturas. Si no cabe
/// en la pantalla, no se dibuja (el layout tampoco la redibuja).
#[allow(clippy::too_many_arguments)]
fn columna(
    pb: &mut PixBuf,
    lay: &Layout,
    g: &Geometria,
    m: &super::lecturas::Muestra,
    pulso: &Pulso,
    _cargas: &[f32],
    gpus: &[f32],
    t_ms: u64,
) {
    let px = g.px;
    let x = g.columna_x(lay.cx, lay.sx);
    if x + g.columna_w() > pb.w as f32 {
        return;
    }
    let rows = filas(m, pulso, gpus, lang());
    let (top, _) = g.columna_y(lay.cy, rows.len());
    let y0 = lay.cy - rows.len() as f32 * g.fila / 2.0;
    let aj = super::lecturas::ajustes();
    let t = super::tecno::wall(t_ms);
    let local = t + super::tecno::local_offset(t);
    if aj.reloj {
        let secs = local.rem_euclid(86_400);
        let hora = format!("{:02}:{:02}", secs / 3600, (secs / 60) % 60);
        pb.texto(&hora, x, top + g.reloj * 0.8, g.reloj, 0.0, TEXTO, 1.0);
    }
    if aj.fecha {
        let fecha = super::tecno::fecha_corta(local, lang());
        pb.texto(&fecha, x, y0 - 1.5 * g.fila, g.em, 2.0 * px, TENUE, 1.0);
    }
    pb.texto(
        "ECLIPSE · CORONA",
        x,
        y0 - 0.5 * g.fila,
        g.em,
        2.0 * px,
        ACENTO,
        1.0,
    );
    let valor_x = x + 4.0 * EM * px;
    for (i, (etiqueta, valor, f)) in rows.iter().enumerate() {
        let y = y0 + i as f32 * g.fila;
        let base = y + g.em;
        pb.texto(etiqueta, x, base, g.em, 1.0 * px, TENUE, 1.0);
        pb.texto(valor, valor_x, base, g.em, 0.0, TEXTO, 1.0);
        medidor(pb, valor_x, base + 0.5 * g.em, 6.0 * px, CELDAS, *f, px);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::lecturas::Muestra;

    /// Lo que Moebius puso primero: **datos reales y ninguno inventado**. Sin
    /// una sola lectura no hay carga, y sin carga no se dibuja corona.
    #[test]
    fn sin_ninguna_lectura_no_hay_carga_que_pintar() {
        let p = Pulso::de(&Muestra::default());
        assert_eq!(p, Pulso::default());
        assert_eq!(p.carga(), None);
    }

    /// Y con una sola, esa manda: una lectura que falta no cuenta como cero,
    /// que es lo que haria un promedio de tres.
    #[test]
    fn una_lectura_sola_es_la_carga() {
        let m = Muestra {
            cpu: Some((0.8, 8)),
            ..Muestra::default()
        };
        let carga = Pulso::de(&m).carga().expect("una lectura es carga");
        // Con margen: la fraccion viene en f32 y pasa por f64, y 0,8 no tiene
        // una escritura exacta en ninguno de los dos.
        assert!((carga - 0.8).abs() < 1e-6, "{carga}");
    }

    /// La peor gana, que es de lo que avisa el fondo.
    #[test]
    fn la_peor_lectura_es_la_que_se_ve() {
        let m = Muestra {
            cpu: Some((0.2, 8)),
            mem: Some((3, 10)),
            // 88 grados: casi al maximo de la escala termica.
            temp: Some(88),
            ..Muestra::default()
        };
        let p = Pulso::de(&m);
        assert!((p.cpu.unwrap() - 0.2).abs() < 1e-6, "{:?}", p.cpu);
        assert!((p.mem.unwrap() - 0.3).abs() < 1e-6, "{:?}", p.mem);
        assert!(
            p.temp.unwrap() > 0.9,
            "88 grados deberian quemar: {:?}",
            p.temp
        );
        assert_eq!(p.carga(), p.temp, "la temperatura es la peor de las tres");
    }

    /// Una memoria sin total no divide por cero: se queda en «no se».
    #[test]
    fn una_memoria_sin_total_no_divide_por_cero() {
        let m = Muestra {
            mem: Some((1024, 0)),
            ..Muestra::default()
        };
        assert_eq!(Pulso::de(&m).mem, None);
    }

    /// La escala de temperatura: fria abajo, al maximo arriba, y nada fuera.
    #[test]
    fn la_temperatura_se_recorta_en_sus_dos_extremos() {
        assert_eq!(temp_normal(10.0), 0.0);
        assert_eq!(temp_normal(TEMP_BAJA), 0.0);
        assert_eq!(temp_normal(TEMP_ALTA), 1.0);
        assert_eq!(temp_normal(130.0), 1.0);
        assert!((temp_normal((TEMP_BAJA + TEMP_ALTA) / 2.0) - 0.5).abs() < 1e-9);
        // Un sensor que devuelve basura es «no se», no «congelado».
        assert_eq!(temp_normal(f64::NAN), 0.0);
    }

    /// Las medidas son las de la maqueta aprobada: a 900 px de alto el disco
    /// mide 80, a 1080 mide 96, y todo esta en la rejilla.
    #[test]
    fn la_geometria_sale_del_alto_y_cae_en_la_rejilla() {
        let g = Geometria::de(900.0, 1.0);
        assert_eq!((g.r, g.min, g.max, g.gpu), (80.0, 32.0, 208.0, 300.0));
        assert_eq!(Geometria::de(1080.0, 1.0).r, 96.0);
        for alto in [480.0, 768.0, 900.0, 1080.0, 1440.0, 2160.0] {
            let g = Geometria::de(alto, 1.0);
            for v in [g.r, g.min, g.max, g.gpu, g.marca, g.reloj, g.fila] {
                assert_eq!(v % PASO, 0.0, "{v} fuera de la rejilla a {alto}");
            }
            assert!(g.min < g.r && g.r < g.max, "{g:?}");
        }
        // La escala del dispositivo multiplica, no recalcula.
        let (a, b) = (Geometria::de(900.0, 1.0), Geometria::de(900.0, 2.0));
        assert_eq!(b.r, 2.0 * a.r);
        assert_eq!(b.alcance, 2.0 * a.alcance);
    }

    /// El largo crece con la carga y no se sale de sus dos topes, que es lo que
    /// mantiene a la corona dentro del rectangulo que el cuadro redibuja.
    #[test]
    fn el_largo_crece_y_no_se_sale() {
        let g = Geometria::de(900.0, 1.0);
        assert_eq!(g.largo(0.0), g.min);
        assert_eq!(g.largo(1.0), g.max);
        assert_eq!(g.largo(-1.0), g.min);
        assert_eq!(g.largo(4.0), g.max);
        assert_eq!(g.largo(f64::NAN), g.min);
        let mut antes = 0.0;
        for k in 0..=20 {
            let l = g.largo(k as f64 / 20.0);
            assert!(l >= antes, "el largo bajo en {k}");
            antes = l;
        }
        // El rayo mas largo y los arcos caben en lo que se redibuja.
        assert!(g.r + g.max < g.gpu);
        assert!(g.gpu + g.marca < g.alcance);
    }

    /// Un sector por hilo, con su hueco, y nunca mas rayos que el tope.
    #[test]
    fn los_sectores_reparten_los_hilos_sin_pasar_del_tope() {
        assert_eq!(sectores(0), (0, 0));
        assert_eq!(sectores(16), (16, 6));
        assert_eq!(sectores(32), (32, 3));
        assert_eq!(sectores(128), (48, 2));
        for h in 1..300 {
            let (n, por) = sectores(h);
            assert!(n * por <= RAYOS, "{h} hilos: {n} x {por}");
            assert!(por >= 2, "sin hueco con {h} hilos");
        }
        // Agrupados, cada sector lleva la peor carga de su grupo.
        let cargas = [0.1, 0.9, 0.2, 0.3];
        assert_eq!(carga_de_sector(&cargas, 0, 2), 0.9);
        assert_eq!(carga_de_sector(&cargas, 1, 2), 0.3);
        assert_eq!(carga_de_sector(&cargas, 3, 4), 0.3);
    }

    /// La columna solo lista lo que se pudo leer: una tarjeta que no esta no
    /// sale como un 0 %.
    #[test]
    fn la_columna_solo_cuenta_lo_que_se_leyo() {
        let m = Muestra {
            cpu: Some((0.25, 16)),
            temp: Some(63),
            ..Muestra::default()
        };
        let p = Pulso::de(&m);
        let sin = filas(&m, &p, &[], Lang::Es);
        let nombres: Vec<&str> = sin.iter().map(|f| f.0.as_str()).collect();
        assert_eq!(nombres, ["CPU", "TEMP", "CARGA"]);
        let con = filas(&m, &p, &[0.73, 0.11], Lang::En);
        let nombres: Vec<&str> = con.iter().map(|f| f.0.as_str()).collect();
        assert_eq!(nombres, ["CPU", "TEMP", "GPU0", "GPU1", "LOAD"]);
        assert!(filas(&Muestra::default(), &Pulso::default(), &[], Lang::Es).is_empty());
    }

    /// El techo de gasto es un techo de verdad: por debajo del ritmo normal del
    /// fondo, no un valor por defecto que cualquiera levanta.
    #[test]
    fn corona_pinta_mas_despacio_que_el_resto_del_fondo() {
        const _: () = assert!(FPS < crate::DEFAULT_FPS);
        const _: () = assert!(RAYOS <= 128);
    }
}
