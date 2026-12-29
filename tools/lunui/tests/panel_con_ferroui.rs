//! **Un control de LunUI pintado dentro del panel de un compositor de verdad.**
//!
//! Los otros dos ficheros de test prueban las dos mitades por separado: que el
//! aspecto sale con los colores de Eclipse (pintando sin pantalla) y que sway
//! acepta nuestro panel y nuestros buffers. Esto es la costura: la aplicacion
//! se arranca sobre la plataforma de LunUI, se le pide un panel, se le cuelga
//! un boton, y lo que pinta Vello acaba en el compositor.
//!
//! Este fichero es un binario aparte a proposito: monta una aplicacion y una
//! plataforma, que son de proceso, y mezclarlas con los tests sin pantalla del
//! otro fichero haria que el orden de los tests decidiera cual gana.

mod comun;

use comun::Sway;
use ferroui_base::media::Color;
use ferroui_base::threading::Dispatcher;
use ferroui_base::{ferro_class, ferro_impl_classes, instantiate, FerroObjectImpl, Ref, Thickness};
use ferroui_controls::{Application, ApplicationImpl, Button, Control, NewApplication, TextBlock};
use lunui::plataforma::Borde;
use lunui::sistema::{ConstructorDeLunUI, Opciones};
use std::time::{Duration, Instant};

/// La aplicacion de la prueba: la misma que montara un lunar*.
#[repr(C)]
struct AppDePrueba {
    base: Application,
}

ferro_class!(AppDePrueba: Application);
ferro_impl_classes!(AppDePrueba: FerroObjectImpl);

impl NewApplication for AppDePrueba {
    fn new_application() -> Ref<Self> {
        let app = instantiate(Self {
            base: Application::construct(),
        });
        lunui::vestir(&app.clone().upcast::<Application>(), &lunui::tecno::PALETA);
        app
    }
}

impl ApplicationImpl for AppDePrueba {}

/// Cuantos pixeles del fotograma estan a menos de `tolerancia` de `color`.
///
/// El fotograma viene en BGRA, que es el formato que pide `wl_shm`.
fn cuantos(pixeles: &[u8], color: Color, tolerancia: i32) -> usize {
    let cerca = |a: u8, b: u8| i32::from(a).abs_diff(i32::from(b)) as i32 <= tolerancia;
    pixeles
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| cerca(p[2], color.r) && cerca(p[1], color.g) && cerca(p[0], color.b))
        .count()
}

/// Un boton de LunUI, dibujado en el panel, llega al compositor con los colores
/// de Eclipse.
///
/// Lo que prueba de verdad: que la plataforma de LunUI arranca una aplicacion
/// entera (localizador, compositor, reloj de dibujo), que el panel de Wayland
/// le sirve de ventana, que **el hilo de render pinta en nuestra superficie**,
/// y que el fotograma que sale de ahi lo acepta el compositor.
#[test]
fn un_boton_de_lunui_llega_al_compositor_dentro_del_panel() {
    let Some(sway) = Sway::levantar(1) else {
        return;
    };
    sway.apuntar_el_entorno();

    // La aplicacion vive en el hilo de la interfaz, que aqui es el del test.
    let _ambito = Dispatcher::unit_test_scope();
    lunui::constructor::<AppDePrueba>()
        .use_lunar(Opciones::default())
        .setup_without_starting();

    let montado = lunui::sistema::montar("lunui-test", Borde::Arriba, 32).expect("sway lo acepta");
    let (ancho, alto) = montado.techo().panel().borrow().medida();
    assert_eq!((ancho, alto), (1920, 32));

    let boton = Button::new();
    let etiqueta = TextBlock::new();
    etiqueta.set_text(Some("Aceptar"));
    boton.set_content(Some(Control::boxed(etiqueta.upcast::<Control>())));
    boton.set_margin(Thickness::uniform(4.0));
    montado
        .raiz
        .set_content(Some(Control::boxed(boton.upcast::<Control>())));

    // El reloj de dibujo es de fondo, asi que el fotograma no esta listo al
    // volver: hay que dejar correr el despachador hasta que la superficie
    // tenga uno. Lo que se espera es trabajo de otro hilo, no un tiempo fijo.
    let empezo = Instant::now();
    while !montado.techo().superficie().hay_fotograma() {
        Dispatcher::ui_thread().run_jobs(None);
        assert!(
            empezo.elapsed() < Duration::from_secs(30),
            "el hilo de render no entrego ningun fotograma"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // Se **mira** sin llevarselo: quien se lo lleva es `presentar`, que es la
    // otra mitad de lo que este test comprueba.
    let (medida, fondo, placa, texto) = montado
        .techo()
        .superficie()
        .mirar_fotograma(|f| {
            (
                f.medida,
                cuantos(&f.pixeles, lunui::tecno::FONDO, 2),
                cuantos(&f.pixeles, lunui::tecno::PLACA, 2),
                cuantos(&f.pixeles, lunui::tecno::TEXTO, 2),
            )
        })
        .expect("acaba de decir que lo tenia");
    assert_eq!(medida.width, ancho as i32);
    assert_eq!(medida.height, alto as i32);

    assert!(
        fondo > 0 && placa > 0 && texto > 0,
        "el panel deberia tener fondo, la placa del boton y el texto del tema, \
         y tiene fondo {fondo}, placa {placa} y texto {texto} pixeles"
    );

    // Y el fotograma se le puede dar al compositor sin que nos eche: un error
    // de protocolo en Wayland cierra la conexion, asi que la prueba de que el
    // buffer estaba bien es que la conexion siga viva despues.
    assert!(montado.presentar().expect("el compositor lo acepta"));
    montado
        .techo()
        .panel()
        .borrow_mut()
        .bombear(false)
        .expect("la conexion sigue viva");
}
