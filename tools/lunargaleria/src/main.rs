//! **lunargaleria**: la galeria de LunUI. Cada control de la libreria con un
//! ejemplo vivo, sus estados, sus propiedades, lo que hace con el teclado y
//! el raton, y su codigo al lado para copiarlo.
//!
//! ```text
//! lunargaleria                      # Corona o tecno, segun el escritorio
//! lunargaleria --tema tecno --idioma en --control tabla
//! lunargaleria --ejemplos DIR       # otra carpeta de ejemplos
//! ```
//!
//! Los controles no estan en el programa: son las carpetas de `ejemplos/`
//! (en Eclipse, `/usr/share/eclipse/galeria`), cada una con su `ficha`, su
//! `ejemplo.xaml` y sus datos. Ver [`ficha`].
//!
//! Lo de serie no se edita: «Abrir» copia la carpeta del control a
//! `~/.local/share/eclipse/galeria` y abre la copia, que es la que se enseña
//! desde entonces. Borrar la copia devuelve el ejemplo de serie.

use lunarbar::look::Look;
use lunargaleria::aplicacion::{arrancar, paleta_de};
use lunargaleria::vista::{Galeria, Salida};
use lunargaleria::{ficha, textos};
use lunui::base::threading::{Dispatcher, DispatcherTimer};
use lunui::controls::Control;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

/// Donde estan los ejemplos de serie.
const DIR_DE_SERIE: &str = "/usr/share/eclipse/galeria";

/// El tema que se pide, o el del escritorio: Corona tiene el suyo y todo lo
/// demas se queda en `tecno`, como en `lunarpagina`.
fn tema_de(pedido: Option<&str>) -> &'static str {
    match pedido {
        Some("tecno") => "tecno",
        Some("corona") => "corona",
        _ => match Look::current() {
            Look::Corona => "corona",
            _ => "tecno",
        },
    }
}

/// La carpeta de los ejemplos de serie: la pedida, la del sistema, o la del
/// arbol de fuentes (para probarla sin instalar).
fn dir_de_serie(pedido: Option<PathBuf>) -> PathBuf {
    if let Some(d) = pedido {
        return d;
    }
    let sistema = Path::new(DIR_DE_SERIE);
    if sistema.is_dir() {
        return sistema.to_path_buf();
    }
    Path::new(env!("CARGO_MANIFEST_DIR")).join("ejemplos")
}

/// Donde van las copias que el usuario edita.
fn dir_propio() -> PathBuf {
    let datos = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("/root/.local/share"));
    datos.join("eclipse/galeria")
}

struct Argumentos {
    tema: Option<String>,
    en: Option<bool>,
    control: Option<String>,
    ejemplos: Option<PathBuf>,
}

fn argumentos(args: impl Iterator<Item = String>) -> Result<Argumentos, String> {
    let mut a = Argumentos {
        tema: None,
        en: None,
        control: None,
        ejemplos: None,
    };
    let mut it = args;
    while let Some(arg) = it.next() {
        let mut valor = |n: &str| it.next().ok_or(format!("{n} pide un valor"));
        match arg.as_str() {
            "--tema" => a.tema = Some(valor("--tema")?),
            "--idioma" => a.en = Some(valor("--idioma")? == "en"),
            "--control" => a.control = Some(valor("--control")?),
            "--ejemplos" => a.ejemplos = Some(PathBuf::from(valor("--ejemplos")?)),
            otro => return Err(format!("no conozco «{otro}»")),
        }
    }
    Ok(a)
}

fn main() -> ExitCode {
    let a = match argumentos(std::env::args().skip(1)) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("lunargaleria: {e}");
            eprintln!("uso: lunargaleria [--tema corona|tecno] [--idioma es|en] [--control ID] [--ejemplos DIR]");
            return ExitCode::from(2);
        }
    };
    let tema = tema_de(a.tema.as_deref());
    let en =
        a.en.unwrap_or_else(|| lunarbar::i18n::Lang::current() == lunarbar::i18n::Lang::En);
    textos::poner_ingles(en);

    let serie = dir_de_serie(a.ejemplos.clone());
    let propio = dir_propio();
    let (mut fichas, avisos) = ficha::todas(&serie, en);
    for av in &avisos {
        eprintln!("lunargaleria: {av}");
    }
    // Las copias del usuario pasan por delante de las de serie.
    for f in fichas.iter_mut() {
        if let Some(n) = f.dir.file_name() {
            let copia = propio.join(n);
            if copia.join("ficha").is_file() {
                if let Ok(t) = std::fs::read_to_string(copia.join("ficha")) {
                    if let Ok(nueva) = ficha::leer(&t, &f.id, &copia, en) {
                        *f = nueva;
                    }
                }
            }
        }
    }
    if fichas.is_empty() {
        eprintln!("lunargaleria: no hay ejemplos en {}", serie.display());
        return ExitCode::FAILURE;
    }
    let elegida = a
        .control
        .as_deref()
        .and_then(|c| fichas.iter().position(|f| f.id == c))
        .unwrap_or(0);

    arrancar(paleta_de(tema));
    let montada = match lunui::sistema::montar_ventana_con(
        if en {
            "LunUI gallery"
        } else {
            "Galería de LunUI"
        },
        "lunargaleria",
        1600,
        960,
        lunui::ventana::Marco::DelServidor,
    ) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("lunargaleria: la ventana: {e}");
            return ExitCode::FAILURE;
        }
    };

    let mut galeria = Galeria::nueva(paleta_de(tema), tema, en, fichas, elegida, propio);
    montada
        .raiz
        .set_content(Some(Control::boxed(galeria.control())));

    // Cada segundo se miran los ficheros del ejemplo, por si se guardaron.
    let reloj = DispatcherTimer::new();
    reloj.set_interval(Duration::from_secs(1));
    let toca = std::rc::Rc::new(std::cell::Cell::new(false));
    let _tic = {
        let toca = toca.clone();
        reloj.tick(move |_| toca.set(true))
    };
    reloj.start();

    while !montada.cerrada() {
        if let Err(e) = montada.atender(!galeria.tiene_pendientes()) {
            eprintln!("lunargaleria: {e}");
            return ExitCode::FAILURE;
        }
        Dispatcher::ui_thread().run_jobs(None);
        if toca.replace(false) {
            galeria.mirar();
        }
        for s in galeria.atender() {
            match s {
                Salida::Copiar(texto) => {
                    let bytes: std::sync::Arc<[u8]> = texto.as_bytes().into();
                    let datos = lunui::portapapeles::TIPOS_DE_TEXTO
                        .iter()
                        .map(|t| (t.to_string(), bytes.clone()))
                        .collect();
                    if let Err(e) = montada.ventana().borrow_mut().poner_portapapeles(datos) {
                        eprintln!("lunargaleria: el portapapeles: {e}");
                    }
                }
                Salida::Relanzar { tema, en, control } => {
                    let yo = match std::env::current_exe() {
                        Ok(yo) => yo,
                        Err(e) => {
                            eprintln!("lunargaleria: no se pudo abrir de nuevo: {e}");
                            continue;
                        }
                    };
                    let mut orden = std::process::Command::new(yo);
                    orden
                        .args(["--tema", &tema, "--idioma", if en { "en" } else { "es" }])
                        .args(["--control", &control]);
                    if let Some(d) = &a.ejemplos {
                        orden.arg("--ejemplos").arg(d);
                    }
                    match orden.spawn() {
                        Ok(_) => return ExitCode::SUCCESS,
                        Err(e) => eprintln!("lunargaleria: no se pudo abrir de nuevo: {e}"),
                    }
                }
            }
        }
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunargaleria::muestra;

    fn args(s: &str) -> Result<Argumentos, String> {
        argumentos(s.split_whitespace().map(str::to_string))
    }

    #[test]
    fn los_argumentos() {
        let a = args("--tema tecno --idioma en --control tabla").unwrap();
        assert_eq!(a.tema.as_deref(), Some("tecno"));
        assert_eq!(a.en, Some(true));
        assert_eq!(a.control.as_deref(), Some("tabla"));
        assert!(args("--tema").is_err());
        assert!(args("--otra").is_err());
    }

    #[test]
    fn el_tema_pedido_gana_al_del_escritorio() {
        assert_eq!(tema_de(Some("tecno")), "tecno");
        assert_eq!(tema_de(Some("corona")), "corona");
        assert_eq!(*paleta_de("corona"), lunui::corona::PALETA);
        assert_eq!(*paleta_de("tecno"), lunui::tecno::PALETA);
    }

    /// Cada ejemplo de serie se lee entero: su ficha, su XAML (que LunUI lo
    /// entiende) y sus datos. Un ejemplo roto en la galeria de la libreria
    /// seria lo peor que puede enseñar.
    #[test]
    fn cada_ejemplo_de_serie_esta_entero() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("ejemplos");
        for en in [false, true] {
            let (fichas, avisos) = ficha::todas(&dir, en);
            assert!(avisos.is_empty(), "{avisos:?}");
            assert!(fichas.len() >= 20, "solo {} fichas", fichas.len());
            for f in &fichas {
                assert!(!f.descripcion.is_empty(), "{}: sin descripcion", f.id);
                let hecho = f.grupo != ficha::Grupo::PorHacer;
                assert_eq!(f.xaml().is_some(), hecho, "{}: ejemplo.xaml", f.id);
                if !hecho {
                    continue;
                }
                assert!(!f.fuente.is_empty(), "{}: sin fuente", f.id);
                match f.datos() {
                    ficha::Fuente::Claves(r) => {
                        let t = std::fs::read_to_string(&r).unwrap();
                        let d = muestra::de_claves(&t, "x", en, &f.sin_aplicar);
                        assert!(d.avisos.is_empty(), "{}: {:?}", f.id, d.avisos);
                    }
                    ficha::Fuente::Datos(r) => {
                        let t = std::fs::read_to_string(&r).unwrap();
                        muestra::leer_datos(&t).unwrap_or_else(|e| panic!("{}: {e}", f.id));
                    }
                    ficha::Fuente::Ninguna => {}
                }
                if en {
                    continue;
                }
                let x = std::fs::read_to_string(f.xaml().unwrap()).unwrap();
                if let Err(e) = lunui::pagina::leer(&x) {
                    panic!("{}: ejemplo.xaml: {e}", f.id);
                }
            }
        }
    }
}
