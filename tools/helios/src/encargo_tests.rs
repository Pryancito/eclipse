use super::*;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

/// Un programa de mentira, con este cuerpo.
fn programa(nombre: &str, cuerpo: &str) -> std::path::PathBuf {
    let f = std::env::temp_dir().join(format!("helios-encargo-{}-{nombre}", std::process::id()));
    std::fs::write(&f, format!("#!/bin/sh\n{cuerpo}\n")).unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
    f
}

fn siguiente(e: &mut Encargo) -> Aviso {
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(10) {
        if let Some(a) = e.aviso() {
            return a;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("no ha dicho nada");
}

fn dice(s: &str) -> Aviso {
    Aviso::Dice(s.to_string())
}

#[test]
fn cada_linea_dice_una_cosa() {
    assert_eq!(lee("% 42"), Some(Aviso::Avance(42)));
    assert_eq!(lee("% 250"), Some(Aviso::Avance(100)));
    assert_eq!(
        lee("? ¿Reinicio?"),
        Some(Aviso::Pregunta("¿Reinicio?".into()))
    );
    assert_eq!(lee("  hecho \r"), Some(dice("hecho")));
    assert_eq!(lee("   "), None);
    // Un porcentaje que no lo es se enseña, que es mejor que perderlo.
    assert_eq!(lee("% mucho"), Some(dice("% mucho")));
    // Un color de terminal no llega a la pantalla como basura invisible.
    assert_eq!(lee("\u{1b}[1mhecho"), Some(dice("[1mhecho")));
}

#[test]
fn lo_escrito_va_por_la_entrada_y_no_por_argumento() {
    let p = programa("eco", "read l; echo \"$# $1\"; echo \"$l\"");
    let mut e = Encargo::manda(p.to_str().unwrap(), "--deshaz; rm -rf $HOME\nmas").unwrap();
    assert_eq!(siguiente(&mut e), dice("1 --cajetin"));
    assert_eq!(siguiente(&mut e), dice("--deshaz; rm -rf $HOME mas"));
    assert_eq!(siguiente(&mut e), Aviso::Fin(true));
    let _ = std::fs::remove_file(p);
}

#[test]
fn una_pregunta_espera_su_respuesta() {
    let p = programa(
        "pregunta",
        "read l; echo '? sigo'; read r; echo \"dijo $r\"; exit 3",
    );
    for (si, dijo) in [(true, "dijo si"), (false, "dijo no")] {
        let mut e = Encargo::manda(p.to_str().unwrap(), "x").unwrap();
        assert_eq!(siguiente(&mut e), Aviso::Pregunta("sigo".into()));
        e.contesta(si);
        assert_eq!(siguiente(&mut e), dice(dijo));
        assert_eq!(siguiente(&mut e), Aviso::Fin(false), "salio con 3");
    }
    let _ = std::fs::remove_file(p);
}

#[test]
fn cerrar_a_medias_es_un_no_y_se_le_deja_acabar() {
    let hecho = std::env::temp_dir().join(format!("helios-encargo-hecho-{}", std::process::id()));
    let cuerpo = format!(
        "read l; echo '? sigo'; if read r; then echo si; else sleep 0.2; echo cerrando; echo no > '{}'; fi",
        hecho.display()
    );
    let p = programa("cierra", &cuerpo);
    let mut e = Encargo::manda(p.to_str().unwrap(), "x").unwrap();
    assert_eq!(siguiente(&mut e), Aviso::Pregunta("sigo".into()));
    e.acaba();
    assert_eq!(std::fs::read_to_string(&hecho).unwrap().trim(), "no");
    let _ = std::fs::remove_file(p);
    let _ = std::fs::remove_file(hecho);
}

#[test]
fn un_programa_que_no_esta_se_dice() {
    assert!(Encargo::manda("/no/hay/nada/aqui", "x").is_err());
}
