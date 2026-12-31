//! **El color del codigo**: cada linea de un fichero en trozos con su papel,
//! para pintar el XAML, las claves y el Rust con cuatro tonos del tema y
//! ninguno mas.
//!
//! No es un resaltador general: conoce lo justo de cada formato para que se
//! lea de un vistazo que es etiqueta, que es atributo y que es valor.

/// El papel de un trozo; la vista le da el color del tema.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tinta {
    /// Una etiqueta de XAML, la cabecera de un bloque, una palabra de Rust.
    Etiqueta,
    /// Un atributo, una clave.
    Atributo,
    /// Lo demas: valores, cadenas, texto.
    Texto,
    /// Un comentario.
    Comentario,
}

/// En que formato esta escrito un fichero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Formato {
    Xaml,
    Claves,
    Rust,
}

pub type Linea = Vec<(String, Tinta)>;

fn empuja(linea: &mut Linea, texto: &str, tinta: Tinta) {
    if texto.is_empty() {
        return;
    }
    match linea.last_mut() {
        Some((t, k)) if *k == tinta => t.push_str(texto),
        _ => linea.push((texto.to_string(), tinta)),
    }
}

/// Las lineas de `texto`, en trozos.
pub fn colorear(texto: &str, formato: Formato) -> Vec<Linea> {
    match formato {
        Formato::Xaml => xaml(texto),
        Formato::Claves => texto.lines().map(claves).collect(),
        Formato::Rust => texto.lines().map(rust).collect(),
    }
}

/// `# comentario`, `[bloque]` y `clave = valor`.
fn claves(l: &str) -> Linea {
    let mut out = Linea::new();
    let t = l.trim_start();
    if t.starts_with('#') || t.starts_with("//") {
        empuja(&mut out, l, Tinta::Comentario);
    } else if t.starts_with('[') {
        empuja(&mut out, l, Tinta::Etiqueta);
    } else if let Some(i) = l.find('=') {
        let (k, v) = l.split_at(i);
        empuja(&mut out, k, Tinta::Atributo);
        empuja(&mut out, v, Tinta::Texto);
    } else {
        empuja(&mut out, l, Tinta::Texto);
    }
    out
}

const PALABRAS: [&str; 10] = [
    "let", "fn", "use", "mut", "move", "pub", "struct", "impl", "if", "match",
];

/// Comentarios `//`, cadenas y palabras reservadas.
fn rust(l: &str) -> Linea {
    let mut out = Linea::new();
    let mut resto = l;
    while !resto.is_empty() {
        if resto.starts_with("//") {
            empuja(&mut out, resto, Tinta::Comentario);
            break;
        }
        if let Some(r) = resto.strip_prefix('"') {
            // Hasta la comilla que no va escapada.
            let mut fin = r.len();
            let mut escapada = false;
            for (i, c) in r.char_indices() {
                if escapada {
                    escapada = false;
                } else if c == '\\' {
                    escapada = true;
                } else if c == '"' {
                    fin = i + 1;
                    break;
                }
            }
            let (cad, sigue) = resto.split_at(1 + fin.min(r.len()));
            empuja(&mut out, cad, Tinta::Texto);
            resto = sigue;
            continue;
        }
        let c = resto.chars().next().unwrap();
        if c.is_alphabetic() || c == '_' {
            let fin = resto
                .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                .unwrap_or(resto.len());
            let (palabra, sigue) = resto.split_at(fin);
            let tinta = if PALABRAS.contains(&palabra) {
                Tinta::Etiqueta
            } else {
                Tinta::Atributo
            };
            empuja(&mut out, palabra, tinta);
            resto = sigue;
            continue;
        }
        let (s, sigue) = resto.split_at(c.len_utf8());
        empuja(&mut out, s, Tinta::Texto);
        resto = sigue;
    }
    out
}

/// XAML: comentarios (que pueden ocupar varias lineas), etiquetas, atributos
/// y valores entre comillas.
fn xaml(texto: &str) -> Vec<Linea> {
    let mut lineas = Vec::new();
    let mut en_comentario = false;
    let mut en_etiqueta = false;
    for l in texto.lines() {
        let mut out = Linea::new();
        let mut resto = l;
        while !resto.is_empty() {
            if en_comentario {
                match resto.find("-->") {
                    Some(i) => {
                        empuja(&mut out, &resto[..i + 3], Tinta::Comentario);
                        resto = &resto[i + 3..];
                        en_comentario = false;
                    }
                    None => {
                        empuja(&mut out, resto, Tinta::Comentario);
                        resto = "";
                    }
                }
                continue;
            }
            if resto.starts_with("<!--") {
                en_comentario = true;
                continue;
            }
            if en_etiqueta {
                if let Some(r) = resto.strip_prefix("/>") {
                    empuja(&mut out, "/>", Tinta::Etiqueta);
                    resto = r;
                    en_etiqueta = false;
                } else if let Some(r) = resto.strip_prefix('>') {
                    empuja(&mut out, ">", Tinta::Etiqueta);
                    resto = r;
                    en_etiqueta = false;
                } else if let Some(r) = resto.strip_prefix('"') {
                    let fin = r.find('"').map(|i| i + 2).unwrap_or(resto.len());
                    empuja(&mut out, &resto[..fin], Tinta::Texto);
                    resto = &resto[fin..];
                } else if resto.starts_with(char::is_whitespace) {
                    let fin = resto
                        .find(|c: char| !c.is_whitespace())
                        .unwrap_or(resto.len());
                    empuja(&mut out, &resto[..fin], Tinta::Texto);
                    resto = &resto[fin..];
                } else {
                    let fin = resto
                        .find(|c: char| c == '"' || c == '>' || c == '/' || c.is_whitespace())
                        .unwrap_or(resto.len())
                        .max(1);
                    let (trozo, sigue) = resto.split_at(fin);
                    // El nombre del atributo y su `=`; los espacios, aparte.
                    let tinta = if trozo.trim().is_empty() {
                        Tinta::Texto
                    } else {
                        Tinta::Atributo
                    };
                    empuja(&mut out, trozo, tinta);
                    resto = sigue;
                }
                continue;
            }
            if resto.starts_with('<') {
                let fin = resto[1..]
                    .find(|c: char| c.is_whitespace() || c == '>' || c == '/')
                    .map(|i| i + 1)
                    .unwrap_or(resto.len());
                // `</Seccion` lleva su barra pegada.
                let fin = if resto[1..].starts_with('/') {
                    resto[2..]
                        .find(|c: char| c.is_whitespace() || c == '>')
                        .map(|i| i + 2)
                        .unwrap_or(resto.len())
                } else {
                    fin
                };
                empuja(&mut out, &resto[..fin], Tinta::Etiqueta);
                resto = &resto[fin..];
                en_etiqueta = true;
                continue;
            }
            let fin = resto.find('<').unwrap_or(resto.len());
            empuja(&mut out, &resto[..fin], Tinta::Texto);
            resto = &resto[fin..];
        }
        lineas.push(out);
    }
    lineas
}

#[cfg(test)]
mod tests {
    use super::*;
    use Tinta::*;

    fn de(l: &Linea) -> Vec<(&str, Tinta)> {
        l.iter().map(|(t, k)| (t.as_str(), *k)).collect()
    }

    #[test]
    fn el_xaml_separa_etiqueta_atributo_y_valor() {
        let l = colorear("  <Deslizador Clave=\"fondo.fps\"/>", Formato::Xaml);
        assert_eq!(
            de(&l[0]),
            [
                ("  ", Texto),
                ("<Deslizador", Etiqueta),
                (" ", Texto),
                ("Clave=", Atributo),
                ("\"fondo.fps\"", Texto),
                ("/>", Etiqueta),
            ]
        );
        let l = colorear("</Seccion>", Formato::Xaml);
        assert_eq!(de(&l[0]), [("</Seccion>", Etiqueta)]);
    }

    #[test]
    fn una_etiqueta_puede_seguir_en_la_linea_de_abajo() {
        let l = colorear("<Pagina A=\"1\"\n        B=\"2\">", Formato::Xaml);
        assert_eq!(
            de(&l[1]),
            [
                ("        ", Texto),
                ("B=", Atributo),
                ("\"2\"", Texto),
                (">", Etiqueta)
            ]
        );
    }

    #[test]
    fn un_comentario_largo_ocupa_sus_lineas() {
        let l = colorear("<!-- uno\n dos -->\n<A/>", Formato::Xaml);
        assert_eq!(de(&l[0]), [("<!-- uno", Comentario)]);
        assert_eq!(de(&l[1]), [(" dos -->", Comentario)]);
        assert_eq!(de(&l[2]), [("<A/>", Etiqueta)]);
    }

    #[test]
    fn las_claves_y_el_rust() {
        let l = colorear("# nota\n[ej.fps]\ntipo = elegir", Formato::Claves);
        assert_eq!(de(&l[0]), [("# nota", Comentario)]);
        assert_eq!(de(&l[1]), [("[ej.fps]", Etiqueta)]);
        assert_eq!(de(&l[2]), [("tipo ", Atributo), ("= elegir", Texto)]);
        let l = colorear("let d = Datos::con(\"a\\\"b\"); // fin", Formato::Rust);
        assert_eq!(l[0][0], ("let".to_string(), Etiqueta));
        assert!(de(&l[0])
            .iter()
            .any(|(t, k)| *k == Texto && t.contains("\"a\\\"b\"")));
        assert_eq!(l[0].last().unwrap().1, Comentario);
    }
}
