//! **Los datos de un ejemplo**: lo que leen los `{Binding}` de su fichero.
//!
//! Dos formas, las mismas que tiene un programa de verdad:
//!
//! * `ejemplo.claves`: bloques de claves.d, para los controles de editar. Se
//!   leen con `lunarbar::claves`, el lector del panel de control, y se pasan a
//!   los campos que esperan los controles (`lunui::pagina::ajustes`). Aqui no
//!   se aplica nada: lo que se mueve se queda en memoria y se marca «sin
//!   aplicar», que es lo que se ve en una pagina de ajustes.
//! * `ejemplo.datos`: campos con nombre y listas, para todo lo demas.
//!
//! ```text
//! Total = 4               un campo
//! [Funciones]             una fila nueva de la lista «Funciones»
//! Nombre = NVIDIA RTX 4090
//! Ids    = 10de:2684
//! [Funciones]             y otra
//! Nombre = Intel I225-V
//! ```
//!
//! De `ejemplo.datos` sale tambien [`en_rust`]: el mismo arbol escrito con la
//! API de LunUI, para copiarlo a un programa.

use lunarbar::claves::{self, Catalogo, Tipo};
use lunui::pagina::Datos;
use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

/// Un campo o una fila de una lista, en el orden del fichero.
#[derive(Clone, Debug, PartialEq)]
pub enum Entrada {
    Campo(String, String),
    Fila(String, Vec<(String, String)>),
}

/// Lee un `ejemplo.datos`.
pub fn leer_datos(texto: &str) -> Result<Vec<Entrada>, String> {
    let mut salida: Vec<Entrada> = Vec::new();
    for (n, l) in texto.lines().enumerate() {
        let l = l.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        if let Some(lista) = l.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
            salida.push(Entrada::Fila(lista.trim().to_string(), Vec::new()));
            continue;
        }
        let Some((k, v)) = l.split_once('=') else {
            return Err(format!("linea {}: falta «=»", n + 1));
        };
        let par = (k.trim().to_string(), v.trim().to_string());
        match salida.last_mut() {
            Some(Entrada::Fila(_, campos)) => campos.push(par),
            _ => salida.push(Entrada::Campo(par.0, par.1)),
        }
    }
    Ok(salida)
}

/// Las entradas como un arbol de [`Datos`].
pub fn datos_de(entradas: &[Entrada]) -> Datos {
    let raiz = Datos::nuevo();
    let mut listas: Vec<(String, Vec<Datos>)> = Vec::new();
    for e in entradas {
        match e {
            Entrada::Campo(k, v) => raiz.poner(k, v.as_str()),
            Entrada::Fila(lista, campos) => {
                let fila = Datos::nuevo();
                for (k, v) in campos {
                    fila.poner(k, v.as_str());
                }
                match listas.iter_mut().find(|(n, _)| n == lista) {
                    Some((_, filas)) => filas.push(fila),
                    None => listas.push((lista.clone(), vec![fila])),
                }
            }
        }
    }
    for (n, filas) in listas {
        raiz.poner(&n, filas);
    }
    raiz
}

/// Una cadena de Rust con las comillas y barras escapadas.
fn cadena(s: &str) -> String {
    format!("{s:?}")
}

/// El mismo arbol, escrito con la API de LunUI.
pub fn en_rust(entradas: &[Entrada]) -> String {
    let mut s = String::from("let datos = Datos::nuevo();\n");
    let mut listas: Vec<(String, Vec<&Vec<(String, String)>>)> = Vec::new();
    for e in entradas {
        match e {
            Entrada::Campo(k, v) => {
                s += &format!("datos.poner({}, {});\n", cadena(k), cadena(v));
            }
            Entrada::Fila(lista, campos) => match listas.iter_mut().find(|(n, _)| n == lista) {
                Some((_, filas)) => filas.push(campos),
                None => listas.push((lista.clone(), vec![campos])),
            },
        }
    }
    for (n, filas) in listas {
        s += "datos.poner(";
        s += &cadena(&n);
        s += ", vec![\n";
        for campos in filas {
            let pares: Vec<String> = campos
                .iter()
                .map(|(k, v)| format!("({}, {})", cadena(k), cadena(v)))
                .collect();
            s += &format!("    Datos::con([{}]),\n", pares.join(", "));
        }
        s += "]);\n";
    }
    s += "let viva = PaginaViva::abrir(\"ejemplo.xaml\", datos, |orden| {\n";
    s += "    // lo que haga cada <Boton Orden=\"...\">\n";
    s += "});";
    s
}

/// Lo que se cuenta en lugar del codigo cuando los datos son claves.
pub fn en_rust_de_claves(en: bool) -> String {
    if en {
        "// Datos=\"claves\": the blocks of claves.d.\n\
         // Copy ejemplo.claves to /etc/eclipse/claves.d/\n\
         // and open the page with:\n\
         //   eclipse-pagina /path/ejemplo.xaml\n\
         // lunarpagina fills it, applies and undoes."
            .into()
    } else {
        "// Datos=\"claves\": los bloques de claves.d.\n\
         // Copia ejemplo.claves a /etc/eclipse/claves.d/\n\
         // y abre la pagina con:\n\
         //   eclipse-pagina /ruta/ejemplo.xaml\n\
         // lunarpagina la rellena, aplica y deshace."
            .into()
    }
}

/// El tipo de un bloque como lo nombran los controles, si es de editar.
fn tipo_de(t: &Tipo) -> Option<(&'static str, Option<(i64, i64, i64)>)> {
    match t {
        Tipo::Elegir => Some(("elegir", None)),
        Tipo::SiNo => Some(("si-no", None)),
        Tipo::Numero { min, max, paso } => Some(("numero", Some((*min, *max, *paso)))),
        _ => None,
    }
}

/// Los datos de un `ejemplo.claves`, vivos: lo que los controles escriben se
/// cuenta como sin aplicar y el filtro oculta lo que no encaja. Hay que
/// guardar lo que devuelve mientras se enseñe el ejemplo: son los vigias.
pub struct DeClaves {
    pub raiz: Datos,
    pub avisos: Vec<String>,
    _vigias: Vec<Rc<dyn Fn()>>,
}

pub fn de_claves(texto: &str, origen: &str, en: bool, sin_aplicar: &[String]) -> DeClaves {
    let mut cat = Catalogo::default();
    cat.lee_texto(texto, origen);
    let raiz = Datos::nuevo();
    let (si, no) = if en { ("On", "Off") } else { ("Sí", "No") };
    raiz.poner("Si", si);
    raiz.poner("No", no);
    raiz.poner(
        "SinAplicarTexto",
        if en { "unapplied" } else { "sin aplicar" },
    );
    raiz.poner("Filtro", "");

    let ajustes = Datos::nuevo();
    let mut nodos: Vec<(usize, String, Datos, String)> = Vec::new();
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
        ajustes.poner(&c.id, nodo.clone());
        nodos.push((i, c.id.clone(), nodo, valor));
    }
    let grupos = Datos::nuevo();
    for (g, gr) in cat.grupos.iter().enumerate() {
        let n = Datos::nuevo();
        n.poner("Nombre", gr.nombre(en).to_string());
        let total = cat
            .del_grupo(g)
            .into_iter()
            .filter(|&i| tipo_de(&cat.claves[i].tipo).is_some())
            .count();
        n.poner("Total", total.to_string());
        grupos.poner(&gr.id, n);
    }
    raiz.poner("Ajustes", ajustes);
    raiz.poner(
        "Orden",
        nodos
            .iter()
            .map(|(_, _, n, _)| n.clone())
            .collect::<Vec<_>>(),
    );
    raiz.poner("Grupos", grupos);
    raiz.poner("Total", nodos.len().to_string());

    let forzados: HashSet<String> = sin_aplicar.iter().cloned().collect();
    let nodos = Rc::new(nodos);
    let recontar = {
        let nodos = nodos.clone();
        let raiz = raiz.clone();
        let forzados = forzados.clone();
        move || {
            let mut n = 0;
            for (_, id, nodo, leido) in nodos.iter() {
                let cambiado =
                    forzados.contains(id) || nodo.texto("Valor").is_some_and(|v| v != *leido);
                // Solo se escribe si cambia: poner avisa a quien mira, y el
                // vigia de «Valor» no tiene por que repintar el resto.
                let ahora = if cambiado { "si" } else { "" };
                if nodo.texto("Cambiado").as_deref() != Some(ahora) {
                    nodo.poner("Cambiado", ahora);
                }
                n += cambiado as usize;
            }
            raiz.poner("SinAplicar", n.to_string());
        }
    };
    recontar();
    let recontar: Rc<dyn Fn()> = Rc::new(recontar);
    let mut vigias: Vec<Rc<dyn Fn()>> = Vec::new();
    for (_, _, nodo, _) in nodos.iter() {
        let r = recontar.clone();
        vigias.push(nodo.vigilar("Valor", move || r()));
    }
    let avisos = cat.avisos.clone();
    // El filtro, como el de la pagina Apariencia: nombre, clave y ayuda.
    let cat = Rc::new(RefCell::new(cat));
    let filtrar = {
        let nodos = nodos.clone();
        let raiz_f = raiz.clone();
        move || {
            let q = raiz_f.texto("Filtro").unwrap_or_default();
            let cat = cat.borrow();
            let quedan: Vec<usize> = if q.trim().is_empty() {
                (0..cat.claves.len()).collect()
            } else {
                cat.busca(&q)
            };
            for (i, _, nodo, _) in nodos.iter() {
                let ve = if quedan.contains(i) { "si" } else { "no" };
                if nodo.texto("Visible").as_deref() != Some(ve) {
                    nodo.poner("Visible", ve);
                }
            }
        }
    };
    vigias.push(raiz.vigilar("Filtro", filtrar));
    DeClaves {
        raiz,
        avisos,
        _vigias: vigias,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunui::pagina::Valor;

    const DATOS: &str = "\
# muestra
Total = 2
[Filas]
Nombre = RTX 4090
Estado = funciona
[Filas]
Nombre = \"ALC1220\"
";

    #[test]
    fn los_datos_se_leen_en_campos_y_filas() {
        let e = leer_datos(DATOS).unwrap();
        assert_eq!(e[0], Entrada::Campo("Total".into(), "2".into()));
        let d = datos_de(&e);
        assert_eq!(d.texto("Total").as_deref(), Some("2"));
        let Some(Valor::Lista(filas)) = d.leer("Filas") else {
            panic!("Filas no es una lista");
        };
        assert_eq!(filas.0.len(), 2);
        assert_eq!(filas.0[1].texto("Nombre").as_deref(), Some("\"ALC1220\""));
        assert!(leer_datos("sin igual").is_err());
    }

    #[test]
    fn el_rust_dice_lo_mismo_que_el_fichero() {
        let r = en_rust(&leer_datos(DATOS).unwrap());
        assert!(r.contains("datos.poner(\"Total\", \"2\");"));
        assert!(r.contains("Datos::con([(\"Nombre\", \"RTX 4090\"), (\"Estado\", \"funciona\")])"));
        // Las comillas de un valor van escapadas: el codigo compila.
        assert!(r.contains("(\"Nombre\", \"\\\"ALC1220\\\"\")"));
        assert!(r.contains("PaginaViva::abrir(\"ejemplo.xaml\", datos"));
    }

    const CLAVES: &str = "\
[grupo:ejemplo]
es = Ejemplo
[ej.fps]
grupo = ejemplo
clave = fps
fichero = /tmp/no-existe
tipo = elegir
valores = 4 8 15
defecto = 8
es = Imágenes por segundo
ayuda = Más gasta más
[ej.animado]
grupo = ejemplo
clave = animado
fichero = /tmp/no-existe
tipo = si-no
valores = si no
defecto = si
es = Fondo animado
";

    #[test]
    fn las_claves_dan_los_campos_de_los_controles() {
        let d = de_claves(CLAVES, "t", false, &["ej.animado".into()]);
        let fps = match d.raiz.ruta("Ajustes.ej.fps") {
            Some(Valor::Nodo(n)) => n,
            _ => match d.raiz.leer("Ajustes") {
                Some(Valor::Nodo(a)) => match a.leer("ej.fps") {
                    Some(Valor::Nodo(n)) => n,
                    otro => panic!("ej.fps: {otro:?}"),
                },
                otro => panic!("Ajustes: {otro:?}"),
            },
        };
        assert_eq!(fps.texto("Valor").as_deref(), Some("8"));
        assert_eq!(fps.texto("Tipo").as_deref(), Some("elegir"));
        // El forzado cuenta desde el principio.
        assert_eq!(d.raiz.texto("SinAplicar").as_deref(), Some("1"));
        fps.poner("Valor", "15");
        assert_eq!(fps.texto("Cambiado").as_deref(), Some("si"));
        assert_eq!(d.raiz.texto("SinAplicar").as_deref(), Some("2"));
        fps.poner("Valor", "8");
        assert_eq!(d.raiz.texto("SinAplicar").as_deref(), Some("1"));
        d.raiz.poner("Filtro", "animado");
        assert_eq!(fps.texto("Visible").as_deref(), Some("no"));
        d.raiz.poner("Filtro", "");
        assert_eq!(fps.texto("Visible").as_deref(), Some("si"));
        assert!(d.avisos.is_empty(), "{:?}", d.avisos);
    }
}
