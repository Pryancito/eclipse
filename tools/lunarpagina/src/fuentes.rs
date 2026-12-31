//! **Las fuentes de datos** de las paginas: lo que una pagina pide con
//! `Datos="..."`, y lo que hacen sus `<Boton Orden="...">`.
//!
//! Una fuente rellena un [`Datos`] con lo que lee del sistema, lo vuelve a
//! leer cuando toca, y atiende las ordenes. La logica no vive aqui: la de los
//! dispositivos es la de `lunarbar::dispositivos`, la misma que usa el panel
//! de control; aqui solo se pasa a campos con nombre.

use lunarbar::claves::{self, Catalogo, Tipo};
use lunarbar::dispositivos::{self, Estado, Fila, Nombres};
use lunarbar::i18n::{Key, Lang};
use lunui::pagina::{Datos, PaginaViva};
use std::collections::HashMap;
use std::path::Path;
use std::rc::Weak;
use std::time::{Duration, Instant};

/// Lo que hace una fuente.
pub trait Fuente {
    /// Vuelve a leer el sistema, si toca (cada fuente sabe cada cuanto).
    fn refrescar(&mut self);
    /// Un `<Boton Orden="...">` de la pagina.
    fn ordenar(&mut self, orden: &str);
    /// Si la pagina tiene que abrirse otra vez (se aplico el aspecto o el
    /// idioma, y la ventana tiene que vestirse con el nuevo). Lo dice una
    /// vez.
    fn reabrir(&mut self) -> bool {
        false
    }
}

/// La fuente que pide la pagina, o ninguna si no la conocemos.
pub fn de(
    nombre: &str,
    datos: Datos,
    viva: Weak<PaginaViva>,
    copiar: Box<dyn Fn(&str)>,
) -> Option<Box<dyn Fuente>> {
    match nombre {
        "dispositivos" => Some(Box::new(Dispositivos::nueva(datos, viva, copiar))),
        "claves" => Some(Box::new(super::claves::Claves::nueva(datos, viva))),
        "servicios" => Some(Box::new(super::servicios::Servicios::nueva(datos, viva))),
        "identidad" => Some(Box::new(super::identidad::Identidad::nueva(datos, viva))),
        "" => None,
        otro => {
            eprintln!("lunarpagina: no hay ninguna fuente de datos «{otro}»");
            None
        }
    }
}

/// Cada cuanto se vuelve a mirar el bus: leer `/sys` es barato, pero un
/// dispositivo no aparece cada segundo.
const CADA: Duration = Duration::from_secs(5);

/// Los dispositivos PCI y quien los conduce: la pagina «Dispositivos y
/// drivers».
///
/// Campos: `Funciones` (una fila por dispositivo: `Nombre`, `Ids`, `Ranura`,
/// `Driver`, `Instancia`, `Estado`, `Tono`, `Ayuda`, `Fabricante`, `Clase`),
/// `Elegida` (la fila elegida), `Total`, `ConDriver` y `SinDriver`.
///
/// Ordenes: `informe` (copia el informe de todos), `copiar-ids` (copia la
/// linea del elegido) e `instalar` (instala para el elegido el primer `.drv`
/// que case con sus ids en `~`, `~/Descargas` o `~/Downloads`).
pub struct Dispositivos {
    datos: Datos,
    viva: Weak<PaginaViva>,
    copiar: Box<dyn Fn(&str)>,
    cat: Catalogo,
    nombres: Nombres,
    lang: Lang,
    filas: Vec<Fila>,
    /// Un nodo por ranura PCI, para que la fila elegida siga siendo la
    /// misma al volver a leer.
    nodos: HashMap<String, Datos>,
    leido: Option<Instant>,
}

impl Dispositivos {
    fn nueva(datos: Datos, viva: Weak<PaginaViva>, copiar: Box<dyn Fn(&str)>) -> Self {
        let dirs: Vec<&Path> = claves::DIRS.iter().map(Path::new).collect();
        let mut fuente = Dispositivos {
            datos,
            viva,
            copiar,
            cat: Catalogo::carga(&dirs),
            nombres: Nombres::carga(),
            lang: Lang::current(),
            filas: Vec::new(),
            nodos: HashMap::new(),
            leido: None,
        };
        fuente.leer();
        // Al abrir, elegido el primero que no tiene driver: es por lo que se
        // suele venir aqui.
        let primero = fuente
            .filas
            .iter()
            .position(|f| f.estado == Estado::SinDriver)
            .or(if fuente.filas.is_empty() {
                None
            } else {
                Some(0)
            });
        if let Some(i) = primero {
            let nodo = fuente.nodos[&fuente.filas[i].pci.bdf].clone();
            fuente.datos.poner("Elegida", nodo);
        }
        fuente
    }

    fn clave(&self) -> Option<&claves::Clave> {
        self.cat
            .claves
            .iter()
            .find(|c| c.tipo == Tipo::Dispositivos)
    }

    fn leer(&mut self) {
        self.leido = Some(Instant::now());
        let Some(clave) = self.clave() else {
            self.avisar(
                "Ningún bloque de claves.d es de tipo «dispositivos».",
                "aviso",
            );
            return;
        };
        self.filas = dispositivos::lee(clave, &self.cat.drivers, &self.nombres);
        let lang = self.lang;
        let mut lista = Vec::new();
        for f in &self.filas {
            let nodo = self.nodos.entry(f.pci.bdf.clone()).or_default().clone();
            let driver = f.driver.and_then(|i| self.cat.drivers.get(i));
            let (estado, tono) = estado_de(f.estado, lang);
            nodo.poner("Nombre", f.nombre.clone());
            nodo.poner("Ids", f.pci.ids());
            nodo.poner("Ranura", f.pci.donde().to_string());
            nodo.poner("Driver", driver.map_or("—".to_string(), |d| d.es.clone()));
            nodo.poner("Instancia", f.item.clone().unwrap_or_default());
            nodo.poner("Estado", estado);
            nodo.poner("Tono", tono);
            nodo.poner("Ayuda", lang.s(por_que(f.estado)));
            nodo.poner("Fabricante", f.fabricante.clone().unwrap_or_default());
            nodo.poner("Clase", f.clase.clone().unwrap_or_default());
            lista.push(nodo);
        }
        let sin = self
            .filas
            .iter()
            .filter(|f| f.estado == Estado::SinDriver)
            .count();
        let con = self
            .filas
            .iter()
            .filter(|f| !matches!(f.estado, Estado::SinDriver | Estado::Sistema))
            .count();
        self.datos.poner("Funciones", lista);
        self.datos.poner("Total", self.filas.len().to_string());
        self.datos.poner("ConDriver", con.to_string());
        self.datos.poner("SinDriver", sin.to_string());
    }

    /// La fila elegida en la pagina.
    fn elegida(&self) -> Option<&Fila> {
        let Some(lunui::pagina::Valor::Nodo(nodo)) = self.datos.leer("Elegida") else {
            return None;
        };
        let bdf = self
            .nodos
            .iter()
            .find(|(_, n)| **n == nodo)
            .map(|(b, _)| b.clone())?;
        self.filas.iter().find(|f| f.pci.bdf == bdf)
    }

    fn avisar(&self, texto: &str, tono: &str) {
        if let Some(viva) = self.viva.upgrade() {
            viva.avisar(texto, tono);
        }
    }
}

impl Fuente for Dispositivos {
    fn refrescar(&mut self) {
        if self.leido.is_none_or(|t| t.elapsed() >= CADA) {
            self.leer();
        }
    }

    fn ordenar(&mut self, orden: &str) {
        match orden {
            "informe" => {
                (self.copiar)(&dispositivos::informe(&self.filas, &self.cat.drivers));
                self.avisar("Informe copiado al portapapeles.", "bien");
            }
            "copiar-ids" => match self.elegida() {
                Some(f) => {
                    (self.copiar)(&f.linea());
                    self.avisar(&format!("{} copiado al portapapeles.", f.pci.ids()), "bien");
                }
                None => self.avisar("Elige un dispositivo primero.", "aviso"),
            },
            "instalar" => self.instalar(),
            otra => self.avisar(
                &format!("La orden «{otra}» no la conoce esta página."),
                "aviso",
            ),
        }
    }
}

impl Dispositivos {
    fn instalar(&mut self) {
        let Some(f) = self.elegida().cloned() else {
            self.avisar("Elige un dispositivo primero.", "aviso");
            return;
        };
        let home = std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| "/root".into());
        let dirs = dispositivos::dirs_candidatos(&home);
        let candidatos = dispositivos::candidatos(&dirs, (f.pci.vendor, f.pci.device));
        let Some(fichero) = candidatos.first() else {
            let donde: Vec<String> = dirs.iter().map(|d| d.display().to_string()).collect();
            self.avisar(
                &format!(
                    "No hay ningún .drv para {} en {}.",
                    f.pci.ids(),
                    donde.join(", ")
                ),
                "aviso",
            );
            return;
        };
        let Some(clave) = self.clave() else { return };
        match dispositivos::instala(clave, &f.pci, Some(fichero)) {
            Ok(()) => {
                self.avisar(
                    &format!(
                        "{} instalado para {} · {}",
                        fichero.display(),
                        f.pci.ids(),
                        self.lang.s(Key::panel_on_reboot)
                    ),
                    "bien",
                );
                let dirs: Vec<&Path> = claves::DIRS.iter().map(Path::new).collect();
                self.cat.drivers = Catalogo::carga(&dirs).drivers;
                self.leer();
            }
            Err(e) => self.avisar(&e, "peligro"),
        }
    }
}

/// Lo que dice la columna Estado, y su tono: los mismos textos y colores que
/// la pagina del panel de control.
fn estado_de(e: Estado, lang: Lang) -> (&'static str, &'static str) {
    match e {
        Estado::Usuario => (lang.s(Key::panel_dev_user), "bien"),
        Estado::Parado => (lang.s(Key::panel_dev_stopped), "aviso"),
        Estado::Nucleo => (lang.s(Key::panel_dev_kernel), "bien"),
        Estado::Libre => (lang.s(Key::panel_dev_free), "acento"),
        Estado::SinDriver => (lang.s(Key::panel_dev_none), "aviso"),
        Estado::Sistema => (lang.s(Key::panel_dev_system), "tenue"),
    }
}

/// La explicacion del estado, para el detalle.
fn por_que(e: Estado) -> Key {
    match e {
        Estado::Usuario => Key::panel_dev_why_user,
        Estado::Parado => Key::panel_dev_why_stopped,
        Estado::Nucleo => Key::panel_dev_why_kernel,
        Estado::Libre => Key::panel_dev_why_free,
        Estado::SinDriver => Key::panel_dev_why_none,
        Estado::Sistema => Key::panel_dev_why_system,
    }
}
