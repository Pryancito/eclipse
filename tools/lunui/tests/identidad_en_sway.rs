//! **Una ficha con QR, llave y botones**, dentro de sway con un raton de
//! verdad: `paginas/identidad.xaml` se lee con datos hechos aqui. La
//! cabecera calcula el QR del codigo, la llave de un dato escribe en los
//! datos, los botones salen o no segun la fila elegida, y el campo de
//! importar solo aparece cuando los datos lo piden.

mod comun;

use comun::aplicacion;
use comun::raton::RatonVirtual;
use comun::Sway;
use ferroui_base::{Point, Ref, Visual};
use ferroui_controls::{Control, TextBlock};
use lunui::pagina::{Boton, Cabecera, Campo, Datos, PaginaViva, Seccion, Tabla};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const PAGINA: &str = include_str!("../../lunarpagina/paginas/identidad.xaml");

fn llave(nombre: &str, raiz: bool, vida: &str) -> Datos {
    Datos::con([
        ("Nombre", nombre),
        ("Para", "para algo"),
        ("Algoritmo", "ML-DSA-87"),
        ("Huella", "AFD7-7756"),
        ("Estado", "serie 1 · 80 días"),
        ("Tono", ""),
        ("Vida", vida),
        ("Raiz", if raiz { "si" } else { "no" }),
        ("Renovable", if raiz { "no" } else { "si" }),
        ("Renovar", "Renovar"),
    ])
}

#[test]
fn la_cabecera_la_llave_y_los_botones_siguen_a_los_datos() {
    let Some(sway) = Sway::levantar(1) else {
        return;
    };
    sway.apuntar_el_entorno();
    let mut raton = RatonVirtual::nuevo().expect("sway sirve el puntero virtual");
    raton.mover_a(960, 540, 1920, 1080);

    let _ambito = aplicacion::arrancar();
    let montada = lunui::sistema::montar_ventana("lunui-identidad", 900, 700)
        .expect("sway acepta la ventana");
    let ruta: PathBuf =
        std::env::temp_dir().join(format!("lunui-identidad-{}.xaml", std::process::id()));
    std::fs::write(&ruta, PAGINA).unwrap();
    let llaves = vec![
        llave("RAÍZ", true, ""),
        llave("FIRMA", false, "0.8"),
        llave("CIFRADO", false, "0.95"),
    ];
    let cerca = vec![Datos::con([
        ("Nombre", "taller-rtx"),
        ("Bytes", "a0b1bda3c4d5e6f708192a3b4c5d6e7f"),
        ("Huella", "A0B1-BDA3"),
        ("Direccion", "192.168.1.23"),
        ("Estado", "conocida · serie 2"),
        ("Tono", "acento"),
        ("Conocer", "Olvidar"),
        ("Entrar", "Entra"),
    ])];
    let raiz = Datos::con([
        ("Codigo", "ECLIPSE2:XNGGEC7JABCDEFGHIJKLMNOPQRSTUVWXYZ234567ABCDEFGHIJKLMNOPQRSTUVWX"),
        ("Nombre", "eclipse"),
        ("SobreNombre", ""),
        ("Huella", "BB4C-620B-E968-3A51-8290"),
        ("SobreHuella", "huella SHA-384 de la raíz"),
        ("Bytes", "bb4c620be9683a518290aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff"),
        ("Visible", "no"),
        ("SobreRed", "se anuncia por mDNS"),
        ("Carpeta", "~/.e-keys/"),
        ("Copia", ""),
        ("Importando", "no"),
        ("Cuantas", "01"),
        ("Si", "Sí"),
        ("No", "No"),
    ]);
    raiz.poner("Llaves", llaves.clone());
    raiz.poner("Llave", llaves[0].clone());
    raiz.poner("Cerca", cerca.clone());
    raiz.poner("Maquina", cerca[0].clone());
    let viva = PaginaViva::abrir(&ruta, raiz.clone(), |_| {});
    assert_eq!(viva.error(), None, "identidad.xaml se lee sin errores");
    montada
        .raiz
        .set_content(Some(Control::boxed(viva.control())));
    let control = viva.control();
    let tablas = || -> Vec<Ref<Tabla>> {
        control
            .get_visual_descendants()
            .filter_map(|v| v.cast::<Tabla>())
            .collect()
    };
    esperar(&montada, || {
        tablas()
            .first()
            .is_some_and(|t| t.caja_de_fila(1).is_some())
            && montada.ventana().borrow().tiene_puntero()
    });
    esperar(&montada, || sway.origen_de("lunui-identidad").is_some());
    let (ox, oy) = sway.origen_de("lunui-identidad").unwrap();
    let a_pantalla = |(x, y): (u32, u32)| ((x as i32 + ox) as u32, (y as i32 + oy) as u32);

    // La cabecera calcula el QR del codigo y deja sitio para su margen.
    let cabecera = control
        .get_visual_descendants()
        .find_map(|v| v.cast::<Cabecera>())
        .expect("la cabecera");
    assert!(cabecera.modulos() >= 21);
    assert_eq!(cabecera.lado(), (cabecera.modulos() + 8) as f64 * 4.0);
    let datos = cabecera.datos();
    assert_eq!(datos.len(), 4);
    assert_eq!(datos[0].texto().as_deref(), Some("eclipse"));
    // Los valores empiezan todos en la misma columna.
    let x_valor = |i: usize| {
        let t = datos[i]
            .get_visual_descendants()
            .filter_map(|v| v.cast::<TextBlock>())
            .find(|t| {
                t.text().is_some_and(|s| {
                    !s.is_empty() && !s.starts_with("Nombre") && !s.starts_with("Identidad")
                })
            })
            .unwrap();
        t.translate_point(Point::new(0.0, 0.0), &cabecera)
            .unwrap()
            .x
    };
    assert_eq!(x_valor(0), x_valor(1));

    // Las secciones dicen su nota en vez de una cuenta.
    let secciones: Vec<_> = control
        .get_visual_descendants()
        .filter_map(|v| v.cast::<Seccion>())
        .collect();
    assert_eq!(secciones.len(), 2);
    let notas: Vec<String> = secciones[0]
        .get_visual_descendants()
        .filter_map(|v| v.cast::<TextBlock>())
        .filter_map(|t| t.text())
        .collect();
    assert!(notas.iter().any(|t| t == "~/.e-keys/"), "{notas:?}");

    // Un clic de verdad en la llave de «Visible en la red» la enciende, y el
    // dato lo dice.
    let llave_red = datos[3].llave().expect("el dato lleva llave");
    assert!(!llave_red.encendida());
    assert_eq!(llave_red.texto().as_deref(), Some("No"));
    clic_en(
        &mut raton,
        &montada,
        a_pantalla(centro_de(&llave_red, 0.05, 0.5)),
        &llave_red,
    );
    esperar(&montada, || raiz.texto("Visible").as_deref() == Some("si"));
    esperar(&montada, || llave_red.texto().as_deref() == Some("Sí"));
    // Y lo que cambia por fuera (no se pudo escribir) la vuelve a apagar.
    raiz.poner("Visible", "no");
    esperar(&montada, || !llave_red.encendida());

    // Con la raiz elegida salen exportar, importar y apartar; renovar no.
    let boton = |orden: &str| {
        control
            .get_visual_descendants()
            .filter_map(|v| v.cast::<Boton>())
            .find(|b| b.orden().as_deref() == Some(orden))
            .unwrap_or_else(|| panic!("no hay boton {orden}"))
    };
    esperar(&montada, || {
        boton("exportar").is_visible() && !boton("renovar").is_visible()
    });

    // Un clic en la fila de la firma: al reves.
    let tabla = tablas()[0].clone();
    let caja = tabla.caja_de_fila(1).unwrap();
    clic_en(
        &mut raton,
        &montada,
        a_pantalla(centro_de(
            &tabla,
            0.1,
            (caja.y + caja.height / 2.0) / tabla.bounds().height,
        )),
        &tabla,
    );
    esperar(&montada, || {
        !boton("exportar").is_visible() && boton("renovar").is_visible()
    });
    assert!(boton("renovar").bounds().width > 0.0);

    // El campo de importar solo cuando los datos lo piden.
    let campo = control
        .get_visual_descendants()
        .find_map(|v| v.cast::<Campo>())
        .expect("el campo");
    assert!(!campo.is_visible());
    raiz.poner("Importando", "si");
    esperar(&montada, || {
        campo.is_visible() && campo.bounds().height > 0.0
    });

    // La tabla de maquinas: la firma va delante del nombre, que se lee
    // entero.
    let maquinas = tablas()[1].clone();
    assert_eq!(maquinas.celda(0, 0).as_deref(), Some("taller-rtx"));
    assert!(maquinas.anchos()[0] > 16.0 * 4.0);

    let _ = std::fs::remove_file(&ruta);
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
