use super::*;

/// La ayuda nombra las opciones que hay, y el modelo y el ollama de verdad.
///
/// Lo segundo no es adorno: el primer tropiezo al probar esto es un ollama que
/// no esta escuchando donde se cree, y la ayuda es donde se mira.
#[test]
fn la_ayuda_dice_lo_que_hay() {
    let a = ayuda();
    for o in ["--dilo", "--deshaz", "--si", "--que-puedes"] {
        assert!(a.contains(o), "la ayuda no nombra {o}");
    }
    assert!(a.contains(helios::ollama::MODELO), "{a}");
    assert!(a.contains(helios::ollama::SERVIDOR), "{a}");
}

/// `--que-puedes` lista el catalogo con su nivel, y dice lo que no toca.
///
/// Es la respuesta a «¿y esto que puede hacer?» sin tener que leer el codigo,
/// y lo que ensena los tres niveles de un vistazo.
#[test]
fn que_puedes_lista_el_catalogo_con_su_nivel() {
    let s = que_puede(Lang::Es);
    for n in [
        "tema",
        "idioma",
        "teclado",
        "zona_horaria",
        "volumen",
        "silencio",
        "por_que_va_lento",
        "apaga",
        "abre",
    ] {
        assert!(s.contains(n), "«{n}» no sale en --que-puedes:\n{s}");
    }
    assert!(s.contains("[lo hace]"), "{s}");
    assert!(s.contains("[pregunta]"), "{s}");
    // Y el tercer nivel, que es el que no tiene acciones.
    assert!(s.contains("nucleo"), "{s}");
    assert!(s.contains("particiones"), "{s}");
    // En ingles, lo mismo con otras palabras.
    let en = que_puede(Lang::En);
    assert!(en.contains("[asks first]"), "{en}");
    assert!(en.contains("kernel"), "{en}");
}

/// Una opcion que no existe se dice, con su nombre, en vez de tomarse por lo
/// que la persona quiere.
#[test]
fn una_opcion_que_no_existe_se_dice() {
    let e = manda(&["--dime".to_string()], Lang::Es).unwrap_err();
    assert!(e.contains("--dime"), "{e}");
    assert!(e.contains("--help"), "{e}");
}

/// `--help` y `--version` contestan y no hacen nada mas.
#[test]
fn help_y_version_no_hacen_nada_mas() {
    assert!(manda(&["--help".to_string()], Lang::Es).is_ok());
    assert!(manda(&["-V".to_string()], Lang::Es).is_ok());
    // Y sin nada que hacer, la ayuda: un `lunarai` a secas no se queda
    // esperando a un modelo que no le han pedido.
    assert!(manda(&[], Lang::Es).is_ok());
}

/// **Las palabras con las que se acaba la charla**, en las dos lenguas y como
/// se escriban.
///
/// Una charla de la que no se sabe salir es una ventana que hay que matar: el
/// modo de charla es lo que abre la entrada de menu, y ahi no hay una linea de
/// ordenes de la que se vuelva con Ctrl-C.
#[test]
fn de_la_charla_se_sabe_salir() {
    for d in [
        "salir", "SALIR", "adios", "adiós", "exit", "quit", "q", "bye",
    ] {
        assert!(se_despide(d), "«{d}» tiene que acabar la charla");
    }
    for no in [
        "",
        "sal de la carpeta",
        "pon el tema tecno",
        "quita el silencio",
    ] {
        assert!(!se_despide(no), "«{no}» NO es una despedida");
    }
}

/// Lo primero que se lee al abrirlo dice **que pedirle y como irse**.
///
/// Una ventana que solo dice «>» no dice que se le puede pedir, y esto se abre
/// desde un menu, no desde un terminal donde ya se sabia lo que se escribia.
#[test]
fn la_bienvenida_dice_que_pedir_y_como_salir() {
    let es = bienvenida(Lang::Es);
    assert!(es.contains("tema tecno"), "{es}");
    assert!(es.contains("salir"), "{es}");
    assert!(es.contains(env!("CARGO_PKG_VERSION")), "{es}");
    let en = bienvenida(Lang::En);
    assert!(en.contains("exit"), "{en}");
}

/// **El cajetin y el terminal son la misma voz con dos salidas.**
///
/// Lo que las separa es solo el avance y la pregunta: el cajetin los quiere
/// marcados (`% 42`, `? texto`) y el terminal los quiere donde no estorben.
/// Si esto se separara en dos caminos, uno de los dos se quedaria sin los
/// arreglos del otro.
#[test]
fn la_voz_del_cajetin_y_la_del_terminal_son_la_misma() {
    let caja = Voz::nueva(true, Lang::Es);
    let term = Voz::nueva(false, Lang::Es);
    assert!(caja.cajetin);
    assert!(!term.cajetin);
    assert_eq!(caja.lang, term.lang);
}

/// Y `--cajetin` se nombra en la ayuda: una opcion que no se cuenta no existe
/// para quien lee.
#[test]
fn la_ayuda_nombra_el_cajetin() {
    let a = ayuda();
    assert!(a.contains("--cajetin"), "{a}");
    assert!(a.contains("--deshaz"), "{a}");
}
