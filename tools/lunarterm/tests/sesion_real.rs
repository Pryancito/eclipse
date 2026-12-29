//! Una sesion de verdad: bash en una pty, las ordenes tecleadas y los bloques
//! leidos del registro.
//!
//! Los tests de dentro de la crate prueban la logica con bytes a mano. Este
//! prueba lo que no se puede fingir: que el guion de `interprete.rs` **funciona
//! de verdad con bash**, que las marcas salen por la pty y que el codigo de
//! salida que trae la `D` es el de la orden.
//!
//! Sin `/bin/bash` se salta: en una imagen de Eclipse con solo busybox no hay
//! `PS0` y no hay marcas que mirar. Con `LUNARTERM_EXIGE_BASH=1` falla en vez de
//! saltarse, que es como tiene que correr donde si lo hay.

use std::time::{Duration, Instant};

use lunarterm::bloques::Fase;
use lunarterm::motor::{Ajustes, Motor, Tamano};

/// Cuanto se espera a que una orden acabe antes de dar el test por roto.
const PLAZO: Duration = Duration::from_secs(30);

/// Levanta bash con el guion de las marcas puesto.
fn con_bash() -> Option<(Motor, std::path::PathBuf)> {
    if !std::path::Path::new("/bin/bash").exists() {
        assert!(
            std::env::var_os("LUNARTERM_EXIGE_BASH").is_none(),
            "LUNARTERM_EXIGE_BASH=1 y no hay /bin/bash"
        );
        return None;
    }

    let rc = std::env::temp_dir().join(format!(
        "lunarterm-prueba-{}-{:?}.sh",
        std::process::id(),
        std::thread::current().id()
    ));
    let mut guion = String::from("PS1='$ '\n");
    guion.push_str(lunarterm::interprete::GUION_BASH);
    std::fs::write(&rc, guion).expect("el fichero de arranque");

    let motor = Motor::arrancar(Ajustes {
        interprete: Some((
            "/bin/bash".into(),
            vec![
                "--rcfile".into(),
                rc.to_string_lossy().into_owned(),
                "-i".into(),
            ],
        )),
        tamano: Tamano::nuevo(24, 80),
        ..Default::default()
    })
    .expect("la pty");

    Some((motor, rc))
}

/// Bombea hasta que `listo` diga que si.
fn hasta(motor: &mut Motor, listo: impl Fn(&Motor) -> bool) -> bool {
    let desde = Instant::now();
    while desde.elapsed() < PLAZO {
        let leidos = motor.bombear().expect("la pty");
        if listo(motor) {
            return true;
        }
        if motor.terminado() {
            return listo(motor);
        }
        if leidos == 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    false
}

/// Teclea una orden y espera a que su bloque termine.
fn ordenar(motor: &mut Motor, orden: &str) {
    let antes = motor
        .registro()
        .bloques()
        .iter()
        .filter(|b| b.fase == Fase::Terminado)
        .count();
    motor
        .escribir(format!("{orden}\n").as_bytes())
        .expect("teclear");
    assert!(
        hasta(motor, |m| {
            m.registro()
                .bloques()
                .iter()
                .filter(|b| b.fase == Fase::Terminado)
                .count()
                > antes
        }),
        "la orden «{orden}» no acabo en {PLAZO:?}"
    );
}

#[test]
fn bash_emite_las_marcas_y_salen_los_bloques() {
    let Some((mut motor, rc)) = con_bash() else {
        return;
    };

    assert!(
        hasta(&mut motor, |m| !m
            .registro()
            .en_curso()
            .indicador
            .is_empty()),
        "bash no pinto el indicador"
    );

    ordenar(&mut motor, "echo hola");
    let bloques: Vec<_> = motor.registro().bloques().to_vec();
    let _ = std::fs::remove_file(&rc);

    let primero = bloques
        .iter()
        .find(|b| b.orden == "echo hola")
        .expect("el bloque del echo");
    assert_eq!(primero.codigo, Some(0), "el echo sale bien");
    assert_eq!(primero.salida.trim_end(), "hola");
    assert!(!primero.fallo());
    assert!(
        primero.fila_inicio.is_some(),
        "el bloque tiene que quedar anclado a su fila"
    );
}

#[test]
fn el_codigo_de_una_orden_que_falla_llega_entero() {
    let Some((mut motor, rc)) = con_bash() else {
        return;
    };
    assert!(hasta(&mut motor, |m| !m
        .registro()
        .en_curso()
        .indicador
        .is_empty()));

    // Un subshell que sale con 42 sin cerrar la sesion.
    ordenar(&mut motor, "( exit 42 )");
    let bloques: Vec<_> = motor.registro().bloques().to_vec();
    let _ = std::fs::remove_file(&rc);

    let b = bloques
        .iter()
        .find(|b| b.orden.contains("42"))
        .expect("el bloque");
    assert_eq!(b.codigo, Some(42));
    assert!(b.fallo(), "42 no es 0, asi que el bloque esta fallado");
}

#[test]
fn lo_que_tarda_una_orden_se_mide() {
    let Some((mut motor, rc)) = con_bash() else {
        return;
    };
    assert!(hasta(&mut motor, |m| !m
        .registro()
        .en_curso()
        .indicador
        .is_empty()));

    ordenar(&mut motor, "sleep 0.4");
    let bloques: Vec<_> = motor.registro().bloques().to_vec();
    let _ = std::fs::remove_file(&rc);

    let b = bloques
        .iter()
        .find(|b| b.orden == "sleep 0.4")
        .expect("el bloque del sleep");
    let ms = b.duracion_ms.expect("tiene que haber duracion");
    assert!(ms >= 350, "medio {ms} ms para un sleep de 400 ms");
    assert!(ms < 10_000, "medio {ms} ms, que no se parece a 400");
}

#[test]
fn la_salida_de_la_orden_tambien_llega_a_la_pantalla() {
    let Some((mut motor, rc)) = con_bash() else {
        return;
    };
    assert!(hasta(&mut motor, |m| !m
        .registro()
        .en_curso()
        .indicador
        .is_empty()));

    ordenar(&mut motor, "printf 'una\\ndos\\n'");
    let pantalla = motor.pantalla();
    let _ = std::fs::remove_file(&rc);

    assert!(
        pantalla.contains("una"),
        "la rejilla no tiene la salida:\n{pantalla}"
    );
    assert!(
        pantalla.contains("dos"),
        "la rejilla no tiene la salida:\n{pantalla}"
    );
    assert!(
        !pantalla.contains("133"),
        "las marcas no se pintan:\n{pantalla}"
    );
}

#[test]
fn una_sesion_sin_marcas_sigue_siendo_util() {
    // Sin el guion no hay marcas: es el caso de `busybox sh`, y el terminal
    // tiene que seguir enseñando la salida en un bloque.
    if !std::path::Path::new("/bin/sh").exists() {
        return;
    }
    let mut motor = Motor::arrancar(Ajustes {
        interprete: Some((
            "/bin/sh".into(),
            vec!["-c".into(), "echo sin-marcas".into()],
        )),
        ..Default::default()
    })
    .expect("la pty");

    let desde = Instant::now();
    while desde.elapsed() < PLAZO && !motor.terminado() {
        if motor.bombear().expect("la pty") == 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    assert_eq!(
        motor.registro().bloques().len(),
        1,
        "un solo bloque, el de todo"
    );
    assert!(motor.registro().bloques()[0].salida.contains("sin-marcas"));
    assert_eq!(
        motor.registro().bloques()[0].codigo,
        None,
        "sin marcas no hay codigo que dar"
    );
}
