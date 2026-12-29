//! **Una pagina viva**: la que se lee de un fichero, se rehace cuando el
//! fichero cambia, y se queda como estaba si el fichero nuevo tiene un error.
//!
//! Es lo mismo que hace `claves.d` con un bloque malo: lo malo se dice (aqui,
//! en una linea encima de la pagina, con la linea y la columna del fallo) y no
//! se aplica. Nunca se queda la ventana en blanco porque alguien guardo a
//! medias.
//!
//! No mira el fichero por su cuenta: quien tenga el bucle llama a
//! [`PaginaViva::mirar`] de vez en cuando (el programa que abre paginas lo hace
//! con un temporizador). Mirar es leer la fecha y el tamaño del fichero, que
//! cuesta una llamada al sistema.

use super::controles::{registrar, Pagina};
use super::datos::{AccesoADatos, Datos};
use ferroui_base::{Ref, Thickness};
use ferroui_controls::{ContentControl, Control, Dock, DockPanel, TextBlock};
use ferroui_markup_xaml_loader::FerroRuntimeXamlLoader;
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::SystemTime;

/// El margen alrededor de la pagina en su ventana: tres pasos de la rejilla.
const MARGEN: f64 = 12.0;

/// Lee una pagina de un texto XAML. El error, si lo hay, trae la linea y la
/// posicion del fallo, tal como lo cuenta el lector de FerroUI.
pub fn leer(xaml: &str) -> Result<Ref<Pagina>, String> {
    registrar();
    AccesoADatos::instalar();
    let raiz = FerroRuntimeXamlLoader::parse(xaml, None).map_err(|e| e.to_string())?;
    raiz.downcast_ref::<Ref<Pagina>>()
        .cloned()
        .ok_or_else(|| "el fichero tiene que empezar por <Pagina>".to_string())
}

/// Una pagina leida de un fichero, con sus datos puestos y lista para ir en
/// una ventana ([`PaginaViva::control`]).
pub struct PaginaViva {
    ruta: PathBuf,
    datos: Datos,
    marco: Ref<DockPanel>,
    aviso: Ref<TextBlock>,
    hueco: Ref<ContentControl>,
    pagina: RefCell<Option<Ref<Pagina>>>,
    error: RefCell<Option<String>>,
    firma: Cell<Option<(SystemTime, u64)>>,
    ordenes: Rc<dyn Fn(&str)>,
}

impl PaginaViva {
    /// Lee `ruta` y le pone `datos`. Los `<Boton Orden="...">` llaman a
    /// `ordenes`. Si el fichero no se puede leer, la pagina viva se abre igual,
    /// con el error dicho, y se rehara en cuanto el fichero se arregle.
    pub fn abrir(
        ruta: impl AsRef<Path>,
        datos: Datos,
        ordenes: impl Fn(&str) + 'static,
    ) -> Rc<PaginaViva> {
        let marco = DockPanel::new();
        marco.set_last_child_fill(true);
        marco.set_margin(Thickness::uniform(MARGEN));
        let aviso = TextBlock::new();
        aviso.set_text_wrapping(ferroui_base::media::TextWrapping::Wrap);
        aviso.set_is_visible(false);
        DockPanel::set_dock(&aviso.clone().upcast::<Control>(), Dock::Top);
        let hueco = ContentControl::new();
        marco.children().add(aviso.clone());
        marco.children().add(hueco.clone());
        let viva = Rc::new(PaginaViva {
            ruta: ruta.as_ref().to_path_buf(),
            datos,
            marco,
            aviso,
            hueco,
            pagina: RefCell::new(None),
            error: RefCell::new(None),
            firma: Cell::new(None),
            ordenes: Rc::new(ordenes),
        });
        viva.recargar();
        viva
    }

    /// Lo que va en la ventana: el aviso de error (si lo hay) y la pagina.
    pub fn control(&self) -> Ref<Control> {
        self.marco.clone().upcast()
    }

    /// La pagina que se ve ahora (la ultima buena).
    pub fn pagina(&self) -> Option<Ref<Pagina>> {
        self.pagina.borrow().clone()
    }

    /// El error del ultimo intento de leer el fichero, si fallo.
    pub fn error(&self) -> Option<String> {
        self.error.borrow().clone()
    }

    pub fn datos(&self) -> &Datos {
        &self.datos
    }

    pub fn ruta(&self) -> &Path {
        &self.ruta
    }

    /// Mira si el fichero cambio desde la ultima vez y, si cambio, lo vuelve a
    /// leer. Devuelve si lo leyo.
    pub fn mirar(&self) -> bool {
        if self.firma_del_fichero() == self.firma.get() {
            return false;
        }
        self.recargar();
        true
    }

    /// Lee el fichero otra vez. Si esta bien, la pagina nueva sustituye a la
    /// vieja con los mismos datos; si no, la vieja se queda y el error se dice.
    pub fn recargar(&self) {
        self.firma.set(self.firma_del_fichero());
        let leida = std::fs::read_to_string(&self.ruta)
            .map_err(|e| format!("{}: {e}", self.ruta.display()))
            .and_then(|xaml| leer(&xaml));
        match leida {
            Ok(pagina) => {
                let ordenes = self.ordenes.clone();
                pagina.al_ordenar(move |orden| ordenes(orden));
                pagina.set_data_context(Some(
                    Rc::new(self.datos.clone()) as ferroui_base::BoxedValue
                ));
                self.hueco
                    .set_content(Some(Control::boxed(pagina.clone().upcast::<Control>())));
                *self.pagina.borrow_mut() = Some(pagina);
                *self.error.borrow_mut() = None;
                self.aviso.set_is_visible(false);
            }
            Err(e) => {
                let antes = if self.pagina.borrow().is_some() {
                    "La página sigue como estaba hasta que lo arregles."
                } else {
                    "No hay página que enseñar hasta que lo arregles."
                };
                let texto = format!("{} tiene un error: {e}. {antes}", self.ruta.display());
                self.aviso.set_text(Some(texto.as_str()));
                if let Some(p) = super::controles::pincel_de_tono(&self.aviso, "aviso") {
                    self.aviso.set_foreground(Some(p));
                }
                self.aviso.set_is_visible(true);
                *self.error.borrow_mut() = Some(e);
            }
        }
    }

    /// Dice algo encima de la pagina (lo que hizo una orden, por ejemplo),
    /// con el tono de su papel: `bien`, `aviso`, `peligro`. Un error del
    /// fichero manda: mientras lo haya, se sigue viendo el error.
    pub fn avisar(&self, texto: &str, tono: &str) {
        if self.error.borrow().is_some() {
            return;
        }
        self.aviso.set_text(Some(texto));
        self.aviso
            .set_foreground(super::controles::pincel_de_tono(&self.aviso, tono));
        self.aviso.set_is_visible(!texto.is_empty());
    }

    fn firma_del_fichero(&self) -> Option<(SystemTime, u64)> {
        let meta = std::fs::metadata(&self.ruta).ok()?;
        Some((meta.modified().ok()?, meta.len()))
    }
}
