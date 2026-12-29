use super::*;

fn p(s: &str) -> PathBuf {
    PathBuf::from(s)
}

/// **Dos imagenes con el mismo nombre harian una gramatica ambigua.**
///
/// El modelo escribe el nombre, asi que con dos «montana» no habria forma de
/// saber cual pidio. Gana la primera, que es la de la carpeta que se mira
/// antes: las del usuario antes que las del sistema.
#[test]
fn dos_imagenes_con_el_mismo_nombre_se_quedan_en_una() {
    let v = de(vec![
        ("montana".into(), p("/home/u/Pictures/montana.png")),
        ("montana".into(), p("/usr/share/backgrounds/montana.png")),
    ]);
    assert_eq!(v.len(), 1);
    assert_eq!(v[0].1, p("/home/u/Pictures/montana.png"));
}

/// Una ruta relativa no se ofrece: el guion la rechaza y lunarbg tambien, asi
/// que ofrecerla seria ofrecer un fondo que al aplicarse no cambia nada.
#[test]
fn una_ruta_relativa_no_entra() {
    let v = de(vec![
        ("buena".into(), p("/usr/share/wallpapers/buena.png")),
        ("mala".into(), p("fondos/mala.png")),
        ("".into(), p("/x/.png")),
    ]);
    assert_eq!(nombres(&v), vec!["buena".to_string()]);
}

/// El tope es duro: una carpeta de fotos con cientos de ficheros no se come la
/// ventana de contexto entera.
#[test]
fn el_tope_de_imagenes_se_respeta() {
    let crudas: Vec<(String, PathBuf)> = (0..MAX_IMAGENES * 3)
        .map(|i| (format!("f{i}"), p(&format!("/fondos/f{i}.png"))))
        .collect();
    assert_eq!(de(crudas).len(), MAX_IMAGENES);
}

/// **PNG y nada mas**, que es lo unico que lunarbg sabe descodificar: un JPEG
/// en la lista seria un fondo que al ponerse dice «de momento solo se entiende
/// PNG».
#[test]
fn solo_png_y_la_extension_da_igual_como_este_escrita() {
    assert!(es_png(&p("/x/foto.png")));
    assert!(es_png(&p("/x/foto.PNG")));
    assert!(!es_png(&p("/x/foto.jpg")));
    assert!(!es_png(&p("/x/foto")));
}

/// El nombre es el del fichero SIN extension, que es como lo diria la persona.
#[test]
fn el_nombre_es_el_fichero_sin_extension() {
    assert_eq!(nombre_de(&p("/x/montana.png")).as_deref(), Some("montana"));
    assert_eq!(nombre_de(&p("/x/.png")), None);
}

/// **La ruta sale de la tabla, no del modelo**: es la misma frontera que en
/// `programas`, y lo que hace que un nombre inventado no se vuelva una ruta.
#[test]
fn la_ruta_sale_de_la_tabla_y_un_nombre_que_no_esta_no_da_ninguna() {
    let t = vec![("montana".to_string(), p("/fondos/montana.png"))];
    assert_eq!(ruta_en(&t, "montana"), Some(p("/fondos/montana.png")));
    assert_eq!(ruta_en(&t, "/etc/shadow"), None);
    assert_eq!(ruta_en(&t, "playa"), None);
}

/// Y el escaneo de verdad, contra una carpeta de verdad: ordenado por nombre y
/// sin lo que no es un PNG.
#[test]
fn el_escaneo_lee_los_png_de_una_carpeta_en_orden() {
    let dir = std::env::temp_dir().join(format!("lunarai-fondos-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    for f in ["playa.png", "montana.png", "notas.txt"] {
        std::fs::write(dir.join(f), b"x").unwrap();
    }
    let v = pngs_de(&dir);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        nombres(&v),
        vec!["montana".to_string(), "playa".to_string()]
    );
}

/// Una carpeta que no existe no es un error: la mayoria de las maquinas no
/// tienen las cinco.
#[test]
fn una_carpeta_que_no_esta_no_da_nada_y_no_se_queja() {
    assert!(pngs_de(&p("/no/esta/esta/carpeta")).is_empty());
}
