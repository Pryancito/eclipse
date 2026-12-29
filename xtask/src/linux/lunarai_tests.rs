use super::*;

/// Instalar en una raiz propia y devolverla.
fn instalado(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("eclipse-lunarai-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    instala_en_el_escritorio(&dir);
    dir
}

/// **La entrada de menu apunta a algo que existe.**
///
/// Es el fallo clasico de una entrada nueva: el `.desktop` nombra una ruta que
/// nadie escribe y el clic no hace nada, sin decir por que. El envoltorio es
/// una ruta FIJA, y esta aunque la imagen se haya construido sin LunarAI.
#[test]
fn la_entrada_de_menu_apunta_al_envoltorio_que_se_instala() {
    let dir = instalado("menu");
    let entrada = fs::read_to_string(dir.join("root/.local/share/applications/lunarai.desktop"))
        .expect("la entrada de menu");
    let envoltorio = dir.join("usr/local/bin/eclipse-lunarai");
    assert!(envoltorio.is_file(), "el envoltorio no se escribio");
    assert!(
        entrada.contains("Exec=/usr/local/bin/eclipse-lunarai"),
        "{entrada}"
    );
    assert!(entrada.contains("TryExec=/usr/local/bin/eclipse-lunarai"));
    // Terminal=false: el terminal lo abre el envoltorio, que es quien sabe
    // cual es el de Eclipse.
    assert!(entrada.contains("Terminal=false"), "{entrada}");
    let _ = fs::remove_dir_all(&dir);
}

/// El envoltorio parsea como `sh` y **dice algo cuando no hay binario**.
///
/// Una ventana que se abre y se cierra sin una linea es un fallo que no se
/// puede contar; por eso el envoltorio existe aunque LunarAI no.
#[test]
fn el_envoltorio_parsea_y_dice_cuando_no_esta() {
    let dir = instalado("envoltorio");
    let script = dir.join("usr/local/bin/eclipse-lunarai");
    if let Ok(status) = std::process::Command::new("sh")
        .arg("-n")
        .arg(&script)
        .status()
    {
        assert!(status.success(), "eclipse-lunarai does not parse as sh");
    }
    let texto = fs::read_to_string(&script).unwrap();
    assert!(texto.contains("command -v lunarai"), "{texto}");
    assert!(texto.contains("no esta instalado"), "{texto}");
    // Y lo normal: el terminal de Eclipse con lunarai dentro.
    assert!(texto.contains("eclipse-terminal lunarai"), "{texto}");
    let _ = fs::remove_dir_all(&dir);
}

/// **El binario se busca donde `cargo` lo deja**, y la fuente cuenta la de
/// Helios: sin eso, una imagen recien hecha podria llevar un LunarAI
/// construido contra el cliente de ollama de anteayer.
#[test]
fn el_binario_y_sus_fuentes_son_los_que_son() {
    let p = binario("x86_64-unknown-linux-musl");
    assert!(
        p.ends_with("target/x86_64-unknown-linux-musl/release/lunarai"),
        "{}",
        p.display()
    );
    // Las fuentes de LunarAI existen en el arbol, asi que esto contesta.
    let mia = super::super::newest_mtime_under(&crate_dir().join("src"));
    assert!(mia.is_some(), "no se leyo tools/lunarai/src");
    // Y lo que se devuelve es al menos tan nuevo como la suya: ahi dentro
    // entra ademas la de Helios.
    assert!(fuente_mtime() >= mia);
}
