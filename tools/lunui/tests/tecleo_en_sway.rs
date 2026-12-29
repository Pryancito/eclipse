//! **Escribir una ñ de verdad en un campo de LunUI, dentro del panel.**
//!
//! Este es el test que dice si el teclado funciona. Un teclado virtual del
//! compositor sube un mapa **español** y pulsa la tecla que en ese mapa lleva la
//! `ñ`; el compositor nos manda el mapa por un descriptor de fichero, kbvm lo
//! lee, el techo traduce la tecla y FerroUI la mete en el campo. La `ñ` es a
//! proposito: es justo la letra que adivinar la tecla por su codigo **no puede
//! dar**, que es lo que hacia `lunarbar` hasta hoy.
//!
//! Binario aparte porque monta una aplicacion y una plataforma, que son de
//! proceso.

mod comun;

use comun::aplicacion;
use comun::teclado::TecladoVirtual;
use comun::Sway;
use ferroui_base::input::PhysicalKey;
use ferroui_base::threading::Dispatcher;
use ferroui_controls::{Control, TextBox};
use lunui::plataforma::{Borde, Teclas};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Lo que se teclea llega al campo, con la ñ y con las mayusculas.
#[test]
fn lo_que_se_teclea_llega_al_campo_con_la_ene() {
    let Some(sway) = Sway::levantar(1) else {
        return;
    };
    sway.apuntar_el_entorno();

    // El teclado se crea antes que el panel, por lo mismo que el raton: hasta
    // que el compositor no anuncia que hay teclado no hay a quien mandarle las
    // teclas, y las que se manden antes se pierden.
    let mut teclado = TecladoVirtual::nuevo("es").expect("sway sirve el teclado virtual");

    let _ambito = aplicacion::arrancar();
    // `Teclas::Siempre`: sin esto el compositor **no le da el teclado al
    // panel**, que es lo correcto para una barra y lo inutil para un cajetin.
    // Con `CuandoHagaFalta` habria que pulsarlo primero, que es lo que hace un
    // lanzador al que se va con el raton; este se queda el teclado al abrirse,
    // como dmenu.
    let montado = lunui::sistema::montar_con("lunui-test", Borde::Arriba, 48, Teclas::Siempre)
        .expect("sway lo acepta");

    let campo = TextBox::new();
    // La POSICION de cada tecla, segun la recibe FerroUI. Es la otra mitad de
    // lo que manda el teclado: la `ñ` prueba la letra, y esto prueba que la
    // tecla que la escribio sigue siendo la de `;` de un teclado americano,
    // que es por donde pregunta un atajo o un juego.
    let posiciones: Rc<RefCell<Vec<PhysicalKey>>> = Rc::new(RefCell::new(Vec::new()));
    {
        let posiciones = posiciones.clone();
        campo.key_down(move |_, e| posiciones.borrow_mut().push(e.physical_key));
    }
    montado
        .raiz
        .set_content(Some(Control::boxed(campo.clone().upcast::<Control>())));

    // Hasta que el campo este medido y **el compositor nos haya dado el
    // teclado**. Lo segundo es lo que costo encontrar: tener el mapa no es
    // tener el teclado, y lo que se pulse antes del foco se pierde igual que un
    // clic antes de que haya raton.
    esperar(&montado, "el campo medido y el foco de teclas", || {
        campo.bounds().width > 0.0 && montado.techo().panel().borrow().tiene_foco_de_teclas()
    });
    campo.focus();
    esperar(&montado, "que el campo coja el foco", || campo.is_focused());

    // 39 es `KEY_SEMICOLON`: la tecla que en un teclado español lleva la `ñ`.
    teclado.teclear(39);
    esperar(&montado, "la primera letra escrita", || {
        !campo.text().unwrap_or_default().is_empty()
    });
    assert_eq!(campo.text().as_deref(), Some("ñ"));

    // Y con mayusculas puestas, la misma tecla escribe la grande.
    teclado.modificadores(1);
    teclado.teclear(39);
    esperar(&montado, "la segunda letra escrita", || {
        campo.text().unwrap_or_default().chars().count() > 1
    });
    assert_eq!(campo.text().as_deref(), Some("ñÑ"));

    // Y las dos pulsaciones llegaron con su posicion, no con `None`: la tecla
    // de la `ñ` es `Semicolon` en los dos casos, lo escriba como lo escriba.
    assert_eq!(
        *posiciones.borrow(),
        vec![PhysicalKey::Semicolon, PhysicalKey::Semicolon],
        "la posicion de la tecla deberia llegar al control, y ser la misma con mayusculas"
    );

    montado
        .techo()
        .panel()
        .borrow_mut()
        .bombear(false)
        .expect("la conexion sigue viva");
}

/// Da vueltas al bucle del panel hasta que `listo` dice que si, o se acaba el
/// plazo. Lo que se espera es trabajo de otro proceso, asi que no vale un
/// tiempo fijo.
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
