//! **Los controles de editar de una pagina**, dentro de sway con un raton y
//! un teclado de verdad: `paginas/apariencia.xaml` se lee con datos hechos
//! aqui, y cada control escribe en ellos lo que se pulsa o se teclea (la
//! llave, las fichas, el riel, la lista y el campo), lo que cambia en los
//! datos se ve sin rehacer nada, un control que no cuadra con su ajuste lo
//! dice en su sitio, el filtro oculta filas y secciones, y lo que no cabe se
//! desplaza con la rueda.

mod comun;

use comun::aplicacion;
use comun::raton::RatonVirtual;
use comun::teclado::TecladoVirtual;
use comun::Sway;
use ferroui_base::{Point, Ref, Visual};
use ferroui_controls::{ComboBox, Control, TextBlock};
use lunui::pagina::{
    Campo, Datos, Deslizador, Desplegable, Fichas, Interruptor, Interruptores, Llave, Opciones,
    PaginaViva, Riel, Seccion,
};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const PAGINA: &str = include_str!("../../lunarpagina/paginas/apariencia.xaml");

/// Un ajuste como lo da la fuente `claves` de lunarpagina.
fn ajuste(id: &str, nombre: &str, tipo: &str, valores: &[&str], valor: &str) -> Datos {
    let n = Datos::con([
        ("Id", id),
        ("Nombre", nombre),
        ("Ayuda", "una ayuda"),
        ("Tipo", tipo),
        ("Valor", valor),
        ("Cambiado", ""),
        ("Visible", "si"),
    ]);
    let vs: Vec<Datos> = valores
        .iter()
        .map(|v| Datos::con([("V", *v), ("Etiqueta", *v)]))
        .collect();
    n.poner("Valores", vs);
    n
}

fn datos() -> Datos {
    let lista = vec![
        ajuste(
            "aspecto",
            "Aspecto",
            "elegir",
            &["corona", "tecno", "eclipse", "kde", "win11", "gnome"],
            "corona",
        ),
        ajuste(
            "acento",
            "Acento",
            "elegir",
            &["cian", "verde", "violeta", "rojo"],
            "cian",
        ),
        ajuste("reloj", "Reloj", "elegir", &["24", "12"], "24"),
        ajuste("efectos", "Efectos", "si-no", &["on", "off"], "on"),
        // Tres valores: el `<Interruptor Clave="texto"/>` de la pagina no
        // cuadra, y lo tiene que decir.
        ajuste(
            "texto",
            "Texto",
            "elegir",
            &["vector", "bitmap", "otro"],
            "vector",
        ),
        ajuste("fondo.animado", "Fondo animado", "si-no", &["0", "1"], "0"),
        ajuste(
            "fondo.fps",
            "Imágenes por segundo",
            "elegir",
            &["4", "8", "15", "24", "30"],
            "8",
        ),
        ajuste(
            "fondo.lecturas",
            "Lecturas",
            "elegir",
            &["derecha", "izquierda", "no"],
            "derecha",
        ),
        ajuste(
            "fondo.reloj",
            "Reloj en los anillos",
            "si-no",
            &["si", "no"],
            "si",
        ),
        ajuste("fondo.fecha", "Fecha", "si-no", &["si", "no"], "si"),
        ajuste("lectura.cpu", "Lectura: CPU", "si-no", &["si", "no"], "si"),
        ajuste(
            "lectura.disco",
            "Lectura: disco",
            "si-no",
            &["si", "no"],
            "no",
        ),
        ajuste(
            "barra.alto",
            "Altura de la barra",
            "elegir",
            &["auto", "28", "32", "40"],
            "auto",
        ),
        ajuste("barra.cpu", "CPU en la barra", "si-no", &["si", "no"], "si"),
    ];
    let ajustes = Datos::nuevo();
    for n in &lista {
        ajustes.poner(&n.texto("Id").unwrap(), n.clone());
    }
    let grupos = Datos::nuevo();
    for (id, nombre, total) in [
        ("apariencia", "Apariencia", "3"),
        ("escritorio", "Escritorio", "2"),
        ("fondo", "Fondo de escritorio", "7"),
        ("barra", "Barra superior", "2"),
    ] {
        grupos.poner(id, Datos::con([("Nombre", nombre), ("Total", total)]));
    }
    let raiz = Datos::con([
        ("Filtro", ""),
        ("SinAplicar", "0"),
        ("Si", "Sí"),
        ("No", "No"),
        ("SinAplicarTexto", "sin aplicar"),
    ]);
    raiz.poner("Ajustes", ajustes);
    raiz.poner("Orden", lista);
    raiz.poner("Grupos", grupos);
    raiz
}

fn nodo(raiz: &Datos, id: &str) -> Datos {
    match raiz.leer("Ajustes") {
        Some(lunui::pagina::Valor::Nodo(a)) => match a.leer(id) {
            Some(lunui::pagina::Valor::Nodo(n)) => n,
            _ => panic!("no hay ajuste {id}"),
        },
        _ => panic!("no hay Ajustes"),
    }
}

#[test]
fn los_controles_de_editar_escriben_en_los_datos_y_se_enteran_de_ellos() {
    let Some(sway) = Sway::levantar(1) else {
        return;
    };
    sway.apuntar_el_entorno();
    let mut raton = RatonVirtual::nuevo().expect("sway sirve el puntero virtual");
    let mut teclado = TecladoVirtual::nuevo("es").expect("sway sirve el teclado virtual");
    raton.mover_a(960, 540, 1920, 1080);

    let _ambito = aplicacion::arrancar();
    let montada =
        lunui::sistema::montar_ventana("lunui-ajustes", 900, 600).expect("sway acepta la ventana");
    let ruta: PathBuf =
        std::env::temp_dir().join(format!("lunui-ajustes-{}.xaml", std::process::id()));
    std::fs::write(&ruta, PAGINA).unwrap();
    let raiz = datos();
    let viva = PaginaViva::abrir(&ruta, raiz.clone(), |_| {});
    assert_eq!(viva.error(), None, "apariencia.xaml se lee sin errores");
    montada
        .raiz
        .set_content(Some(Control::boxed(viva.control())));
    let control = viva.control();

    let buscar = |clave: &str| -> Option<Ref<Control>> {
        control
            .get_visual_descendants()
            .filter_map(|v| v.cast::<Control>())
            .find(|c| {
                c.cast::<Interruptor>().and_then(|f| f.clave()).as_deref() == Some(clave)
                    || c.cast::<Opciones>().and_then(|f| f.clave()).as_deref() == Some(clave)
                    || c.cast::<Deslizador>().and_then(|f| f.clave()).as_deref() == Some(clave)
                    || c.cast::<Desplegable>().and_then(|f| f.clave()).as_deref() == Some(clave)
            })
    };
    let fila = |clave: &str| buscar(clave).unwrap_or_else(|| panic!("no hay fila para {clave}"));
    esperar(&montada, || {
        buscar("efectos").is_some_and(|f| f.bounds().height > 0.0)
            && montada.ventana().borrow().tiene_puntero()
    });
    esperar(&montada, || sway.origen_de("lunui-ajustes").is_some());
    let (ox, oy) = sway.origen_de("lunui-ajustes").unwrap();
    let a_pantalla = |(x, y): (u32, u32)| ((x as i32 + ox) as u32, (y as i32 + oy) as u32);

    // Las secciones se rotulan con los datos del grupo.
    let secciones: Vec<Ref<Seccion>> = control
        .get_visual_descendants()
        .filter_map(|v| v.cast::<Seccion>())
        .collect();
    assert_eq!(secciones.len(), 4);
    assert_eq!(
        secciones[2].nombre().as_deref(),
        Some("FONDO DE ESCRITORIO")
    );

    // La columna de los controles es la misma para todas las filas.
    let x_de = |clave: &str| {
        let f = fila(clave);
        let e = editor(&f);
        e.translate_point(Point::new(0.0, 0.0), &f).unwrap().x
    };
    assert_eq!(x_de("efectos"), x_de("acento"));
    assert_eq!(x_de("acento"), x_de("aspecto"));

    // Un clic de verdad en la llave de «efectos» la apaga, y el dato lo dice.
    let llave = editor(&fila("efectos")).cast::<Llave>().expect("una llave");
    assert!(llave.encendida());
    assert_eq!(llave.texto().as_deref(), Some("Sí"));
    clic_en(
        &mut raton,
        &montada,
        a_pantalla(centro_de(&llave, 0.05, 0.5)),
        &llave,
    );
    esperar(&montada, || {
        nodo(&raiz, "efectos").texto("Valor").as_deref() == Some("off")
    });
    esperar(&montada, || llave.texto().as_deref() == Some("No"));

    // Una ficha: «violeta» se elige con un clic.
    let fichas = editor(&fila("acento")).cast::<Fichas>().expect("fichas");
    let violeta = fichas
        .get_visual_descendants()
        .filter_map(|v| v.cast::<TextBlock>())
        .find(|t| t.text().as_deref() == Some("violeta"))
        .expect("la ficha violeta");
    clic_en(
        &mut raton,
        &montada,
        a_pantalla(centro_de(&violeta, 0.5, 0.5)),
        &fichas,
    );
    esperar(&montada, || {
        nodo(&raiz, "acento").texto("Valor").as_deref() == Some("violeta")
    });
    assert_eq!(fichas.elegida().as_deref(), Some("violeta"));

    // Un dato que cambia por fuera (un «deshacer») mueve el control solo.
    nodo(&raiz, "acento").poner("Valor", "rojo");
    esperar(&montada, || fichas.elegida().as_deref() == Some("rojo"));

    // El riel, con el teclado: la flecha a la derecha va a la parada
    // siguiente, y Fin a la ultima.
    let riel = editor(&fila("fondo.fps")).cast::<Riel>().expect("un riel");
    assert_eq!(riel.elegida().as_deref(), Some("8"));
    riel.focus();
    esperar(&montada, || riel.is_focused());
    teclado.teclear(106); // KEY_RIGHT
    esperar(&montada, || {
        nodo(&raiz, "fondo.fps").texto("Valor").as_deref() == Some("15")
    });
    teclado.teclear(107); // KEY_END
    esperar(&montada, || {
        nodo(&raiz, "fondo.fps").texto("Valor").as_deref() == Some("30")
    });

    // La lista desplegable: elegir el cuarto escribe «kde», y un dato que
    // cambia mueve lo elegido.
    let lista = editor(&fila("aspecto"))
        .cast::<ComboBox>()
        .expect("un ComboBox");
    assert_eq!(lista.selected_index(), 0);
    lista.set_selected_index(3);
    esperar(&montada, || {
        nodo(&raiz, "aspecto").texto("Valor").as_deref() == Some("kde")
    });
    nodo(&raiz, "aspecto").poner("Valor", "gnome");
    esperar(&montada, || lista.selected_index() == 5);

    // Un control que no cuadra con su ajuste lo dice en su sitio.
    let texto = fila("texto").cast::<Interruptor>().unwrap();
    assert!(texto.es_error());
    let e = texto.etiqueta().unwrap_or_default();
    assert!(e.contains("Interruptor pide un si-no"), "{e}");

    // «Sin aplicar» se ve cuando los datos lo dicen.
    nodo(&raiz, "efectos").poner("Cambiado", "si");
    esperar(&montada, || {
        textos(&fila("efectos"))
            .iter()
            .any(|t| t == "· sin aplicar")
    });

    // La rejilla junta los si-no que encajan con sus patrones, en orden; la
    // altura de la barra (un elegir) no entra en `barra.*`.
    let rejillas: Vec<Ref<Interruptores>> = control
        .get_visual_descendants()
        .filter_map(|v| v.cast::<Interruptores>())
        .collect();
    let nombres = |r: &Ref<Interruptores>| -> Vec<String> {
        r.llaves().iter().filter_map(|l| l.texto()).collect()
    };
    assert_eq!(
        nombres(&rejillas[0]),
        [
            "Reloj en los anillos",
            "Fecha",
            "Lectura: CPU",
            "Lectura: disco"
        ]
    );
    assert_eq!(nombres(&rejillas[1]), ["CPU en la barra"]);
    let disco = &rejillas[0].llaves()[3];
    assert!(!disco.encendida());
    disco.cambiar();
    assert_eq!(
        nodo(&raiz, "lectura.disco").texto("Valor").as_deref(),
        Some("si")
    );

    // Lo que no cabe se desplaza con la rueda de verdad.
    let pagina = viva.pagina().unwrap();
    assert_eq!(pagina.desplazado(), 0.0);
    let (px, py) = a_pantalla(centro_de(&pagina, 0.5, 0.5));
    raton.mover_a(px, py, 1920, 1080);
    esperar(&montada, || pagina.is_pointer_over());
    // Hacia abajo, como en la tabla.
    raton.rueda(2);
    esperar(&montada, || pagina.desplazado() > 0.0);
    // El foco en un control de abajo lo trae a la vista.
    let barra = editor(&fila("barra.alto"));
    barra.focus();
    esperar(&montada, || {
        let p = barra
            .translate_point(Point::new(0.0, 0.0), &pagina)
            .unwrap();
        p.y >= 0.0 && p.y + barra.bounds().height <= pagina.bounds().height
    });

    // El campo, tecleado de verdad, escribe el filtro.
    let campo = control
        .get_visual_descendants()
        .filter_map(|v| v.cast::<Campo>())
        .next()
        .expect("el campo");
    let caja = campo.caja().unwrap();
    caja.focus();
    esperar(&montada, || caja.is_keyboard_focus_within());
    for codigo in [19, 18, 38, 24, 36] {
        // r e l o j
        teclado.teclear(codigo);
    }
    esperar(&montada, || {
        raiz.texto("Filtro").as_deref() == Some("reloj")
    });

    // Una fila que el filtro deja fuera se oculta, y una seccion sin filas
    // a la vista desaparece entera.
    nodo(&raiz, "barra.alto").poner("Visible", "no");
    nodo(&raiz, "barra.cpu").poner("Visible", "no");
    esperar(&montada, || !fila("barra.alto").is_visible());
    esperar(&montada, || secciones[3].bounds().height == 0.0);
    nodo(&raiz, "barra.alto").poner("Visible", "si");
    esperar(&montada, || secciones[3].bounds().height > 0.0);

    let _ = std::fs::remove_file(&ruta);
}

/// El control de una fila (lo que no es texto).
fn editor(fila: &Ref<Control>) -> Ref<Control> {
    if let Some(f) = fila.cast::<Interruptor>() {
        return f.editor().expect("la fila tiene control");
    }
    if let Some(f) = fila.cast::<Opciones>() {
        return f.editor().expect("la fila tiene control");
    }
    if let Some(f) = fila.cast::<Deslizador>() {
        return f.editor().expect("la fila tiene control");
    }
    if let Some(f) = fila.cast::<Desplegable>() {
        return f.editor().expect("la fila tiene control");
    }
    panic!("no es una fila de ajuste")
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

fn textos(raiz: &Ref<Control>) -> Vec<String> {
    raiz.get_visual_descendants()
        .filter_map(|v| v.cast::<TextBlock>())
        .filter(|t| t.is_effectively_visible())
        .filter_map(|t| t.text())
        .collect()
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
