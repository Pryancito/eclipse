use super::*;

fn progs() -> Vec<String> {
    vec!["Firefox".to_string(), "Terminal".to_string()]
}

/// **La instruccion nombra lo mismo que la gramatica.**
///
/// Si se separan, la instruccion pide algo que la gramatica no permite, y eso
/// desde fuera no se ve: lo que se ve es un modelo que «no obedece». Paso en
/// Helios y costo dos tandas.
#[test]
fn la_instruccion_nombra_lo_mismo_que_la_gramatica() {
    let i = de("pon el tema oscuro", &progs(), Lang::Es);
    for t in TEMAS {
        assert!(i.contains(t), "la instruccion no nombra el tema «{t}»");
    }
    for l in IDIOMAS {
        assert!(i.contains(l), "la instruccion no nombra el idioma «{l}»");
    }
    for m in MOTIVOS {
        assert!(i.contains(m), "la instruccion no explica el motivo «{m}»");
    }
    // Y cada accion del catalogo se nombra, o el modelo no sabe que existe.
    for n in [
        "tema",
        "idioma",
        "teclado",
        "zona_horaria",
        "volumen",
        "silencio",
        "abre",
        "por_que_va_lento",
        "apaga",
    ] {
        assert!(i.contains(n), "la instruccion no nombra «{n}»");
    }
}

/// Los programas que se pueden abrir se nombran uno a uno.
///
/// Y si no hay ninguno, `abre` no se menciona: pedirselo cuando la gramatica
/// no lo permite es la misma separacion de arriba, al reves.
#[test]
fn los_programas_se_nombran_y_sin_ellos_no_se_habla_de_abrir() {
    let i = de("abre el navegador", &progs(), Lang::Es);
    assert!(i.contains("Firefox"));
    assert!(i.contains("Terminal"));

    let sin = de("abre el navegador", &[], Lang::Es);
    assert!(
        !sin.contains("«abre»"),
        "sin programas no se puede ofrecer abrir: {sin}"
    );
    // **Y que un programa que no esta no se cambia por otro.** Con gemma4 de
    // verdad, «abre firefox» en una maquina sin Firefox abria ImageMagick: la
    // gramatica solo le deja nombrar los que HAY, asi que la salida honesta es
    // la otra puerta, y hay que decirselo.
    assert!(i.contains("ese_programa_no_esta_instalado"), "{i}");
    assert!(
        i.contains(
            "do not open a \
             different one"
        ),
        "{i}"
    );
}

/// Lo que la persona pidio va dentro, tal cual.
#[test]
fn lo_que_pidio_la_persona_va_dentro() {
    let i = de("  pon el volumen a la mitad  ", &progs(), Lang::Es);
    assert!(i.contains("pon el volumen a la mitad"));
    // Al final, que es donde un modelo lo atiende mejor, y despues de las
    // reglas.
    let pos_peticion = i.find("pon el volumen").unwrap();
    let pos_reglas = i.find("Rules:").unwrap();
    assert!(pos_reglas < pos_peticion);
}

/// En castellano se le pide la frase en castellano, y en ingles en ingles.
///
/// `entendido` es lo unico que lee la persona.
#[test]
fn la_frase_que_lee_la_persona_va_en_su_lengua() {
    let es = de("x", &progs(), Lang::Es);
    assert!(es.contains("IN SPANISH"), "{es}");
    // Con un ejemplo, no solo con el nombre del idioma: «in Spanish» a secas
    // lo cumplen a medias.
    assert!(es.contains("Voy a poner"), "{es}");
    let en = de("x", &progs(), Lang::En);
    assert!(!en.contains("IN SPANISH"), "{en}");
    assert!(en.contains("in English"), "{en}");
}

/// Se le dice que NO elija lo que no se le pidio, que es el error que tiene
/// precio en un agente que cambia la maquina.
#[test]
fn se_le_dice_que_no_elija_lo_que_no_se_le_pidio() {
    let i = de("x", &progs(), Lang::Es);
    assert!(i.contains("Pick nothing you were not asked for"), "{i}");
    // Y el tope de acciones, con su numero.
    assert!(i.contains(&MAX_ACCIONES.to_string()), "{i}");
    // Y que ante lo imposible conteste que no puede en vez de lo mas parecido.
    assert!(i.contains("lo_que_no_puedo"), "{i}");
    assert!(i.contains("do NOT pick"), "{i}");
    // Y que esa clave es UNA FRASE y no una etiqueta, con su ejemplo: sin esa
    // linea gemma4 escribia ahi el nombre del motivo.
    assert!(i.contains("A SENTENCE for the person"), "{i}");
    assert!(i.contains("No puedo cambiar el brillo"), "{i}");
}

/// Y que no escribe ordenes: es lo primero que tiene que quedar claro.
#[test]
fn se_le_dice_que_no_escribe_ordenes() {
    let i = de("x", &progs(), Lang::Es);
    assert!(i.contains("You do not write commands"), "{i}");
}
