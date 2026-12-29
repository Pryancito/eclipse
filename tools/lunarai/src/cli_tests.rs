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
