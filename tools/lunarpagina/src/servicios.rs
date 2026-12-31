//! **La fuente `servicios`**: los servicios de eclipse-init como datos de
//! pagina, para `paginas/servicios.xaml`.
//!
//! La logica es la de `lunarbar::servicios` y `lunarbar::sysmon`, la misma
//! que usa el panel de control: un servicio que no debe arrancar al iniciar
//! se renombra `NOMBRE.service.off`, y arrancar, parar o reiniciar uno ahora
//! se le pide a init por su directorio de control. Aqui solo se pasa a campos
//! con nombre y se lleva la cuenta de lo elegido sin aplicar.
//!
//! Campos: `Filtros` (las fichas de arriba), `Filtro` (la elegida),
//! `Servicios` (una fila por servicio que deja el filtro: `Nombre`,
//! `Descripcion`, `Estado`, `Tono`, `AlArrancar`, `Esencial`, `Cambiado`,
//! `Desde`, `Titulo`, `Ayuda`, `Arrancar`), `Elegido`, y las cuentas
//! `EnMarcha`, `Parados`, `Abandonados` y `SinAplicar`.
//!
//! Ordenes: `aplicar` (renombra lo elegido en «Al arrancar»), `deshacer`,
//! `registro` (abre el registro del elegido en el editor), `reiniciar` e
//! `iniciar-o-parar` (le pide a init lo que toque con el elegido).

use crate::fuentes::Fuente;
use lunarbar::i18n::{Key, Lang};
use lunarbar::servicios::{self, Estado, Servicio};
use lunarbar::sysmon::{self, Verb};
use lunui::pagina::{Datos, PaginaViva, Valor};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

/// Cada cuanto se vuelve a mirar lo que dice init: un servicio cambia de
/// estado cuando muere o arranca, y eso se quiere ver pronto.
const CADA: Duration = Duration::from_secs(2);

/// Los filtros, con su valor en los datos.
const FILTROS: [(&str, Key); 4] = [
    ("todos", Key::hunt_all),
    ("escritorio", Key::panel_svc_desktop),
    ("drivers", Key::panel_svc_drivers),
    ("parados", Key::panel_svc_stopped_filter),
];

/// Donde lee y escribe: las del sistema, o las de una prueba.
pub struct Rutas {
    /// El directorio de los `NOMBRE.service`.
    pub dir: PathBuf,
    /// Lo que init dice de cada uno.
    pub estado: PathBuf,
    /// Los que la pagina no deja quitar del arranque.
    pub esenciales: Vec<String>,
}

/// Lo que comparten la fuente y los vigias de los nodos.
struct Compartido {
    datos: Datos,
    lang: Lang,
    filas: Vec<Servicio>,
    /// Un nodo por servicio, para que el elegido siga siendo el mismo al
    /// volver a leer.
    nodos: HashMap<String, Datos>,
    /// «Al arrancar» elegido y sin aplicar, por nombre.
    pendiente: BTreeMap<String, bool>,
    ahora: u64,
}

pub struct Servicios {
    c: Rc<RefCell<Compartido>>,
    viva: Weak<PaginaViva>,
    rutas: Rutas,
    vigias: HashMap<String, Rc<dyn Fn()>>,
    _vigia_filtro: Rc<dyn Fn()>,
    leido: Option<Instant>,
}

impl Servicios {
    pub fn nueva(datos: Datos, viva: Weak<PaginaViva>) -> Self {
        let dirs: Vec<&std::path::Path> = lunarbar::claves::DIRS
            .iter()
            .map(std::path::Path::new)
            .collect();
        let cat = lunarbar::claves::Catalogo::carga(&dirs);
        let bloque = cat
            .claves
            .iter()
            .find(|c| c.tipo == lunarbar::claves::Tipo::Servicios);
        let rutas = Rutas {
            dir: bloque
                .and_then(|c| c.fichero.clone())
                .unwrap_or_else(|| "/etc/eclipse/services".into()),
            estado: sysmon::SERVICES_FILE.into(),
            esenciales: bloque
                .map(|c| c.valores.iter().map(|v| v.v.clone()).collect())
                .unwrap_or_default(),
        };
        Self::con_rutas(datos, viva, rutas, Lang::current())
    }

    pub fn con_rutas(datos: Datos, viva: Weak<PaginaViva>, rutas: Rutas, lang: Lang) -> Self {
        let filtros: Vec<String> = FILTROS
            .iter()
            .map(|(v, k)| format!("{v}:{}", lang.s(*k).replace(' ', "_")))
            .collect();
        datos.poner("Filtros", filtros.join(" "));
        datos.poner("Filtro", "todos");
        let c = Rc::new(RefCell::new(Compartido {
            datos: datos.clone(),
            lang,
            filas: Vec::new(),
            nodos: HashMap::new(),
            pendiente: BTreeMap::new(),
            ahora: 0,
        }));
        let vigia_filtro = {
            let c = Rc::downgrade(&c);
            datos.vigilar("Filtro", move || {
                if let Some(c) = c.upgrade() {
                    if let Ok(c) = c.try_borrow() {
                        c.listar();
                    }
                }
            })
        };
        let mut fuente = Servicios {
            c,
            viva,
            rutas,
            vigias: HashMap::new(),
            _vigia_filtro: vigia_filtro,
            leido: None,
        };
        fuente.leer();
        fuente
    }

    /// Lee los servicios y lo que init dice de ellos, y lo pone en los
    /// nodos.
    fn leer(&mut self) {
        self.leido = Some(Instant::now());
        let svcs = std::fs::read_to_string(&self.rutas.estado)
            .map(|t| sysmon::parse_services(&t))
            .unwrap_or_default();
        let esenciales: Vec<&str> = self.rutas.esenciales.iter().map(String::as_str).collect();
        let filas = servicios::lee(&self.rutas.dir, &svcs, &esenciales);
        let mut nuevos = Vec::new();
        {
            let mut c = self.c.borrow_mut();
            c.ahora = ahora();
            // Lo elegido que ya es como esta, o de un servicio que ya no
            // esta, no queda pendiente.
            let pendiente = std::mem::take(&mut c.pendiente);
            c.pendiente = pendiente
                .into_iter()
                .filter(|(n, on)| filas.iter().any(|s| s.nombre == *n && s.al_arrancar != *on))
                .collect();
            c.filas = filas;
            for s in c.filas.clone() {
                if !c.nodos.contains_key(&s.nombre) {
                    nuevos.push(s.nombre.clone());
                }
                let nodo = c.nodos.entry(s.nombre.clone()).or_default().clone();
                c.pintar(&s, &nodo);
            }
            let vivos: Vec<String> = c.filas.iter().map(|s| s.nombre.clone()).collect();
            c.nodos.retain(|n, _| vivos.contains(n));
        }
        self.vigias
            .retain(|n, _| self.c.borrow().nodos.contains_key(n));
        for nombre in nuevos {
            let nodo = self.c.borrow().nodos[&nombre].clone();
            let c = Rc::downgrade(&self.c);
            let n = nombre.clone();
            let v = nodo.clone();
            let vigia = nodo.vigilar("AlArrancar", move || {
                let Some(c) = c.upgrade() else { return };
                let on = v.texto("AlArrancar").as_deref() == Some("si");
                // Mientras se leen los ficheros no: ahi se pone lo que hay.
                if let Ok(mut c) = c.try_borrow_mut() {
                    c.elige(&n, on);
                };
            });
            self.vigias.insert(nombre, vigia);
        }
        let c = self.c.borrow();
        c.listar();
        c.contar();
    }

    fn avisar(&self, texto: &str, tono: &str) {
        if let Some(viva) = self.viva.upgrade() {
            viva.avisar(texto, tono);
        }
    }

    /// El servicio elegido en la pagina.
    fn elegido(&self) -> Option<Servicio> {
        let c = self.c.borrow();
        let Some(Valor::Nodo(nodo)) = c.datos.leer("Elegido") else {
            return None;
        };
        let nombre = c.nodos.iter().find(|(_, n)| **n == nodo)?.0.clone();
        c.filas.iter().find(|s| s.nombre == nombre).cloned()
    }

    fn aplicar(&mut self) {
        let lang = self.c.borrow().lang;
        let pendiente = self.c.borrow().pendiente.clone();
        if pendiente.is_empty() {
            self.avisar("No hay nada sin aplicar.", "tenue");
            return;
        }
        let mut hechos = 0;
        let mut fallo = None;
        for (nombre, on) in &pendiente {
            let s = self
                .c
                .borrow()
                .filas
                .iter()
                .find(|s| s.nombre == *nombre)
                .cloned();
            let Some(s) = s else { continue };
            match servicios::al_arrancar(&self.rutas.dir, &s, *on) {
                Ok(()) => hechos += 1,
                Err(e) => {
                    eprintln!("lunarpagina: {e}");
                    fallo.get_or_insert(e);
                }
            }
        }
        self.c.borrow_mut().pendiente.clear();
        self.leer();
        match fallo {
            Some(e) => self.avisar(&e, "peligro"),
            None => self.avisar(
                &format!(
                    "{} · {hechos} · {}",
                    lang.s(Key::hunt_applied),
                    lang.s(Key::panel_on_reboot)
                ),
                "bien",
            ),
        }
    }

    fn deshacer(&mut self) {
        self.c.borrow_mut().pendiente.clear();
        self.leer();
    }

    fn pedir(&mut self, verbo: Option<Verb>) {
        let Some(s) = self.elegido() else {
            self.avisar("Elige un servicio primero.", "aviso");
            return;
        };
        let lang = self.c.borrow().lang;
        let Some(verbo) = verbo.filter(|_| s.estado() != Estado::NoCargado) else {
            self.avisar(
                &format!("{}: {}", s.nombre, lang.s(Key::panel_svc_why_new)),
                "aviso",
            );
            return;
        };
        match sysmon::request(verbo, &s.nombre) {
            Ok(()) => {
                let que = lang.s(match verbo {
                    Verb::Start => Key::mon_start,
                    Verb::Stop => Key::mon_stop,
                    Verb::Restart => Key::mon_restart,
                });
                self.avisar(
                    &format!(
                        "{} {} {}",
                        lang.s(Key::panel_svc_asked),
                        que.to_lowercase(),
                        s.nombre
                    ),
                    "bien",
                );
                self.leer();
            }
            Err(e) => self.avisar(
                &format!("{}: {} ({e})", s.nombre, lang.s(Key::mon_could_not)),
                "peligro",
            ),
        }
    }

    fn registro(&mut self) {
        let Some(s) = self.elegido() else {
            self.avisar("Elige un servicio primero.", "aviso");
            return;
        };
        let log = s.registro();
        if !std::path::Path::new(&log).is_file() {
            let lang = self.c.borrow().lang;
            self.avisar(
                &format!("{} · {log}", lang.s(Key::mon_this_service_keeps_no_log)),
                "aviso",
            );
            return;
        }
        let abierto = std::process::Command::new("eclipse-edit")
            .arg(&log)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .is_ok();
        if abierto {
            self.avisar(&log, "tenue");
        } else {
            self.avisar(&format!("No se pudo abrir eclipse-edit {log}"), "peligro");
        }
    }
}

impl Compartido {
    /// Si `s` arranca al iniciar, con lo elegido sin aplicar.
    fn al_arrancar(&self, s: &Servicio) -> bool {
        self.pendiente
            .get(&s.nombre)
            .copied()
            .unwrap_or(s.al_arrancar)
    }

    /// Pone en el nodo lo que se ve de `s`.
    fn pintar(&self, s: &Servicio, nodo: &Datos) {
        let lang = self.lang;
        let (estado, tono) = estado_de(s, lang);
        let on = self.al_arrancar(s);
        let pendiente = self.pendiente.contains_key(&s.nombre);
        nodo.poner("Nombre", s.nombre.clone());
        nodo.poner("Descripcion", s.sub());
        nodo.poner("Estado", estado);
        nodo.poner("Tono", tono);
        nodo.poner("AlArrancar", if on { "si" } else { "no" });
        nodo.poner("Esencial", if s.esencial { "si" } else { "no" });
        nodo.poner("Cambiado", if pendiente { "si" } else { "" });
        let started = s.ahora.as_ref().and_then(|x| x.started);
        nodo.poner("Desde", servicios::desde(started, self.ahora));
        let titulo = if s.exec.is_empty() {
            s.nombre.clone()
        } else {
            format!("{} · {}", s.nombre, s.exec)
        };
        nodo.poner("Titulo", titulo);
        let mut ayuda = por_que(s, self.ahora, lang);
        if pendiente {
            let cambio = if on {
                "arrancará al iniciar"
            } else {
                "no arrancará al iniciar"
            };
            ayuda = format!("· {}: {cambio}. {ayuda}", lang.s(Key::net_unapplied));
        } else if s.esencial {
            ayuda.push_str(" Es esencial: no se puede quitar del arranque.");
        }
        nodo.poner("Ayuda", ayuda);
        let verbo = match s.estado() {
            Estado::EnMarcha | Estado::Esperando => Key::mon_stop,
            _ => Key::mon_start,
        };
        nodo.poner("Arrancar", lang.s(verbo));
    }

    /// Lo que se eligio en «Al arrancar» de `nombre`: queda pendiente si no
    /// es lo que hay. Un esencial no se quita.
    fn elige(&mut self, nombre: &str, on: bool) {
        let Some(s) = self.filas.iter().find(|s| s.nombre == nombre).cloned() else {
            return;
        };
        if s.esencial && !on {
            if let Some(n) = self.nodos.get(nombre) {
                n.poner("AlArrancar", "si");
            }
            return;
        }
        if s.al_arrancar == on {
            self.pendiente.remove(nombre);
        } else {
            self.pendiente.insert(nombre.to_string(), on);
        }
        if let Some(n) = self.nodos.get(nombre).cloned() {
            self.pintar(&s, &n);
        }
        self.contar();
    }

    /// La lista que deja el filtro, con el elegido dentro de ella.
    fn listar(&self) {
        let filtro = self.datos.texto("Filtro").unwrap_or_default();
        let lista: Vec<Datos> = self
            .filas
            .iter()
            .filter(|s| match filtro.as_str() {
                "escritorio" => s.escritorio,
                "drivers" => s.udriver.is_some(),
                "parados" => s.estado() != Estado::EnMarcha,
                _ => true,
            })
            .filter_map(|s| self.nodos.get(&s.nombre).cloned())
            .collect();
        let elegido = match self.datos.leer("Elegido") {
            Some(Valor::Nodo(n)) if lista.contains(&n) => Some(n),
            _ => lista.first().cloned(),
        };
        self.datos.poner("Servicios", lista);
        match elegido {
            Some(n) => self.datos.poner("Elegido", n),
            None => self.datos.poner("Elegido", Datos::nuevo()),
        }
    }

    fn contar(&self) {
        let cuenta = |e: Estado| self.filas.iter().filter(|s| s.estado() == e).count();
        self.datos
            .poner("EnMarcha", cuenta(Estado::EnMarcha).to_string());
        self.datos
            .poner("Parados", cuenta(Estado::Parado).to_string());
        self.datos
            .poner("Abandonados", cuenta(Estado::Abandonado).to_string());
        self.datos
            .poner("SinAplicar", self.pendiente.len().to_string());
    }
}

impl Fuente for Servicios {
    fn refrescar(&mut self) {
        if self.leido.is_none_or(|t| t.elapsed() >= CADA) {
            self.leer();
        }
    }

    fn ordenar(&mut self, orden: &str) {
        match orden {
            "aplicar" => self.aplicar(),
            "deshacer" => self.deshacer(),
            "registro" => self.registro(),
            "reiniciar" => self.pedir(Some(Verb::Restart)),
            "iniciar-o-parar" => {
                let verbo = self.elegido().and_then(|s| match s.estado() {
                    Estado::EnMarcha | Estado::Esperando => Some(Verb::Stop),
                    Estado::Parado | Estado::Abandonado => Some(Verb::Start),
                    Estado::NoCargado => None,
                });
                self.pedir(verbo);
            }
            otra => self.avisar(
                &format!("La orden «{otra}» no la conoce esta página."),
                "aviso",
            ),
        }
    }
}

/// Lo que dice la columna Estado y su tono: los textos del panel de control,
/// con los colores por su papel (ámbar solo para lo que pide atención).
fn estado_de(s: &Servicio, lang: Lang) -> (&'static str, &'static str) {
    match s.estado() {
        Estado::EnMarcha => (lang.s(Key::mon_running), "bien"),
        Estado::Esperando => (lang.s(Key::panel_svc_waiting), "acento"),
        Estado::Parado if s.tipo == "oneshot" => (lang.s(Key::panel_svc_done), "tenue"),
        Estado::Parado => (lang.s(Key::panel_svc_stopped), "aviso"),
        Estado::Abandonado => (lang.s(Key::panel_svc_given_up), "peligro"),
        Estado::NoCargado if !s.al_arrancar => (lang.s(Key::hunt_sched_disabled), "tenue"),
        Estado::NoCargado => (lang.s(Key::panel_svc_not_loaded), "tenue"),
    }
}

fn por_que(s: &Servicio, ahora: u64, lang: Lang) -> String {
    let started = s.ahora.as_ref().and_then(|x| x.started);
    let key = match s.estado() {
        Estado::EnMarcha => {
            return lang
                .s(Key::panel_svc_why_running)
                .replace("{}", &servicios::desde(started, ahora));
        }
        Estado::Esperando => Key::panel_svc_why_waiting,
        Estado::Parado if s.tipo == "oneshot" => Key::panel_svc_why_done,
        Estado::Parado => Key::panel_svc_why_stopped,
        Estado::Abandonado => Key::panel_svc_why_given_up,
        Estado::NoCargado if !s.al_arrancar => Key::panel_svc_why_off,
        Estado::NoCargado => Key::panel_svc_why_new,
    };
    lang.s(key).to_string()
}

fn ahora() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn carpeta(nombre: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("lunarpagina-serv-{nombre}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("services")).unwrap();
        d
    }

    fn fuente(d: &std::path::Path) -> (Datos, Servicios) {
        let s = d.join("services");
        std::fs::write(
            s.join("labwc.service"),
            "# labwc session.\nexec = /usr/bin/labwc\ntype = respawn\ndesktop = si\n",
        )
        .unwrap();
        std::fs::write(
            s.join("ntpd.service"),
            "# Network time.\nexec = /usr/sbin/ntpd\ntype = respawn\n",
        )
        .unwrap();
        std::fs::write(
            s.join("dbus.service"),
            "# Message bus.\nexec = /usr/bin/dbus-daemon\ntype = respawn\n",
        )
        .unwrap();
        std::fs::write(s.join("viejo.service.off"), "# Old.\nexec = /bin/true\n").unwrap();
        let datos = Datos::nuevo();
        let rutas = Rutas {
            dir: s,
            estado: d.join("estado"),
            esenciales: vec!["dbus".into()],
        };
        let f = Servicios::con_rutas(datos.clone(), Weak::new(), rutas, Lang::Es);
        (datos, f)
    }

    fn filas(datos: &Datos) -> Vec<Datos> {
        match datos.leer("Servicios") {
            Some(Valor::Lista(l)) => l.0.as_ref().clone(),
            _ => Vec::new(),
        }
    }

    fn fila(datos: &Datos, nombre: &str) -> Datos {
        filas(datos)
            .into_iter()
            .find(|n| n.texto("Nombre").as_deref() == Some(nombre))
            .unwrap()
    }

    #[test]
    fn lee_los_servicios_y_el_filtro_los_deja_ver() {
        let d = carpeta("filtro");
        let (datos, _f) = fuente(&d);
        assert_eq!(filas(&datos).len(), 4);
        assert_eq!(
            fila(&datos, "viejo").texto("AlArrancar").as_deref(),
            Some("no")
        );
        assert_eq!(
            fila(&datos, "dbus").texto("Esencial").as_deref(),
            Some("si")
        );
        datos.poner("Filtro", "escritorio");
        let n: Vec<String> = filas(&datos)
            .iter()
            .filter_map(|n| n.texto("Nombre"))
            .collect();
        assert_eq!(n, vec!["labwc"]);
        // El elegido queda dentro de lo que se ve.
        match datos.leer("Elegido") {
            Some(Valor::Nodo(e)) => assert_eq!(e.texto("Nombre").as_deref(), Some("labwc")),
            otro => panic!("{otro:?}"),
        }
    }

    #[test]
    fn lo_elegido_queda_sin_aplicar_hasta_aplicar() {
        let d = carpeta("aplicar");
        let (datos, mut f) = fuente(&d);
        let ntpd = fila(&datos, "ntpd");
        ntpd.poner("AlArrancar", "no");
        assert_eq!(ntpd.texto("Cambiado").as_deref(), Some("si"));
        assert_eq!(datos.texto("SinAplicar").as_deref(), Some("1"));
        assert!(ntpd.texto("Ayuda").unwrap().contains("no arrancará"));
        // Volver a como estaba lo quita de la cuenta.
        ntpd.poner("AlArrancar", "si");
        assert_eq!(datos.texto("SinAplicar").as_deref(), Some("0"));
        ntpd.poner("AlArrancar", "no");
        // Releer no pierde lo elegido.
        f.leer();
        assert_eq!(
            fila(&datos, "ntpd").texto("AlArrancar").as_deref(),
            Some("no")
        );
        f.ordenar("aplicar");
        assert!(d.join("services/ntpd.service.off").exists());
        assert!(!d.join("services/ntpd.service").exists());
        assert_eq!(datos.texto("SinAplicar").as_deref(), Some("0"));
        assert_eq!(fila(&datos, "ntpd").texto("Cambiado").as_deref(), Some(""));
    }

    #[test]
    fn un_esencial_no_se_quita_del_arranque() {
        let d = carpeta("esencial");
        let (datos, mut f) = fuente(&d);
        let dbus = fila(&datos, "dbus");
        dbus.poner("AlArrancar", "no");
        assert_eq!(dbus.texto("AlArrancar").as_deref(), Some("si"));
        assert_eq!(datos.texto("SinAplicar").as_deref(), Some("0"));
        f.ordenar("aplicar");
        assert!(d.join("services/dbus.service").exists());
    }
}
