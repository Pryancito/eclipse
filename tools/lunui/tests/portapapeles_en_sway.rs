//! **Copiar y pegar con otro programa del escritorio**, dentro de sway.
//!
//! El otro programa es `wl-copy`/`wl-paste` (wl-clipboard), que es un cliente
//! de Wayland de verdad y no sabe nada de LunUI. Y lo que copia y pega en
//! LunUI es **un teclado de verdad**: `Ctrl+A`, `Ctrl+C` y `Ctrl+V` en un
//! `TextBox`, el mismo camino que sigue una persona. Llamar nosotros al
//! portapapeles de FerroUI no probaria ni los atajos ni el serial que pide el
//! compositor.
//!
//! Sin wl-clipboard instalado se salta, salvo con `LUNUI_EXIGE_COMPOSITOR=1`.

mod comun;

use comun::aplicacion;
use comun::teclado::TecladoVirtual;
use comun::Sway;
use ferroui_base::threading::Dispatcher;
use ferroui_controls::{Control, TextBox};
use lunui::plataforma::{Borde, Teclas};
use lunui::sistema::PanelMontado;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const CTRL: u32 = 4;
const KEY_A: u32 = 30;
const KEY_C: u32 = 46;
const KEY_V: u32 = 47;
const KEY_END: u32 = 107;

#[test]
fn se_copia_hacia_fuera_y_se_pega_desde_fuera() {
    let Some(sway) = Sway::levantar(1) else {
        return;
    };
    if Command::new("wl-paste").arg("--version").output().is_err() {
        assert!(
            std::env::var_os("LUNUI_EXIGE_COMPOSITOR").is_none(),
            "falta wl-clipboard (apt-get install wl-clipboard)"
        );
        return;
    }
    sway.apuntar_el_entorno();
    let mut teclado = TecladoVirtual::nuevo("es").expect("sway sirve el teclado virtual");

    let _ambito = aplicacion::arrancar();
    let montado =
        lunui::sistema::montar_con("lunui-portapapeles", Borde::Arriba, 48, Teclas::Siempre)
            .expect("sway lo acepta");
    let campo = TextBox::new();
    campo.set_text(Some("copiado desde LunUI, con ñ"));
    montado
        .raiz
        .set_content(Some(Control::boxed(campo.clone().upcast::<Control>())));
    esperar(&montado, "el campo con el teclado", || {
        campo.bounds().width > 0.0 && montado.techo().panel().borrow().tiene_foco_de_teclas()
    });
    assert!(
        montado.techo().panel().borrow().portapapeles().sirve(),
        "sway sirve wl_data_device"
    );
    campo.focus();
    esperar(&montado, "el foco en el campo", || campo.is_focused());

    // Hacia fuera: Ctrl+A, Ctrl+C, y wl-paste lo lee.
    teclado.modificadores(CTRL);
    teclado.teclear(KEY_A);
    teclado.teclear(KEY_C);
    teclado.modificadores(0);
    esperar(&montado, "la seleccion nuestra", || {
        montado.techo().panel().borrow().portapapeles().es_nuestro()
    });
    // wl-paste se queda esperando a que escribamos en el tubo, asi que el
    // panel tiene que seguir atendiendo mientras tanto.
    let pegador = Command::new("wl-paste")
        .args(["--no-newline", "--type", "text/plain;charset=utf-8"])
        .stdout(Stdio::piped())
        .spawn()
        .expect("wl-paste arranca");
    let mut pegador = Some(pegador);
    let mut salida = None;
    esperar(&montado, "que wl-paste lea", || {
        if let Some(hijo) = pegador.as_mut() {
            if hijo.try_wait().ok().flatten().is_some() {
                salida = pegador
                    .take()
                    .map(|h| h.wait_with_output().expect("salida"));
            }
        }
        salida.is_some()
    });
    let salida = salida.expect("wl-paste acabo");
    assert_eq!(
        String::from_utf8_lossy(&salida.stdout),
        "copiado desde LunUI, con ñ",
        "wl-paste deberia leer lo que se copio con Ctrl+C"
    );

    // Desde fuera: wl-copy pone otra cosa, y Ctrl+V la pega al final.
    let estado = Command::new("wl-copy")
        .arg(" y pegado con ñandú")
        .status()
        .expect("wl-copy arranca");
    assert!(estado.success());
    esperar(&montado, "la seleccion de wl-copy", || {
        let panel = montado.techo().panel().borrow();
        !panel.portapapeles().es_nuestro() && !panel.portapapeles().tipos().is_empty()
    });
    teclado.teclear(KEY_END);
    teclado.modificadores(CTRL);
    teclado.teclear(KEY_V);
    teclado.modificadores(0);
    esperar(&montado, "el texto pegado", || {
        campo.text().unwrap_or_default().ends_with("ñandú")
    });
    assert_eq!(
        campo.text().as_deref(),
        Some("copiado desde LunUI, con ñ y pegado con ñandú")
    );
    let _ = Command::new("wl-copy").arg("--clear").status();
}

fn esperar(montado: &PanelMontado, que: &str, mut listo: impl FnMut() -> bool) {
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
