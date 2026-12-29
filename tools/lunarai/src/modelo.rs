//! La peticion a ollama y lo que vuelve.
//!
//! El cliente HTTP, el troceado de Go, la cuenta de fichas y el aviso de
//! avance son los de Helios (`helios::ollama::corriendo`): entre una escena y
//! una lista de acciones no cambia como se habla con ollama, cambia el cuerpo
//! que se manda y lo que se hace con la respuesta. Y con el cliente viene lo
//! que de verdad importa: **el mismo `gemma4`, cargado una vez**, que es lo
//! que pidio Moebius al decir que LunarAI funcionaria con Helios.

use eclipse_i18n::Lang;
use helios::ollama::{self, Avance, Config, Fallo};
use serde_json::json;

use crate::catalogo::Accion;

/// Lo que el modelo contesta.
#[derive(Clone, Debug, PartialEq)]
pub enum Respuesta {
    /// Lo que hay que hacer, y la frase que lo resume para la persona.
    Acciones {
        acciones: Vec<Accion>,
        entendido: String,
    },
    /// No puede, y por que: uno de [`crate::esquema::MOTIVOS`].
    NoPuedo { no_puedo: String, porque: String },
}

/// Cuanto se le deja escribir.
///
/// Una lista de cuatro acciones y una frase son un par de cientos de fichas;
/// el tope esta para que un modelo que se enrosca no se quede ahi cinco
/// minutos.
pub const MAX_RESPUESTA: u32 = 512;

/// Pedirle al modelo que decida, y leer lo que diga.
pub fn pregunta(
    cfg: &Config,
    peticion: &str,
    programas: &[String],
    imagenes: &[String],
    lang: Lang,
    avisa: &mut dyn FnMut(Avance),
) -> Result<Respuesta, Fallo> {
    let prompt = crate::instruccion::de(peticion, programas, imagenes, lang);
    let ventana = ollama::ventana_para(cfg, &prompt);
    let mut cuerpo = json!({
        "model": cfg.modelo,
        "prompt": prompt,
        "stream": true,
        "format": crate::esquema::esquema(programas, imagenes),
        "options": {
            // **Cero.** En Helios una pizca de variedad es buena: la misma
            // palabra dos veces no tiene por que dar el mismo dibujo. Aqui no:
            // la misma frase dos veces tiene que cambiar lo mismo, y «variedad»
            // en una orden que toca la maquina es otro nombre para «a veces
            // hace otra cosa».
            "temperature": 0.0,
            // La ventana, dicha a proposito: sin decirla ollama usa 4096 y la
            // instruccion sola ya ocupa su parte.
            "num_ctx": ventana,
            "num_predict": MAX_RESPUESTA,
        }
    });
    // **gemma4 razona antes de contestar**, y pensar gasta ventana. La clave se
    // anade solo si el modelo lo admite: mandarsela a uno que no razona es un
    // 400.
    if ollama::razona(cfg) {
        cuerpo["think"] = json!(false);
    }
    let corrida = ollama::corriendo(cfg, &cuerpo, avisa)?;
    lee(&corrida.respuesta)
}

/// Lo que significa un motivo, en una frase.
///
/// Se usa cuando el modelo pone una etiqueta donde iba la explicacion, y
/// tambien cuando no explica nada: lo que la persona tiene que leer es por que
/// no se ha hecho lo que pidio, no el nombre interno de un motivo.
pub fn dicho_del_motivo(porque: &str) -> &'static str {
    match porque {
        "no_entiendo_lo_que_pides" => "No he entendido lo que me pides.",
        "eclipse_no_sabe_hacer_eso" => "Eclipse todavia no sabe hacer eso.",
        "me_falta_un_dato" => "Me falta un dato para hacerlo.",
        "ese_programa_no_esta_instalado" => "Ese programa no esta instalado.",
        "esa_imagen_no_esta_en_la_maquina" => "Esa imagen no esta en la maquina.",
        _ => "No puedo hacer eso.",
    }
}

/// La frase que se le ensena a la persona: la suya, si escribio una.
fn en_palabras(escrito: &str, porque: &str) -> String {
    let es_etiqueta = crate::esquema::MOTIVOS.contains(&escrito);
    if escrito.is_empty() || es_etiqueta {
        return dicho_del_motivo(porque).to_string();
    }
    escrito.to_string()
}

/// Leer la respuesta del modelo.
///
/// **El «no puedo» se lee ANTES que las acciones**, que es la leccion de
/// Helios: al reves, una negativa sale por pantalla como «no se pudieron leer
/// las acciones», que es un error de programa donde lo que hay es una
/// respuesta perfectamente clara.
pub fn lee(bruto: &str) -> Result<Respuesta, Fallo> {
    let texto = ollama::sin_vallas(bruto);
    let v: serde_json::Value = serde_json::from_str(&texto).map_err(|e| {
        Fallo::de(
            format!("no se pudo leer lo que contesto: {e}"),
            texto.as_str(),
        )
    })?;
    // La clave de prosa es `lo_que_no_puedo`; `no_puedo` se sigue leyendo por
    // si contesta un modelo al que le llego la gramatica de antes (el servidor
    // es quien manda el esquema, y uno viejo sigue contestando hasta que se le
    // releva).
    if let Some(q) = v
        .get("lo_que_no_puedo")
        .or_else(|| v.get("no_puedo"))
        .and_then(|x| x.as_str())
    {
        let porque = v
            .get("porque")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        return Ok(Respuesta::NoPuedo {
            // **Si lo que escribio es una ETIQUETA, no es una frase.** Se vio
            // con gemma4 de verdad: escribia «eclipse_no_sabe_hacer_eso» en el
            // hueco de la explicacion, y eso es lo que leia la persona. El
            // esquema no puede impedirlo (una clave de texto libre no tiene
            // enum), asi que se cambia por la frase que esa etiqueta significa.
            no_puedo: en_palabras(q.trim(), &porque),
            // Un motivo que no conozcamos no se inventa: se deja como vino y
            // se ensena lo que el modelo dijo.
            porque,
        });
    }
    let Some(lista) = v.get("acciones").and_then(|x| x.as_array()) else {
        return Err(Fallo::de(
            "no dijo ni que hacer ni que no puede".to_string(),
            texto.as_str(),
        ));
    };
    let mut acciones = Vec::new();
    for (i, a) in lista.iter().enumerate() {
        let accion: Accion = serde_json::from_value(a.clone()).map_err(|e| {
            Fallo::de(
                format!("la accion {} no se entiende: {e}", i + 1),
                texto.as_str(),
            )
        })?;
        // **La gramatica ya lo impide, y aun asi se comprueba.** Detras de
        // esto hay una orden que cambia la maquina, y el esquema es la primera
        // puerta, no la unica.
        accion
            .valor_valido()
            .map_err(|q| Fallo::de(q, texto.as_str()))?;
        acciones.push(accion);
    }
    if acciones.is_empty() {
        return Err(Fallo::de(
            "contesto una lista de acciones vacia".to_string(),
            texto.as_str(),
        ));
    }
    Ok(Respuesta::Acciones {
        acciones,
        entendido: v
            .get("entendido")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string(),
    })
}

#[cfg(test)]
#[path = "modelo_tests.rs"]
mod tests;
