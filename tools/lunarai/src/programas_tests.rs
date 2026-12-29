use super::*;

fn crudos() -> Vec<(String, String)> {
    [
        ("Firefox", "eclipse-firefox"),
        ("Terminal", "eclipse-terminal"),
        ("", "nada"),
        ("Sin orden", "   "),
        ("Firefox", "otro-firefox"),
    ]
    .map(|(a, b)| (a.to_string(), b.to_string()))
    .to_vec()
}

/// Lo que no se puede abrir no entra: sin nombre no hay forma de pedirlo, y
/// sin orden no hay forma de abrirlo.
#[test]
fn lo_que_no_se_puede_abrir_no_entra() {
    let p = de(crudos());
    let nombres = nombres(&p);
    assert_eq!(nombres, ["Firefox", "Terminal"]);
}

/// **Dos entradas con el mismo nombre harian una gramatica ambigua**: el
/// modelo escribiria el nombre y no habria forma de saber cual pidio. Gana la
/// primera, que es la que el menu ensena antes.
#[test]
fn un_nombre_repetido_se_queda_en_uno() {
    let p = de(crudos());
    assert_eq!(p.iter().filter(|(n, _)| n == "Firefox").count(), 1);
    assert_eq!(orden_en(&p, "Firefox").as_deref(), Some("eclipse-firefox"));
}

/// La orden sale de la tabla, no del modelo: lo que el escribe es el nombre.
#[test]
fn la_orden_sale_de_la_tabla_y_no_del_modelo() {
    let p = de(crudos());
    assert_eq!(
        orden_en(&p, "Terminal").as_deref(),
        Some("eclipse-terminal")
    );
    // Un nombre que no esta no tiene orden. Es lo que convierte un nombre
    // inventado en «no pasa nada» en vez de en una linea de consola.
    assert_eq!(orden_en(&p, "rm -rf /"), None);
    assert_eq!(orden_en(&p, "firefox"), None, "el nombre es exacto");
}

/// El tope acota la ventana de contexto, no el menu.
#[test]
fn la_lista_esta_acotada() {
    let muchos: Vec<(String, String)> = (0..MAX_PROGRAMAS + 20)
        .map(|i| (format!("App {i}"), format!("app{i}")))
        .collect();
    let p = de(muchos);
    assert_eq!(p.len(), MAX_PROGRAMAS);
    // Y se queda con los primeros, que son los primeros del menu.
    assert_eq!(p[0].0, "App 0");
}

/// Sin `.desktop` no hay nada que abrir, y eso no es un error.
#[test]
fn sin_programas_la_lista_esta_vacia() {
    assert!(de(Vec::new()).is_empty());
    assert!(nombres(&[]).is_empty());
    assert_eq!(orden_en(&[], "Firefox"), None);
}
