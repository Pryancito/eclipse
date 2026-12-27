//! What can be checked of a dmabuf importer with no card to import on.
//!
//! There is no `/dev/dri` in the container this was written in, so nothing
//! here opens a renderer. What is checked is the part that would be wrong in
//! a way his screen could not tell apart from a broken client: which node is
//! opened, and which way up the frame comes out.

use super::*;

#[test]
fn el_nodo_por_defecto_es_el_de_render_y_se_puede_cambiar() {
    std::env::remove_var("HELIOSC_RENDER");
    assert_eq!(
        ruta_del_nodo(),
        std::path::Path::new("/dev/dri/renderD128"),
        "el nodo de RENDER, no card0: importar no pide ser el amo de la sesion"
    );
    std::env::set_var("HELIOSC_RENDER", "/dev/dri/renderD129");
    assert_eq!(ruta_del_nodo(), std::path::Path::new("/dev/dri/renderD129"));
    // Vacia es como no estar: es lo que deja un envoltorio que la exporta.
    std::env::set_var("HELIOSC_RENDER", "");
    assert_eq!(ruta_del_nodo(), std::path::Path::new("/dev/dri/renderD128"));
    std::env::remove_var("HELIOSC_RENDER");
}

/// GL cuenta las filas desde ABAJO. Un cuadro copiado tal cual sale es la
/// ventana del cliente del reves, y eso parece un fallo DEL CLIENTE.
#[test]
fn un_cuadro_volteado_se_endereza_y_uno_derecho_no_se_toca() {
    // Dos filas de un pixel: la primera roja, la segunda azul.
    let rojo = [0u8, 0, 255, 255];
    let azul = [255u8, 0, 0, 255];
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&rojo);
    bytes.extend_from_slice(&azul);

    let derecho = endereza(&bytes, 1, 2, false);
    assert_eq!(
        &derecho[0..4],
        &rojo,
        "sin voltear, la primera fila es la primera"
    );

    let vuelto = endereza(&bytes, 1, 2, true);
    assert_eq!(
        &vuelto[0..4],
        &azul,
        "volteado, la ultima fila pasa a ser la primera"
    );
    assert_eq!(&vuelto[4..8], &rojo);
}

/// Una lectura corta no puede tumbar el compositor: pasa por el `commit` de
/// un cliente, y un panico ahi se lleva la sesion entera por un cliente.
#[test]
fn una_lectura_corta_no_entra_en_panico() {
    let corto = [1u8, 2, 3, 4];
    let v = endereza(&corto, 4, 4, true);
    assert_eq!(v.len(), 4 * 4 * 4, "del tamaño que dice el cuadro");
    assert_eq!(&v[0..4], &corto, "y con lo que hubiera");
}
