//! **Un menu de verdad que sale del panel**, con su submenu, dentro de sway.
//!
//! Lo que se prueba es lo que separa un menu de juguete de uno de escritorio:
//!
//! * el menu es **otra superficie** (`xdg_popup`) y no un dibujo dentro del
//!   panel, asi que cae **por debajo** de una barra de 40 pixeles en vez de
//!   cortarse en su borde;
//! * un submenu cuelga del menu, no del panel;
//! * el raton que pulsa es un raton de verdad dentro de sway, y el clic llega
//!   al `Click` del elemento del menu por el `wl_pointer` de la superficie del
//!   menu.
//!
//! Binario aparte porque monta una aplicacion y una plataforma, que son de
//! proceso.

mod comun;

use comun::aplicacion;
use comun::raton::RatonVirtual;
use comun::Sway;
use ferroui_base::threading::Dispatcher;
use ferroui_base::{Point, Ref};
use ferroui_controls::{Control, MenuFlyout, MenuItem};
use lunui::plataforma::Borde;
use lunui::sistema::PanelMontado;
use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

const GROSOR: u32 = 40;

#[test]
fn el_menu_sale_por_debajo_del_panel_y_su_elemento_recibe_el_clic() {
    let Some(sway) = Sway::levantar(1) else {
        return;
    };
    sway.apuntar_el_entorno();
    // El raton antes que el panel: sway solo anuncia el puntero si hay uno.
    let mut raton = RatonVirtual::nuevo().expect("sway sirve el puntero virtual");
    raton.mover_a(960, 540, 1920, 1080);

    let _ambito = aplicacion::arrancar();
    let montado =
        lunui::sistema::montar("lunui-menu", Borde::Arriba, GROSOR).expect("sway lo acepta");

    let abrir = elemento("Abrir");
    let sub = elemento("Submenu");
    let mas = elemento("Mas");
    mas.items().add(Some(Control::boxed(sub.clone())));
    let menu = MenuFlyout::new();
    menu.items().add(Some(Control::boxed(abrir.clone())));
    menu.items().add(Some(Control::boxed(mas.clone())));

    let boton = aplicacion::boton("Menu");
    boton.set_flyout(&menu);
    montado
        .raiz
        .set_content(Some(Control::boxed(boton.clone().upcast::<Control>())));

    let abiertos = Rc::new(Cell::new(0u32));
    {
        let abiertos = abiertos.clone();
        abrir.click(move |_, _| abiertos.set(abiertos.get() + 1));
    }

    esperar(&montado, "el boton medido y el raton", || {
        boton.bounds().width > 0.0 && montado.techo().panel().borrow().tiene_puntero()
    });
    pulsar(&montado, &mut raton, &boton.clone().upcast::<Control>());

    // El menu es una superficie propia, configurada por el compositor.
    esperar(&montado, "el menu en pantalla", || {
        menus_en_pantalla(&montado) == 1 && abrir.bounds().height > 0.0
    });
    let emergente = &montado.techo().emergentes()[0];
    let colocado = emergente.configuracion().expect("configurado");
    let fondo_del_boton = boton
        .point_to_screen(Point::new(0.0, boton.bounds().height))
        .y;
    assert!(
        colocado.y >= fondo_del_boton,
        "el menu deberia salir por debajo del boton (y={fondo_del_boton}), y el compositor lo \
         puso en y={}",
        colocado.y
    );
    let fondo_del_elemento = abrir
        .point_to_screen(Point::new(0.0, abrir.bounds().height))
        .y;
    assert!(
        fondo_del_elemento > GROSOR as i32,
        "un elemento del menu deberia estar fuera del panel (y={fondo_del_elemento}): si no, el \
         menu se esta pintando dentro de la barra"
    );

    // El submenu cuelga del menu: pasar por encima de «Mas» lo abre.
    apuntar(&montado, &mut raton, &mas.clone().upcast::<Control>());
    esperar(&montado, "el submenu en pantalla", || {
        menus_en_pantalla(&montado) == 2 && sub.bounds().height > 0.0
    });
    let sub_x = sub.point_to_screen(Point::new(0.0, 0.0)).x;
    let mas_x = mas.point_to_screen(Point::new(0.0, 0.0)).x;
    assert!(
        sub_x > mas_x,
        "el submenu deberia salir al lado del menu (x={sub_x}), no encima de el (x={mas_x})"
    );

    // Y el clic en un elemento del menu llega a su `Click` y cierra el menu.
    pulsar(&montado, &mut raton, &abrir.clone().upcast::<Control>());
    esperar(&montado, "el clic en «Abrir»", || abiertos.get() > 0);
    esperar(&montado, "el menu cerrado", || {
        menus_en_pantalla(&montado) == 0
    });
    assert_eq!(abiertos.get(), 1, "el clic deberia haber llegado una vez");
}

/// Un elemento de menu con su texto.
fn elemento(texto: &str) -> Ref<MenuItem> {
    let item = MenuItem::new();
    item.set_header(Some(Rc::new(texto.to_string())));
    item
}

/// Cuantos menus hay a la vista ahora mismo.
fn menus_en_pantalla(montado: &PanelMontado) -> usize {
    montado
        .techo()
        .emergentes()
        .iter()
        .filter(|e| e.configuracion().is_some())
        .count()
}

/// Lleva el raton al centro de un control, este en el panel o en un menu, y
/// espera a que el control se sepa apuntado.
///
/// El centro sale de `point_to_screen`, que es la cuenta que hace la
/// plataforma: el panel esta en la esquina de la pantalla, asi que sus
/// coordenadas son las de sway, y las de un menu son las del panel mas donde
/// el compositor lo puso. Si esa cuenta estuviera mal, el raton caeria fuera.
fn apuntar(montado: &PanelMontado, raton: &mut RatonVirtual, control: &Ref<Control>) {
    let medida = control.bounds();
    let centro = control.point_to_screen(Point::new(medida.width / 2.0, medida.height / 2.0));
    raton.mover_a(centro.x.max(0) as u32, centro.y.max(0) as u32, 1920, 1080);
    esperar(montado, "el control apuntado", || control.is_pointer_over());
}

fn pulsar(montado: &PanelMontado, raton: &mut RatonVirtual, control: &Ref<Control>) {
    apuntar(montado, raton, control);
    raton.clic();
}

/// Da vueltas al bucle del panel hasta que `listo` dice que si, o se acaba el
/// plazo. Lo que se espera es trabajo de otros procesos (el compositor) y de
/// otros hilos (el de dibujo), asi que no vale un tiempo fijo.
fn esperar(montado: &PanelMontado, que: &str, listo: impl Fn() -> bool) {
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
