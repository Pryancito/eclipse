//! **Una pagina escrita como fichero**, dentro de sway y con un raton de
//! verdad: `paginas/dispositivos.xaml` se lee, se pinta en una ventana con
//! sus datos, un clic en una fila la elige (y el detalle lo dice), un clic en
//! un boton da su orden, un dato que cambia se repinta solo, el fichero que se
//! guarda cambiado rehace la pagina, y el que se guarda roto no la rompe.

mod comun;

use comun::aplicacion;
use comun::raton::RatonVirtual;
use comun::Sway;
use ferroui_base::{Point, Ref, Visual};
use ferroui_controls::{Control, TextBlock};
use lunui::pagina::{Datos, PaginaViva, Tabla};
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

const PAGINA: &str = include_str!("../../lunarpagina/paginas/dispositivos.xaml");

fn fila(
    nombre: &str,
    ids: &str,
    ranura: &str,
    driver: &str,
    instancia: &str,
    estado: &str,
    tono: &str,
) -> Datos {
    Datos::con([
        ("Nombre", nombre),
        ("Ids", ids),
        ("Ranura", ranura),
        ("Driver", driver),
        ("Instancia", instancia),
        ("Estado", estado),
        ("Tono", tono),
        ("Ayuda", "texto de ayuda"),
    ])
}

#[test]
fn la_pagina_del_fichero_se_pinta_se_pulsa_y_se_rehace_al_guardar() {
    let Some(sway) = Sway::levantar(1) else {
        return;
    };
    sway.apuntar_el_entorno();
    let mut raton = RatonVirtual::nuevo().expect("sway sirve el puntero virtual");
    raton.mover_a(960, 540, 1920, 1080);

    let _ambito = aplicacion::arrancar();
    let montada =
        lunui::sistema::montar_ventana("lunui-pagina", 900, 600).expect("sway acepta la ventana");

    let ruta: PathBuf =
        std::env::temp_dir().join(format!("lunui-pagina-{}.xaml", std::process::id()));
    std::fs::write(&ruta, PAGINA).unwrap();

    let gpu = fila(
        "GeForce RTX 4090",
        "10de:2684",
        "01:00.0",
        "nvidia",
        "",
        "en uso · núcleo",
        "bien",
    );
    let smbus = fila(
        "Alder Lake-S SMBus",
        "8086:7aa3",
        "00:1f.4",
        "—",
        "",
        "sin driver",
        "aviso",
    );
    let datos = Datos::con([("Total", "2"), ("ConDriver", "1"), ("SinDriver", "1")]);
    datos.poner("Funciones", vec![gpu.clone(), smbus.clone()]);

    let ordenes = Rc::new(RefCell::new(Vec::<String>::new()));
    let viva = {
        let ordenes = ordenes.clone();
        PaginaViva::abrir(&ruta, datos.clone(), move |o| {
            ordenes.borrow_mut().push(o.to_string())
        })
    };
    assert_eq!(
        viva.error(),
        None,
        "el fichero de la pagina se lee sin errores"
    );
    montada
        .raiz
        .set_content(Some(Control::boxed(viva.control())));

    let tabla = || -> Ref<Tabla> {
        let pagina = viva.pagina().expect("hay pagina");
        pagina
            .children()
            .snapshot()
            .iter()
            .find_map(|h| h.cast::<Tabla>())
            .expect("la pagina tiene tabla")
    };
    esperar(&montada, || {
        tabla().bounds().height > 0.0 && montada.ventana().borrow().tiene_puntero()
    });

    // Lo que escribio el fichero, con los datos del programa.
    let t = tabla();
    assert_eq!(t.columnas().len(), 4);
    assert_eq!(t.numero_de_filas(), 2);
    assert_eq!(t.celda(0, 0).as_deref(), Some("GeForce RTX 4090"));
    assert_eq!(t.celda(1, 3).as_deref(), Some("sin driver"));
    // Las anchuras salen del texto: la de «Dónde» (00:1f.4) es la mas
    // estrecha, y la primera se queda lo que sobra.
    let anchos = t.anchos();
    assert!(
        anchos[1] < anchos[3],
        "Dónde ({}) deberia ser mas estrecha que Estado ({})",
        anchos[1],
        anchos[3]
    );
    let cuenta = textos(&viva.control())
        .into_iter()
        .find(|s| s.contains("dispositivos"));
    assert_eq!(cuenta.as_deref(), Some("2 dispositivos"));

    // Un clic de verdad en la segunda fila la elige, y el detalle la cuenta.
    // Donde esta la ventana en la pantalla, para que el raton apunte bien.
    esperar(&montada, || sway.origen_de("lunui-pagina").is_some());
    let (ox, oy) = sway.origen_de("lunui-pagina").unwrap();
    let a_pantalla = |(x, y): (u32, u32)| ((x as i32 + ox) as u32, (y as i32 + oy) as u32);
    let (x, _) = a_pantalla(centro_de(&t, 0.25, 0.0));
    let (_, y) = a_pantalla((0, fila_y(&t, 1)));
    raton.mover_a(x, y, 1920, 1080);
    esperar(&montada, || t.is_pointer_over());
    raton.clic();
    esperar(&montada, || t.elegida().is_some());
    esperar(&montada, || datos.leer("Elegida").is_some());
    match datos.leer("Elegida") {
        Some(lunui::pagina::Valor::Nodo(n)) => assert!(
            n == smbus,
            "eligio {:?} y no la segunda fila",
            n.texto("Nombre")
        ),
        otro => panic!("Elegida deberia ser una fila: {otro:?}"),
    }
    esperar(&montada, || {
        textos(&viva.control()).iter().any(|s| s == "8086:7aa3")
    });

    // Un boton da su orden al programa.
    let boton = boton_con(&viva.control(), "COPIAR IDS");
    let (bx, by) = a_pantalla(centro_de(&boton, 0.5, 0.5));
    raton.mover_a(bx, by, 1920, 1080);
    esperar(&montada, || boton.is_pointer_over());
    raton.clic();
    esperar(&montada, || !ordenes.borrow().is_empty());
    assert_eq!(*ordenes.borrow(), vec!["copiar-ids".to_string()]);

    // Un dato que cambia se repinta solo, sin volver a leer nada.
    gpu.poner("Estado", "parado");
    esperar(&montada, || {
        tabla().celda(0, 3).as_deref() == Some("parado")
    });

    // Con mas filas de las que caben, la tabla se desplaza: la rueda de
    // verdad baja, y una fila elegida desde los datos se pone a la vista.
    let muchas: Vec<Datos> = (0..40)
        .map(|i| {
            fila(
                &format!("Funcion {i}"),
                &format!("1af4:{i:04x}"),
                "00:00.0",
                "virtio",
                "",
                "en uso",
                "bien",
            )
        })
        .collect();
    datos.poner("Funciones", muchas.clone());
    esperar(&montada, || {
        tabla().numero_de_filas() == 40 && tabla().caben() > 0
    });
    let t = tabla();
    assert!(
        t.caben() < 40,
        "en 600 px no caben 40 filas y caben {}",
        t.caben()
    );
    assert_eq!(t.desde(), 0);
    let (x, y) = a_pantalla(centro_de(&t, 0.5, 0.5));
    raton.mover_a(x, y, 1920, 1080);
    esperar(&montada, || t.is_pointer_over());
    raton.rueda(2);
    esperar(&montada, || t.desde() == 6);
    raton.rueda(-1);
    esperar(&montada, || t.desde() == 3);
    // Ni con cien golpes se pasa del final: la ultima fila queda abajo.
    raton.rueda(100);
    esperar(&montada, || t.desde() + t.caben() == 40);
    datos.poner("Elegida", muchas[1].clone());
    esperar(&montada, || t.desde() == 1);
    datos.poner("Funciones", vec![gpu.clone(), smbus.clone()]);
    esperar(&montada, || {
        tabla().numero_de_filas() == 2 && tabla().desde() == 0
    });

    // Guardar el fichero cambiado rehace la pagina, con los mismos datos.
    let sin_donde: String = PAGINA
        .lines()
        .filter(|l| !l.contains("Titulo=\"Dónde\""))
        .collect::<Vec<_>>()
        .join("\n");
    escribir_despues(&ruta, &sin_donde);
    assert!(viva.mirar(), "el fichero cambio y se volvio a leer");
    assert_eq!(viva.error(), None);
    esperar(&montada, || tabla().columnas().len() == 3);
    assert_eq!(tabla().celda(1, 2).as_deref(), Some("sin driver"));

    // Y uno roto no rompe la pagina: se queda la buena y se dice el fallo.
    escribir_despues(
        &ruta,
        &sin_donde.replace("Orden=\"informe\"/>", "Orden=\"informe\">"),
    );
    assert!(viva.mirar());
    let error = viva.error().expect("el fichero roto da error");
    assert!(
        error.contains("Line") || error.contains("line"),
        "el error dice la linea: {error}"
    );
    assert_eq!(tabla().columnas().len(), 3, "la pagina buena sigue puesta");
    assert!(!viva.mirar(), "sin cambios no se vuelve a leer");

    let _ = std::fs::remove_file(&ruta);
}

/// Todos los textos que se ven bajo `raiz`.
fn textos(raiz: &Ref<Control>) -> Vec<String> {
    raiz.get_visual_descendants()
        .filter_map(|v| v.cast::<TextBlock>())
        .filter(|t| t.is_effectively_visible())
        .filter_map(|t| t.text())
        .collect()
}

fn boton_con(raiz: &Ref<Control>, texto: &str) -> Ref<lunui::pagina::Boton> {
    raiz.get_visual_descendants()
        .filter_map(|v| v.cast::<lunui::pagina::Boton>())
        .find(|b| {
            b.get_visual_descendants()
                .filter_map(|v| v.cast::<TextBlock>())
                .any(|t| t.text().as_deref() == Some(texto))
        })
        .unwrap_or_else(|| panic!("no hay boton {texto}"))
}

/// Un punto de un control en la pantalla (la ventana es la unica de sway,
/// asi que esta en el origen), como fraccion de su ancho y alto.
fn centro_de(v: &Visual, fx: f64, fy: f64) -> (u32, u32) {
    let raiz = v.get_visual_root().expect("esta montado");
    let b = v.bounds();
    let p = v
        .translate_point(Point::new(b.width * fx, b.height * fy), &raiz)
        .expect("en el mismo arbol");
    (p.x.max(1.0) as u32, p.y.max(1.0) as u32)
}

/// La mitad de alto de la fila `n` de la tabla, en la pantalla.
fn fila_y(t: &Ref<Tabla>, n: usize) -> u32 {
    let celda = t
        .children()
        .snapshot()
        .iter()
        .filter_map(|h| h.cast::<TextBlock>())
        .find(|tb| tb.text() == t.celda(n, 0))
        .expect("la celda");
    centro_de(&celda, 0.5, 0.5).1
}

/// Escribe el fichero con otra fecha que la que tenia: un sistema de
/// ficheros con fechas de un segundo no veria dos guardados seguidos.
fn escribir_despues(ruta: &PathBuf, texto: &str) {
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(ruta, texto).unwrap();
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
