//! **La forma del puntero**: la I sobre un campo de texto y la mano sobre un
//! enlace, con un raton de verdad dentro de sway.
//!
//! La forma la pide FerroUI (cada control dice que cursor quiere) y la pinta
//! el compositor con su tema (`cursor-shape-v1`). Lo que se comprueba aqui es
//! el camino entero de este lado: el raton entra por `wl_pointer`, FerroUI
//! decide que control tiene encima, pide su cursor, y la plataforma se lo pide
//! al compositor con el serial de la entrada.

mod comun;

use comun::aplicacion;
use comun::raton::RatonVirtual;
use comun::Sway;
use ferroui_base::layout::Orientation;
use ferroui_base::threading::Dispatcher;
use ferroui_base::{Point, Ref};
use ferroui_controls::{Control, HyperlinkButton, StackPanel, TextBlock, TextBox};
use lunui::plataforma::{Borde, Shape};
use lunui::sistema::PanelMontado;
use std::time::{Duration, Instant};

#[test]
fn el_puntero_cambia_de_forma_segun_lo_que_tiene_debajo() {
    let Some(sway) = Sway::levantar(1) else {
        return;
    };
    sway.apuntar_el_entorno();
    let mut raton = RatonVirtual::nuevo().expect("sway sirve el puntero virtual");
    raton.mover_a(960, 540, 1920, 1080);

    let _ambito = aplicacion::arrancar();
    let montado =
        lunui::sistema::montar("lunui-puntero", Borde::Arriba, 40).expect("sway lo acepta");
    assert!(
        montado.techo().panel().borrow().tiene_formas(),
        "sway 1.9 sirve cursor-shape-v1"
    );

    let campo = TextBox::new();
    campo.set_width(200.0);
    let enlace = HyperlinkButton::new();
    let texto = TextBlock::new();
    texto.set_text(Some("eclipse"));
    enlace.set_content(Some(Control::boxed(texto.upcast::<Control>())));
    let fila = StackPanel::new();
    fila.set_orientation(Orientation::Horizontal);
    fila.children().add(campo.clone().upcast::<Control>());
    fila.children().add(enlace.clone().upcast::<Control>());
    montado
        .raiz
        .set_content(Some(Control::boxed(fila.upcast::<Control>())));

    esperar(&montado, "el panel medido y el raton", || {
        enlace.bounds().width > 0.0 && montado.techo().panel().borrow().tiene_puntero()
    });

    apuntar(&mut raton, &campo.clone().upcast::<Control>());
    esperar(&montado, "la I sobre el campo", || {
        forma(&montado) == Some(Some(Shape::Text))
    });

    apuntar(&mut raton, &enlace.clone().upcast::<Control>());
    esperar(&montado, "la mano sobre el enlace", || {
        forma(&montado) == Some(Some(Shape::Pointer))
    });

    // Fuera de los dos, en el panel vacio, vuelve la flecha.
    raton.mover_a(1500, 20, 1920, 1080);
    esperar(&montado, "la flecha en el panel vacio", || {
        forma(&montado) == Some(Some(Shape::Default))
    });
}

fn forma(montado: &PanelMontado) -> Option<Option<Shape>> {
    montado.techo().panel().borrow().forma_pedida()
}

fn apuntar(raton: &mut RatonVirtual, control: &Ref<Control>) {
    let medida = control.bounds();
    let centro = control.point_to_screen(Point::new(medida.width / 2.0, medida.height / 2.0));
    raton.mover_a(centro.x.max(0) as u32, centro.y.max(0) as u32, 1920, 1080);
}

fn esperar(montado: &PanelMontado, que: &str, listo: impl Fn() -> bool) {
    let empezo = Instant::now();
    while !listo() {
        montado.atender(false).expect("el compositor sigue ahi");
        Dispatcher::ui_thread().run_jobs(None);
        assert!(
            empezo.elapsed() < Duration::from_secs(30),
            "se acabo el plazo esperando {que} (forma pedida: {:?})",
            forma(montado)
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}
