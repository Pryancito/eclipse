//! **lunarpagina**: abre una pagina escrita como fichero (XAML con los
//! controles en español de LunUI) en su propia ventana, con los datos del
//! sistema que la pagina pide, y la rehace en cuanto se guarda el fichero.
//!
//! ```text
//! lunarpagina dispositivos            # /etc/eclipse/paginas o /usr/share/eclipse/paginas
//! lunarpagina ~/mi-pagina.xaml        # cualquier fichero
//! ```
//!
//! La pagina dice que datos quiere con `Datos="..."`; los que hay estan en
//! [`fuentes`]. Lo que no sea una fuente conocida se abre con datos vacios: el
//! fichero se ve, y sus `{Binding}` se quedan en blanco.

mod claves;
mod fuentes;
mod identidad;
mod servicios;

use lunarbar::look::Look;
use lunui::base::threading::{Dispatcher, DispatcherTimer};
use lunui::base::{ferro_class, ferro_impl_classes, instantiate, FerroObjectImpl, Ref};
use lunui::controls::{Application, ApplicationImpl, Control, NewApplication};
use lunui::pagina::{Datos, PaginaViva};
use lunui::sistema::{ConstructorDeLunUI, Opciones};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::time::Duration;

/// Donde se buscan las paginas por nombre: las de la maquina antes que las
/// de serie, igual que `claves.d`.
const DIRS: [&str; 2] = ["/etc/eclipse/paginas", "/usr/share/eclipse/paginas"];

#[repr(C)]
pub struct AppDePagina {
    base: Application,
}

ferro_class!(AppDePagina: Application);
ferro_impl_classes!(AppDePagina: FerroObjectImpl);

impl NewApplication for AppDePagina {
    fn new_application() -> Ref<Self> {
        let app = instantiate(Self {
            base: Application::construct(),
        });
        lunui::vestir(
            &app.clone().upcast::<Application>(),
            paleta_de(Look::current()),
        );
        app
    }
}

/// La paleta de LunUI que lleva el aspecto del escritorio: la pagina es parte
/// del panel de control y tiene que vestir igual que el. Corona tiene la suya;
/// cualquier otro aspecto se queda en `tecno`, que es lo que llevaba siempre.
fn paleta_de(look: Look) -> &'static lunui::tema::Paleta {
    match look {
        Look::Corona => &lunui::corona::PALETA,
        _ => &lunui::tecno::PALETA,
    }
}

impl ApplicationImpl for AppDePagina {}

/// La ruta de la pagina: el argumento tal cual si es un fichero, o
/// `NOMBRE.xaml` en el primero de [`DIRS`] que lo tenga.
fn ruta_de(arg: &str) -> PathBuf {
    if arg.contains('/') || arg.ends_with(".xaml") {
        return PathBuf::from(arg);
    }
    DIRS.iter()
        .map(|d| Path::new(d).join(format!("{arg}.xaml")))
        .find(|p| p.is_file())
        .unwrap_or_else(|| Path::new(DIRS[1]).join(format!("{arg}.xaml")))
}

fn main() -> ExitCode {
    let Some(arg) = std::env::args().nth(1) else {
        eprintln!("uso: lunarpagina NOMBRE | RUTA.xaml");
        return ExitCode::from(2);
    };
    let ruta = ruta_de(&arg);

    lunui::constructor::<AppDePagina>()
        .use_lunar(Opciones::default())
        .setup_without_starting();
    let montada = match lunui::sistema::montar_ventana_con(
        "Eclipse",
        "lunarpagina",
        960,
        640,
        lunui::ventana::Marco::DelServidor,
    ) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("lunarpagina: la ventana: {e}");
            return ExitCode::FAILURE;
        }
    };

    let datos = Datos::nuevo();
    // La fuente se elige cuando la pagina se ha leido (dice cual quiere en
    // `Datos`), pero las ordenes llegan antes de saberlo: se guardan aqui.
    let fuente: Rc<RefCell<Option<Box<dyn fuentes::Fuente>>>> = Rc::new(RefCell::new(None));
    let viva = {
        let fuente = fuente.clone();
        PaginaViva::abrir(&ruta, datos.clone(), move |orden| {
            if let Some(f) = fuente.borrow_mut().as_mut() {
                f.ordenar(orden);
            }
        })
    };
    if let Some(e) = viva.error() {
        eprintln!("lunarpagina: {e}");
    }
    let nombre = viva.pagina().and_then(|p| p.datos()).unwrap_or_default();
    let copiar: Box<dyn Fn(&str)> = {
        let ventana = Rc::downgrade(montada.ventana());
        Box::new(move |texto: &str| {
            let Some(ventana) = ventana.upgrade() else {
                return;
            };
            let bytes: std::sync::Arc<[u8]> = texto.as_bytes().into();
            let datos = lunui::portapapeles::TIPOS_DE_TEXTO
                .iter()
                .map(|t| (t.to_string(), bytes.clone()))
                .collect();
            let hecho = ventana.borrow_mut().poner_portapapeles(datos);
            if let Err(e) = hecho {
                eprintln!("lunarpagina: el portapapeles: {e}");
            }
        })
    };
    *fuente.borrow_mut() = fuentes::de(&nombre, datos.clone(), Rc::downgrade(&viva), copiar);
    if let Some(p) = viva.pagina() {
        if let Some(t) = p.titulo() {
            montada.ventana().borrow().titular(&t);
        }
    }
    montada
        .raiz
        .set_content(Some(Control::boxed(viva.control())));

    // Cada segundo: el fichero (por si se guardo) y los datos (por si el
    // sistema cambio). Las dos cosas cuestan una lectura del disco.
    let reloj = DispatcherTimer::new();
    reloj.set_interval(Duration::from_secs(1));
    let _tic = {
        let viva = viva.clone();
        let fuente = fuente.clone();
        reloj.tick(move |_| {
            if viva.mirar() {
                if let Some(e) = viva.error() {
                    eprintln!("lunarpagina: {e}");
                }
            }
            if let Some(f) = fuente.borrow_mut().as_mut() {
                f.refrescar();
            }
        })
    };
    reloj.start();

    while !montada.cerrada() {
        if let Err(e) = montada.atender(true) {
            eprintln!("lunarpagina: {e}");
            return ExitCode::FAILURE;
        }
        Dispatcher::ui_thread().run_jobs(None);
        // Se aplico el aspecto o el idioma: la pagina se abre otra vez, ya
        // vestida con el nuevo, y esta se cierra.
        let reabrir = fuente.borrow_mut().as_mut().is_some_and(|f| f.reabrir());
        if reabrir {
            match std::env::current_exe() {
                Ok(yo) => {
                    if let Err(e) = std::process::Command::new(yo).arg(&arg).spawn() {
                        eprintln!("lunarpagina: no se pudo abrir de nuevo: {e}");
                        continue;
                    }
                    return ExitCode::SUCCESS;
                }
                Err(e) => eprintln!("lunarpagina: no se pudo abrir de nuevo: {e}"),
            }
        }
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::{paleta_de, ruta_de};
    use lunarbar::look::Look;
    use std::path::PathBuf;

    #[test]
    fn la_pagina_viste_el_aspecto_del_escritorio() {
        assert_eq!(*paleta_de(Look::Corona), lunui::corona::PALETA);
        assert_eq!(*paleta_de(Look::Tecno), lunui::tecno::PALETA);
        assert_eq!(*paleta_de(Look::Eclipse), lunui::tecno::PALETA);
    }

    #[test]
    fn un_fichero_se_abre_tal_cual() {
        assert_eq!(ruta_de("./mia.xaml"), PathBuf::from("./mia.xaml"));
        assert_eq!(ruta_de("/tmp/otra"), PathBuf::from("/tmp/otra"));
        assert_eq!(ruta_de("suelta.xaml"), PathBuf::from("suelta.xaml"));
    }

    #[test]
    fn un_nombre_se_busca_en_las_paginas_del_sistema() {
        // En la maquina de pruebas no hay ninguna instalada: se queda la de
        // serie, y el error de leerla dira esa ruta.
        assert_eq!(
            ruta_de("no-existe-ninguna"),
            PathBuf::from("/usr/share/eclipse/paginas/no-existe-ninguna.xaml")
        );
    }
}
