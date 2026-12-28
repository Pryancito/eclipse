//! Lo que una ventana lee del disco: que una ruta sea una ruta, y que un
//! fichero cualquiera no cueste la ventana.

use super::*;

/// Una carpeta propia por test, con la puerta de la crate: cual es la carpeta
/// de Helios lo dice una variable de entorno, y el entorno es uno por proceso.
struct Dir(
    std::path::PathBuf,
    #[allow(dead_code)] std::sync::MutexGuard<'static, ()>,
);

impl Dir {
    fn nueva(nombre: &str) -> Dir {
        let guard = crate::cache::de_una_en_una();
        let p = std::env::temp_dir().join(format!("helios-arch-{nombre}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        // SAFETY: the lock above is what makes this the only thread touching
        // the environment.
        unsafe { std::env::set_var("HELIOS_ARCHIVOS", &p) };
        Dir(p, guard)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
        // SAFETY: as above; the lock is still held until this returns.
        unsafe { std::env::remove_var("HELIOS_ARCHIVOS") };
    }
}

#[test]
fn una_carpeta_sale_ordenada_y_sin_lo_oculto() {
    let d = Dir::nueva("carpeta");
    std::fs::write(d.0.join("notas.txt"), "x").unwrap();
    std::fs::write(d.0.join("agenda.txt"), "x").unwrap();
    std::fs::write(d.0.join(".oculto"), "x").unwrap();
    std::fs::create_dir(d.0.join("fotos")).unwrap();
    assert_eq!(
        lineas(".").unwrap(),
        vec!["agenda.txt", "fotos/", "notas.txt"],
        "ordenada, con barra en lo que es carpeta y sin lo oculto"
    );
}

#[test]
fn un_fichero_sale_por_lineas() {
    let d = Dir::nueva("fichero");
    std::fs::write(d.0.join("compra.txt"), "pan\nleche\nhuevos\n").unwrap();
    assert_eq!(
        lineas("compra.txt").unwrap(),
        vec!["pan", "leche", "huevos"]
    );
}

#[test]
fn un_fichero_que_no_esta_lo_dice_en_vez_de_romper_la_ventana() {
    let _d = Dir::nueva("falta");
    // Una ventana que enseña lo que falta se arregla sola creando el fichero;
    // una que no pinta nada parece Helios roto.
    let e = lineas("no-esta.txt").unwrap_err();
    assert!(e.contains("no-esta.txt"), "{e}");
}

#[test]
fn una_ruta_tiene_que_ser_una_ruta() {
    let _d = Dir::nueva("ruta");
    // **Moebius, 28-dic: «puede tocar lo que quiera del sistema operativo»**,
    // asi que una ruta absoluta vale tal cual.
    assert_eq!(
        resuelve("/etc/hostname").unwrap().to_str(),
        Some("/etc/hostname")
    );
    // Y una relativa cuelga de la carpeta de Helios, que es donde esta lo suyo.
    assert_eq!(resuelve("notas.txt").unwrap(), carpeta().join("notas.txt"));
    // Lo que no es una ruta no lo es: vacia no nombra nada y un NUL no se le
    // puede pasar al sistema.
    assert!(resuelve("   ").is_err());
    assert!(resuelve("no\0ta").is_err());
    assert!(resuelve(&"a".repeat(MAX_RUTA + 1)).is_err());
}

#[test]
fn un_fichero_enorme_o_binario_no_se_lleva_la_ventana() {
    let d = Dir::nueva("enorme");
    // Un fichero mas grande de lo que se lee se dice por su tamaño: leerlo
    // entero para enseñar veinte lineas es un giga de memoria por nada.
    std::fs::write(d.0.join("gordo.bin"), vec![b'a'; MAX_BYTES as usize + 1]).unwrap();
    let e = lineas("gordo.bin").unwrap_err();
    assert!(e.contains("bigger than"), "{e}");

    // Uno binario se lee sin fallar y sin pintar controles: un `\t` es un
    // espacio, lo demas se cae, y lo que no es UTF-8 sale con su rombo.
    std::fs::write(d.0.join("raro.bin"), [0x41, 0x09, 0x42, 0x07, 0xff, 0x0a]).unwrap();
    let v = lineas("raro.bin").unwrap();
    assert_eq!(v.len(), 1);
    assert!(v[0].starts_with("A B"), "{:?}", v[0]);
    assert!(!v[0].chars().any(|c| c.is_control()), "{:?}", v[0]);

    // Y ni mas lineas ni mas anchas de las que caben en una caja.
    let muchas = (0..MAX_LINEAS + 50)
        .map(|i| format!("{i}{}", "x".repeat(MAX_ANCHO + 10)))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(d.0.join("muchas.txt"), muchas).unwrap();
    let v = lineas("muchas.txt").unwrap();
    assert_eq!(v.len(), MAX_LINEAS);
    assert!(v.iter().all(|l| l.chars().count() <= MAX_ANCHO));
}

#[test]
fn guardar_escribe_de_una_pieza_y_dice_si_el_fichero_ya_estaba() {
    let d = Dir::nueva("guarda");
    // Uno nuevo se escribe sin mas: no se lleva nada por delante.
    assert!(!existe("notas.txt"));
    let p = guarda("notas.txt", "pan\nleche").unwrap();
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "pan\nleche\n");
    // Acaba en salto de linea, que es lo que espera cualquier otra cosa que
    // lea un fichero de texto.
    assert!(existe("notas.txt"));
    // Y no queda ningun temporal por medio: se escribe al lado y se renombra,
    // porque un fichero suyo cortado por la mitad es peor que no escribirlo.
    let sobras: Vec<_> = std::fs::read_dir(&d.0)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains("helios-nuevo"))
        .collect();
    assert!(sobras.is_empty(), "{sobras:?}");

    // En una carpeta que todavia no esta, la carpeta se hace.
    guarda("listas/compra.txt", "x").unwrap();
    assert!(existe("listas/compra.txt"));
}

/// Una tuberia o un dispositivo no se leen: `/dev/zero` no se acaba nunca, y
/// una tuberia sin nadie al otro lado deja la ventana colgada al abrirse.
#[test]
fn lo_que_no_es_un_fichero_no_se_lee() {
    assert!(lineas("/dev/zero").unwrap_err().contains("not a file"));
    // Y uno de `/proc`, que dice que mide cero, si.
    assert!(!lineas("/proc/self/status").unwrap().is_empty());
}

/// Pisar un fichero no le cambia ni los permisos ni el sitio.
#[test]
fn guardar_encima_respeta_los_permisos_y_los_enlaces() {
    use std::os::unix::fs::PermissionsExt;
    let d = Dir::nueva("permisos");
    let real = d.0.join("secreto.txt");
    std::fs::write(&real, "viejo").unwrap();
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
    let enlace = d.0.join("enlace.txt");
    std::os::unix::fs::symlink(&real, &enlace).unwrap();
    guarda(enlace.to_str().unwrap(), "nuevo").unwrap();
    assert_eq!(std::fs::read_to_string(&real).unwrap(), "nuevo\n");
    let modo = std::fs::metadata(&real).unwrap().permissions().mode() & 0o777;
    assert_eq!(modo, 0o600);
    assert!(std::fs::symlink_metadata(&enlace).unwrap().is_symlink());
}
