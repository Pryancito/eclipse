use super::*;

/// Una respuesta normal se lee entera: las acciones y la frase.
#[test]
fn una_respuesta_normal_se_lee_entera() {
    let r = lee(
        r#"{"acciones":[{"accion":"tema","nombre":"tecno"}],"entendido":"Voy a poner el tema tecno"}"#,
    )
    .unwrap();
    assert_eq!(
        r,
        Respuesta::Acciones {
            acciones: vec![Accion::Tema {
                nombre: "tecno".into()
            }],
            entendido: "Voy a poner el tema tecno".into(),
        }
    );
}

/// Varias acciones en una frase.
#[test]
fn varias_acciones_en_una_frase() {
    let r = lee(r#"{"acciones":[{"accion":"teclado","cual":"es"},
            {"accion":"volumen","por_ciento":50}],"entendido":"dos cosas"}"#)
    .unwrap();
    let Respuesta::Acciones { acciones, .. } = r else {
        panic!("{r:?}");
    };
    assert_eq!(
        acciones,
        vec![
            Accion::Teclado { cual: "es".into() },
            Accion::Volumen { por_ciento: 50 },
        ]
    );
}

/// **El «no puedo» se lee ANTES que las acciones.**
///
/// Al reves, una negativa perfectamente clara sale por pantalla como «no se
/// pudieron leer las acciones», que es un error de programa donde lo que hay
/// es una respuesta.
#[test]
fn el_no_puedo_se_lee_antes_que_las_acciones() {
    let r = lee(r#"{"no_puedo":"no se hacer cafe","porque":"eclipse_no_sabe_hacer_eso"}"#).unwrap();
    assert_eq!(
        r,
        Respuesta::NoPuedo {
            no_puedo: "no se hacer cafe".into(),
            porque: "eclipse_no_sabe_hacer_eso".into(),
        }
    );
}

/// Un motivo que no conocemos no se inventa: se deja como vino.
///
/// Un `lunarai` viejo contra un catalogo nuevo tiene que poder ensenar lo que
/// el modelo dijo, no callarselo.
#[test]
fn un_motivo_desconocido_se_deja_como_vino() {
    let r = lee(r#"{"no_puedo":"ni idea","porque":"otra_cosa_nueva"}"#).unwrap();
    let Respuesta::NoPuedo { porque, .. } = r else {
        panic!("{r:?}");
    };
    assert_eq!(porque, "otra_cosa_nueva");
    // Y sin motivo tampoco se rompe.
    let r = lee(r#"{"no_puedo":"ni idea"}"#).unwrap();
    assert!(matches!(r, Respuesta::NoPuedo { .. }));
}

/// **Un valor de fuera de la lista no pasa, aunque llegue.**
///
/// La gramatica lo impide; esto es el segundo cinturon, porque detras hay una
/// orden que cambia la maquina.
#[test]
fn un_valor_de_fuera_de_la_lista_no_pasa() {
    let e = lee(r#"{"acciones":[{"accion":"tema","nombre":"rosa"}],"entendido":"x"}"#).unwrap_err();
    assert!(e.queja.contains("rosa"), "{}", e.queja);
    // Y lo que contesto queda en el bruto, que es lo que hace falta para
    // arreglarlo.
    assert!(e.bruto.contains("rosa"), "{}", e.bruto);

    let e =
        lee(r#"{"acciones":[{"accion":"volumen","por_ciento":150}],"entendido":"x"}"#).unwrap_err();
    assert!(
        e.queja.contains("150") || e.queja.contains("volumen"),
        "{}",
        e.queja
    );
}

/// Una accion que no existe se rechaza diciendo cual era.
#[test]
fn una_accion_que_no_existe_se_rechaza() {
    let e =
        lee(r#"{"acciones":[{"accion":"formatea","disco":"sda"}],"entendido":"x"}"#).unwrap_err();
    assert!(e.queja.contains("accion 1"), "{}", e.queja);
}

/// Una lista vacia no es «no hacer nada callando»: es una respuesta que no
/// dice nada y hay que decirlo.
#[test]
fn una_lista_vacia_no_vale() {
    let e = lee(r#"{"acciones":[],"entendido":"nada"}"#).unwrap_err();
    assert!(e.queja.contains("vacia"), "{}", e.queja);
}

/// Ni acciones ni negativa es un error, y dice las dos cosas que faltan.
#[test]
fn sin_acciones_y_sin_negativa_es_un_error() {
    let e = lee(r#"{"otra_cosa":1}"#).unwrap_err();
    assert!(
        e.queja.contains("ni que hacer ni que no puede"),
        "{}",
        e.queja
    );
}

/// Lo que no es JSON se dice como lo que es, con lo recibido delante.
#[test]
fn lo_que_no_es_json_se_dice() {
    let e = lee("lo siento, no puedo ayudarte con eso").unwrap_err();
    assert!(e.queja.contains("no se pudo leer"), "{}", e.queja);
    assert!(e.bruto.contains("lo siento"), "{}", e.bruto);
}

/// Un modelo que envuelve la respuesta en vallas de markdown ha contestado
/// igual.
///
/// `format` lo hace imposible con ollama, y aun asi cuesta un `trim`: es lo
/// mismo que hace Helios con las escenas guardadas en disco.
#[test]
fn las_vallas_de_markdown_no_estorban() {
    let r = lee("```json\n{\"acciones\":[{\"accion\":\"silencio\",\"activa\":true}],\"entendido\":\"x\"}\n```")
        .unwrap();
    let Respuesta::Acciones { acciones, .. } = r else {
        panic!("{r:?}");
    };
    assert_eq!(acciones, vec![Accion::Silencio { activa: true }]);
}

/// Sin frase que ensenar no se rompe nada: lo que importa es lo que hace.
#[test]
fn sin_frase_sigue_valiendo() {
    let r = lee(r#"{"acciones":[{"accion":"por_que_va_lento"}]}"#).unwrap();
    assert_eq!(
        r,
        Respuesta::Acciones {
            acciones: vec![Accion::PorQueVaLento],
            entendido: String::new(),
        }
    );
}
