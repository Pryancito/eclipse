//! Que una ventana guardada sea una fila de menu que de verdad la abre.
//!
//! Lo que hay que sujetar aqui es el `.desktop`: quien lo lee es
//! `lunarbar::apps`, y quien acaba ejecutando su `Exec` es `/bin/sh`.

use super::*;

/// Un directorio propio por test, con la puerta de la crate: cual es la
/// carpeta lo dice una variable de entorno, y el entorno es uno por proceso.
struct Dir(
    std::path::PathBuf,
    #[allow(dead_code)] std::sync::MutexGuard<'static, ()>,
);

impl Dir {
    fn nueva(nombre: &str) -> Dir {
        let guard = crate::cache::de_una_en_una();
        let p = std::env::temp_dir().join(format!("helios-prog-{nombre}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        // SAFETY: the lock above is what makes this the only thread touching
        // the environment.
        unsafe { std::env::set_var("HELIOS_PROGRAMAS", &p) };
        Dir(p, guard)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
        // SAFETY: as above; the lock is still held until this returns.
        unsafe { std::env::remove_var("HELIOS_PROGRAMAS") };
    }
}

/// Lo que dice una clave del fichero.
fn clave<'a>(texto: &'a str, k: &str) -> Option<&'a str> {
    texto.lines().find_map(|l| l.strip_prefix(&format!("{k}=")))
}

#[test]
fn el_programa_guardado_abre_esa_misma_ventana() {
    let _d = Dir::nueva("abre");
    let exe = std::path::Path::new("/usr/local/bin/helios");
    let p = guardar(
        "calculadora | con teclas grandes",
        "Calculadora",
        exe,
        "{}",
        &[],
    )
    .unwrap();
    assert!(p.to_string_lossy().ends_with(".desktop"));
    let t = std::fs::read_to_string(&p).unwrap();
    assert_eq!(clave(&t, "Type"), Some("Application"));
    assert_eq!(clave(&t, "Name"), Some("Calculadora"));
    assert_eq!(clave(&t, "Terminal"), Some("false"));
    // La orden tiene que ser exactamente la que abre esa ventana, y la cadena
    // de pasos, UN argumento: lleva un «|» de separador, y `Exec` acaba en
    // `/bin/sh -c`, donde eso sin comillas es una TUBERIA.
    let escena = std::fs::read_dir(carpeta_de_escenas())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(
        clave(&t, "Exec").unwrap(),
        format!(
            "/usr/local/bin/helios --ventana '{}' --pasos 'calculadora | con teclas grandes'",
            escena.display()
        )
    );
    // **La escena va con el programa**, no se busca en la cache: la cache
    // caduca con cada Helios nuevo, y entonces abrirlo volvia a usar la IA.
    assert_eq!(std::fs::read_to_string(&escena).unwrap(), "{}");
    // Y guardarla otra vez es la misma fila, no una segunda: es la misma
    // ventana, y el binario puede haber cambiado de sitio.
    let otra = guardar(
        "calculadora | con teclas grandes",
        "Calculadora",
        exe,
        "{}",
        &[],
    )
    .unwrap();
    assert_eq!(p, otra);
    let filas = std::fs::read_dir(carpeta())
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "desktop"))
        .count();
    assert_eq!(filas, 1);
}

#[test]
fn una_palabra_no_es_un_nombre_de_fichero() {
    let _d = Dir::nueva("ruta");
    let exe = std::path::Path::new("/usr/local/bin/helios");
    // Lo mismo que en la cache, y por lo mismo: una palabra es lo que la
    // persona escribio, y eso puede ser una ruta que se sale de la carpeta.
    let p = guardar("../../etc/cron.d/x", "x", exe, "{}", &[]).unwrap();
    assert_eq!(p.parent(), Some(carpeta().as_path()));
    assert!(p
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("helios-"));
}

#[test]
fn una_comilla_en_la_palabra_no_parte_la_orden() {
    // Cerrar, la comilla entre dobles, y volver a abrir. Sin ninguna barra,
    // que en un `.desktop` se dobla.
    assert_eq!(entrecomillado("l'agenda"), r#"'l'"'"'agenda'"#);
    // Y nada de lo de dentro lo mira el shell.
    assert_eq!(entrecomillado("$(rm -rf /) | sh"), "'$(rm -rf /) | sh'");
}

#[test]
fn el_titulo_lo_escribe_el_modelo_asi_que_se_sanea() {
    // Un salto de linea en el nombre partiria el fichero en dos y la segunda
    // mitad seria una clave inventada.
    let n = nombre_de("w", "Calculadora\nExec=/bin/sh -c id");
    assert_eq!(n, "Calculadora Exec=/bin/sh -c id");
    assert!(!n.contains('\n'));
    // Sin titulo, el nombre es lo que la persona escribio.
    assert_eq!(nombre_de("  la   agenda ", ""), "la agenda");
    // Y no crece sin fin.
    assert_eq!(nombre_de("w", &"a".repeat(400)).chars().count(), MAX_NOMBRE);
    // Una barra en el valor se escapa, que es lo que dice la especificacion.
    assert_eq!(escapado(r"c:\x"), r"c:\\x");
}

#[test]
fn una_ventana_sin_palabras_detras_no_se_guarda() {
    let _d = Dir::nueva("vacia");
    let exe = std::path::Path::new("/usr/local/bin/helios");
    // Pasa con `helios --ventana E.json`: hay escena pero no hay nada que
    // escribir en el `Exec` que la vuelva a abrir.
    assert!(guardar("   ", "x", exe, "{}", &[]).is_err());
    assert!(!carpeta().exists());
}

/// **La orden, entera, por donde pasa de verdad**: el `.desktop` lo lee
/// lunarbar y lo que saca lo ejecuta `/bin/sh -c`.
///
/// Una comilla en la palabra rompia justo ese camino y ninguno de los dos
/// trozos por separado: Helios la escapaba con una barra, el `.desktop` doblaba
/// la barra, y a `sh` le llegaba una comilla abierta y el resto de la frase
/// como orden suelta.
#[test]
fn la_orden_llega_entera_al_programa_pasando_por_lunarbar_y_por_sh() {
    let d = Dir::nueva("camino");
    std::fs::create_dir_all(&d.0).unwrap();
    // Un «helios» que solo escribe los argumentos que le llegan, uno por linea.
    let exe = d.0.join("eco");
    std::fs::write(&exe, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let pasos = "l'agenda; echo $HOME | al 100%f";
    let p = guardar(pasos, "Agenda", &exe, "{}", &["/tmp/una foto.png".into()]).unwrap();
    let t = std::fs::read_to_string(&p).unwrap();
    let orden = lunarbar::apps::strip_field_codes(clave(&t, "Exec").unwrap());
    let sale = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(&orden)
        .output()
        .unwrap();
    let sale = String::from_utf8(sale.stdout).unwrap();
    let args: Vec<&str> = sale.lines().collect();
    assert_eq!(args.len(), 6, "{args:?}");
    assert_eq!(args[0], "--ventana");
    assert_eq!(&args[2..4], ["--pasos", pasos]);
    assert_eq!(&args[4..], ["--imagen", "/tmp/una foto.png"]);
}
