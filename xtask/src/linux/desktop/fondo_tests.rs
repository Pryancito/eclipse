use super::*;

use std::process::Command;

/// Instalar el guion en una raiz propia y devolverla.
fn instalado(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("eclipse-fondo-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    write_eclipse_fondo(&dir);
    dir
}

/// El guion, con su fichero de ajuste apuntando a uno de mentira.
///
/// La ruta va escrita dentro (es un ajuste del sistema, no una variable de
/// entorno), asi que para PROBARLO de verdad -- y no solo leerlo -- se copia
/// cambiando esa linea. Lo que se prueba sigue siendo el guion que se
/// instala: si la linea cambiara de forma, esto deja de encontrarla y el test
/// se cae en vez de pasar mirando otra cosa.
fn ejecutable(dir: &std::path::Path, conf: &std::path::Path) -> std::path::PathBuf {
    let texto = fs::read_to_string(dir.join("usr/local/bin/eclipse-fondo")).unwrap();
    assert!(
        texto.contains("CONF=/etc/eclipse/wallpaper"),
        "el guion ya no nombra su fichero de ajuste como se esperaba"
    );
    let texto = texto.replace(
        "CONF=/etc/eclipse/wallpaper",
        &format!("CONF={}", conf.display()),
    );
    // Y el relevo de lunarbg fuera: aqui no hay sesion, y `pkill -x lunarbg`
    // en esta maquina mataria el lunarbg de quien este probando.
    let texto = texto.replace("pkill -x lunarbg", "true");
    let script = dir.join("eclipse-fondo-de-prueba");
    fs::write(&script, texto).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    script
}

fn corre(script: &std::path::Path, arg: &str) -> (bool, String) {
    let mut c = Command::new("sh");
    c.arg(script);
    if !arg.is_empty() {
        c.arg(arg);
    }
    let out = c.output().expect("sh");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).trim().to_string(),
    )
}

/// Parsea como `sh`, que es el primer requisito de un guion que se escribe
/// como una cadena de Rust.
#[test]
fn el_guion_del_fondo_parsea_como_sh() {
    let dir = instalado("parsea");
    let script = dir.join("usr/local/bin/eclipse-fondo");
    if let Ok(status) = Command::new("sh").arg("-n").arg(&script).status() {
        assert!(status.success(), "eclipse-fondo does not parse as sh");
    }
    let _ = fs::remove_dir_all(&dir);
}

/// **El valor por defecto es `tema`**, que es la condicion que puso el hilo de
/// LunUI: una maquina que no ha tocado el fondo tiene que seguir pintando
/// exactamente lo de hoy, y el fondo de Corona sera otro valor de esta misma
/// clave.
#[test]
fn la_imagen_sale_con_el_fondo_del_tema() {
    let dir = instalado("defecto");
    let conf = fs::read_to_string(dir.join("etc/eclipse/wallpaper")).unwrap();
    assert!(conf.contains("origen=tema"), "{conf}");
    let _ = fs::remove_dir_all(&dir);
}

/// Las tres formas se guardan, y se leen igual que se guardaron.
#[test]
fn las_tres_formas_del_fondo_van_y_vuelven() {
    let dir = instalado("formas");
    let conf = dir.join("wallpaper");
    let script = ejecutable(&dir, &conf);
    let png = dir.join("montana.png");
    fs::write(&png, b"x").unwrap();

    for valor in [
        "tema".to_string(),
        "color:#102030".to_string(),
        format!("imagen:{}", png.display()),
    ] {
        let (ok, dicho) = corre(&script, &valor);
        assert!(ok, "eclipse-fondo {valor} fallo");
        assert_eq!(dicho, valor);
        // Y leerlo sin argumentos devuelve lo mismo: es lo que lee LunarAI
        // para poder deshacer.
        assert_eq!(corre(&script, "").1, valor);
        assert!(fs::read_to_string(&conf).unwrap().contains(&valor));
    }
    let _ = fs::remove_dir_all(&dir);
}

/// **Corona se guarda como un origen mas**, que es como se acordo cuando
/// todavia no existia: otro valor de esta clave, no otro mecanismo ni otro
/// fichero, para que LunarAI solo tenga que saber poner `origen=`.
#[test]
fn corona_se_guarda_como_un_origen_mas() {
    let dir = instalado("corona");
    let conf = dir.join("wallpaper");
    let script = ejecutable(&dir, &conf);
    let (ok, salida) = corre(&script, "corona");
    assert!(ok, "eclipse-fondo no acepto «corona»: {salida}");
    let escrito = fs::read_to_string(&conf).unwrap();
    assert!(
        escrito.contains("origen=corona"),
        "el ajuste guardado es {escrito:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// **Lo que no tiene la forma de un origen no se guarda.**
///
/// Es el segundo cinturon de lo que ya sujeta la gramatica de LunarAI: el
/// guion lo puede llamar cualquiera, y un valor que lunarbg no entiende
/// dejaria el escritorio con el fondo del tema y el ajuste diciendo otra cosa.
#[test]
fn un_origen_que_no_lo_es_no_se_guarda() {
    let dir = instalado("malos");
    let conf = dir.join("wallpaper");
    let script = ejecutable(&dir, &conf);
    for malo in [
        "color:morado",
        "color:#fff",
        "color:#1020300",
        "imagen:relativa.png",
        "/etc/shadow",
    ] {
        let (ok, _) = corre(&script, malo);
        assert!(!ok, "eclipse-fondo acepto «{malo}»");
        assert!(!conf.is_file(), "«{malo}» llego a escribirse");
    }
    // Y una imagen que no esta tampoco: se pediria un fondo que no se puede
    // pintar, y el escritorio se quedaria como estaba sin decir por que.
    let (ok, _) = corre(&script, "imagen:/no/esta/esta.png");
    assert!(!ok, "acepto una imagen que no existe");
    assert!(!conf.is_file());
    let _ = fs::remove_dir_all(&dir);
}

/// Un ajuste escrito a mano se lee igual: espacios, comentarios y una clave
/// que no es la nuestra.
#[test]
fn el_ajuste_se_lee_como_lo_escribe_una_persona() {
    let dir = instalado("a-mano");
    let conf = dir.join("wallpaper");
    let script = ejecutable(&dir, &conf);
    fs::write(
        &conf,
        "# el fondo del escritorio\n\
         otra_clave=x\n\
         \x20 origen = color:#ff8800 \n",
    )
    .unwrap();
    assert_eq!(corre(&script, "").1, "color:#ff8800");

    // Y un valor que no es ninguna de las tres formas se lee como `tema`, que
    // es lo que lunarbg pinta en ese caso: las dos mitades dicen lo mismo.
    fs::write(&conf, "origen=lo-que-sea\n").unwrap();
    assert_eq!(corre(&script, "").1, "tema");
    let _ = fs::remove_dir_all(&dir);
}

/// Ayuda a mano: instalar el guion de verdad donde diga `$ECLIPSE_FONDO_OUT`,
/// para probar la cadena entera (LunarAI -> guion -> ajuste -> lunarbg) sin
/// reconstruir el rootfs ni la imagen, que es como Moebius prueba Helios.
///
/// `cargo test -p xtask instala_el_fondo -- --ignored`
#[test]
#[ignore]
fn instala_el_fondo() {
    let out = std::env::var("ECLIPSE_FONDO_OUT").unwrap_or_else(|_| "/".into());
    write_eclipse_fondo(std::path::Path::new(&out));
    eprintln!("eclipse-fondo escrito en {out}usr/local/bin");
}
