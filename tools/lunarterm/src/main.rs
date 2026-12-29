//! `lunarterm` sin ventana: corre un interprete en una pty, lee sus marcas y
//! enseña los bloques.
//!
//! No es el terminal todavia -- el terminal necesita LunUI, que aun no abre
//! ventanas normales --, pero es lo que permite **ver funcionando** lo que hay:
//! en este contenedor, y en la maquina de Moebius, sin tocar su escritorio.
//!
//! ```text
//! lunarterm --orden "ls -la /; false"   # corre eso y enseña los bloques
//! lunarterm --guion                     # escupe el guion de bash de las marcas
//! lunarterm --pantalla --orden "..."    # ademas, la pantalla tal como quedo
//! ```

use std::io::Write;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use lunarterm::bloques::Fase;
use lunarterm::motor::{Ajustes, Motor, Tamano};
use lunarterm::vista::{Fila, Vista};

/// Cuanto se espera como mucho a que la orden acabe.
const PLAZO: Duration = Duration::from_secs(120);

fn main() -> ExitCode {
    let mut orden: Option<String> = None;
    let mut pantalla = false;
    let mut plegar = false;
    let mut filas = 24usize;
    let mut columnas = 80usize;

    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--guion" => {
                print!("{}", lunarterm::interprete::GUION_BASH);
                return ExitCode::SUCCESS;
            }
            "--orden" | "-c" => match args.next() {
                Some(v) => orden = Some(v),
                None => return error("a --orden le falta la orden"),
            },
            "--pantalla" => pantalla = true,
            "--plegar" => {
                plegar = true;
                pantalla = true;
            }
            "--filas" => match args.next().and_then(|v| v.parse().ok()) {
                Some(v) => filas = v,
                None => return error("a --filas le falta un numero"),
            },
            "--columnas" => match args.next().and_then(|v| v.parse().ok()) {
                Some(v) => columnas = v,
                None => return error("a --columnas le falta un numero"),
            },
            "--ayuda" | "-h" => {
                ayuda();
                return ExitCode::SUCCESS;
            }
            otro => return error(&format!("no conozco la opcion {otro}")),
        }
    }

    let Some(orden) = orden else {
        ayuda();
        return ExitCode::SUCCESS;
    };

    // El guion de las marcas se mete por `--rcfile` para no depender de que el
    // rootfs ya lo tenga: asi esto enseña los bloques **hoy**, en cualquier
    // maquina.
    let rc = match escribir_rc() {
        Ok(r) => r,
        Err(e) => return error(&format!("no pude escribir el arranque de bash: {e}")),
    };

    // **Interactivo y la orden se teclea**, no `bash -c`: con `-c` bash no pinta
    // indicador, y sin indicador no hay `PS0` ni `PROMPT_COMMAND`, que son los
    // que emiten las marcas. O sea que con `-c` no habria bloques que enseñar.
    let ajustes = Ajustes {
        interprete: Some((
            "/bin/bash".into(),
            vec![
                "--rcfile".into(),
                rc.to_string_lossy().into_owned(),
                "-i".into(),
            ],
        )),
        tamano: Tamano::nuevo(filas, columnas),
        ..Default::default()
    };

    let mut motor = match Motor::arrancar(ajustes) {
        Ok(m) => m,
        Err(e) => return error(&format!("no pude arrancar el interprete: {e}")),
    };

    // Primero el indicador: hasta que no salga, lo que se teclee se pierde.
    if let Err(e) = bombear_hasta(&mut motor, Duration::from_secs(10), |m| {
        !m.registro().en_curso().indicador.is_empty()
    }) {
        return error(&format!("la pty fallo esperando el indicador: {e}"));
    }

    // La orden, tecleada, y detras el `exit` que cierra la pty.
    if let Err(e) = motor.escribir(format!("{orden}\n").as_bytes()) {
        return error(&format!("no pude teclear la orden: {e}"));
    }
    if let Err(e) = bombear_hasta(&mut motor, PLAZO, |m| {
        m.registro()
            .bloques()
            .iter()
            .any(|b| b.fase == Fase::Terminado && !b.orden.is_empty())
    }) {
        return error(&format!("la pty fallo: {e}"));
    }
    let _ = motor.escribir(b"exit\n");
    let _ = bombear_hasta(&mut motor, Duration::from_secs(5), |m| m.terminado());

    let _ = std::fs::remove_file(&rc);

    let registro = motor.registro();
    println!("--- bloques ({}) ---", registro.bloques().len());
    for (n, b) in registro.bloques().iter().enumerate() {
        let estado = match (b.fase, b.codigo) {
            (Fase::Terminado, Some(0)) => "ok".to_string(),
            (Fase::Terminado, Some(c)) => format!("FALLO {c}"),
            (Fase::Terminado, None) => "terminado".to_string(),
            (Fase::Corriendo, _) => "corriendo".to_string(),
            (Fase::Tecleando, _) => "tecleando".to_string(),
        };
        let cuanto = b
            .duracion_ms
            .map(|m| format!(" · {m} ms"))
            .unwrap_or_default();
        let filas = match (b.fila_inicio, b.fila_fin) {
            (Some(a), Some(z)) => format!(" · filas {a}-{z}"),
            (Some(a), None) => format!(" · fila {a}"),
            _ => String::new(),
        };
        println!("[{n}] {estado}{cuanto}{filas}");
        if !b.orden.is_empty() {
            println!("    $ {}", b.orden);
        }
        for linea in b.salida.lines() {
            println!("    | {linea}");
        }
    }

    if pantalla {
        println!("--- pantalla ---");
        if plegar {
            // Lo que salio bien, en una linea; lo que fallo, abierto. Es la
            // vista que se quiere cuando algo se tuerce en una tanda larga.
            let mut vista = Vista::nueva();
            vista.plegar_los_que_fueron_bien(motor.registro());
            let (desde, hasta) = motor.rango_visible();
            for fila in vista.filas(motor.registro(), desde, hasta) {
                match fila {
                    Fila::Rejilla(f) => println!("{}", motor.texto_de(f).unwrap_or_default()),
                    Fila::Resumen(r) => println!("{}", r.linea()),
                }
            }
        } else {
            println!("{}", motor.pantalla());
        }
    }

    ExitCode::SUCCESS
}

/// Bombea la pty hasta que `listo` dice que si, o hasta que se acaba el plazo o
/// muere el hijo.
fn bombear_hasta(
    motor: &mut Motor,
    plazo: Duration,
    listo: impl Fn(&Motor) -> bool,
) -> std::io::Result<()> {
    let desde = Instant::now();
    while desde.elapsed() < plazo {
        let leidos = motor.bombear()?;
        if listo(motor) || motor.terminado() {
            return Ok(());
        }
        if leidos == 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    Ok(())
}

/// Deja el guion de las marcas en un fichero temporal y devuelve su ruta.
fn escribir_rc() -> std::io::Result<std::path::PathBuf> {
    let ruta = std::env::temp_dir().join(format!("lunarterm-rc-{}.sh", std::process::id()));
    let mut f = std::fs::File::create(&ruta)?;
    // Sin `/etc/profile` por delante: aqui interesa el guion, no el rootfs.
    f.write_all(b"PS1='$ '\n")?;
    f.write_all(lunarterm::interprete::GUION_BASH.as_bytes())?;
    Ok(ruta)
}

fn ayuda() {
    println!(
        "lunarterm -- el terminal principal de Eclipse (todavia sin ventana)\n\
         \n\
         Uso:\n\
         \x20 lunarterm --orden \"ls -la /\"     corre la orden y enseña sus bloques\n\
         \x20 lunarterm --pantalla --orden ... ademas, la pantalla tal como quedo\n\
         \x20 lunarterm --plegar --orden ...   la pantalla con lo que fue bien plegado\n\
         \x20 lunarterm --filas N --columnas N el tamaño de la rejilla (24x80)\n\
         \x20 lunarterm --guion                el arranque de bash con las marcas OSC 133\n"
    );
}

fn error(texto: &str) -> ExitCode {
    eprintln!("lunarterm: {texto}");
    ExitCode::FAILURE
}
