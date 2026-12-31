//! **La fuente `claves`**: los ajustes de `claves.d` como datos de pagina,
//! para los controles de editar de LunUI (`<Interruptor Clave="...">` y
//! compañia).
//!
//! Lee, escribe y aplica con `lunarbar::claves`, lo mismo que el panel de
//! control: los dos enseñan los mismos bloques y no pueden contar cosas
//! distintas. Aqui solo se pasan a campos con nombre y se lleva la cuenta de
//! lo que aun no se ha aplicado.
//!
//! Campos (los que esperan los controles; ver `lunui::pagina::ajustes`):
//! `Ajustes` (un nodo por clave), `Orden`, `Grupos`, `Filtro`, `SinAplicar`
//! (cuantos), `Total`, y las palabras `Si`, `No` y `SinAplicarTexto`.
//!
//! Ordenes: `aplicar` (escribe lo cambiado, como el APLICAR del panel) y
//! `deshacer` (vuelve a lo que habia).

use crate::fuentes::Fuente;
use lunarbar::claves::{self, Catalogo, Tipo};
use lunarbar::i18n::{Key, Lang};
#[cfg(test)]
use lunui::pagina::Valor;
use lunui::pagina::{Datos, PaginaViva};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

/// Cada cuanto se vuelve a leer lo que dicen los ficheros, por si alguien lo
/// cambio por fuera (el panel, `eclipse-look`, a mano).
const CADA: Duration = Duration::from_secs(5);

/// Un ajuste que se ve en la pagina: su bloque y su nodo.
struct Ajuste {
    indice: usize,
    id: String,
    nodo: Datos,
}

/// Lo que comparten la fuente y los vigias de los nodos.
struct Estado {
    raiz: Datos,
    ajustes: Vec<Ajuste>,
    /// Lo que dice el fichero de cada ajuste: lo que hay aplicado.
    leidos: HashMap<String, String>,
}

impl Estado {
    /// Marca los cambiados y cuenta los que faltan por aplicar.
    fn recontar(&self) {
        let mut n = 0;
        for a in &self.ajustes {
            let valor = a.nodo.texto("Valor").unwrap_or_default();
            let cambiado = self.leidos.get(&a.id).is_some_and(|l| *l != valor);
            a.nodo.poner("Cambiado", if cambiado { "si" } else { "" });
            n += cambiado as usize;
        }
        self.raiz.poner("SinAplicar", n.to_string());
    }
}

pub struct Claves {
    estado: Rc<RefCell<Estado>>,
    cat: Rc<Catalogo>,
    viva: Weak<PaginaViva>,
    lang: Lang,
    _vigias: Vec<Rc<dyn Fn()>>,
    leido: Instant,
    reabrir: bool,
}

/// El tipo de un bloque como lo nombran los datos, si es de los que se
/// editan en una pagina.
fn tipo_de(t: &Tipo) -> Option<(&'static str, Option<(i64, i64, i64)>)> {
    match t {
        Tipo::Elegir => Some(("elegir", None)),
        Tipo::SiNo => Some(("si-no", None)),
        Tipo::Numero { min, max, paso } => Some(("numero", Some((*min, *max, *paso)))),
        _ => None,
    }
}

impl Claves {
    pub fn nueva(raiz: Datos, viva: Weak<PaginaViva>) -> Self {
        let dirs: Vec<&Path> = claves::DIRS.iter().map(Path::new).collect();
        Self::con_catalogo(raiz, viva, Catalogo::carga(&dirs), Lang::current())
    }

    /// Con un catalogo dado: lo que usan las pruebas.
    pub fn con_catalogo(raiz: Datos, viva: Weak<PaginaViva>, cat: Catalogo, lang: Lang) -> Self {
        let en = lang == Lang::En;
        let (si, no) = if en { ("On", "Off") } else { ("Sí", "No") };
        raiz.poner("Si", si);
        raiz.poner("No", no);
        raiz.poner("SinAplicarTexto", lang.s(Key::net_unapplied));

        let ajustes_nodo = Datos::nuevo();
        let mut ajustes = Vec::new();
        let mut leidos = HashMap::new();
        let mut orden = Vec::new();
        for (i, c) in cat.claves.iter().enumerate() {
            let Some((tipo, rango)) = tipo_de(&c.tipo) else {
                continue;
            };
            let nodo = Datos::nuevo();
            nodo.poner("Id", c.id.clone());
            nodo.poner("Nombre", c.nombre(en).to_string());
            nodo.poner("Ayuda", c.ayuda(en).to_string());
            nodo.poner("Tipo", tipo);
            if let Some((min, max, paso)) = rango {
                nodo.poner("Min", min.to_string());
                nodo.poner("Max", max.to_string());
                nodo.poner("Paso", paso.to_string());
            }
            let valores: Vec<Datos> = c
                .valores
                .iter()
                .map(|v| {
                    let n = Datos::nuevo();
                    n.poner("V", v.v.clone());
                    n.poner("Etiqueta", if en { v.en.clone() } else { v.es.clone() });
                    n
                })
                .collect();
            nodo.poner("Valores", valores);
            let valor = claves::valor_leido(c);
            nodo.poner("Valor", valor.clone());
            nodo.poner("Cambiado", "");
            nodo.poner("Visible", "si");
            leidos.insert(c.id.clone(), valor);
            ajustes_nodo.poner(&c.id, nodo.clone());
            orden.push(nodo.clone());
            ajustes.push(Ajuste {
                indice: i,
                id: c.id.clone(),
                nodo,
            });
        }
        let grupos = Datos::nuevo();
        for (g, gr) in cat.grupos.iter().enumerate() {
            let n = Datos::nuevo();
            n.poner("Nombre", gr.nombre(en).to_string());
            // Los que se editan en una pagina: un «abrir» del grupo no cuenta.
            let total = cat
                .del_grupo(g)
                .into_iter()
                .filter(|&i| tipo_de(&cat.claves[i].tipo).is_some())
                .count();
            n.poner("Total", total.to_string());
            grupos.poner(&gr.id, n);
        }
        raiz.poner("Ajustes", ajustes_nodo);
        raiz.poner("Orden", orden);
        raiz.poner("Grupos", grupos);
        raiz.poner("Total", ajustes.len().to_string());
        if raiz.texto("Filtro").is_none() {
            raiz.poner("Filtro", "");
        }

        let estado = Rc::new(RefCell::new(Estado {
            raiz: raiz.clone(),
            ajustes,
            leidos,
        }));
        let cat = Rc::new(cat);
        let mut vigias: Vec<Rc<dyn Fn()>> = Vec::new();
        // Un valor que cambia (lo escribio un control): se recuenta.
        let nodos: Vec<Datos> = estado
            .borrow()
            .ajustes
            .iter()
            .map(|a| a.nodo.clone())
            .collect();
        for nodo in nodos {
            let estado = Rc::downgrade(&estado);
            vigias.push(nodo.vigilar("Valor", move || {
                if let Some(e) = estado.upgrade() {
                    e.borrow().recontar();
                }
            }));
        }
        // El filtro: lo que no encaja se oculta. Busca igual que el campo de
        // busqueda del panel (nombre, clave, fichero y ayuda, sin tildes).
        {
            let estado_debil = Rc::downgrade(&estado);
            let cat = cat.clone();
            let raiz_f = raiz.clone();
            let filtrar = move || {
                let Some(e) = estado_debil.upgrade() else {
                    return;
                };
                let q = raiz_f.texto("Filtro").unwrap_or_default();
                let quedan: Vec<usize> = if q.trim().is_empty() {
                    (0..cat.claves.len()).collect()
                } else {
                    cat.busca(&q)
                };
                for a in &e.borrow().ajustes {
                    let ve = quedan.contains(&a.indice);
                    a.nodo.poner("Visible", if ve { "si" } else { "no" });
                }
            };
            filtrar();
            vigias.push(raiz.vigilar("Filtro", filtrar));
        }
        estado.borrow().recontar();
        Claves {
            estado,
            cat,
            viva,
            lang,
            _vigias: vigias,
            leido: Instant::now(),
            reabrir: false,
        }
    }

    fn avisar(&self, texto: &str, tono: &str) {
        if let Some(viva) = self.viva.upgrade() {
            viva.avisar(texto, tono);
        }
    }

    /// Escribe lo cambiado, bloque a bloque: lo que falla se dice y se queda
    /// sin aplicar; lo demas pasa a ser lo leido.
    pub fn aplicar(&mut self) {
        let pendientes: Vec<(usize, String, String)> = {
            let e = self.estado.borrow();
            e.ajustes
                .iter()
                .filter(|a| a.nodo.texto("Cambiado").as_deref() == Some("si"))
                .map(|a| {
                    (
                        a.indice,
                        a.id.clone(),
                        a.nodo.texto("Valor").unwrap_or_default(),
                    )
                })
                .collect()
        };
        if pendientes.is_empty() {
            return;
        }
        let mut fallos = Vec::new();
        let mut hechos = 0;
        let mut al_reiniciar = false;
        for (i, id, v) in pendientes {
            let c = &self.cat.claves[i];
            match claves::aplica(c, &v) {
                Ok(()) => {
                    hechos += 1;
                    self.reabrir |= c.reabrir;
                    al_reiniciar |= c.reinicio;
                    self.estado.borrow_mut().leidos.insert(id, v);
                }
                Err(e) => fallos.push(e),
            }
        }
        self.estado.borrow().recontar();
        if let Some(f) = fallos.first() {
            self.avisar(f, "peligro");
        } else {
            let mut t = format!("{hechos} {}", self.lang.s(Key::hunt_applied));
            if al_reiniciar {
                t = format!("{t} · {}", self.lang.s(Key::panel_on_reboot));
            }
            self.avisar(&t, "bien");
        }
    }

    /// Vuelve todo a lo que dicen los ficheros.
    pub fn deshacer(&mut self) {
        let vuelta: Vec<(Datos, String)> = {
            let e = self.estado.borrow();
            e.ajustes
                .iter()
                .filter_map(|a| e.leidos.get(&a.id).map(|l| (a.nodo.clone(), l.clone())))
                .collect()
        };
        for (nodo, v) in vuelta {
            nodo.poner("Valor", v);
        }
        self.avisar(self.lang.s(Key::panel_undone), "tenue");
    }

    /// Vuelve a leer los ficheros: lo que cambio por fuera se ve, sin tocar
    /// lo que aun no se ha aplicado aqui.
    fn releer(&mut self) {
        self.leido = Instant::now();
        let cambios: Vec<(Datos, String, String, bool)> = {
            let e = self.estado.borrow();
            e.ajustes
                .iter()
                .filter_map(|a| {
                    let nuevo = claves::valor_leido(&self.cat.claves[a.indice]);
                    let antes = e.leidos.get(&a.id)?;
                    let sin_tocar = a.nodo.texto("Cambiado").as_deref() != Some("si");
                    (nuevo != *antes).then(|| (a.nodo.clone(), a.id.clone(), nuevo, sin_tocar))
                })
                .collect()
        };
        for (nodo, id, nuevo, sin_tocar) in cambios {
            self.estado.borrow_mut().leidos.insert(id, nuevo.clone());
            if sin_tocar {
                nodo.poner("Valor", nuevo);
            }
        }
        self.estado.borrow().recontar();
    }

    /// El nodo de un ajuste, por su clave.
    #[cfg(test)]
    pub fn nodo(&self, id: &str) -> Option<Datos> {
        self.estado
            .borrow()
            .ajustes
            .iter()
            .find(|a| a.id == id)
            .map(|a| a.nodo.clone())
    }
}

impl Fuente for Claves {
    fn refrescar(&mut self) {
        if self.leido.elapsed() >= CADA {
            self.releer();
        }
    }

    fn ordenar(&mut self, orden: &str) {
        match orden {
            "aplicar" => self.aplicar(),
            "deshacer" => self.deshacer(),
            otra => self.avisar(
                &format!("La orden «{otra}» no la conoce esta página."),
                "aviso",
            ),
        }
    }

    fn reabrir(&mut self) -> bool {
        std::mem::take(&mut self.reabrir)
    }
}

/// Lo que vale un campo de texto de un nodo (para las pruebas).
#[cfg(test)]
fn campo(n: &Datos, c: &str) -> String {
    match n.leer(c) {
        Some(Valor::Texto(t)) => t,
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::{campo, Claves};
    use lunarbar::claves::Catalogo;
    use lunarbar::i18n::Lang;
    use lunui::pagina::{Datos, Valor};
    use std::rc::Weak;

    /// Un catalogo con un fichero de verdad en un directorio temporal.
    fn catalogo(dir: &std::path::Path) -> Catalogo {
        let mut cat = Catalogo::default();
        let fichero = dir.join("entorno");
        std::fs::write(&fichero, "LUNARBG_FPS=15\n").unwrap();
        let f = fichero.display();
        cat.lee_texto(
            &format!(
                "[grupo:fondo]\nes = Fondo de escritorio\n\n\
                 [fondo.fps]\ngrupo = fondo\nfichero = {f}\nclave = LUNARBG_FPS\ntipo = elegir\n\
                 valores = 4 8 15 24 30\ndefecto = 8\nes = Imágenes por segundo\nayuda = Más es más suave\n\n\
                 [fondo.reloj]\ngrupo = fondo\nfichero = {f}\nclave = LUNARBG_RELOJ\ntipo = si-no\n\
                 valores = si no\ndefecto = si\nes = Reloj en los anillos\n\n\
                 [red]\ngrupo = fondo\ntipo = abrir\norden = true\nes = Red\n"
            ),
            "prueba.claves",
        );
        assert!(cat.avisos.is_empty(), "{:?}", cat.avisos);
        cat
    }

    fn tmp(nombre: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("lunarpagina-{nombre}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn cada_ajuste_editable_es_un_nodo_con_su_valor_del_fichero() {
        let dir = tmp("nodos");
        let raiz = Datos::nuevo();
        let f = Claves::con_catalogo(raiz.clone(), Weak::new(), catalogo(&dir), Lang::Es);
        let fps = f.nodo("fondo.fps").expect("fondo.fps es editable");
        assert_eq!(campo(&fps, "Valor"), "15");
        assert_eq!(campo(&fps, "Tipo"), "elegir");
        assert_eq!(campo(&fps, "Nombre"), "Imágenes por segundo");
        // Un «abrir» no se edita en una pagina: no tiene nodo.
        assert!(f.nodo("red").is_none());
        assert_eq!(raiz.texto("Total").as_deref(), Some("2"));
        assert_eq!(raiz.texto("SinAplicar").as_deref(), Some("0"));
        match raiz.leer("Grupos") {
            Some(Valor::Nodo(g)) => match g.leer("fondo") {
                Some(Valor::Nodo(n)) => {
                    assert_eq!(n.texto("Nombre").as_deref(), Some("Fondo de escritorio"));
                    // El «abrir» de la red no se edita aqui: no cuenta.
                    assert_eq!(n.texto("Total").as_deref(), Some("2"));
                }
                otro => panic!("grupo fondo: {otro:?}"),
            },
            otro => panic!("Grupos: {otro:?}"),
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn un_cambio_se_cuenta_se_deshace_y_se_aplica_al_fichero() {
        let dir = tmp("aplicar");
        let raiz = Datos::nuevo();
        let mut f = Claves::con_catalogo(raiz.clone(), Weak::new(), catalogo(&dir), Lang::Es);
        let fps = f.nodo("fondo.fps").unwrap();
        fps.poner("Valor", "24");
        assert_eq!(campo(&fps, "Cambiado"), "si");
        assert_eq!(raiz.texto("SinAplicar").as_deref(), Some("1"));
        f.deshacer();
        assert_eq!(campo(&fps, "Valor"), "15");
        assert_eq!(raiz.texto("SinAplicar").as_deref(), Some("0"));

        fps.poner("Valor", "30");
        f.aplicar();
        assert_eq!(campo(&fps, "Cambiado"), "");
        assert_eq!(raiz.texto("SinAplicar").as_deref(), Some("0"));
        let texto = std::fs::read_to_string(dir.join("entorno")).unwrap();
        assert!(texto.contains("LUNARBG_FPS=30"), "{texto}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn el_filtro_oculta_lo_que_no_encaja() {
        let dir = tmp("filtro");
        let raiz = Datos::nuevo();
        let f = Claves::con_catalogo(raiz.clone(), Weak::new(), catalogo(&dir), Lang::Es);
        raiz.poner("Filtro", "reloj");
        assert_eq!(campo(&f.nodo("fondo.reloj").unwrap(), "Visible"), "si");
        assert_eq!(campo(&f.nodo("fondo.fps").unwrap(), "Visible"), "no");
        // Sin tildes: «imagenes» encuentra «Imágenes».
        raiz.poner("Filtro", "imagenes");
        assert_eq!(campo(&f.nodo("fondo.fps").unwrap(), "Visible"), "si");
        raiz.poner("Filtro", "");
        assert_eq!(campo(&f.nodo("fondo.reloj").unwrap(), "Visible"), "si");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn lo_que_cambia_por_fuera_se_ve_al_releer() {
        let dir = tmp("releer");
        let raiz = Datos::nuevo();
        let mut f = Claves::con_catalogo(raiz.clone(), Weak::new(), catalogo(&dir), Lang::Es);
        std::fs::write(dir.join("entorno"), "LUNARBG_FPS=4\nLUNARBG_RELOJ=no\n").unwrap();
        // Las imagenes por segundo se tocan aqui antes de releer: lo de
        // aqui manda, y sigue sin aplicar frente al fichero nuevo.
        let fps = f.nodo("fondo.fps").unwrap();
        fps.poner("Valor", "24");
        f.releer();
        assert_eq!(campo(&fps, "Valor"), "24");
        assert_eq!(campo(&fps, "Cambiado"), "si");
        // El reloj no se toco: se ve lo que dice el fichero.
        let reloj = f.nodo("fondo.reloj").unwrap();
        assert_eq!(campo(&reloj, "Valor"), "no");
        assert_eq!(campo(&reloj, "Cambiado"), "");
        let _ = std::fs::remove_dir_all(dir);
    }
}
