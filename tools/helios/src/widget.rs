//! **Una escena anclada al escritorio.**
//!
//! Lo pidio Moebius el 28-dic, en su lista: «anclar un reloj o un medidor de
//! CPU al fondo». Un widget es la misma escena de siempre -- el mismo JSON, el
//! mismo pintor, el mismo estado -- puesta en una CAPA del escritorio en vez de
//! en una ventana: sin barra de titulo, sin entrar en el Alt+Tab, y en un
//! rincon de la pantalla que se elige al anclarla.
//!
//! Lo que cambia es el envoltorio de Wayland, no la escena, y eso es a
//! proposito: cualquier cosa que Helios sepa componer se puede anclar, y un
//! widget que dejara de calcular o de contar seria otro programa.

/// Donde se pega un widget.
///
/// Nueve sitios, que son los que se pueden decir sin medir: las cuatro
/// esquinas, los cuatro lados y el centro. Un widget movido al pixel es un
/// gestor de ventanas, y eso ya lo hay.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Rincon {
    ArribaIzquierda,
    Arriba,
    ArribaDerecha,
    Izquierda,
    Centro,
    Derecha,
    AbajoIzquierda,
    Abajo,
    /// El de por defecto: donde menos estorba en un escritorio con barra
    /// arriba, y donde los relojes del escritorio llevan treinta años.
    #[default]
    AbajoDerecha,
}

/// Lo que separa un widget del borde de la pantalla, en pixeles.
///
/// No es decoracion: pegado al canto, un widget con un marco parece que se sale
/// de la pantalla, y en un monitor con esquinas redondeadas se sale de verdad.
pub const MARGEN: i32 = 16;

impl Rincon {
    /// Todos, en el orden en que se escriben.
    pub const ALL: [Rincon; 9] = [
        Rincon::ArribaIzquierda,
        Rincon::Arriba,
        Rincon::ArribaDerecha,
        Rincon::Izquierda,
        Rincon::Centro,
        Rincon::Derecha,
        Rincon::AbajoIzquierda,
        Rincon::Abajo,
        Rincon::AbajoDerecha,
    ];

    /// Como se escribe en la linea de ordenes y en el `.desktop`.
    pub fn nombre(self) -> &'static str {
        match self {
            Rincon::ArribaIzquierda => "arriba-izquierda",
            Rincon::Arriba => "arriba",
            Rincon::ArribaDerecha => "arriba-derecha",
            Rincon::Izquierda => "izquierda",
            Rincon::Centro => "centro",
            Rincon::Derecha => "derecha",
            Rincon::AbajoIzquierda => "abajo-izquierda",
            Rincon::Abajo => "abajo",
            Rincon::AbajoDerecha => "abajo-derecha",
        }
    }

    /// El rincon que nombra este texto, o el de por defecto.
    ///
    /// **Un nombre que no esta NO es un fallo**: lo que se pidio es anclar, y
    /// negarse por una palabra mal escrita deja al widget sin abrir. Se dice y
    /// se usa el de siempre.
    pub fn de(texto: &str) -> Rincon {
        let t = texto.trim().to_ascii_lowercase().replace('_', "-");
        match Rincon::ALL.iter().find(|r| r.nombre() == t) {
            Some(r) => *r,
            None => {
                if !t.is_empty() {
                    eprintln!(
                        "helios: «{texto}» is not a corner; using «{}»",
                        Rincon::default().nombre()
                    );
                }
                Rincon::default()
            }
        }
    }

    /// Los lados a los que se pega, como pares (arriba, abajo, izquierda,
    /// derecha).
    ///
    /// **Pegarse a dos lados opuestos es estirarse entre ellos**, que no es lo
    /// que un widget quiere: por eso el centro no se pega a ninguno (la capa lo
    /// centra sola) y un lado se pega solo a ese.
    pub fn lados(self) -> (bool, bool, bool, bool) {
        match self {
            Rincon::ArribaIzquierda => (true, false, true, false),
            Rincon::Arriba => (true, false, false, false),
            Rincon::ArribaDerecha => (true, false, false, true),
            Rincon::Izquierda => (false, false, true, false),
            Rincon::Centro => (false, false, false, false),
            Rincon::Derecha => (false, false, false, true),
            Rincon::AbajoIzquierda => (false, true, true, false),
            Rincon::Abajo => (false, true, false, false),
            Rincon::AbajoDerecha => (false, true, false, true),
        }
    }

    /// El margen de cada lado: **solo donde se pega**.
    ///
    /// Un margen en un lado al que no estas pegado no hace nada en unos
    /// compositores y te desplaza en otros; el que cuenta es el del lado que
    /// toca el borde.
    pub fn margenes(self) -> (i32, i32, i32, i32) {
        let (a, b, i, d) = self.lados();
        let m = |s: bool| if s { MARGEN } else { 0 };
        (m(a), m(d), m(b), m(i))
    }
}

/// **Donde un widget acepta clics: solo donde la escena puso un control.**
///
/// Un widget ocupa un rincon del escritorio para siempre, asi que si se tragara
/// los clics seria un trozo de pantalla muerto. Pero un medidor con un boton de
/// «reiniciar» tiene que poder pulsarse. La regla es la de siempre en Helios:
/// **lo unico que hay es lo que la escena declaro**, asi que la region de
/// entrada son las cajas de los elementos con accion, y nada mas. Un reloj
/// pelado no tiene ninguna: los clics lo atraviesan.
pub fn donde_se_pulsa(
    es: &crate::escena::Escena,
    est: &crate::estado::Estado,
) -> Vec<(i32, i32, i32, i32)> {
    es.elementos
        .iter()
        .filter(|el| el.accion().is_some() || el.clase() == Some(crate::escena::Tipo::Juego))
        .filter_map(|el| crate::estado::caja(el, est))
        .map(|(x, y, w, h)| {
            (
                x.floor() as i32,
                y.floor() as i32,
                w.ceil().max(1.0) as i32,
                h.ceil().max(1.0) as i32,
            )
        })
        .collect()
}

/// La carpeta donde cada widget deja su marca mientras vive.
///
/// **Un widget no tiene teclado ni barra de titulo**: eso es lo que lo hace un
/// widget y no una ventana, y tambien lo que deja sin sitio al «ciérrame». Asi
/// que cada uno apunta aqui su pid al anclarse y lo borra al salir, y
/// `helios --quitar-widgets` lee la carpeta. Es la lista de lo que hay puesto
/// en el escritorio, que tambien sirve para mirarla.
///
/// En `$XDG_RUNTIME_DIR`, que es de la sesion: los widgets de ayer no estan.
pub fn carpeta() -> std::path::PathBuf {
    let base = std::env::var("HELIOS_WIDGETS")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var("XDG_RUNTIME_DIR").ok())
        .unwrap_or_else(|| "/tmp".to_string());
    if std::env::var("HELIOS_WIDGETS").is_ok() {
        return std::path::PathBuf::from(base);
    }
    std::path::PathBuf::from(base).join("helios-widgets")
}

/// Apuntarse como widget vivo. Devuelve el fichero, para borrarlo al salir.
pub fn apuntate(pid: u32, rincon: Rincon, titulo: &str) -> Option<std::path::PathBuf> {
    apuntate_en(&carpeta(), pid, rincon, titulo)
}

/// Lo mismo, en una carpeta dicha: **es la que toma la decision**, y la de
/// arriba solo dice cual. Asi un test no tiene que tocar el entorno del proceso
/// para probar esto, que es lo que convierte dos tests en una carrera.
pub fn apuntate_en(
    dir: &std::path::Path,
    pid: u32,
    rincon: Rincon,
    titulo: &str,
) -> Option<std::path::PathBuf> {
    std::fs::create_dir_all(dir).ok()?;
    let f = dir.join(pid.to_string());
    // Lo que se escribe es para que una persona lo lea en `--quitar-widgets`:
    // un pid solo no dice que widget es.
    let una_linea: String = titulo
        .chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect();
    std::fs::write(&f, format!("{}\n{una_linea}\n", rincon.nombre())).ok()?;
    Some(f)
}

/// Los widgets puestos ahora mismo: (pid, rincon, titulo).
///
/// **Una marca cuyo proceso ya no esta se borra al leerla**: un widget que
/// murio de mala manera no deja un fantasma en la lista para siempre.
pub fn puestos() -> Vec<(u32, String, String)> {
    puestos_en(&carpeta())
}

/// Lo mismo, en una carpeta dicha.
pub fn puestos_en(dir: &std::path::Path) -> Vec<(u32, String, String)> {
    let mut out = Vec::new();
    let Ok(d) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in d.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let texto = std::fs::read_to_string(e.path()).unwrap_or_default();
        let mut lineas = texto.lines();
        let rincon = lineas.next().unwrap_or_default().to_string();
        let titulo = lineas.next().unwrap_or_default().to_string();
        if !vive(pid) {
            let _ = std::fs::remove_file(e.path());
            continue;
        }
        out.push((pid, rincon, titulo));
    }
    out.sort();
    out
}

/// Si ese proceso sigue ahi. `kill(pid, 0)` no manda nada: pregunta.
pub fn vive(pid: u32) -> bool {
    pid > 0 && unsafe { libc::kill(pid as libc::pid_t, 0) } == 0
}

#[cfg(test)]
#[path = "widget_tests.rs"]
mod tests;
