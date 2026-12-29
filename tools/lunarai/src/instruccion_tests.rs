use super::*;

fn progs() -> Vec<String> {
    vec!["Firefox".to_string(), "Terminal".to_string()]
}

fn imgs() -> Vec<String> {
    vec!["montana".to_string(), "eclipse".to_string()]
}

/// **La instruccion nombra lo mismo que la gramatica.**
///
/// Si se separan, la instruccion pide algo que la gramatica no permite, y eso
/// desde fuera no se ve: lo que se ve es un modelo que «no obedece». Paso en
/// Helios y costo dos tandas.
#[test]
fn la_instruccion_nombra_lo_mismo_que_la_gramatica() {
    let i = de("pon el tema oscuro", &progs(), &imgs(), Lang::Es);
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
    let i = de("abre el navegador", &progs(), &imgs(), Lang::Es);
    assert!(i.contains("Firefox"));
    assert!(i.contains("Terminal"));

    let sin = de("abre el navegador", &[], &[], Lang::Es);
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
    let i = de("  pon el volumen a la mitad  ", &progs(), &imgs(), Lang::Es);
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
    let es = de("x", &progs(), &imgs(), Lang::Es);
    assert!(es.contains("IN SPANISH"), "{es}");
    // Con un ejemplo, no solo con el nombre del idioma: «in Spanish» a secas
    // lo cumplen a medias.
    assert!(es.contains("Voy a poner"), "{es}");
    let en = de("x", &progs(), &imgs(), Lang::En);
    assert!(!en.contains("IN SPANISH"), "{en}");
    assert!(en.contains("in English"), "{en}");
}

/// Se le dice que NO elija lo que no se le pidio, que es el error que tiene
/// precio en un agente que cambia la maquina.
#[test]
fn se_le_dice_que_no_elija_lo_que_no_se_le_pidio() {
    let i = de("x", &progs(), &imgs(), Lang::Es);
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
    let i = de("x", &progs(), &imgs(), Lang::Es);
    assert!(i.contains("You do not write commands"), "{i}");
}

/// **La instruccion nombra las imagenes que la gramatica nombra**, y sin
/// ninguna no ofrece ponerlas: una frase que ofrece algo que la gramatica no
/// permite es la forma de que parezca que el modelo no obedece.
#[test]
fn el_fondo_de_imagen_se_ofrece_solo_si_hay_imagenes() {
    let i = de("pon de fondo la montana", &progs(), &imgs(), Lang::Es);
    for img in imgs() {
        assert!(i.contains(&img), "la instruccion no nombra «{img}»");
    }
    // **Y el motivo al que irse cuando la foto que piden no esta.** Sin un
    // motivo nombrado aqui, gemma4 puso «montana» a «pon de fondo la foto de
    // mi perro»: la gramatica solo le deja nombrar lo que hay, asi que nombra
    // lo mas parecido. Es lo mismo que paso con Firefox.
    assert!(i.contains("esa_imagen_no_esta_en_la_maquina"), "{i}");
    // Y cualquier color se puede: decir solo la FORMA se lee como «solo valen
    // los colores que se dicen en hexadecimal», y asi contestaba que no podia
    // poner el fondo blanco.
    assert!(i.contains("Any colour"), "{i}");
    assert!(i.contains("#ffffff"), "{i}");

    let sin = de("pon de fondo la montana", &progs(), &[], Lang::Es);
    assert!(
        !sin.contains("«fondo_de_imagen»"),
        "sin imagenes no se puede ofrecer ponerlas: {sin}"
    );
    // El color y el fondo del tema no dependen de la maquina.
    assert!(sin.contains("«fondo_de_color»"));
    assert!(sin.contains("«fondo_del_tema»"));
}

/// **La frontera entre el tema y el fondo se dice**, porque sin decirla «ponlo
/// oscuro» y «pon el fondo azul» acaban en la misma accion: el tema cambia el
/// escritorio entero y el fondo con el, y un fondo propio cambia solo el
/// fondo.
#[test]
fn la_instruccion_separa_el_tema_del_fondo() {
    let i = de("x", &progs(), &imgs(), Lang::Es);
    assert!(i.contains("FLAT COLOUR"), "{i}");
    assert!(
        i.contains("is «tema», not a background"),
        "la instruccion no dice que lo general es el tema: {i}"
    );
}
