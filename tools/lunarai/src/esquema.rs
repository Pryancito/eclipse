//! **La gramatica**: el JSON Schema que se le da a ollama en `format`.
//!
//! No es una validacion a posteriori. ollama se lo pasa a llama.cpp, que lo
//! convierte en la gramatica con la que el modelo decodifica, asi que **el
//! modelo no puede escribir nada que esto no permita**. Es lo que vuelve
//! cerrada la lista de [`crate::catalogo`]: no es que se le pida que elija de
//! la lista, es que no hay otra cosa que pueda escribir.
//!
//! Las reglas de aqui estan aprendidas en Helios y escritas en
//! [[el-esquema-que-se-le-da-a-ollama-es-una-gramatica]]:
//!
//! - **Un objeto por variante** (`anyOf`), no un objeto plano con todo
//!   opcional, porque un objeto plano ordena las claves alfabeticamente y el
//!   modelo se queda sin poder escribir las que ya pasaron.
//! - **El discriminante primero**, con un solo valor, para que la gramatica
//!   fije la variante en la primera clave.
//! - **El orden de `properties` ES el orden en que el modelo escribe**, y una
//!   clave que RESUME a las otras va detras de ellas.
//! - **`maxItems` es un tope duro**, no un ruego.
//!
//! ## Y una divergencia DELIBERADA con Helios
//!
//! En Helios la puerta del «no se» va **cerrada** en la primera pasada, porque
//! rendirse son cuatro palabras y componer son cien elementos: a un modelo al
//! que se le ofrece una salida barata, la toma. Aqui va **abierta siempre**, y
//! es a proposito: esa asimetria no existe (elegir una accion equivocada es
//! tan barato como rendirse) **y el precio de equivocarse es otro**. Una
//! escena mal dibujada se vuelve a pedir; un «apaga» que sale de «hazme un
//! cafe» apaga la maquina. Cuando no hay nada de la lista que haga lo que se
//! pide, **la unica respuesta correcta es decirlo**, asi que la gramatica
//! tiene que dejarle decirlo.

use serde_json::{json, Value};

use crate::catalogo::{IDIOMAS, MAX_ACCIONES, TEMAS};

/// Los motivos por los que puede no poder, **lista cerrada**.
///
/// Cerrada y no prosa por lo mismo que en Helios: la cura de cada uno es
/// distinta, y una frase libre hay que leerla para saber cual es.
pub const MOTIVOS: [&str; 5] = [
    // No ha entendido la frase. Se arregla diciendoselo de otra manera.
    "no_entiendo_lo_que_pides",
    // Lo ha entendido y Eclipse no sabe hacerlo todavia. Es lo que hay que
    // leer para saber que accion falta en el catalogo.
    "eclipse_no_sabe_hacer_eso",
    // Lo haria, pero le falta un dato (que tema, que idioma, que programa).
    "me_falta_un_dato",
    // **Le pidieron un programa que no esta instalado.** Tiene motivo propio
    // porque se vio pasar con gemma4 de verdad: con «abre firefox» en una
    // maquina sin Firefox, la gramatica solo le deja nombrar programas que
    // HAY, asi que abrio otro. No es que no entienda la peticion ni que
    // Eclipse no sepa abrir programas: es que ESE no esta, y la cura es
    // instalarlo.
    "ese_programa_no_esta_instalado",
    // **Y lo mismo con una imagen de fondo**, que se vio igual de claro con
    // gemma4 de verdad: a «pon de fondo la foto de mi perro», en una maquina
    // sin esa foto, puso «montana». Es el mismo mecanismo que con Firefox --
    // la gramatica solo le deja nombrar lo que HAY, asi que nombra lo mas
    // parecido -- y la misma cura: un motivo propio al que irse. Sin motivo
    // donde caer, la salida que la gramatica si permite es poner otra cosa.
    "esa_imagen_no_esta_en_la_maquina",
];

/// El esquema entero: **o una lista de acciones, o un «no puedo»**.
///
/// `programas` son los programas instalados, tal como los lista el escaneo de
/// `.desktop`. Entran en la gramatica como el enumerado del campo `programa`,
/// asi que **el modelo solo puede nombrar programas que existen en esta
/// maquina**: ni un nombre inventado ni una ruta. Vacio (una maquina sin
/// `.desktop`, que es lo que pasa en este contenedor), la accion `abre` **no
/// aparece en la gramatica**: no se puede abrir lo que no hay.
pub fn esquema(programas: &[String], imagenes: &[String]) -> Value {
    json!({
        "anyOf": [de_acciones(programas, imagenes), de_no_puedo()],
    })
}

/// La respuesta normal: lo que hay que hacer, y despues lo que se ha
/// entendido.
///
/// **`entendido` va DETRAS de `acciones`**, y no es una preferencia de estilo:
/// es la frase que resume lo que se va a hacer, y una clave que resume a otras
/// no se puede escribir antes que ellas. Puesta delante, el modelo tendria que
/// decir lo que ha entendido antes de haber decidido que hace, que es la misma
/// trampa por la que en Helios el tamano de la ventana iba adivinado.
fn de_acciones(programas: &[String], imagenes: &[String]) -> Value {
    json!({
        "type": "object",
        "properties": {
            "acciones": {
                "type": "array",
                // Tope DURO: `build_repetition` lo vuelve una repeticion
                // acotada de la gramatica, asi que al llegar aqui el modelo
                // tiene que cerrar el array. Una frase que pide mas cosas que
                // esto es una frase que no se ha entendido.
                "maxItems": MAX_ACCIONES,
                "minItems": 1,
                "items": { "anyOf": variantes(programas, imagenes) }
            },
            "entendido": { "type": "string" }
        },
        "required": ["acciones", "entendido"]
    })
}

/// La otra puerta: no puede, y por que.
///
/// Se distingue de la de arriba **en su primera clave**, que es lo unico que
/// la gramatica mira para elegir la rama.
fn de_no_puedo() -> Value {
    json!({
        "type": "object",
        "properties": {
            // Primero QUE no puede, con sus palabras, y despues CUAL de los
            // motivos: clasificar despues de explicar sale mejor que al reves,
            // que es lo que se midio en Helios.
            //
            // **Y la clave se llama asi, y no `no_puedo`, por algo que se vio
            // con gemma4 de verdad**: llamandola `no_puedo`, con la lista de
            // motivos nombrada al lado en la instruccion, lo que escribia
            // dentro era UNA DE LAS ETIQUETAS («eclipse_no_sabe_hacer_eso»), y
            // eso es lo que acababa leyendo la persona. Es la leccion de Helios
            // («el nombre de una accion pesa mas que su explicacion») en una
            // clave de texto: un nombre que suena a la etiqueta se llena con la
            // etiqueta. Esta pide una frase, y `porque` es la unica que admite
            // una etiqueta porque es la unica cerrada.
            "lo_que_no_puedo": { "type": "string" },
            "porque": { "type": "string", "enum": MOTIVOS },
        },
        "required": ["lo_que_no_puedo", "porque"]
    })
}

/// Un objeto por accion, con su nombre fijado en la primera clave.
fn variantes(programas: &[String], imagenes: &[String]) -> Vec<Value> {
    let mut v = vec![
        una("tema", &[("nombre", enumerado(&TEMAS))]),
        // **Un color va con `pattern`, no como cadena libre**: llama.cpp
        // convierte la expresion en gramatica (`_visit_pattern`), asi que el
        // modelo no puede escribir «morado oscuro» ni «#fff» aunque quiera —
        // tiene que escribir seis digitos hexadecimales detras de la
        // almohadilla. Es la forma barata de cerrar un campo cuyos valores son
        // 16 millones y no caben en un `enum`.
        una(
            "fondo_de_color",
            &[("color", json!({ "type": "string", "pattern": COLOR }))],
        ),
        una("idioma", &[("cual", enumerado(&IDIOMAS))]),
        una("teclado", &[("cual", enumerado(&IDIOMAS))]),
        // La zona horaria es la unica cadena libre del catalogo, porque las
        // zonas son cientos y meterlas todas en la gramatica serian miles de
        // fichas de ventana. Lo que la sujeta es `catalogo::zona_valida` y que
        // la orden se lanza sin interprete.
        una("zona_horaria", &[("cual", json!({ "type": "string" }))]),
        una(
            "volumen",
            &[(
                "por_ciento",
                json!({ "type": "integer", "minimum": 0, "maximum": 100 }),
            )],
        ),
        una("silencio", &[("activa", json!({ "type": "boolean" }))]),
    ];
    // Sin imagenes en la maquina, poner una de fondo no se puede pedir: la
    // accion no entra en la gramatica, igual que `abre` sin `.desktop`.
    if !imagenes.is_empty() {
        v.push(una(
            "fondo_de_imagen",
            &[("imagen", enumerado_de(imagenes))],
        ));
    }
    v.push(una("fondo_del_tema", &[]));
    if !programas.is_empty() {
        v.push(una("abre", &[("programa", enumerado_de(programas))]));
    }
    v.push(una("por_que_va_lento", &[]));
    v.push(una("apaga", &[("reinicia", json!({ "type": "boolean" }))]));
    v
}

/// Un objeto de una accion: `accion` primero y con un solo valor posible, y
/// detras sus campos, **todos obligatorios**.
///
/// Obligatorios porque ninguno tiene un valor por defecto que sirva: un
/// «volumen» sin numero no es medio volumen, es una orden a medias. Lo que en
/// Helios se aprendio al reves (un campo opcional que el modelo nunca
/// escribia) aqui no tiene version buena.
fn una(nombre: &str, campos: &[(&str, Value)]) -> Value {
    let mut props = serde_json::Map::new();
    props.insert(
        "accion".into(),
        json!({ "type": "string", "enum": [nombre] }),
    );
    let mut req = vec![json!("accion")];
    for (k, v) in campos {
        props.insert((*k).into(), v.clone());
        req.push(json!(k));
    }
    json!({ "type": "object", "properties": props, "required": req })
}

/// La forma de un color, **anclada**: llama.cpp exige que el patron empiece
/// por `^` y acabe en `$`, y sin eso no lo convierte.
pub const COLOR: &str = "^#[0-9a-fA-F]{6}$";

fn enumerado(vals: &[&str]) -> Value {
    json!({ "type": "string", "enum": vals })
}

fn enumerado_de(vals: &[String]) -> Value {
    json!({ "type": "string", "enum": vals })
}

#[cfg(test)]
#[path = "esquema_tests.rs"]
mod tests;
