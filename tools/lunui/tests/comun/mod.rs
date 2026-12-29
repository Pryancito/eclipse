//! **Sway sin pantalla**, el compositor contra el que se prueban los clientes.
//!
//! Aqui no hay escritorio, pero si se puede levantar sway con
//! `WLR_BACKENDS=headless`, y sway sirve `zwlr_layer_shell_v1` -- es de donde
//! sale el protocolo. O sea que lo que se comprueba con esto no es que nuestras
//! llamadas esten bien escritas, sino que **un compositor de verdad las
//! acepta**. Un simulacro de servidor no probaria eso.

// Cada fichero de test es un binario aparte y compila este modulo entero, asi
// que lo que use solo uno de ellos sobra en los demas.
#![allow(dead_code)]

pub mod aplicacion;
pub mod aspecto;
pub mod raton;
pub mod teclado;

use lunui::plataforma::{Borde, Error, Panel};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Un sway sin pantalla, con su propio directorio de ejecucion. Al soltarlo se
/// mata, tambien si el test entra en panico.
pub struct Sway {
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
    pub fn levantar(numero: u32) -> Option<Sway> {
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

        // `LUNUI_LOG_SWAY=/ruta` guarda ahi el log de sway, que es por donde se
        // mira lo que el compositor cree que esta pasando.
        let registro = std::env::var("LUNUI_LOG_SWAY").ok();

        let config = directorio.join("config");
        // Sin `exec` de nada: no hace falta ningun cliente dentro, y un sway sin
        // clientes se queda quieto esperando, que es lo que se quiere.
        std::fs::write(&config, "output HEADLESS-1 mode 1920x1080\n").expect("la configuracion");

        // `-d` solo cuando se quiere el log: en modo depuracion sway escribe
        // mucho, y lo normal es tirarlo.
        let mut orden = Command::new("sway");
        if registro.is_some() {
            orden.arg("-d");
        }
        let proceso = orden
            .arg("-c")
            .arg(&config)
            .env("XDG_RUNTIME_DIR", &directorio)
            .env("WLR_BACKENDS", "headless")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            // Sin esto sway busca Xwayland, no lo encuentra y lo dice por la
            // salida de error; arranca igual, pero ensucia el log del test.
            .env("XDG_CURRENT_DESKTOP", "sway")
            .stdout(Stdio::null())
            .stderr(match &registro {
                Some(ruta) => Stdio::from(std::fs::File::create(ruta).expect("el log de sway")),
                None => Stdio::null(),
            })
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

    /// Pone en el entorno del proceso lo que un cliente de Wayland lee para
    /// encontrar este sway.
    ///
    /// `Connection::connect_to_env` lee el entorno del **proceso**, asi que los
    /// tests que usan esto corren **en serie**, que es como los corre la CI de
    /// todas formas.
    pub fn apuntar_el_entorno(&self) {
        std::env::set_var("XDG_RUNTIME_DIR", &self.directorio);
        std::env::set_var("WAYLAND_DISPLAY", &self.pantalla);
    }

    /// Donde empieza en la pantalla el contenido de la ventana de `app_id`:
    /// el `rect` de su nodo mas el `window_rect` de dentro, leidos del arbol
    /// que da `swaymsg -t get_tree`. Para apuntar el raton a un control de una
    /// ventana, que no tiene por que estar en el origen.
    pub fn origen_de(&self, app_id: &str) -> Option<(i32, i32)> {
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
        // El nodo de la ventana es el objeto que contiene a su `app_id`: su
        // `rect` y su `window_rect` son los ultimos que aparecen antes.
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

    /// Abre un panel contra este sway.
    pub fn panel(&self, borde: Borde, grosor: u32) -> Result<Panel, Error> {
        self.apuntar_el_entorno();
        Panel::abrir("lunui-test", borde, grosor)
    }
}
