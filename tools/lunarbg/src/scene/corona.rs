//! El fondo **Corona**: la corona del eclipse crece con lo que hace la maquina.
//!
//! Lo aprobo Moebius el 29-dic-2026 sobre un boceto. `tecno` pinta una cara de
//! instrumentos que lee la hora; Corona lee **el computo del equipo**: el mismo
//! eclipse, con una corona de rayos alrededor del limbo cuyo largo, cuyo
//! temblor y cuyo color salen de la carga de verdad. En reposo es fina y cian;
//! trabajando, ambar; al maximo, roja y agitada.
//!
//! ## Las tres condiciones que puso, y donde esta cada una
//!
//! 1. **Datos reales y ninguno inventado.** Los numeros salen de
//!    [`super::lecturas`], que lee `/proc` y `/sys` una vez por segundo -- los
//!    mismos que ya muestra la columna de `tecno`. **Si no se puede leer
//!    ninguno, la corona no se dibuja**: no hay animacion de relleno que finja
//!    una carga que nadie midio, y un eclipse sin corona se entiende solo.
//! 2. **Tope de gasto.** Dos topes, porque el fondo de un escritorio no puede
//!    comerse la maquina que dice estar midiendo: el ritmo va capado a
//!    [`FPS`] cuadros por segundo (`main::fps_from`) frente a los 24 del resto,
//!    y el trabajo por cuadro esta acotado por [`RAYOS`] rayos, que son unas
//!    pocas decenas de lineas finas, no un barrido de la pantalla.
//! 3. **Se para con algo a pantalla completa.** Eso ya lo da el modelo de
//!    `lunarbg` y no hay que añadirlo: cada commit pide un `wl_surface.frame`,
//!    y cuando una ventana tapa el fondo el compositor deja de dar esos
//!    callbacks, con lo que el dibujo baja al latido de 1 Hz. La corona hereda
//!    esa propiedad por estar donde esta.
//!
//! ## De que carga se habla
//!
//! De la **peor de las que se pudieron leer**: CPU, temperatura y memoria. Un
//! equipo al 30% de CPU pero a 88 grados esta en apuros, y pintarlo tranquilo
//! seria mentir con datos verdaderos. Lo que no se pueda leer no participa, y
//! no se sustituye por nada.

use super::{Layout, PixBuf, Rgb};

const fn rgb(r: u8, g: u8, b: u8) -> Rgb {
    (r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0)
}

/// Un color de `lunacolor` como el `Rgb` en coma flotante del dibujo.
const fn de(c: lunacolor::Rgb) -> Rgb {
    rgb(c.r, c.g, c.b)
}

/// El cielo de Corona: el degradado del fondo, de arriba a abajo.
///
/// Arriba el cielo de la paleta y abajo un poco mas, para que el eclipse no
/// quede sobre un plano liso. Los dos salen de `lunacolor`, que es de donde
/// sale tambien el fondo de las ventanas: un escritorio en el que el fondo y
/// la barra no son del mismo negro se nota.
pub(super) const GROUND_TOP: Rgb = de(lunacolor::corona::FONDO);
pub(super) const GROUND_BOTTOM: Rgb = rgb(0x05, 0x0a, 0x12);
/// Lo que el resplandor de detras del eclipse AÑADE en el centro.
pub(super) const GLOW: Rgb = rgb(0x05, 0x1a, 0x24);
pub(super) const GLOW_R: f32 = 560.0;

const ACENTO: Rgb = de(lunacolor::corona::ACENTO);
/// La luna: mas oscura que el cielo, para que el eclipse se lea como un cuerpo.
const LUNA: Rgb = rgb(0x01, 0x03, 0x06);

/// El radio del disco, en las mismas unidades de diseño de 280 px que usan la
/// cara cosmica y la `tecno`, para que Corona escale igual que ellas.
const DISCO_R: f32 = 96.0;
/// Hasta donde llega un rayo en reposo y al maximo, desde el limbo.
const RAYO_MIN: f32 = 26.0;
const RAYO_MAX: f32 = 190.0;
/// Hasta donde tiene que redibujar el cuadro: el rayo mas largo y un margen.
pub(super) const REACH: f32 = DISCO_R + RAYO_MAX + 24.0;

/// Cuantos rayos tiene la corona.
///
/// Es **el tope de trabajo por cuadro**: 96 lineas finas y 96 cuentas de seno,
/// que es lo que cuesta menos de un barrido de una franja de la pantalla. Subir
/// esto es subir el gasto del fondo, que es justo lo que Moebius pidio acotar.
pub(super) const RAYOS: usize = 96;

/// El techo de cuadros por segundo de Corona, por debajo de los 24 del resto.
///
/// La corona se mueve con la carga, que se mide **una vez por segundo**: pintar
/// 24 cuadros para interpolar entre dos lecturas que tardan mil milisegundos en
/// cambiar es gastar el triple para no enseñar nada mas. Es un techo y no un
/// valor por defecto: `--fps 60` tampoco lo levanta.
pub const FPS: u32 = 12;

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

    /// Lo deprisa que tiembla la corona, de 0 a 1.
    ///
    /// La CPU y solo la CPU: es lo unico que cambia de un segundo al siguiente,
    /// y un temblor que siguiera a la memoria o a la temperatura se quedaria
    /// quieto durante minutos. Sin lectura de CPU, no tiembla.
    pub fn agitacion(&self) -> f64 {
        self.cpu.unwrap_or(0.0)
    }
}

/// Una temperatura en grados, de 0 (fria) a 1 (al maximo).
pub fn temp_normal(c: f64) -> f64 {
    if c.is_nan() {
        return 0.0;
    }
    ((c - TEMP_BAJA) / (TEMP_ALTA - TEMP_BAJA)).clamp(0.0, 1.0)
}

/// El largo de un rayo, en unidades de diseño, para una carga de 0 a 1.
///
/// Con la raiz y no lineal: el ojo lee el largo de un rayo por su area, asi que
/// una rampa lineal hace que la primera mitad de la carga no se note y la
/// segunda pegue un salto.
pub fn largo(carga: f64) -> f32 {
    let c = if carga.is_nan() {
        0.0
    } else {
        carga.clamp(0.0, 1.0)
    };
    RAYO_MIN + (RAYO_MAX - RAYO_MIN) * c.sqrt() as f32
}

/// Cuanto se desvia del largo medio el rayo `k` de [`RAYOS`] en el momento
/// `fase`, de 0,6 a 1,4 aproximadamente.
///
/// Tres senos de periodos primos entre si, que es lo barato que no se repite a
/// ojo: una corona cuyos rayos suben y bajan todos a la vez parece un corazon,
/// y una en la que cada rayo va por libre parece ruido. `agita` abre el abanico
/// con la carga: en reposo los rayos son casi iguales.
pub fn perfil(k: usize, fase: f32, agita: f32) -> f32 {
    let a = k as f32 * 0.37 + fase;
    let b = k as f32 * 1.13 - fase * 0.7;
    let c = k as f32 * 2.71 + fase * 1.9;
    let onda = (a.sin() * 0.5 + b.sin() * 0.3 + c.sin() * 0.2) * agita.clamp(0.0, 1.0);
    (1.0 + onda * 0.4).clamp(0.35, 1.6)
}

/// Un cuadro de Corona.
pub(super) fn frame(pb: &mut PixBuf, lay: &Layout, t_ms: u64) {
    let (cx, cy, s, px) = (lay.cx, lay.cy, lay.s, lay.px);
    // Lo que Corona necesita, aunque la columna de `tecno` lo tenga apagado:
    // es gratis despues de la primera vez y evita que un ajuste de OTRA cara
    // deje el fondo sin datos que contar.
    super::lecturas::pide(&[
        super::lecturas::Id::Cpu,
        super::lecturas::Id::Memoria,
        super::lecturas::Id::Temperatura,
    ]);
    let m = super::lecturas::muestra((t_ms / 1000) as i64);
    let pulso = Pulso::de(&m);

    // La corona, si hay algo que contar. Primero, porque el disco se pinta
    // encima y le tapa el arranque a los rayos: asi salen de detras de la luna
    // y no de su borde, que es como se ve en una foto de un eclipse.
    if let Some(carga) = pulso.carga() {
        let color = de(lunacolor::color_de_carga(carga));
        // El temblor avanza con la carga: en reposo casi quieto, al maximo
        // nervioso. En f64 y plegado al final, que es lo que mantiene el
        // movimiento suave despues de dias encendido (igual que la cara
        // cosmica).
        let vel = 0.0004 + 0.0022 * pulso.agitacion();
        let fase = ((t_ms as f64 * vel) % std::f64::consts::TAU) as f32;
        let agita = (0.25 + 0.75 * pulso.agitacion()) as f32;
        let base = DISCO_R * s;
        for k in 0..RAYOS {
            let deg = k as f32 * (360.0 / RAYOS as f32);
            let (sin, cos) = deg.to_radians().sin_cos();
            // Recortado a `RAYO_MAX` DESPUES del perfil: el perfil puede
            // estirar un rayo hasta 1,6 veces, y sin este tope el mas largo se
            // saldria del rectangulo que el cuadro redibuja y dejaria un
            // reguero fuera de el, que es el fallo mas feo de un fondo
            // animado. Ver `el_rayo_mas_largo_cabe_en_la_region`.
            let l = (largo(carga) * perfil(k, fase, agita)).min(RAYO_MAX) * s;
            // Desde DENTRO del limbo hacia fuera, para que no se vea la costura
            // entre el rayo y el disco.
            let (x0, y0) = (
                cx + cos * (base - 2.0 * px) * lay.sx,
                cy + sin * (base - 2.0 * px),
            );
            let (x1, y1) = (cx + cos * (base + l) * lay.sx, cy + sin * (base + l));
            // Tres tramos con menos alpha cada uno: un rayo de alpha constante
            // acaba en un corte recto, y una corona no tiene bordes.
            for (t0, t1, a) in [(0.0, 0.45, 0.30), (0.45, 0.75, 0.16), (0.75, 1.0, 0.07)] {
                let p = |t: f32| (x0 + (x1 - x0) * t, y0 + (y1 - y0) * t);
                let (ax, ay) = p(t0);
                let (bx, by) = p(t1);
                pb.line(ax, ay, bx, by, 1.6 * px, color, a);
            }
        }
        // El limbo: el filo encendido del disco, del color de la carga.
        pb.ring(cx, cy, base, 1.6 * px, color, 0.75);
    }

    // La luna, encima de los arranques de los rayos.
    pb.disc(cx, cy, DISCO_R * s - 1.0 * px, LUNA, 1.0);
    // Y un anillo tenue de referencia, que es lo unico que se ve cuando no hay
    // ninguna lectura: sin el, un fallo al medir dejaria un agujero negro sin
    // explicacion en mitad de la pantalla.
    pb.ring(cx, cy, DISCO_R * s, 1.0 * px, ACENTO, 0.18);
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
        assert_eq!(p.agitacion(), 0.0);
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
        // Y el temblor sigue a la CPU, no a la temperatura.
        assert!((p.agitacion() - 0.2).abs() < 1e-6, "{}", p.agitacion());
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

    /// El largo crece con la carga y no se sale de sus dos topes, que es lo que
    /// mantiene a la corona dentro del rectangulo que el cuadro redibuja.
    #[test]
    fn el_largo_crece_y_no_se_sale() {
        assert_eq!(largo(0.0), RAYO_MIN);
        assert_eq!(largo(1.0), RAYO_MAX);
        assert_eq!(largo(-1.0), RAYO_MIN);
        assert_eq!(largo(4.0), RAYO_MAX);
        assert_eq!(largo(f64::NAN), RAYO_MIN);
        let mut antes = 0.0;
        for k in 0..=20 {
            let l = largo(k as f64 / 20.0);
            assert!(l >= antes, "el largo bajo en {k}");
            antes = l;
        }
    }

    /// El rayo mas largo posible cabe en lo que el layout redibuja: si no, la
    /// corona dejaria restos fuera del rectangulo dañado, que es el fallo mas
    /// feo que puede tener un fondo animado.
    #[test]
    fn el_rayo_mas_largo_cabe_en_la_region() {
        // `frame` recorta el largo de cada rayo a RAYO_MAX despues del perfil,
        // asi que el mas largo posible es el disco mas ese tope.
        let maximo = DISCO_R + RAYO_MAX;
        assert!(
            maximo <= REACH + 1e-3,
            "un rayo de {maximo} no cabe en un alcance de {REACH}"
        );
    }

    /// El perfil no se dispara ni se anula, y en reposo deja la corona casi
    /// pareja: lo que distingue «el equipo esta quieto» de «no hay datos» es
    /// que la corona siga ahi, fina.
    #[test]
    fn el_perfil_queda_acotado_y_en_reposo_casi_no_abre() {
        for k in 0..RAYOS {
            for paso in 0..12 {
                let fase = paso as f32 * 0.5;
                let p = perfil(k, fase, 1.0);
                assert!((0.35..=1.6).contains(&p), "perfil {p} en {k}/{paso}");
                let quieto = perfil(k, fase, 0.0);
                assert!(
                    (quieto - 1.0).abs() < 1e-6,
                    "sin agitacion los rayos deberian ser iguales: {quieto}"
                );
            }
        }
    }

    /// El techo de gasto es un techo de verdad: por debajo del ritmo normal del
    /// fondo, no un valor por defecto que cualquiera levanta.
    #[test]
    fn corona_pinta_mas_despacio_que_el_resto_del_fondo() {
        // En tiempo de compilacion, que es cuando se sabe.
        const _: () = assert!(FPS < crate::DEFAULT_FPS);
        // Y el trabajo por cuadro esta acotado: unas pocas decenas de lineas.
        const _: () = assert!(RAYOS <= 128);
    }
}
