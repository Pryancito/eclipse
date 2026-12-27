//! The cache: that a word cannot become a path, and that an entry survives
//! being written and read back.

use super::*;

/// One directory per test, so the tests do not see each other's words.
///
/// Which directory is the cache's is an environment variable, and the
/// environment is one per process however many threads `cargo test` runs: two
/// of these at once would each be reading the other's directory. So they take
/// a lock and hold it until the directory is gone. The lock is poisoned if a
/// test fails inside it, which would cascade into the rest, so the guard is
/// taken through `unwrap_or_else(|e| e.into_inner())`: a poisoned lock here
/// means another test already failed and said so.
static UNO_A_LA_VEZ: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct Dir(
    std::path::PathBuf,
    #[allow(dead_code)] std::sync::MutexGuard<'static, ()>,
);

impl Dir {
    fn nueva(nombre: &str) -> Dir {
        let guard = UNO_A_LA_VEZ.lock().unwrap_or_else(|e| e.into_inner());
        let p = std::env::temp_dir().join(format!("helios-cache-{nombre}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        // SAFETY: the lock above is what makes this the only thread touching
        // the environment, and nothing else in this crate reads HELIOS_CACHE.
        unsafe { std::env::set_var("HELIOS_CACHE", &p) };
        Dir(p, guard)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
        // SAFETY: as above; the lock is still held until this returns.
        unsafe { std::env::remove_var("HELIOS_CACHE") };
    }
}

/// The one that matters: a word is whatever was typed, and any of `../`, a
/// slash or a NUL would otherwise be a path that leaves the directory.
#[test]
fn no_word_however_written_can_name_a_file_outside_the_cache() {
    // It needs no directory of its own, but it does need the one in the
    // environment to hold still: it reads it once through `fichero` and again
    // through `directorio`, and another test dropping its `Dir` in between
    // left the two disagreeing. Taking the lock is what stops that.
    let _d = Dir::nueva("rutas");
    for palabra in [
        "../../etc/passwd",
        "/etc/shadow",
        "a/b",
        "..",
        ".",
        "con espacios",
        "acentuada ñ",
        "-rf",
        "\u{1}\u{7f}",
    ] {
        let f = fichero(palabra);
        let nombre = f.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            nombre.ends_with(".json") && nombre.len() == 37,
            "«{palabra}» became the file «{nombre}»"
        );
        assert_eq!(f.parent().unwrap(), directorio());
        assert!(
            nombre[..32].bytes().all(|b| b.is_ascii_hexdigit()),
            "«{nombre}»"
        );
    }
}

/// Two spellings of the same word are one entry, which is what makes the cache
/// hit at all for somebody who types by hand.
#[test]
fn the_same_word_written_differently_is_the_same_entry() {
    assert_eq!(clave("benchmark"), clave("  BENCHMARK "));
    assert_eq!(clave("dos palabras"), clave("dos   palabras"));
    assert_ne!(clave("uno"), clave("otro"));
}

#[test]
fn a_scene_comes_back_exactly_as_it_was_written() {
    let _d = Dir::nueva("ida-y-vuelta");
    let json = r#"{"titulo":"x","ancho":320,"alto":240,"elementos":[]}"#;
    assert_eq!(leer("palabra", "m"), None);
    guardar("palabra", "m", json);
    assert_eq!(leer("palabra", "m").as_deref(), Some(json));
    assert_eq!(cuantas(), 1);
    assert_eq!(palabras(), vec!["palabra".to_string()]);
    assert!(olvidar("palabra"));
    assert_eq!(leer("palabra", "m"), None);
    assert_eq!(cuantas(), 0);
}

/// A scene composed by another model is kept but not served: a better model is
/// a reason to compose again, not a reason to throw away what the old one did.
#[test]
fn a_scene_from_another_model_is_not_served() {
    let _d = Dir::nueva("otro-modelo");
    guardar("p", "qwen2.5-coder:1.5b", r#"{"a":1}"#);
    assert_eq!(leer("p", "qwen3-coder"), None);
    // The same model under its `:latest` tag is the same model.
    assert!(leer("p", "qwen2.5-coder").is_some());
    assert!(leer("p", "qwen2.5-coder:1.5b").is_some());
}

/// Half a file is a word that fails to open for ever, so the write goes beside
/// and is renamed.
#[test]
fn a_cache_entry_is_never_left_half_written() {
    let _d = Dir::nueva("a-medias");
    guardar("p", "m", r#"{"a":1}"#);
    let sobras: Vec<_> = std::fs::read_dir(directorio())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "nuevo"))
        .collect();
    assert!(sobras.is_empty(), "a temporary file was left behind");
}

#[test]
fn the_cache_does_not_grow_past_its_ceiling() {
    let _d = Dir::nueva("poda");
    for i in 0..5 {
        guardar(&format!("p{i}"), "m", "{}");
    }
    assert_eq!(cuantas(), 5);
    podar(2);
    assert_eq!(cuantas(), 2);
}

#[test]
fn a_missing_cache_directory_is_not_an_error() {
    let _d = Dir::nueva("sin-directorio");
    std::fs::remove_dir_all(directorio()).unwrap();
    assert_eq!(cuantas(), 0);
    assert!(palabras().is_empty());
    assert_eq!(leer("p", "m"), None);
    assert!(!olvidar("p"));
    // And it is made again on the next write.
    guardar("p", "m", "{}");
    assert_eq!(cuantas(), 1);
}

// ── la huella del formato ───────────────────────────────────────────────────

/// A scene composed under the old format is still drawable, so nothing
/// complains: it just goes on missing whatever was added. The fps meter
/// cached before `{fps_max}` existed would have written `{fps}` three times
/// for ever, on the one machine where it had already been seen.
#[test]
fn a_scene_composed_under_another_format_is_not_served() {
    let _d = Dir::nueva("formato");
    guardar("medidor de fps", "qwen3-coder", r#"{"ancho":1}"#);
    assert_eq!(
        leer("medidor de fps", "qwen3-coder").as_deref(),
        Some(r#"{"ancho":1}"#)
    );

    // The same entry with another format's stamp, which is what a cache
    // written by yesterday's Helios is.
    let crudo = std::fs::read_to_string(fichero("medidor de fps")).unwrap();
    let huella = crate::ollama::huella_del_formato();
    assert!(crudo.contains(&huella), "the stamp is not on the entry");
    std::fs::write(
        fichero("medidor de fps"),
        crudo.replace(&huella, "0000000000000000"),
    )
    .unwrap();
    assert_eq!(leer("medidor de fps", "qwen3-coder"), None);

    // And an entry from before there was a stamp at all.
    std::fs::write(
        fichero("medidor de fps"),
        r#"{"palabra":"medidor de fps","modelo":"qwen3-coder","escena":"{}"}"#,
    )
    .unwrap();
    assert_eq!(leer("medidor de fps", "qwen3-coder"), None);
}

/// The stamp is of the format, not of one request: two words must not get
/// different stamps, or nothing would ever be served from the cache.
#[test]
fn the_stamp_is_the_formats_and_not_one_requests() {
    let h = crate::ollama::huella_del_formato();
    assert_eq!(h, crate::ollama::huella_del_formato());
    assert_eq!(h.len(), 16);
}

/// **Por que deshacer es instantaneo.** La clave es la cadena ENTERA de pasos,
/// asi que cada paso deja su propia entrada y volver atras es leer la de
/// antes, no componer al reves. Si la clave fuera el ultimo paso, «calculadora
/// | con teclas grandes» y «agenda | con teclas grandes» serian la misma.
#[test]
fn cada_paso_de_una_escena_deja_su_propia_entrada() {
    let a = clave("calculadora");
    let b = clave("calculadora | con teclas grandes");
    let c = clave("agenda | con teclas grandes");
    assert_ne!(a, b);
    assert_ne!(b, c);
    // Y la cadena es la misma escriba como escriba los espacios alrededor del
    // separador: lo que cambia un paso no es como se tecleo.
    assert_eq!(b, clave("  Calculadora |  con teclas grandes "));
}

/// **La misma palabra con dos imagenes distintas no es la misma peticion.** Sin
/// esto, pedir «esto» con una captura y luego con otra daria la escena de la
/// primera, y nadie sabria por que.
#[test]
fn lo_que_se_miro_va_en_la_clave_de_la_entrada() {
    let sola = con_imagenes("esto", "");
    assert_eq!(sola, "esto", "una peticion sin imagenes cambia de clave");
    assert_eq!(clave(&sola), clave("esto"), "la cache de siempre se perdio");
    let una = con_imagenes("esto", "a1b2c3d4");
    let otra = con_imagenes("esto", "99887766");
    assert_ne!(clave(&una), clave(&otra));
    assert_ne!(clave(&una), clave("esto"));
    // La etiqueta se ve en `helios --cache`, y eso dice que esa escena salio
    // de mirar algo.
    assert!(una.starts_with("esto"), "{una}");
    assert!(una.contains("a1b2c3d4"), "{una}");
}
