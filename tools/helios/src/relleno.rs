//! Cazar la escena que el modelo compone **cuando no sabe y no lo dice**.
//!
//! Moebius, 28-dic, con dos capturas: escribio `hjklsblhsjkbhjbsjhsshvsjh` y en
//! vez del «no se» salio una calculadora con teclas «hj», «kl», «sb», «sj»,
//! «kb»... — **trozos de su propia palabra** — y con el titulo de la ventana
//! que tenia delante, «Calculadora Averronchante».
//!
//! Eso enseña lo que la puerta del «no se» no arregla sola: **un modelo con una
//! gramatica que le permite dibujar, dibuja**. La negativa es legal, pero la
//! escena tambien, y componer es lo que lleva haciendo todo el rato. Asi que
//! debajo hace falta una red que **no dependa de que colabore**: mirar lo que
//! escribio y ver si esta hecho con los dos unicos materiales que tenia a mano
//! cuando no entendio nada.
//!
//! Las dos señales son deliberadamente estrechas. Esto convierte una ventana en
//! un «no se», asi que **un falso positivo es peor que un fallo**: cada una
//! pide varias pruebas, y ninguna dispara con una escena que de verdad se
//! compuso.

use crate::escena::{Escena, Porque, Rendicion, Tipo};

/// Cuantos rotulos de trozos hacen falta para que sea un patron y no un azar.
const MINIMO_TROZOS: usize = 4;

/// Y que parte de los rotulos tienen que serlo.
const PARTE_DE_TROZOS: f32 = 0.5;

/// Longitud minima de un rotulo para contar: con uno o dos caracteres, las
/// coincidencias son casualidad (los digitos y los operadores de cualquier
/// calculadora caen en cualquier palabra larga).
const MINIMO_DEL_ROTULO: usize = 2;

/// Lo que de verdad dibujo el modelo, si lo que dibujo es relleno.
///
/// `None` es una escena compuesta de verdad, que es lo normal.
pub fn parece_relleno(es: &Escena, palabra: &str, foco_titulo: &str) -> Option<Rendicion> {
    if let Some(cuantos) = hecha_de_trozos(es, palabra) {
        return Some(Rendicion {
            no_se: format!(
                "the scene it composed is made out of pieces of the word itself \
                 ({cuantos} of its labels are)"
            ),
            porque: Porque::NoEntiendoLaPalabra,
            necesito: "a sentence saying what it is, or a picture of it".into(),
        });
    }
    if copio_el_foco(es, palabra, foco_titulo) {
        return Some(Rendicion {
            no_se: format!(
                "it composed the window that already had the focus («{}») instead of \
                 what was asked for",
                foco_titulo.trim()
            ),
            porque: Porque::NoEntiendoLaPalabra,
            necesito: "a sentence saying what it is, or a picture of it".into(),
        });
    }
    None
}

/// **Lo que le falta a una escena que se quedo en el principio**, dicho para
/// que el modelo la componga otra vez.
///
/// El 29-dic una calculadora salio con su pantalla y nada mas: una escena
/// valida, que se dibuja, y que no sirve. Son dos señales y ninguna mira la
/// palabra: una pantalla en la que no hay nada que pueda escribir, y una escena
/// que no llega a la cuarta parte de las formas que el propio modelo dijo en su
/// plano (`formas`), que siempre dice de menos.
pub fn se_quedo_corta(es: &Escena, formas: Option<usize>) -> Option<String> {
    let suya = |e: &&crate::escena::Elemento| {
        e.clase() == Some(Tipo::Campo) && e.canal.is_empty() && !e.nombre.is_empty()
    };
    let manda = es
        .elementos
        .iter()
        .any(|e| e.accion().is_some() || e.es_control());
    if let Some(c) = es.elementos.iter().find(suya).filter(|_| !manda) {
        return Some(format!(
            "it has the display «{}» and nothing that works it: the keys are missing",
            c.nombre
        ));
    }
    let hay = es.elementos.len();
    formas
        .filter(|f| hay * 4 <= *f)
        .map(|f| format!("it stops at {hay} elements, and the design you planned has about {f}"))
}

/// **Lo que se ve y no hace nada**, dicho para que el modelo lo arregle.
///
/// El 29-dic una graficadora salio con sus cajas de escribir, dos botones sin
/// accion y ninguna grafica: todo en su sitio y nada que funcione. Y otra, sin
/// botones siquiera, no usaba para nada lo que se escribia. Solo salta
/// si TODOS los botones estan muertos; uno suelto entre otros que van es un
/// descuido, y no vale otra composicion.
pub fn no_hace_nada(es: &Escena) -> Option<String> {
    let botones: Vec<_> = es
        .elementos
        .iter()
        .filter(|e| e.clase() == Some(Tipo::Boton))
        .collect();
    if botones.iter().any(|e| e.accion().is_some()) {
        return None;
    }
    let nombra = |e: &crate::escena::Elemento, n: &str| {
        e.valor == n
            || e.destino == n
            || e.texto.contains(&format!("{{{n}}}"))
            || [&e.formula, &e.formula_x, &e.formula_y]
                .iter()
                .any(|t| t.contains(n))
    };
    let sueltas = es.elementos.iter().filter(|e| {
        e.clase() == Some(Tipo::Entrada)
            && !es
                .elementos
                .iter()
                .any(|o| o.nombre != e.nombre && nombra(o, &e.nombre))
    });
    let junta = |v: Vec<&str>| v.join("», «");
    let sueltas: Vec<&str> = sueltas.map(|e| e.nombre.as_str()).take(4).collect();
    if botones.is_empty() && sueltas.is_empty() {
        return None;
    }
    let pulsa = format!(
        "nothing happens when «{}» is pressed: a «boton» needs an «accion» whose «destino» is \
         the name of something in the scene, and one that would do nothing is left out",
        junta(botones.iter().take(4).map(|e| e.texto.trim()).collect())
    );
    let escribe = format!(
        "nothing in it shows or uses what is typed in «{}»: «{{{}}}» in a «texto» shows it, and \
         in a «formula» draws it if it is a function",
        junta(sueltas.clone()),
        sueltas.first().unwrap_or(&"")
    );
    Some(match (botones.is_empty(), sueltas.is_empty()) {
        (true, _) => escribe,
        (_, true) => pulsa,
        _ => format!("{pulsa}; and {escribe}"),
    })
}

/// Los rotulos de la escena, los que un humano lee: lo que lleva un `boton`, un
/// `texto` o un `campo`. Lo demas no tiene palabras.
fn rotulos(es: &Escena) -> Vec<String> {
    es.elementos
        .iter()
        .filter(|e| {
            matches!(
                e.clase(),
                Some(Tipo::Boton) | Some(Tipo::Texto) | Some(Tipo::Campo)
            )
        })
        .map(|e| e.texto.trim().to_lowercase())
        .filter(|t| t.chars().count() >= MINIMO_DEL_ROTULO)
        .collect()
}

/// **La escena esta hecha con trozos de la palabra que se pidio.**
///
/// Es lo que hizo con `hjklsblhsjkbhjbsjhsshvsjh`: cortarla en silabas y poner
/// cada una en una tecla. Un modelo que entiende lo que le piden no saca sus
/// rotulos de las letras de la peticion.
///
/// **Una palabra COMPLETA de la peticion no cuenta**: pedir «panel de control
/// de red» y que salga un boton «red» es exactamente lo que tiene que pasar. Lo
/// que delata es el trozo que corta por la mitad.
fn hecha_de_trozos(es: &Escena, palabra: &str) -> Option<usize> {
    let p = palabra.trim().to_lowercase();
    if p.chars().count() < 8 {
        // En una palabra corta casi cualquier rotulo cae dentro por azar.
        return None;
    }
    let enteras: Vec<&str> = p.split_whitespace().collect();
    let rot = rotulos(es);
    if rot.len() < MINIMO_TROZOS {
        return None;
    }
    let trozos = rot
        .iter()
        .filter(|t| p.contains(t.as_str()) && !enteras.contains(&t.as_str()))
        .count();
    let bastantes = trozos >= MINIMO_TROZOS;
    let la_mayoria = trozos as f32 >= rot.len() as f32 * PARTE_DE_TROZOS;
    (bastantes && la_mayoria).then_some(trozos)
}

/// **Compuso la ventana que ya estaba delante.**
///
/// El foco va en la instruccion como contexto, y con una palabra que no dice
/// nada es el unico asidero que le queda: copia su titulo y hace otra vez lo
/// que ya habia. Lo que lo delata es que el titulo sea el del foco **y que la
/// palabra pedida no tenga nada que ver con el**, porque pedir «mas teclas»
/// sobre una calculadora si tiene que dar una calculadora.
fn copio_el_foco(es: &Escena, palabra: &str, foco_titulo: &str) -> bool {
    let foco = foco_titulo.trim().to_lowercase();
    let titulo = es.titulo.trim().to_lowercase();
    if foco.is_empty() || titulo.is_empty() || titulo != foco {
        return false;
    }
    // Si algo de lo que se pidio esta en ese titulo, componerlo era lo
    // razonable: no es que lo copiara, es que era eso.
    !palabra
        .to_lowercase()
        .split_whitespace()
        .any(|w| w.chars().count() >= 3 && foco.contains(w))
}

#[cfg(test)]
#[path = "relleno_tests.rs"]
mod tests;
