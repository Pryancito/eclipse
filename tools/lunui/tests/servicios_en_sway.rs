//! **Una tabla que se edita**, dentro de sway con un raton y un teclado de
//! verdad: `paginas/servicios.xaml` se lee con datos hechos aqui. Las fichas
//! de arriba escriben el filtro, un clic y las flechas eligen fila, las
//! fichas de una celda escriben en su fila (y las de una fila fija no se
//! mueven), y el texto de un boton sigue a la fila elegida.

mod comun;

use comun::aplicacion;
use comun::raton::RatonVirtual;
use comun::teclado::TecladoVirtual;
use comun::Sway;
use ferroui_base::{Point, Visual};
use ferroui_controls::{Control, TextBlock};
use lunui::pagina::{Boton, Datos, Fichas, PaginaViva, Tabla, Valor};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const PAGINA: &str = include_str!("../../lunarpagina/paginas/servicios.xaml");

/// Un servicio como lo da la fuente `servicios` de lunarpagina.
fn servicio(nombre: &str, estado: &str, tono: &str, al_arrancar: &str, esencial: &str) -> Datos {
    Datos::con([
        ("Nombre", nombre),
        ("Descripcion", "un servicio · respawn"),
        ("Estado", estado),
        ("Tono", tono),
        ("AlArrancar", al_arrancar),
        ("Esencial", esencial),
        ("Cambiado", ""),
        ("Desde", "2 h"),
        ("Titulo", nombre),
        ("Ayuda", "una ayuda"),
        (
            "Arrancar",
            if estado == "en marcha" {
                "Parar"
            } else {
                "Iniciar"
            },
        ),
    ])
}

#[test]
fn las_fichas_y_la_tabla_escriben_en_los_datos() {
    let Some(sway) = Sway::levantar(1) else {
        return;
    };
    sway.apuntar_el_entorno();
    let mut raton = RatonVirtual::nuevo().expect("sway sirve el puntero virtual");
    let mut teclado = TecladoVirtual::nuevo("es").expect("sway sirve el teclado virtual");
    raton.mover_a(960, 540, 1920, 1080);

    let _ambito = aplicacion::arrancar();
    let montada = lunui::sistema::montar_ventana("lunui-servicios", 900, 600)
        .expect("sway acepta la ventana");
    let ruta: PathBuf =
        std::env::temp_dir().join(format!("lunui-servicios-{}.xaml", std::process::id()));
    std::fs::write(&ruta, PAGINA).unwrap();
    let filas = vec![
        servicio("dbus", "en marcha", "bien", "si", "si"),
        servicio("ntpd", "en marcha", "bien", "si", "no"),
        servicio("sshd", "parado", "aviso", "no", "no"),
    ];
    let raiz = Datos::con([
        (
            "Filtros",
            "todos:Todos escritorio:Escritorio parados:Sin_arrancar",
        ),
        ("Filtro", "todos"),
        ("EnMarcha", "2"),
        ("Parados", "1"),
        ("Abandonados", "0"),
        ("SinAplicar", "0"),
    ]);
    raiz.poner("Servicios", filas.clone());
    raiz.poner("Elegido", filas[0].clone());
    let viva = PaginaViva::abrir(&ruta, raiz.clone(), |_| {});
    assert_eq!(viva.error(), None, "servicios.xaml se lee sin errores");
    montada
        .raiz
        .set_content(Some(Control::boxed(viva.control())));
    let control = viva.control();
    let tabla_ = || {
        control
            .get_visual_descendants()
            .find_map(|v| v.cast::<Tabla>())
    };
    esperar(&montada, || {
        tabla_().is_some_and(|t| t.caja_de_fila(2).is_some())
            && montada.ventana().borrow().tiene_puntero()
    });
    let tabla = tabla_().unwrap();
    let filtro = control
        .get_visual_descendants()
        .find_map(|v| v.cast::<Fichas>())
        .expect("las fichas del filtro");
    esperar(&montada, || sway.origen_de("lunui-servicios").is_some());
    let (ox, oy) = sway.origen_de("lunui-servicios").unwrap();
    let a_pantalla = |(x, y): (u32, u32)| ((x as i32 + ox) as u32, (y as i32 + oy) as u32);

    // Las fichas del filtro: su etiqueta lleva el espacio de `_`, y un clic
    // de verdad escribe el filtro.
    assert_eq!(filtro.numero(), 3);
    let parados = filtro
        .get_visual_descendants()
        .filter_map(|v| v.cast::<TextBlock>())
        .find(|t| t.text().as_deref() == Some("Sin arrancar"))
        .expect("la ficha «Sin arrancar»");
    clic_en(
        &mut raton,
        &montada,
        a_pantalla(centro_de(&parados, 0.5, 0.5)),
        &filtro,
    );
    esperar(&montada, || {
        raiz.texto("Filtro").as_deref() == Some("parados")
    });
    // Y un filtro que cambia por fuera mueve la ficha.
    raiz.poner("Filtro", "escritorio");
    esperar(&montada, || {
        filtro.elegida().as_deref() == Some("escritorio")
    });

    // La tabla: una fila por servicio, y el punto no tapa el texto.
    assert_eq!(tabla.numero_de_filas(), 3);
    assert_eq!(tabla.celda(2, 1).as_deref(), Some("parado"));

    // Un clic en la tercera fila la elige.
    let caja = tabla.caja_de_fila(2).unwrap();
    let (x, y) = centro_de(
        &tabla,
        0.1,
        (caja.y + caja.height / 2.0) / tabla.bounds().height,
    );
    clic_en(&mut raton, &montada, a_pantalla((x, y)), &tabla);
    esperar(&montada, || elegido(&raiz).as_deref() == Some("sshd"));
    // El texto del boton sigue a la fila elegida.
    let boton = control
        .get_visual_descendants()
        .filter_map(|v| v.cast::<Boton>())
        .find(|b| b.orden().as_deref() == Some("iniciar-o-parar"))
        .expect("el boton de iniciar o parar");
    esperar(&montada, || contenido(&boton) == "INICIAR");

    // Con el teclado: arriba elige la de encima, y la flecha a la izquierda
    // mueve sus fichas de «Al arrancar».
    assert!(tabla.is_focused(), "el clic le da el foco");
    teclado.teclear(103); // KEY_UP
    esperar(&montada, || elegido(&raiz).as_deref() == Some("ntpd"));
    esperar(&montada, || contenido(&boton) == "PARAR");
    teclado.teclear(106); // KEY_RIGHT: «no»
    esperar(&montada, || {
        filas[1].texto("AlArrancar").as_deref() == Some("no")
    });
    let fichas = tabla.fichas_de(1, 2).expect("la celda lleva fichas");
    assert_eq!(fichas.elegida().as_deref(), Some("no"));
    // Un dato que cambia por fuera (un «deshacer») mueve la ficha.
    filas[1].poner("AlArrancar", "si");
    esperar(&montada, || fichas.elegida().as_deref() == Some("si"));

    // Las de un servicio esencial no se mueven.
    teclado.teclear(102); // KEY_HOME: la primera fila, dbus
    esperar(&montada, || elegido(&raiz).as_deref() == Some("dbus"));
    assert!(tabla.fichas_de(0, 2).unwrap().es_fijo());
    teclado.teclear(106);
    teclado.teclear(103);
    esperar(&montada, || elegido(&raiz).as_deref() == Some("dbus"));
    assert_eq!(filas[0].texto("AlArrancar").as_deref(), Some("si"));

    // Fin va a la ultima.
    teclado.teclear(107); // KEY_END
    esperar(&montada, || elegido(&raiz).as_deref() == Some("sshd"));

    let _ = std::fs::remove_file(&ruta);
}

fn elegido(raiz: &Datos) -> Option<String> {
    match raiz.leer("Elegido") {
        Some(Valor::Nodo(n)) => n.texto("Nombre"),
        _ => None,
    }
}

fn contenido(b: &Boton) -> String {
    b.content()
        .and_then(|c| c.downcast_ref::<String>().cloned())
        .unwrap_or_default()
}

fn clic_en(
    raton: &mut RatonVirtual,
    montada: &lunui::sistema::VentanaMontada,
    (x, y): (u32, u32),
    sobre: &Control,
) {
    raton.mover_a(x, y, 1920, 1080);
    esperar(montada, || sobre.is_pointer_over());
    raton.clic();
}

fn centro_de(v: &Visual, fx: f64, fy: f64) -> (u32, u32) {
    let raiz = v.get_visual_root().expect("esta montado");
    let b = v.bounds();
    let p = v
        .translate_point(Point::new(b.width * fx, b.height * fy), &raiz)
        .expect("en el mismo arbol");
    (p.x.max(1.0) as u32, p.y.max(1.0) as u32)
}

#[track_caller]
fn esperar(montada: &lunui::sistema::VentanaMontada, condicion: impl Fn() -> bool) {
    let donde = std::panic::Location::caller();
    let empezo = Instant::now();
    while !condicion() {
        assert!(
            empezo.elapsed() < Duration::from_secs(30),
            "la condicion de la linea {} no se cumplio",
            donde.line()
        );
        montada.atender(false).expect("la conexion sigue viva");
        std::thread::sleep(Duration::from_millis(10));
    }
}
