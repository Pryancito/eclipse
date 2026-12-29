//! El panel anclado, probado contra un compositor **de verdad**.
//!
//! Aqui no hay escritorio, pero si se puede levantar **sway sin pantalla**
//! (`WLR_BACKENDS=headless`), y sway sirve `zwlr_layer_shell_v1` -- es de donde
//! sale el protocolo. O sea que lo que estos tests comprueban no es que
//! nuestras llamadas esten bien escritas, sino que **un compositor las acepta**:
//! que ancla, que contesta con una medida, y que se le puede entregar un buffer
//! de memoria compartida sin que nos eche.
//!
//! Un simulacro de servidor no probaria eso: lo que se queria saber es
//! precisamente que dice el compositor que todos los demas copian.

use lunui::plataforma::{Borde, Error, Panel};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Un sway sin pantalla, con su propio directorio de ejecucion. Al soltarlo se
/// mata, tambien si el test entra en panico.
struct Sway {
    proceso: Child,
    directorio: PathBuf,
    pantalla: String,
}

/// El nombre del socket que sway haya abierto en `directorio`, si ya hay uno.
///
/// **Sway no respeta `WAYLAND_DISPLAY`**: elige el primer `wayland-N` libre de
/// su directorio de ejecucion y lo anuncia por ahi. Medido: con la variable
/// puesta a `lunui-wayland-1` abrio `wayland-1`. Asi que el nombre se
/// descubre, no se impone.
fn socket_abierto(directorio: &Path) -> Option<String> {
    let entradas = std::fs::read_dir(directorio).ok()?;
    entradas
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .find(|nombre| nombre.starts_with("wayland-") && !nombre.ends_with(".lock"))
}

impl Drop for Sway {
    fn drop(&mut self) {
        let _ = self.proceso.kill();
        let _ = self.proceso.wait();
        let _ = std::fs::remove_dir_all(&self.directorio);
    }
}

impl Sway {
    /// Levanta sway y espera a que aparezca su socket.
    ///
    /// `None` cuando sway no esta instalado, que es lo normal en una maquina de
    /// desarrollo y no un fallo del codigo. En CI si esta, y ahi
    /// `LUNUI_EXIGE_COMPOSITOR` hace que su ausencia sea un test rojo: un test
    /// que se salta en silencio es peor que no tenerlo.
    fn levantar(numero: u32) -> Option<Sway> {
        if Command::new("sway")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_err()
        {
            assert!(
                std::env::var("LUNUI_EXIGE_COMPOSITOR").is_err(),
                "LUNUI_EXIGE_COMPOSITOR esta puesta y no hay sway instalado"
            );
            return None;
        }

        let directorio =
            std::env::temp_dir().join(format!("lunui-sway-{}-{numero}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directorio);
        std::fs::create_dir_all(&directorio).expect("el directorio de ejecucion");
        // 0700, que es lo que XDG_RUNTIME_DIR tiene que ser.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&directorio, std::fs::Permissions::from_mode(0o700))
                .expect("los permisos");
        }

        let config = directorio.join("config");
        // Sin `exec` de nada: no hace falta ningun cliente dentro, y un sway sin
        // clientes se queda quieto esperando, que es lo que se quiere.
        std::fs::write(&config, "output HEADLESS-1 mode 1920x1080\n").expect("la configuracion");

        let proceso = Command::new("sway")
            .arg("-c")
            .arg(&config)
            .env("XDG_RUNTIME_DIR", &directorio)
            .env("WLR_BACKENDS", "headless")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            // Sin esto sway busca Xwayland, no lo encuentra y lo dice por la
            // salida de error; arranca igual, pero ensucia el log del test.
            .env("XDG_CURRENT_DESKTOP", "sway")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("sway arranca");

        let mut sway = Sway {
            proceso,
            directorio,
            pantalla: String::new(),
        };
        let empezo = Instant::now();
        loop {
            if let Some(nombre) = socket_abierto(&sway.directorio) {
                sway.pantalla = nombre;
                break;
            }
            assert!(
                empezo.elapsed() < Duration::from_secs(20),
                "sway no abrio su socket"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        Some(sway)
    }

    /// Abre un panel contra este sway.
    fn panel(&self, borde: Borde, grosor: u32) -> Result<Panel, Error> {
        // `Connection::connect_to_env` lee el entorno del proceso, asi que hay
        // que ponerselo. Por eso los tests de este fichero corren **en serie**,
        // que es como los corre la CI de todas formas.
        std::env::set_var("XDG_RUNTIME_DIR", &self.directorio);
        std::env::set_var("WAYLAND_DISPLAY", &self.pantalla);
        Panel::abrir("lunui-test", borde, grosor)
    }
}

/// Una barra de arriba mide el ancho de la pantalla y el grosor que pidio.
#[test]
fn el_panel_de_arriba_lo_configura_el_compositor() {
    let Some(sway) = Sway::levantar(1) else {
        return;
    };

    let panel = sway.panel(Borde::Arriba, 32).expect("sway acepta el panel");
    let (ancho, alto) = panel.medida();

    assert_eq!(
        alto, 32,
        "el grosor lo pedimos nosotros y el compositor lo respeta"
    );
    assert_eq!(
        ancho, 1920,
        "el ancho lo pone la pantalla, que en la configuracion de sway es 1920"
    );
    assert!(!panel.cerrado());
}

/// Una barra lateral es al reves: el alto lo pone la pantalla.
#[test]
fn el_panel_lateral_se_estira_a_lo_alto() {
    let Some(sway) = Sway::levantar(2) else {
        return;
    };

    let panel = sway
        .panel(Borde::Izquierda, 48)
        .expect("sway acepta el panel");
    let (ancho, alto) = panel.medida();

    assert_eq!(ancho, 48);
    assert_eq!(alto, 1080);
}

/// Y se le puede entregar un fotograma: el compositor acepta el buffer y no
/// nos echa.
///
/// Que el panel siga vivo despues de un bombeo es la prueba: un buffer con el
/// tamaño, el paso o el formato mal puestos es un error de protocolo, y un
/// error de protocolo en Wayland **cierra la conexion** -- el siguiente bombeo
/// contestaria `SinCompositor`.
#[test]
fn el_compositor_acepta_el_fotograma() {
    let Some(sway) = Sway::levantar(3) else {
        return;
    };

    let mut panel = sway.panel(Borde::Arriba, 32).expect("sway acepta el panel");
    let fondo = lunui::tecno::PALETA.fondo;

    panel
        .pintar(|lienzo, ancho, alto| {
            assert_eq!(lienzo.len(), (ancho * alto * 4) as usize);
            // BGRA premultiplicado, que es lo que `wl_shm` llama Argb8888.
            for pixel in lienzo.as_chunks_mut::<4>().0 {
                *pixel = [fondo.b, fondo.g, fondo.r, 0xff];
            }
        })
        .expect("el compositor acepta el buffer");

    panel
        .bombear(false)
        .expect("la conexion sigue viva despues de presentar");
    assert!(!panel.cerrado());

    // Y un segundo fotograma, que es donde se veria que el pool no se reusa
    // bien: el primero siempre sale.
    panel
        .pintar(|lienzo, _, _| lienzo.fill(0))
        .expect("el segundo fotograma");
    panel
        .bombear(false)
        .expect("la conexion sigue viva despues del segundo");
}

/// Lo que se pinta llega al panel: la superficie recoge el fotograma de **otro
/// hilo** y el techo se lo entrega al compositor.
///
/// Es el camino entero de la tanda, menos FerroUI: el que pinta en Vello puede
/// ser el hilo de render, y lo que no puede es tocar el `wl_surface` ni el pool
/// de memoria compartida, que son del hilo de la interfaz. Aqui se comprueba
/// justo esa costura, con un hilo de verdad.
#[test]
fn el_fotograma_de_otro_hilo_llega_al_compositor() {
    let Some(sway) = Sway::levantar(4) else {
        return;
    };

    let panel = sway.panel(Borde::Arriba, 32).expect("sway acepta el panel");
    let (ancho, alto) = panel.medida();
    let techo = lunui::techo::Techo::new(panel, None);

    // Nada que entregar todavia.
    assert!(!techo.presentar().expect("sin fotograma no es un fallo"));

    // El fotograma lo pinta otro hilo, como hara el de render de FerroUI.
    let superficie: std::sync::Arc<dyn ferroui_base::platform::surfaces::IPlatformRenderSurface> =
        techo.superficie().clone();
    let fondo = lunui::tecno::PALETA.fondo;
    std::thread::spawn(move || {
        use ferroui_base::platform::RenderTargetSceneInfo;
        use ferroui_base::rendering::composition::CompositionTransparencyLevel;
        let objetivo = superficie
            .as_framebuffer_surface()
            .expect("es de framebuffer")
            .create_framebuffer_render_target();
        let escena = RenderTargetSceneInfo::new(
            ferroui_base::PixelSize::new(ancho as i32, alto as i32),
            1.0,
            CompositionTransparencyLevel::default(),
        );
        let (bloque, _) = objetivo.lock(&escena);
        bloque.with_data(&mut |datos| {
            for pixel in datos.as_chunks_mut::<4>().0 {
                *pixel = [fondo.b, fondo.g, fondo.r, 0xff];
            }
        });
        bloque.dispose();
        objetivo.dispose();
    })
    .join()
    .expect("el hilo que pinta termina");

    assert!(
        techo.superficie().hay_fotograma(),
        "la superficie se quedo el fotograma"
    );
    assert!(techo
        .presentar()
        .expect("el compositor acepta el fotograma"));
    // Y una vez entregado ya no esta: presentar dos veces no presenta dos
    // veces el mismo.
    assert!(!techo.superficie().hay_fotograma());
    assert!(!techo.presentar().expect("la segunda no entrega nada"));

    techo
        .panel()
        .borrow_mut()
        .bombear(false)
        .expect("la conexion sigue viva");
}

/// El techo cuenta en pixeles **logicos**, que es en los que piensa FerroUI.
#[test]
fn el_techo_cuenta_en_pixeles_logicos() {
    use ferroui_controls::platform::ITopLevelImpl;

    let Some(sway) = Sway::levantar(5) else {
        return;
    };

    let panel = sway.panel(Borde::Arriba, 32).expect("sway acepta el panel");
    let escala = f64::from(panel.escala());
    let techo = lunui::techo::Techo::new(panel, None);

    let medida = techo.client_size();
    assert_eq!(medida.width, 1920.0 / escala);
    assert_eq!(medida.height, 32.0 / escala);
    assert_eq!(techo.render_scaling(), escala);
    assert_eq!(techo.desktop_scaling(), escala);

    // Un punto de la pantalla se convierte dividiendo por la escala, no
    // restando una posicion: en Wayland un cliente **no sabe donde esta**.
    let cliente = techo.point_to_client(ferroui_base::PixelPoint::new(40, 8));
    assert_eq!(cliente.x, 40.0 / escala);
    assert_eq!(cliente.y, 8.0 / escala);
}
