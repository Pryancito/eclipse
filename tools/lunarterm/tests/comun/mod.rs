//! **Sway sin pantalla**, el compositor contra el que se prueba el terminal.
//!
//! **Es una copia del arnes de `tools/lunui`**, y lo es porque un arnes de
//! tests no se comparte entre crates: lo que vive en `tests/` de una crate no
//! se publica. Si lo necesita una tercera, su sitio es una feature de `lunui`
//! que lo saque a la libreria; con dos, una copia con este aviso cuesta menos
//! que una feature que haya que mantener encendida.
//!
//! Lo que si es igual es el **porque**: aqui no hay escritorio, pero sway
//! arranca con `WLR_BACKENDS=headless` y sirve `xdg-shell` de verdad, asi que
//! lo que esto comprueba no es que nuestras llamadas esten bien escritas, sino
//! que **un compositor de verdad las acepta**.
//!
//! Aqui no hay escritorio, pero si se puede levantar sway con
//! `WLR_BACKENDS=headless`, y sway sirve `zwlr_layer_shell_v1` -- es de donde
//! sale el protocolo. O sea que lo que se comprueba con esto no es que nuestras
//! llamadas esten bien escritas, sino que **un compositor de verdad las
//! acepta**. Un simulacro de servidor no probaria eso.

// Cada fichero de test es un binario aparte y compila este modulo entero, asi
// que lo que use solo uno de ellos sobra en los demas.
#![allow(dead_code)]

pub mod ollama;
pub mod raton;
pub mod teclado;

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
    /// Le dice algo a este sway por su IPC, con `swaymsg`.
    ///
    /// Es la unica forma de **cambiar la ventana desde fuera** en un test: aqui
    /// no hay nadie que arrastre un borde, asi que lo que se hace es cambiar la
    /// medida de la salida, y como sway es de mosaico la ventana la sigue.
    ///
    /// El socket no se adivina: sway lo abre en su directorio de ejecucion con
    /// un nombre que lleva su pid dentro (`sway-ipc.<uid>.<pid>.sock`), asi que
    /// se busca por el principio del nombre.
    pub fn ordenar(&self, orden: &str) -> bool {
        let Some(socket) = std::fs::read_dir(&self.directorio)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().starts_with("sway-ipc."))
                    .unwrap_or(false)
            })
        else {
            return false;
        };
        Command::new("swaymsg")
            .arg("-s")
            .arg(socket)
            .arg(orden)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    pub fn apuntar_el_entorno(&self) {
        std::env::set_var("XDG_RUNTIME_DIR", &self.directorio);
        std::env::set_var("WAYLAND_DISPLAY", &self.pantalla);
    }
}
