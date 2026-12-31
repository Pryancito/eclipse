//! **La galeria dentro de sway**, con un raton de verdad: se elige un control
//! en la lista con un clic, la tabla de su ejemplo responde, un boton del
//! ejemplo da su orden, la busqueda deja solo lo que encaja, y guardar el
//! fichero del ejemplo cambia el codigo que se enseña.
//!
//! Sin sway instalado se salta, salvo con `LUNUI_EXIGE_COMPOSITOR=1`, como
//! las de LunUI. Con `LUNARGALERIA_RETRATO=/ruta.png` y `grim` instalado,
//! guarda una foto de la ventana para mirarla.

#[path = "../../lunui/tests/comun/raton.rs"]
mod raton;

use lunargaleria::aplicacion::{arrancar, paleta_de};
use lunargaleria::ficha;
use lunargaleria::vista::{Accion, Galeria, Salida};
use lunui::base::threading::Dispatcher;
use lunui::base::{Point, Ref, Visual};
use lunui::controls::{Control, TextBlock};
use lunui::pagina::Tabla;
use raton::RatonVirtual;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Un sway sin pantalla con su directorio; se mata al soltarlo.
struct Sway {
    proceso: Child,
    directorio: PathBuf,
}

impl Drop for Sway {
    fn drop(&mut self) {
        let _ = self.proceso.kill();
        let _ = self.proceso.wait();
        let _ = std::fs::remove_dir_all(&self.directorio);
    }
}

impl Sway {
    fn levantar() -> Option<Sway> {
        if Command::new("sway").arg("--version").output().is_err() {
            assert!(
                std::env::var("LUNUI_EXIGE_COMPOSITOR").is_err(),
                "LUNUI_EXIGE_COMPOSITOR esta puesta y no hay sway instalado"
            );
            return None;
        }
        let directorio = std::env::temp_dir().join(format!("galeria-sway-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directorio);
        std::fs::create_dir_all(&directorio).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&directorio, std::fs::Permissions::from_mode(0o700)).unwrap();
        let config = directorio.join("config");
        std::fs::write(
            &config,
            "output HEADLESS-1 mode 1920x1080\ndefault_border none\n",
        )
        .unwrap();
        let proceso = Command::new("sway")
            .arg("-c")
            .arg(&config)
            .env("XDG_RUNTIME_DIR", &directorio)
            .env("WLR_BACKENDS", "headless")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            .env("XDG_CURRENT_DESKTOP", "sway")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("sway arranca");
        let sway = Sway {
            proceso,
            directorio,
        };
        // Sway elige el nombre de su socket: se descubre.
        let empezo = Instant::now();
        let pantalla = loop {
            let hay = std::fs::read_dir(&sway.directorio)
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .find(|n| n.starts_with("wayland-") && !n.ends_with(".lock"));
            if let Some(n) = hay {
                break n;
            }
            assert!(
                empezo.elapsed() < Duration::from_secs(20),
                "sway no abrio su socket"
            );
            std::thread::sleep(Duration::from_millis(50));
        };
        std::env::set_var("XDG_RUNTIME_DIR", &sway.directorio);
        std::env::set_var("WAYLAND_DISPLAY", pantalla);
        Some(sway)
    }

    /// Donde empieza el contenido de la ventana `app_id` en la pantalla.
    fn origen_de(&self, app_id: &str) -> Option<(i32, i32)> {
        let socket = std::fs::read_dir(&self.directorio)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("sway-ipc."))
            })?;
        let salida = Command::new("swaymsg")
            .arg("-s")
            .arg(socket)
            .args(["-t", "get_tree", "-r"])
            .output()
            .ok()?;
        let arbol = String::from_utf8(salida.stdout).ok()?;
        let fin = arbol.find(&format!("\"app_id\": \"{app_id}\""))?;
        let antes = &arbol[..fin];
        let xy = |clave: &str| -> Option<(i32, i32)> {
            let desde = antes.rfind(&format!("\"{clave}\": {{"))?;
            let trozo = &antes[desde..];
            let numero = |campo: &str| -> Option<i32> {
                let i = trozo.find(&format!("\"{campo}\": "))? + campo.len() + 4;
                trozo[i..]
                    .split([',', '\n', '}'])
                    .next()?
                    .trim()
                    .parse()
                    .ok()
            };
            Some((numero("x")?, numero("y")?))
        };
        let (rx, ry) = xy("rect")?;
        let (wx, wy) = xy("window_rect")?;
        Some((rx + wx, ry + wy))
    }
}

/// Una copia de los ejemplos de serie, para poder guardar sin tocarlos.
fn copia_de_los_ejemplos() -> PathBuf {
    let de = Path::new(env!("CARGO_MANIFEST_DIR")).join("ejemplos");
    let a = std::env::temp_dir().join(format!("galeria-ejemplos-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&a);
    for c in std::fs::read_dir(&de).unwrap().flatten() {
        let destino = a.join(c.file_name());
        std::fs::create_dir_all(&destino).unwrap();
        for f in std::fs::read_dir(c.path()).unwrap().flatten() {
            std::fs::copy(f.path(), destino.join(f.file_name())).unwrap();
        }
    }
    a
}

/// Todos los textos que se ven bajo `raiz`.
fn textos(raiz: &Ref<Control>) -> Vec<String> {
    raiz.get_visual_descendants()
        .filter_map(|v| v.cast::<TextBlock>())
        .filter(|t| t.is_effectively_visible())
        .filter_map(|t| t.text())
        .collect()
}

/// El centro de un control, en la ventana.
fn centro_de(v: &Visual, fx: f64, fy: f64) -> (u32, u32) {
    let raiz = v.get_visual_root().expect("esta montado");
    let b = v.bounds();
    let p = v
        .translate_point(Point::new(b.width * fx, b.height * fy), &raiz)
        .expect("en el mismo arbol");
    (p.x.max(1.0) as u32, p.y.max(1.0) as u32)
}

struct Prueba {
    sway: Sway,
    raton: RatonVirtual,
    montada: lunui::sistema::VentanaMontada,
    galeria: Galeria,
    salidas: Vec<Salida>,
}

impl Prueba {
    /// Una vuelta del bucle del programa.
    fn vuelta(&mut self) {
        self.montada.atender(false).expect("la conexion sigue viva");
        Dispatcher::ui_thread().run_jobs(None);
        self.galeria.mirar();
        let s = self.galeria.atender();
        self.salidas.extend(s);
    }

    #[track_caller]
    fn esperar(&mut self, condicion: impl Fn(&Galeria) -> bool) {
        let linea = std::panic::Location::caller().line();
        let empezo = Instant::now();
        while !condicion(&self.galeria) {
            assert!(
                empezo.elapsed() < Duration::from_secs(30),
                "la condicion de la linea {linea} no se cumplio"
            );
            self.vuelta();
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Un clic de verdad en el punto `(fx, fy)` de `v`.
    fn clic_en(&mut self, v: Ref<Control>, fx: f64, fy: f64) {
        let sobre = v.clone();
        self.clic_en_sobre(v, sobre, fx, fy);
    }

    /// Lo mismo, esperando a que el raton este sobre `sobre` (una celda de
    /// tabla es solo tinta: quien sabe que el raton esta encima es la tabla).
    fn clic_en_sobre(&mut self, v: Ref<Control>, sobre: Ref<Control>, fx: f64, fy: f64) {
        let destino = centro_de(&v, fx, fy);
        let v = sobre;
        // Apunta, mira donde cayo y corrige: el sitio de la ventana en la
        // pantalla lo decide el compositor y puede moverse.
        raton::apuntar_en_la_ventana(
            &mut self.raton,
            &mut self.montada.ventana().borrow_mut(),
            destino,
            (1920, 1080),
        );
        self.esperar(move |_| v.is_pointer_over());
        self.raton.clic();
        // La pulsacion y la suelta, repartidas antes de volver: el siguiente
        // apunte se come la cola, y una suelta comida deja el raton
        // capturado por el control pulsado, que ya no suelta a nadie mas.
        for _ in 0..20 {
            self.vuelta();
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn la_galeria_se_elige_se_pulsa_se_busca_y_se_rehace_al_guardar() {
    let Some(sway) = Sway::levantar() else {
        return;
    };
    let mut raton = RatonVirtual::nuevo().expect("sway sirve el puntero virtual");
    raton.mover_a(960, 540, 1920, 1080);

    let _ambito = Dispatcher::unit_test_scope();
    arrancar(paleta_de("tecno"));
    let montada = lunui::sistema::montar_ventana_con(
        "Galería de LunUI",
        "lunargaleria",
        1600,
        960,
        lunui::ventana::Marco::DelServidor,
    )
    .expect("sway acepta la ventana");

    let ejemplos = copia_de_los_ejemplos();
    let (fichas, avisos) = ficha::todas(&ejemplos, false);
    assert!(avisos.is_empty(), "{avisos:?}");
    let desliz = fichas.iter().position(|f| f.id == "deslizador").unwrap();
    let propio = std::env::temp_dir().join(format!("galeria-propio-{}", std::process::id()));
    let galeria = Galeria::nueva(paleta_de("tecno"), "tecno", false, fichas, desliz, propio);
    montada
        .raiz
        .set_content(Some(Control::boxed(galeria.control())));
    let mut p = Prueba {
        sway,
        raton,
        montada,
        galeria,
        salidas: Vec::new(),
    };
    p.esperar(|g| g.control().bounds().height > 0.0);
    {
        let s = &p.sway;
        let empezo = Instant::now();
        while s.origen_de("lunargaleria").is_none() {
            assert!(empezo.elapsed() < Duration::from_secs(20));
            p.montada.atender(false).unwrap();
        }
    }
    // Sway no coloca la ventana hasta que su primer fotograma llega o se le
    // acaba la paciencia (200 ms), y al colocarla el raton que ya estaba
    // dentro recibe un `Sale`. Se espera a que se asiente antes de apuntar.
    let asentar = Instant::now();
    while asentar.elapsed() < Duration::from_millis(1500) {
        p.vuelta();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(p.galeria.codigo_xaml().contains("<Deslizador"));

    // Un clic en «Tabla» de la lista la elige, y su ejemplo es una tabla.
    let fila = p.galeria.fila_de("tabla").unwrap();
    p.clic_en(fila.upcast(), 0.5, 0.5);
    p.esperar(|g| g.ficha().is_some_and(|f| f.id == "tabla"));
    assert!(p.galeria.codigo_xaml().contains("<Tabla"));
    let tabla = |g: &Galeria| -> Ref<Tabla> {
        g.ejemplo()
            .and_then(|v| v.pagina())
            .and_then(|pg| {
                pg.children()
                    .snapshot()
                    .iter()
                    .find_map(|h| h.cast::<Tabla>())
            })
            .expect("el ejemplo tiene tabla")
    };
    p.esperar(move |g| tabla(g).bounds().height > 0.0);
    let t = tabla(&p.galeria);
    assert_eq!(t.numero_de_filas(), 4);
    assert_eq!(t.celda(3, 3).as_deref(), Some("sin driver"));

    // Un clic en una fila la elige, y el detalle de debajo la cuenta.
    let celda = t
        .children()
        .snapshot()
        .iter()
        .filter_map(|h| h.cast::<TextBlock>())
        .find(|tb| tb.text().as_deref() == Some("Intel I225-V"))
        .expect("la celda");
    p.clic_en_sobre(celda.upcast(), t.clone().upcast(), 0.5, 0.5);
    let t2 = t.clone();
    p.esperar(move |_| t2.elegida().is_some());
    let vista = p.galeria.ejemplo().unwrap().control();
    let vista2 = vista.clone();
    p.esperar(move |_| textos(&vista2).iter().any(|s| s.contains("2,5 Gb/s")));

    // Un boton del ejemplo da su orden, y la galeria la dice.
    // Con un clic en la lista, como lo haria una persona: el raton queda en
    // la lista mientras el ejemplo cambia debajo.
    let fila = p.galeria.fila_de("boton").unwrap();
    p.clic_en(fila.upcast(), 0.5, 0.5);
    p.esperar(|g| g.ficha().is_some_and(|f| f.id == "boton"));
    let vista = p.galeria.ejemplo().unwrap().control();
    let aplicar = {
        let v = vista.clone();
        let encontrar = move || {
            v.get_visual_descendants()
                .filter_map(|x| x.cast::<lunui::pagina::Boton>())
                .find(|b| {
                    b.get_visual_descendants()
                        .filter_map(|x| x.cast::<TextBlock>())
                        .any(|t| t.text().is_some_and(|s| s.eq_ignore_ascii_case("aplicar")))
                })
        };
        let e2 = encontrar.clone();
        p.esperar(move |_| e2().is_some_and(|b| b.bounds().width > 0.0));
        encontrar().unwrap()
    };
    p.clic_en(aplicar.upcast(), 0.5, 0.5);
    let v2 = vista.clone();
    p.esperar(move |_| textos(&v2).iter().any(|s| s.contains("«aplicar»")));

    // Copiar da el XAML que se ve.
    p.galeria.pulsar(Accion::CopiarXaml);
    p.salidas.clear();
    p.esperar(|_| true);
    p.vuelta();
    assert!(
        p.salidas
            .iter()
            .any(|s| matches!(s, Salida::Copiar(t) if t.contains("Orden=\"aplicar\""))),
        "copiar da el fichero del ejemplo"
    );

    // La busqueda deja solo lo que encaja, sin mirar tildes.
    p.galeria.busqueda().set_text(Some("PESTANAS"));
    p.esperar(|g| g.ids_visibles() == ["pestanas"]);
    p.esperar(|g| g.ficha().is_some_and(|f| f.id == "pestanas"));
    p.galeria.busqueda().set_text(Some(""));
    let todas = std::fs::read_dir(&ejemplos).unwrap().count();
    p.esperar(|g| g.ids_visibles().len() == todas);

    // Guardar el fichero del ejemplo: la pagina y el codigo cambian.
    let xaml = ejemplos.join("13-deslizador/ejemplo.xaml");
    p.galeria
        .pulsar(Accion::Elegir(p.galeria.indice_de("deslizador").unwrap()));
    p.esperar(|g| g.ficha().is_some_and(|f| f.id == "deslizador"));
    std::thread::sleep(Duration::from_millis(20));
    let nuevo = std::fs::read_to_string(&xaml)
        .unwrap()
        .replace("<Deslizador Clave=\"ej.mal\"/>", "");
    std::fs::write(&xaml, &nuevo).unwrap();
    p.esperar(|g| !g.codigo_xaml().contains("ej.mal"));
    let v = p.galeria.ejemplo().unwrap().control();
    p.esperar(move |_| !textos(&v).iter().any(|s| s.contains("«ej.mal»")));

    if let Ok(ruta) = std::env::var("LUNARGALERIA_RETRATO") {
        let _ = Command::new("grim").arg(ruta).status();
    }
    let _ = std::fs::remove_dir_all(&ejemplos);
}
