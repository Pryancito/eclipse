//! **Las teclas muertas de un teclado español**, dentro de sway: `´` y luego
//! `a` escriben `á` en un campo de LunUI, y con mayusculas la de la dieresis y
//! luego `u` escriben `ü`.
//!
//! El teclado es uno virtual del compositor con el mapa `es`, asi que lo que
//! llega al panel son eventos de `wl_keyboard` de verdad, y la composicion la
//! hace la tabla del sistema (la misma de GTK y Qt) leida con kbvm.

mod comun;

use comun::aplicacion;
use comun::teclado::TecladoVirtual;
use comun::Sway;
use ferroui_base::threading::Dispatcher;
use ferroui_controls::{Control, TextBox};
use lunui::plataforma::{Borde, Teclas};
use std::time::{Duration, Instant};

/// `KEY_APOSTROPHE`: en el mapa `es`, la tecla muerta del acento agudo, y con
/// mayusculas la de la dieresis.
const MUERTA: u32 = 40;
const KEY_A: u32 = 30;
const KEY_U: u32 = 22;
const MAYUSCULAS: u32 = 1;

#[test]
fn la_tecla_muerta_y_la_letra_llegan_al_campo_como_una_letra_acentuada() {
    let Some(sway) = Sway::levantar(1) else {
        return;
    };
    sway.apuntar_el_entorno();
    let mut teclado = TecladoVirtual::nuevo("es").expect("sway sirve el teclado virtual");

    let _ambito = aplicacion::arrancar();
    let montado = lunui::sistema::montar_con("lunui-acentos", Borde::Arriba, 48, Teclas::Siempre)
        .expect("sway lo acepta");
    let campo = TextBox::new();
    montado
        .raiz
        .set_content(Some(Control::boxed(campo.clone().upcast::<Control>())));
    esperar(&montado, "el campo medido y el foco de teclas", || {
        campo.bounds().width > 0.0 && montado.techo().panel().borrow().tiene_foco_de_teclas()
    });
    campo.focus();
    esperar(&montado, "que el campo coja el foco", || campo.is_focused());

    teclado.teclear(MUERTA);
    teclado.teclear(KEY_A);
    esperar(&montado, "la letra con acento", || {
        !campo.text().unwrap_or_default().is_empty()
    });
    assert_eq!(
        campo.text().as_deref(),
        Some("á"),
        "la tecla muerta no deberia escribir nada sola, y con la a deberia dar á"
    );

    teclado.modificadores(MAYUSCULAS);
    teclado.teclear(MUERTA);
    teclado.modificadores(0);
    teclado.teclear(KEY_U);
    esperar(&montado, "la segunda letra, con dieresis", || {
        campo.text().unwrap_or_default().chars().count() > 1
    });
    assert_eq!(campo.text().as_deref(), Some("áü"));
}

fn esperar(montado: &lunui::sistema::PanelMontado, que: &str, listo: impl Fn() -> bool) {
    let empezo = Instant::now();
    while !listo() {
        montado.atender(false).expect("el compositor sigue ahi");
        Dispatcher::ui_thread().run_jobs(None);
        assert!(
            empezo.elapsed() < Duration::from_secs(30),
            "se acabo el plazo esperando {que}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}
