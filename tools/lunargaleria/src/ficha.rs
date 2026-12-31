//! **La ficha de un control**: lo que la galeria cuenta de el, escrito como
//! datos y no como codigo.
//!
//! Cada control es una carpeta de `ejemplos/` con un fichero `ficha` y, si
//! LunUI ya lo tiene, su ejemplo (`ejemplo.xaml`) y los datos del ejemplo
//! (`ejemplo.claves` o `ejemplo.datos`). Añadir un control a la galeria es
//! añadir una carpeta: el programa no tiene la lista en ningun sitio.
//!
//! ```text
//! nombre      = Deslizador
//! grupo       = editar            # pagina | datos | editar | por-hacer
//! fuente      = src/pagina/ajustes.rs
//! descripcion = Un riel que solo se para en los valores admitidos.
//! descripcion = (otra linea: se juntan con un espacio)
//! propiedad   = Clave | texto | el ajuste que muestra; obligatoria
//! tecla       = ← → | un valor
//! falta       = ↑ ↓ | aun sin teclado        # una tecla que todavia no hace nada
//! sin-aplicar = estado.cambiado              # nodos que salen como sin aplicar
//! ```
//!
//! Cada linea de texto puede ir tambien en ingles con `.en` detras de la
//! clave (`descripcion.en = ...`); sin ella, el ingles enseña la española.

use std::path::{Path, PathBuf};

/// A que grupo de la lista va un control.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Grupo {
    Pagina,
    Datos,
    Editar,
    PorHacer,
}

impl Grupo {
    pub const TODOS: [Grupo; 4] = [Grupo::Pagina, Grupo::Datos, Grupo::Editar, Grupo::PorHacer];

    fn de(s: &str) -> Option<Grupo> {
        match s {
            "pagina" => Some(Grupo::Pagina),
            "datos" => Some(Grupo::Datos),
            "editar" => Some(Grupo::Editar),
            "por-hacer" => Some(Grupo::PorHacer),
            _ => None,
        }
    }
}

/// Una tecla (o un gesto del raton) y lo que hace.
#[derive(Clone, Debug, PartialEq)]
pub struct Tecla {
    pub tecla: String,
    pub hace: String,
    /// Todavia no hace nada: la galeria lo enseña apagado.
    pub falta: bool,
}

/// De donde salen los datos del ejemplo.
#[derive(Clone, Debug, PartialEq)]
pub enum Fuente {
    /// `ejemplo.claves`: bloques de claves.d, como los de la pagina Apariencia.
    Claves(PathBuf),
    /// `ejemplo.datos`: campos con nombre y listas (ver `muestra`).
    Datos(PathBuf),
    /// Sin datos.
    Ninguna,
}

#[derive(Clone, Debug)]
pub struct Ficha {
    /// El nombre de la carpeta, sin el numero de delante.
    pub id: String,
    pub dir: PathBuf,
    pub nombre: String,
    pub grupo: Grupo,
    pub fuente: String,
    pub descripcion: String,
    /// Nombre, tipo y para que sirve.
    pub propiedades: Vec<[String; 3]>,
    pub teclas: Vec<Tecla>,
    pub sin_aplicar: Vec<String>,
}

impl Ficha {
    /// El fichero del ejemplo, si el control lo tiene.
    pub fn xaml(&self) -> Option<PathBuf> {
        let p = self.dir.join("ejemplo.xaml");
        p.is_file().then_some(p)
    }

    pub fn datos(&self) -> Fuente {
        let c = self.dir.join("ejemplo.claves");
        if c.is_file() {
            return Fuente::Claves(c);
        }
        let d = self.dir.join("ejemplo.datos");
        if d.is_file() {
            return Fuente::Datos(d);
        }
        Fuente::Ninguna
    }

    /// Lo que dice la busqueda: el nombre y la descripcion, sin tildes.
    pub fn encaja(&self, q: &str) -> bool {
        let hay = lunarbar::claves::minus(&format!("{} {}", self.nombre, self.descripcion));
        q.split_whitespace()
            .all(|w| hay.contains(lunarbar::claves::minus(w).as_str()))
    }
}

/// `clave = valor` de una linea, sin comentarios. Un `#` despues del valor
/// es comentario solo si lleva un espacio delante, para que `#38e1ff` no lo
/// sea.
fn linea(l: &str) -> Option<(&str, &str)> {
    let l = l.trim();
    if l.is_empty() || l.starts_with('#') {
        return None;
    }
    let (k, v) = l.split_once('=')?;
    let v = match v.find(" #") {
        Some(i) => &v[..i],
        None => v,
    };
    Some((k.trim(), v.trim()))
}

/// Los valores de una clave en el idioma pedido: los `.en` si es ingles y
/// los hay, si no los españoles.
fn valores<'a>(pares: &[(&'a str, &'a str)], clave: &str, en: bool) -> Vec<&'a str> {
    let de = |k: &str| -> Vec<&'a str> {
        pares
            .iter()
            .filter(|(c, _)| *c == k)
            .map(|(_, v)| *v)
            .collect()
    };
    if en {
        let ingles = de(&format!("{clave}.en"));
        if !ingles.is_empty() {
            return ingles;
        }
    }
    de(clave)
}

/// `a | b | c` en sus trozos.
fn trozos(v: &str) -> Vec<String> {
    v.split('|').map(|t| t.trim().to_string()).collect()
}

/// Lee una ficha. `id` y `dir` son los de su carpeta.
pub fn leer(texto: &str, id: &str, dir: &Path, en: bool) -> Result<Ficha, String> {
    let pares: Vec<(&str, &str)> = texto.lines().filter_map(linea).collect();
    let uno = |k: &str| valores(&pares, k, en).first().map(|s| s.to_string());
    let nombre = uno("nombre").ok_or("falta «nombre»")?;
    let grupo = uno("grupo").ok_or("falta «grupo»")?;
    let grupo = Grupo::de(&grupo).ok_or_else(|| format!("grupo «{grupo}» no existe"))?;
    let mut propiedades = Vec::new();
    for p in valores(&pares, "propiedad", en) {
        let t = trozos(p);
        let [a, b, c] = t.as_slice() else {
            return Err(format!("«propiedad = {p}»: van tres trozos con «|»"));
        };
        propiedades.push([a.clone(), b.clone(), c.clone()]);
    }
    let mut teclas = Vec::new();
    // En el orden del fichero, las que hay y las que faltan mezcladas.
    let elegidas: Vec<(&str, &str)> = {
        let base = if en
            && pares
                .iter()
                .any(|(k, _)| *k == "tecla.en" || *k == "falta.en")
        {
            ("tecla.en", "falta.en")
        } else {
            ("tecla", "falta")
        };
        pares
            .iter()
            .filter(|(k, _)| *k == base.0 || *k == base.1)
            .map(|(k, v)| (if *k == base.0 { "tecla" } else { "falta" }, *v))
            .collect()
    };
    for (k, v) in elegidas {
        let t = trozos(v);
        let [a, b] = t.as_slice() else {
            return Err(format!("«{k} = {v}»: van dos trozos con «|»"));
        };
        teclas.push(Tecla {
            tecla: a.clone(),
            hace: b.clone(),
            falta: k == "falta",
        });
    }
    Ok(Ficha {
        id: id.to_string(),
        dir: dir.to_path_buf(),
        nombre,
        grupo,
        fuente: uno("fuente").unwrap_or_default(),
        descripcion: valores(&pares, "descripcion", en).join(" "),
        propiedades,
        teclas,
        sin_aplicar: valores(&pares, "sin-aplicar", false)
            .iter()
            .flat_map(|v| v.split_whitespace().map(str::to_string))
            .collect(),
    })
}

/// `03-deslizador` -> `deslizador`: el numero solo ordena.
fn id_de(carpeta: &str) -> &str {
    match carpeta.split_once('-') {
        Some((n, resto)) if n.chars().all(|c| c.is_ascii_digit()) => resto,
        _ => carpeta,
    }
}

/// Todas las fichas de `dir`, por grupo y por el orden de sus carpetas. Una
/// carpeta con la ficha mal escrita no se calla: sale en `avisos`.
pub fn todas(dir: &Path, en: bool) -> (Vec<Ficha>, Vec<String>) {
    let mut carpetas: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|r| {
            r.flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect()
        })
        .unwrap_or_default();
    carpetas.sort();
    let mut fichas = Vec::new();
    let mut avisos = Vec::new();
    for c in carpetas {
        let Some(nombre) = c.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let id = id_de(nombre).to_string();
        match std::fs::read_to_string(c.join("ficha")) {
            Ok(t) => match leer(&t, &id, &c, en) {
                Ok(f) => fichas.push(f),
                Err(e) => avisos.push(format!("{}: {e}", c.display())),
            },
            Err(e) => avisos.push(format!("{}/ficha: {e}", c.display())),
        }
    }
    fichas.sort_by_key(|f| f.grupo);
    (fichas, avisos)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FICHA: &str = "\
# un comentario
nombre      = Deslizador
grupo       = editar
fuente      = src/pagina/ajustes.rs
descripcion = Un riel que solo se para
descripcion = en los valores admitidos.
descripcion.en = A rail that only stops on allowed values.
propiedad   = Clave | texto | el ajuste que muestra
tecla       = ← → | un valor
falta       = Re Pág | aún no   # comentario
tecla       = Inicio Fin | los extremos
sin-aplicar = a.b c.d
";

    #[test]
    fn una_ficha_se_lee_entera() {
        let f = leer(FICHA, "deslizador", Path::new("/x"), false).unwrap();
        assert_eq!(f.nombre, "Deslizador");
        assert_eq!(f.grupo, Grupo::Editar);
        assert_eq!(
            f.descripcion,
            "Un riel que solo se para en los valores admitidos."
        );
        assert_eq!(f.propiedades[0][2], "el ajuste que muestra");
        let teclas: Vec<_> = f
            .teclas
            .iter()
            .map(|t| (t.tecla.as_str(), t.falta))
            .collect();
        assert_eq!(
            teclas,
            [("← →", false), ("Re Pág", true), ("Inicio Fin", false)]
        );
        assert_eq!(f.sin_aplicar, ["a.b", "c.d"]);
    }

    #[test]
    fn el_ingles_sale_si_lo_hay_y_si_no_el_español() {
        let f = leer(FICHA, "d", Path::new("/x"), true).unwrap();
        assert_eq!(f.descripcion, "A rail that only stops on allowed values.");
        assert_eq!(f.nombre, "Deslizador");
        assert_eq!(f.propiedades[0][0], "Clave");
    }

    #[test]
    fn lo_mal_escrito_se_dice() {
        assert!(leer("grupo = editar", "x", Path::new("/x"), false).is_err());
        assert!(leer("nombre = X\ngrupo = otro", "x", Path::new("/x"), false).is_err());
        let e = leer(
            "nombre = X\ngrupo = datos\npropiedad = a | b",
            "x",
            Path::new("/x"),
            false,
        );
        assert!(e.unwrap_err().contains("tres trozos"));
    }

    #[test]
    fn el_numero_de_la_carpeta_solo_ordena() {
        assert_eq!(id_de("03-deslizador"), "deslizador");
        assert_eq!(id_de("arrastrar-y-soltar"), "arrastrar-y-soltar");
    }

    #[test]
    fn la_busqueda_no_mira_tildes() {
        let f = leer(FICHA, "d", Path::new("/x"), false).unwrap();
        assert!(f.encaja("RIEL valores"));
        assert!(f.encaja("deslizador"));
        assert!(!f.encaja("tabla"));
    }
}
