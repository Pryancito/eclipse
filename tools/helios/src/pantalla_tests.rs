//! What can be checked of a session backend with no card to run it on.
//!
//! There is no `/dev/dri` in the container this was written in, so nothing
//! here opens anything. What is checked is every DECISION: which connector,
//! which mode, and where a row of pixels lands -- which is the part that
//! would be wrong in a way a photo of his screen could not tell apart from
//! a driver bug.

use super::*;

fn mano(n: u32) -> connector::Handle {
    use smithay::reexports::drm::control::RawResourceHandle;
    connector::Handle::from(RawResourceHandle::try_from(n).unwrap())
}

#[test]
fn se_elige_el_conector_que_tiene_pantalla_enchufada() {
    let estados = [
        (mano(1), connector::State::Disconnected),
        (mano(2), connector::State::Connected),
        (mano(3), connector::State::Connected),
    ];
    assert_eq!(
        elige_conector(&estados),
        Some(mano(2)),
        "the first connected"
    );
}

#[test]
fn un_conector_sin_pantalla_no_vale_como_recambio() {
    // A mode set on a disconnected connector is a session nobody can see,
    // which from the outside looks exactly like Helios not starting.
    let estados = [
        (mano(1), connector::State::Disconnected),
        (mano(2), connector::State::Unknown),
    ];
    assert_eq!(elige_conector(&estados), None);
    assert_eq!(elige_conector(&[]), None);
}

#[test]
fn el_modo_es_el_que_el_monitor_prefiere() {
    let modos = [(1024, 768, 60, false), (1920, 1080, 60, true)];
    assert_eq!(elige_modo(&modos), Some(1));
}

#[test]
fn sin_preferido_se_coge_el_mas_grande_no_el_primero() {
    // The card lists modes in its own order and the first is promised
    // nothing. Taking it would put his 1080p screen at whatever came first.
    let modos = [
        (640, 480, 60, false),
        (1920, 1080, 60, false),
        (1280, 1024, 75, false),
    ];
    assert_eq!(elige_modo(&modos), Some(1));
    // Same size, the faster one.
    let modos = [(1920, 1080, 60, false), (1920, 1080, 144, false)];
    assert_eq!(elige_modo(&modos), Some(1));
}

#[test]
fn una_pantalla_sin_modos_no_es_una_pantalla() {
    assert_eq!(elige_modo(&[]), None);
}

#[test]
fn las_filas_van_al_pitch_de_la_tarjeta_no_al_ancho() {
    // A card rounds the row length up, so the bytes from one row to the next
    // are NOT width * 4. Writing at width * 4 into a wider buffer is the
    // classic slanted picture -- and on his screen it would look like a
    // driver bug, not like this.
    let (ancho, alto, pitch) = (3u32, 2u32, 16usize);
    let mut destino = vec![0u8; pitch * alto as usize];
    let origen: Vec<u8> = (0..(ancho * alto * 4) as u8).collect();
    vuelca_con_pitch(&mut destino, pitch, &origen, ancho, alto);
    assert_eq!(&destino[0..12], &origen[0..12], "the first row");
    assert_eq!(
        &destino[12..16],
        &[0, 0, 0, 0],
        "the padding was written over"
    );
    assert_eq!(&destino[16..28], &origen[12..24], "the second row");
}

#[test]
fn un_cuadro_que_no_cabe_no_se_sale_del_buffer() {
    // While a mode change is settling the frame and the buffer disagree, and
    // a compositor that wrote past its scanout buffer is a machine down, not
    // a glitch.
    let mut destino = vec![9u8; 16];
    vuelca_con_pitch(&mut destino, 8, &[1u8; 4096], 2, 100);
    // Two rows of eight bytes fit and are written; the ninety-eight rows
    // that do not fit stop the copy instead of running off the end.
    assert_eq!(destino, [1u8; 16], "the two rows that fit were not written");
    assert_eq!(destino.len(), 16, "the buffer grew");
    // A buffer that cannot hold even one row is left alone.
    let mut corto = vec![9u8; 4];
    vuelca_con_pitch(&mut corto, 8, &[1u8; 4096], 2, 100);
    assert_eq!(corto, [9u8; 4]);
    // A pitch narrower than a row is a card saying something impossible:
    // nothing is written rather than something crooked.
    let mut destino = vec![9u8; 64];
    vuelca_con_pitch(&mut destino, 4, &[1u8; 64], 4, 2);
    assert!(destino.iter().all(|&b| b == 9));
    // And a zero-wide frame divides nothing.
    vuelca_con_pitch(&mut destino, 16, &[], 0, 0);
    assert!(destino.iter().all(|&b| b == 9));
}

#[test]
fn la_tarjeta_por_defecto_es_card0_y_se_puede_cambiar() {
    std::env::remove_var("HELIOSC_TARJETA_DRM");
    assert_eq!(ruta_de_la_tarjeta(), Path::new("/dev/dri/card0"));
    std::env::set_var("HELIOSC_TARJETA_DRM", "/dev/dri/card1");
    assert_eq!(ruta_de_la_tarjeta(), Path::new("/dev/dri/card1"));
    // Empty is not a path: it is a variable somebody cleared.
    std::env::set_var("HELIOSC_TARJETA_DRM", "");
    assert_eq!(ruta_de_la_tarjeta(), Path::new("/dev/dri/card0"));
    std::env::remove_var("HELIOSC_TARJETA_DRM");
}

#[test]
fn el_puntero_no_se_sale_de_la_pantalla() {
    // libinput hands over a MOVEMENT, not a place: a pointer let past the
    // edge never comes back, which on his machine looks like the mouse
    // having died rather than like a bug here.
    assert_eq!(
        mueve_el_puntero((10.0, 10.0), (5.0, -3.0), 800, 600),
        (15.0, 7.0)
    );
    assert_eq!(
        mueve_el_puntero((0.0, 0.0), (-50.0, -50.0), 800, 600),
        (0.0, 0.0)
    );
    assert_eq!(
        mueve_el_puntero((799.0, 599.0), (50.0, 50.0), 800, 600),
        (799.0, 599.0),
        "the last pixel is inside, one past it is not"
    );
    // A screen of nothing divides nothing.
    assert_eq!(mueve_el_puntero((0.0, 0.0), (5.0, 5.0), 0, 0), (0.0, 0.0));
}

/// The session and the wrapper have to agree on the name of the mark, or
/// Helios paints and labwc takes the screen anyway. `HELIOS_VIVO` moves it
/// for both.
#[test]
fn la_marca_de_vivo_es_la_que_espera_el_envoltorio() {
    std::env::remove_var("HELIOS_VIVO");
    assert_eq!(marca_de_vivo(), Path::new("/run/helios-vivo"));
    std::env::set_var("HELIOS_VIVO", "/tmp/caja/vivo");
    assert_eq!(marca_de_vivo(), Path::new("/tmp/caja/vivo"));
    // Empty is unset and not a path at the root: an exported-but-empty
    // variable is what a wrapper leaves behind, and «» would be written to
    // the current directory.
    std::env::set_var("HELIOS_VIVO", "");
    assert_eq!(marca_de_vivo(), Path::new("/run/helios-vivo"));
    std::env::remove_var("HELIOS_VIVO");
}

/// Escribir el buffer mapeado NO pinta: el KMS de Eclipse presenta en
/// `SETCRTC` y en `PAGE_FLIP` y copia el framebuffer entonces. Medido en
/// QEMU: sin pedir el pase, la pantalla se quedaba en el primer cuadro
/// (negro) mientras Helios decia que pintaba. Y una tarjeta que rechaza el
/// flip no es una tarjeta que no pueda presentar: se pasa a modeset por
/// cuadro y se dice UNA vez, en vez de pagar un rechazo 60 veces por segundo.
#[test]
fn un_flip_rechazado_pasa_a_modeset_y_lo_dice_una_vez() {
    let (como, queja) = tras_el_flip(Ok(()));
    assert_eq!(como, Como::Flip);
    assert!(queja.is_none(), "un flip que vale no tiene nada que decir");

    let (como, queja) = tras_el_flip(Err("EINVAL".into()));
    assert_eq!(como, Como::Modeset, "el rechazo no deja la pantalla quieta");
    let q = queja.expect("un rechazo se dice");
    assert!(
        q.contains("EINVAL"),
        "la razon de la tarjeta, en el mensaje"
    );
    assert!(q.contains("modeset"), "y con que se sigue: {q}");
}
