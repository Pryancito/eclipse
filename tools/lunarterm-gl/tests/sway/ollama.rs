//! **Un ollama de mentira**, para el test del cajetin dentro de la ventana.
//!
//! Hermano del de `tools/lunarterm`, con dos cosas cambiadas, y las dos porque
//! aqui **el terminal es otro proceso** y usa su configuracion de verdad
//! (`Config::default()`, con el servidor que diga `HELIOS_OLLAMA`):
//!
//! 1. **Atiende conexiones en bucle**, no una sola. El de alla contestaba una y por eso tenia que
//!    decirle a mano a la configuracion si el modelo razona y si ve; aqui no se puede decir nada a
//!    mano, porque quien construye la configuracion es el terminal.
//! 2. **Contesta a `/api/show`** lo que ollama contesta: las capacidades del modelo. Es la primera
//!    pregunta que hace el cliente, y sin respuesta se quedaria sin saber si puede mandar `think`.
//!
//! Lo que si se conserva es lo que de verdad prueba algo: **trocea con
//! `Transfer-Encoding: chunked` como el servidor en Go de ollama** (que no manda
//! `Content-Length`), y lee la peticion **entera, cuerpo incluido**, o el nucleo
//! manda un RST y el cliente pierde la respuesta.
#![allow(dead_code)]

use std::io::{Read, Write};

/// Levanta el ollama de mentira y devuelve su `host:puerto`.
///
/// Contesta `trozos` a cada `/api/generate` y las capacidades a `/api/show`. El
/// hilo se queda escuchando hasta que el proceso acaba: un test no lo para.
pub fn ollama_de_mentira(trozos: Vec<String>) -> String {
    let oreja = std::net::TcpListener::bind("127.0.0.1:0").expect("sin puerto");
    let direccion = oreja.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for conexion in oreja.incoming() {
            let Ok(mut conexion) = conexion else {
                continue;
            };
            let Some(peticion) = leer_la_peticion(&mut conexion) else {
                continue;
            };
            if peticion.contains("/api/show") {
                // Lo que ollama contesta de `gemma4`: sin «thinking» en la
                // lista, el cliente no manda `think`, que es lo que hace falta
                // para que la respuesta no se gaste pensando.
                contestar(&mut conexion, vec!["{\"capabilities\":[\"completion\"]}".to_string()]);
            } else {
                contestar(&mut conexion, trozos.clone());
            }
        }
    });
    direccion
}

/// **El mismo, contestando por turnos y guardando lo que se le pregunto.**
///
/// Hace falta para la investigacion de varios pasos: a cada `/api/generate` le
/// toca la respuesta siguiente (la ultima se repite si se le pregunta de mas), y
/// **las peticiones quedan guardadas**, que es donde se ve lo unico que de
/// verdad prueba que el lazo anda: que la salida del paso anterior va dentro de
/// la pregunta del siguiente.
pub fn ollama_por_turnos(
    respuestas: Vec<Vec<String>>,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    let oreja = std::net::TcpListener::bind("127.0.0.1:0").expect("sin puerto");
    let direccion = oreja.local_addr().unwrap().to_string();
    let peticiones = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let guardadas = std::sync::Arc::clone(&peticiones);
    std::thread::spawn(move || {
        let mut turno = 0usize;
        for conexion in oreja.incoming() {
            let Ok(mut conexion) = conexion else {
                continue;
            };
            let Some(peticion) = leer_la_peticion(&mut conexion) else {
                continue;
            };
            if peticion.contains("/api/show") {
                contestar(&mut conexion, vec!["{\"capabilities\":[\"completion\"]}".to_string()]);
                continue;
            }
            guardadas.lock().unwrap().push(peticion);
            let cual = turno.min(respuestas.len() - 1);
            turno += 1;
            contestar(&mut conexion, respuestas[cual].clone());
        }
    });
    (direccion, peticiones)
}

/// La peticion entera, cabecera y cuerpo.
fn leer_la_peticion(conexion: &mut std::net::TcpStream) -> Option<String> {
    let mut peticion = Vec::new();
    let mut buf = [0u8; 4096];
    let corte = loop {
        if let Some(i) = peticion.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        match conexion.read(&mut buf) {
            Ok(0) => return None,
            Ok(n) => peticion.extend_from_slice(&buf[..n]),
            Err(_) => return None,
        }
    };
    // El cuerpo tambien: contestar sin leerlo hace que el nucleo mande un RST y
    // el cliente pierda la respuesta.
    let cabecera = String::from_utf8_lossy(&peticion[..corte]).to_ascii_lowercase();
    let largo = cabecera
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    while peticion.len() < corte + 4 + largo {
        match conexion.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => peticion.extend_from_slice(&buf[..n]),
            Err(_) => break,
        }
    }
    Some(String::from_utf8_lossy(&peticion).into_owned())
}

fn contestar(conexion: &mut std::net::TcpStream, trozos: Vec<String>) {
    let _ = conexion.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n\
          Transfer-Encoding: chunked\r\n\r\n",
    );
    for trozo in trozos {
        let _ = conexion.write_all(format!("{:x}\r\n", trozo.len()).as_bytes());
        let _ = conexion.write_all(trozo.as_bytes());
        let _ = conexion.write_all(b"\r\n");
        let _ = conexion.flush();
    }
    let _ = conexion.write_all(b"0\r\n\r\n");
    let _ = conexion.flush();
}

/// Una respuesta partida **letra a letra**, como la manda ollama: un objeto JSON
/// por ficha, donde un lector que esperase objetos enteros se caeria.
pub fn troceada(respuesta: &str) -> Vec<String> {
    let mut trozos: Vec<String> = respuesta
        .chars()
        .map(|c| format!("{}\n", serde_json::json!({ "response": c.to_string(), "done": false })))
        .collect();
    trozos.push(format!(
        "{}\n",
        serde_json::json!({
            "response": "",
            "done": true,
            "done_reason": "stop",
            "prompt_eval_count": 500,
            "eval_count": 30,
        })
    ));
    trozos
}
