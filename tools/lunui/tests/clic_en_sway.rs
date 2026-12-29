//! **Un clic de verdad en un boton de LunUI dentro del panel.**
//!
//! Lo que hace este test es lo unico que prueba que la entrada funciona: mueve
//! un raton de verdad dentro de sway (con `zwlr_virtual_pointer_v1`) y pulsa.
//! El clic sale del compositor, entra por `wl_pointer`, lo traduce el techo y
//! lo reparte FerroUI hasta el `Click` del boton. Llamar nosotros mismos a
//! nuestro traductor con un evento inventado no probaria ninguno de esos pasos.
//!
//! Binario aparte porque monta una aplicacion y una plataforma, que son de
//! proceso.

mod comun;

use comun::aplicacion;
use comun::raton::RatonVirtual;
use comun::Sway;
use ferroui_base::threading::Dispatcher;
use ferroui_controls::Control;
use lunui::plataforma::Borde;
use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Un clic del raton en el panel llega hasta el `Click` del boton.
#[test]
fn un_clic_del_raton_llega_al_boton() {
    let Some(sway) = Sway::levantar(1) else {
        return;
    };
    sway.apuntar_el_entorno();

    // **El raton se crea antes que el panel.** Sway solo anuncia la capacidad
    // de puntero cuando hay un raton, y un cliente que se conecta despues de un
    // clic no lo recibe: lo unico que le llega es el `Enter` de haber aparecido
    // el raton encima. En un escritorio de verdad el raton ya esta ahi; aqui
    // hay que ponerlo antes.
    let mut raton = RatonVirtual::nuevo().expect("sway sirve el puntero virtual");
    raton.mover_a(960, 540, 1920, 1080);

    let _ambito = aplicacion::arrancar();
    let montado = lunui::sistema::montar("lunui-test", Borde::Arriba, 40).expect("sway lo acepta");

    // El boton ocupa el panel entero, asi que no hace falta adivinar donde cae:
    // cualquier punto de la barra es el boton.
    let boton = aplicacion::boton("Aceptar");
    let pulsado = Rc::new(Cell::new(0u32));
    {
        let pulsado = pulsado.clone();
        boton.click(move |_, _| pulsado.set(pulsado.get() + 1));
    }
    montado
        .raiz
        .set_content(Some(Control::boxed(boton.clone().upcast::<Control>())));

    // Vueltas hasta que el arbol esta medido y **el asiento nos ha dado el
    // raton**. Lo segundo es lo que costo encontrar: hasta que el compositor no
    // anuncia la capacidad no hay objeto al que mandar los clics, y los que se
    // manden antes se pierden sin dejar rastro.
    esperar(&montado, "el arbol medido y el raton anunciado", || {
        boton.bounds().width > 0.0 && montado.techo().panel().borrow().tiene_puntero()
    });

    // El boton mide lo que pide su contenido y empieza en la esquina, asi que
    // el clic va dentro de el, no en medio de la barra.
    let sitio = boton.bounds();
    let x = (sitio.x + sitio.width / 2.0) as u32;
    let y = (sitio.y + sitio.height / 2.0) as u32;
    raton.mover_a(x, y, 1920, 1080);
    // Y antes de pulsar, hasta que el boton **se sepa apuntado**: un `Press`
    // sobre un control que todavia no sabe que tiene el raton encima no es un
    // clic suyo.
    esperar(&montado, "que el boton se sepa apuntado", || {
        boton.is_pointer_over()
    });
    raton.clic();

    esperar(&montado, "que el clic llegue al boton", || {
        pulsado.get() > 0
    });

    assert_eq!(
        pulsado.get(),
        1,
        "el clic deberia haber llegado al boton una vez"
    );
    montado
        .techo()
        .panel()
        .borrow_mut()
        .bombear(false)
        .expect("la conexion sigue viva");
}

/// Da vueltas al bucle del panel hasta que `listo` dice que si, o se acaba el
/// plazo. Lo que se espera es trabajo de otros procesos (el compositor) y de
/// otros hilos (el de dibujo), asi que no vale un tiempo fijo.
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
