use super::*;

use crate::catalogo::Accion;

/// Los programas de mentira que usan los tests.
fn progs() -> Vec<String> {
    vec!["Firefox".to_string(), "Terminal".to_string()]
}

/// Y las imagenes de mentira, que salen del escaneo igual que los programas.
fn imgs() -> Vec<String> {
    vec!["montana".to_string(), "eclipse".to_string()]
}

/// **El orden de `properties` es el orden en que el modelo escribe**, y
/// `entendido` resume a `acciones`, asi que va detras.
///
/// Es el fallo que en Helios costo dos tandas de culpar al modelo: pedirle
/// primero lo que resume a lo que viene despues es pedirle que lo adivine.
/// Este test mira el ORDEN, no solo que las claves esten.
#[test]
fn lo_que_resume_va_detras_de_lo_que_resume() {
    let e = esquema(&progs(), &imgs());
    let rama = &e["anyOf"][0];
    let claves: Vec<&str> = rama["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(|s| s.as_str())
        .collect();
    assert_eq!(claves, ["acciones", "entendido"]);
}

/// Y dentro de cada accion, `accion` es la PRIMERA clave y tiene un solo
/// valor: es lo que le fija la variante a la gramatica en la primera clave.
#[test]
fn el_discriminante_va_primero_y_con_un_solo_valor() {
    for v in esquema(&progs(), &imgs())["anyOf"][0]["properties"]["acciones"]["items"]["anyOf"]
        .as_array()
        .unwrap()
    {
        let props = v["properties"].as_object().unwrap();
        assert_eq!(
            props.keys().next().map(|s| s.as_str()),
            Some("accion"),
            "«accion» no es la primera clave de {v}"
        );
        let vals = props["accion"]["enum"].as_array().unwrap();
        assert_eq!(vals.len(), 1, "«accion» admite mas de un valor en {v}");
        // Y es obligatoria, la primera de `required`.
        assert_eq!(v["required"][0], "accion");
    }
}

/// Cada accion del catalogo esta en la gramatica, con sus campos, y los
/// nombres son los que serde escribe.
///
/// Es el test que compara el esquema con el tipo campo a campo, como el de
/// Helios: sin el, un campo renombrado en el enumerado deja la gramatica
/// pidiendo el nombre viejo, y eso desde fuera parece un modelo que no
/// obedece.
#[test]
fn el_esquema_y_el_enumerado_dicen_los_mismos_campos() {
    let muestras = [
        Accion::Tema {
            nombre: "tecno".into(),
        },
        Accion::Idioma { cual: "es".into() },
        Accion::Teclado { cual: "es".into() },
        Accion::ZonaHoraria { cual: "ES".into() },
        Accion::Volumen { por_ciento: 50 },
        Accion::Silencio { activa: true },
        Accion::Abre {
            programa: "Firefox".into(),
        },
        Accion::PorQueVaLento,
        Accion::Apaga { reinicia: false },
    ];
    let variantes = esquema(&progs(), &imgs())["anyOf"][0]["properties"]["acciones"]["items"]
        ["anyOf"]
        .as_array()
        .unwrap()
        .clone();
    for a in muestras {
        let json = serde_json::to_value(&a).unwrap();
        let campos: Vec<&str> = json
            .as_object()
            .unwrap()
            .keys()
            .map(|s| s.as_str())
            .collect();
        let v = variantes
            .iter()
            .find(|v| v["properties"]["accion"]["enum"][0] == a.nombre())
            .unwrap_or_else(|| panic!("«{}» no esta en la gramatica", a.nombre()));
        let del_esquema: Vec<&str> = v["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(|s| s.as_str())
            .collect();
        assert_eq!(del_esquema, campos, "los campos de «{}»", a.nombre());
        // Todos obligatorios: una orden a medias no es media orden.
        let req: Vec<&str> = v["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_str().unwrap())
            .collect();
        assert_eq!(req, campos, "los obligatorios de «{}»", a.nombre());
    }
}

/// **Los valores van cerrados con `enum`**, que es lo que impide que el modelo
/// se invente un tema o un idioma.
#[test]
fn los_valores_van_cerrados() {
    let variantes = variantes(&progs(), &imgs());
    let de = |n: &str| {
        variantes
            .iter()
            .find(|v| v["properties"]["accion"]["enum"][0] == n)
            .unwrap()
            .clone()
    };
    assert_eq!(
        de("tema")["properties"]["nombre"]["enum"],
        serde_json::json!(TEMAS)
    );
    assert_eq!(
        de("idioma")["properties"]["cual"]["enum"],
        serde_json::json!(IDIOMAS)
    );
    assert_eq!(
        de("teclado")["properties"]["cual"]["enum"],
        serde_json::json!(IDIOMAS)
    );
    // El volumen va acotado en la gramatica, no solo comprobado despues.
    assert_eq!(de("volumen")["properties"]["por_ciento"]["minimum"], 0);
    assert_eq!(de("volumen")["properties"]["por_ciento"]["maximum"], 100);
}

/// **`abre` solo nombra programas que hay**, y si no hay ninguno no esta.
///
/// Es la lista cerrada en su forma mas clara: el valor no esta escrito en el
/// codigo sino en lo que tiene la maquina, y una maquina sin `.desktop` no
/// tiene nada que abrir.
#[test]
fn abre_nombra_los_programas_que_hay_y_solo_esos() {
    let con = variantes(&progs(), &imgs());
    let abre = con
        .iter()
        .find(|v| v["properties"]["accion"]["enum"][0] == "abre")
        .expect("con programas, «abre» esta");
    assert_eq!(
        abre["properties"]["programa"]["enum"],
        serde_json::json!(["Firefox", "Terminal"])
    );

    let sin = variantes(&[], &[]);
    assert!(
        !sin.iter()
            .any(|v| v["properties"]["accion"]["enum"][0] == "abre"),
        "sin programas instalados «abre» no puede estar en la gramatica"
    );
    // Y las demas siguen estando: no tener programas no deja a LunarAI mudo.
    assert!(sin
        .iter()
        .any(|v| v["properties"]["accion"]["enum"][0] == "tema"));
}

/// El tope de acciones es DURO: `maxItems` se vuelve una repeticion acotada de
/// la gramatica, asi que al llegar el modelo tiene que cerrar el array.
#[test]
fn el_tope_de_acciones_esta_en_la_gramatica() {
    let e = esquema(&progs(), &imgs());
    let arr = &e["anyOf"][0]["properties"]["acciones"];
    assert_eq!(arr["maxItems"], MAX_ACCIONES);
    // Y al menos una: una lista vacia con una frase bonita no hace nada y
    // parece que si.
    assert_eq!(arr["minItems"], 1);
}

/// **La puerta de «no puedo» esta abierta**, y se distingue en su primera
/// clave.
///
/// Es la divergencia deliberada con Helios, donde esa puerta va cerrada en la
/// primera pasada. Aqui no puede ir cerrada: con la gramatica permitiendo solo
/// acciones, a «hazme un cafe» el modelo tiene que contestar una accion, y la
/// que elija sera una que nadie pidio.
#[test]
fn la_puerta_de_no_puedo_esta_abierta() {
    let e = esquema(&progs(), &imgs());
    let ramas = e["anyOf"].as_array().unwrap();
    assert_eq!(ramas.len(), 2);
    let np = &ramas[1];
    let claves: Vec<&str> = np["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(|s| s.as_str())
        .collect();
    // Primero lo que no puede, con sus palabras, y despues cual de los
    // motivos: clasificar despues de explicar sale mejor.
    assert_eq!(claves, ["lo_que_no_puedo", "porque"]);
    // La primera clave de cada rama es distinta, que es lo unico que la
    // gramatica mira para elegir entre las dos.
    assert_ne!(claves[0], "acciones");
    assert_eq!(
        np["properties"]["porque"]["enum"],
        serde_json::json!(MOTIVOS)
    );
}

/// Los motivos son distintos entre si, y cada uno tiene una cura distinta.
#[test]
fn los_motivos_son_distintos() {
    let mut v = MOTIVOS.to_vec();
    v.sort_unstable();
    v.dedup();
    assert_eq!(v.len(), MOTIVOS.len());
    for m in MOTIVOS {
        assert!(!m.is_empty());
        // En minusculas y con guiones bajos: es lo que un cliente compara, y
        // una mayuscula de mas es una comparacion que falla sin decir nada.
        assert_eq!(m, m.to_lowercase());
        assert!(!m.contains(' '));
    }
}

/// El esquema es JSON valido y no tiene claves duplicadas aunque se construya
/// dos veces: `preserve_order` conserva el orden, no lo altera.
#[test]
fn el_esquema_sale_igual_dos_veces() {
    assert_eq!(
        esquema(&progs(), &imgs()).to_string(),
        esquema(&progs(), &imgs()).to_string(),
        "el esquema tiene que ser el mismo byte a byte: su huella decide cosas"
    );
}

/// **Un color se cierra con `pattern`, no con una frase.**
///
/// Los colores son 16 millones y no caben en un `enum`, pero la forma si cabe
/// en la gramatica: llama.cpp convierte la expresion en reglas
/// (`_visit_pattern`), asi que el modelo **no puede** escribir «morado» ni
/// «#fff» ni `$(rm -rf /)` en ese hueco. El patron va anclado porque sin `^` y
/// `$` llama.cpp no lo convierte.
#[test]
fn un_color_solo_puede_escribirse_como_seis_digitos() {
    let v = variantes(&progs(), &imgs());
    let color = v
        .iter()
        .find(|v| v["properties"]["accion"]["enum"][0] == "fondo_de_color")
        .expect("la accion del color esta siempre: no depende de la maquina");
    let pat = color["properties"]["color"]["pattern"].as_str().unwrap();
    assert!(pat.starts_with('^') && pat.ends_with('$'), "{pat}");
    // Y la comprobacion de `catalogo` dice lo mismo que el patron, que es lo
    // que impide que el segundo cinturon acepte lo que el primero rechaza.
    for bueno in ["#102030", "#ABCDEF"] {
        assert!(crate::catalogo::color_valido(bueno), "{bueno}");
    }
    for malo in ["#fff", "102030", "#10203", "#gggggg", "morado"] {
        assert!(!crate::catalogo::color_valido(malo), "{malo}");
    }
}

/// **El fondo de imagen solo nombra imagenes que hay**, y sin ninguna no
/// esta: lo mismo que `abre` con los programas, porque una RUTA escrita por el
/// modelo es una ruta inventada.
#[test]
fn el_fondo_de_imagen_nombra_las_que_hay_y_sin_ninguna_no_esta() {
    let con = variantes(&progs(), &imgs());
    let img = con
        .iter()
        .find(|v| v["properties"]["accion"]["enum"][0] == "fondo_de_imagen")
        .expect("con imagenes, la accion esta");
    assert_eq!(
        img["properties"]["imagen"]["enum"],
        serde_json::json!(["montana", "eclipse"])
    );

    let sin = variantes(&progs(), &[]);
    assert!(
        !sin.iter()
            .any(|v| v["properties"]["accion"]["enum"][0] == "fondo_de_imagen"),
        "sin imagenes en la maquina no se puede poner una de fondo"
    );
    // Pero el color y el fondo del tema siguen estando: no dependen de lo que
    // tenga la maquina.
    for n in ["fondo_de_color", "fondo_del_tema"] {
        assert!(
            sin.iter()
                .any(|v| v["properties"]["accion"]["enum"][0] == n),
            "«{n}» no depende de la maquina y tiene que estar siempre"
        );
    }
}
