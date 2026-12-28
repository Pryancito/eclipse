//! Los canales, probados sobre una carpeta propia: estos tests no tocan
//! `$XDG_RUNTIME_DIR` ni se pisan entre ellos.

use super::*;
use std::path::Path;

/// Una carpeta de canales sólo para este test, y las funciones apuntadas a
/// ella. **Sin tocar variables de entorno**: `cargo test` corre en paralelo y
/// una variable es de todo el proceso, así que dos tests que la pusieran se
/// pisarían y fallarían sólo a veces, que es lo peor que puede hacer un test.
fn aparte(nombre: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("helios-canal-{}-{nombre}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Publicar en una carpeta dada, que es lo que hace `publica` con la suya.
fn publica_en(dir: &Path, canal: &str, texto: &str) {
    let f = dir.join(nombre_de(canal).unwrap());
    let tmp = dir.join(".tmp");
    std::fs::write(&tmp, texto).unwrap();
    std::fs::rename(&tmp, &f).unwrap();
}

/// Lo que se publica es lo que se lee, y lo último publicado es lo que queda:
/// una ventana que abre después se encuentra lo que ya se dijo.
#[test]
fn lo_ultimo_publicado_es_lo_que_lee_quien_llega_despues() {
    let d = aparte("ultimo");
    publica_en(&d, "cuenta", "41");
    publica_en(&d, "cuenta", "42");
    let f = d.join("cuenta");
    assert_eq!(std::fs::read_to_string(f).unwrap(), "42");
}

/// **El nombre de un canal no puede ser una ruta.** Lo escribe el modelo, y un
/// canal llamado `../../etc/passwd` escribiría donde no debe.
#[test]
fn el_nombre_de_un_canal_nunca_es_una_ruta() {
    assert_eq!(nombre_de("../../etc/passwd").unwrap(), "etcpasswd");
    assert_eq!(nombre_de("/tmp/x").unwrap(), "tmpx");
    assert_eq!(nombre_de("La Cuenta").unwrap(), "la-cuenta");
    assert_eq!(nombre_de("cuenta_1").unwrap(), "cuenta_1");
    // Lo que no deja ni una letra no es un nombre.
    assert_eq!(nombre_de("///"), None);
    assert_eq!(nombre_de("  "), None);
    // Y es largo como mucho lo que quepa en un nombre de fichero.
    let largo = "a".repeat(MAX_NOMBRE * 3);
    assert_eq!(nombre_de(&largo).unwrap().len(), MAX_NOMBRE);
    // El nombre es el mismo se escriba como se escriba: dos ventanas tienen
    // que acertar el MISMO nombre, y «La cuenta» y «la-cuenta» son el mismo.
    assert_eq!(nombre_de("LA CUENTA"), nombre_de("la-cuenta"));
}

/// Un canal en el que nadie ha publicado no es un fallo: es una ventana que se
/// abrió antes que la que habla.
#[test]
fn un_canal_vacio_no_es_un_fallo() {
    let d = aparte("vacio");
    assert!(!d.join("nadie").exists());
    assert_eq!(std::fs::read_to_string(d.join("nadie")).ok(), None);
}

/// Publicar de verdad, con `publica` y `lee`, sobre la carpeta que dice
/// `HELIOS_CANALES`. **Un solo test la pone**, porque es del proceso entero.
#[test]
fn publica_y_lee_de_punta_a_punta() {
    let d = aparte("punta");
    // SAFETY: un solo test de este fichero toca el entorno, y lo deja puesto.
    unsafe { std::env::set_var("HELIOS_CANALES", &d) };
    assert_eq!(lee("cuenta"), None);
    assert_eq!(cuando("cuenta"), None);
    publica("cuenta", "42").unwrap();
    assert_eq!(lee("cuenta").as_deref(), Some("42"));
    assert!(cuando("cuenta").is_some());
    // Lo que se publica se corta por lo sano: un canal lleva lo que un campo
    // guarda, no un fichero.
    publica("cuenta", &"x".repeat(MAX_TEXTO * 2)).unwrap();
    assert_eq!(lee("cuenta").unwrap().len(), MAX_TEXTO);
    // Y no queda ningún temporal por medio: lo que hay en la carpeta son los
    // canales y nada más.
    let sueltos: Vec<String> = std::fs::read_dir(&d)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with('.'))
        .collect();
    assert!(sueltos.is_empty(), "{sueltos:?}");
    // Un nombre que no es un nombre no escribe nada.
    assert!(publica("///", "x").is_err());
}
