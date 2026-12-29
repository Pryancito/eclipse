//! **Un ollama de mentira**, el que usan los tests de la IA de este terminal.
//!
//! Vive aqui y no dentro de un fichero de test porque lo usan dos: el de la
//! cadena de la IA a secas y el del cajetin dentro de la ventana. Es el mismo
//! truco que usa LunarAI, y por la misma razon que costo una tanda alli: uno
//! que simule la parte facil del protocolo no prueba el protocolo. Este
//! **trocea con `Transfer-Encoding: chunked` como el servidor en Go de ollama y
//! guarda la peticion**, que es la unica forma de mirar el `format` que llego.
//!
//! Dos trampas que ya se pagaron: contesta **una sola conexion**, asi que la
//! configuracion tiene que decir a mano si el modelo razona y si ve (si no, la
//! pregunta a `/api/show` se lleva la conexion buena), y hay que leer la
//! peticion **entera, cuerpo incluido**, o el nucleo manda un RST y el cliente
//! pierde la respuesta.

use std::io::{Read, Write};

use helios::ollama::Config;

/// Un ollama de mentira que contesta `trozos` troceado y devuelve la peticion
/// que recibio.
pub fn ollama_de_mentira(trozos: Vec<String>) -> (String, std::thread::JoinHandle<String>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").expect("sin puerto");
    let dir = l.local_addr().unwrap().to_string();
    let h = std::thread::spawn(move || {
        let Ok((mut c, _)) = l.accept() else {
            return String::new();
        };
        let mut pet = Vec::new();
        let mut b = [0u8; 4096];
        let corte = loop {
            if let Some(i) = pet.windows(4).position(|w| w == b"\r\n\r\n") {
                break i;
            }
            match c.read(&mut b) {
                Ok(0) => return String::new(),
                Ok(n) => pet.extend_from_slice(&b[..n]),
                Err(_) => return String::new(),
            }
        };
        // La peticion ENTERA, cuerpo incluido: contestar sin leerlo hace que el
        // nucleo mande un RST y el cliente pierda la respuesta.
        let cab = String::from_utf8_lossy(&pet[..corte]).to_ascii_lowercase();
        let largo = cab
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(0);
        while pet.len() < corte + 4 + largo {
            match c.read(&mut b) {
                Ok(0) => break,
                Ok(n) => pet.extend_from_slice(&b[..n]),
                Err(_) => break,
            }
        }
        let _ = c.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n\
              Transfer-Encoding: chunked\r\n\r\n",
        );
        for t in trozos {
            let _ = c.write_all(format!("{:x}\r\n", t.len()).as_bytes());
            let _ = c.write_all(t.as_bytes());
            let _ = c.write_all(b"\r\n");
            let _ = c.flush();
        }
        let _ = c.write_all(b"0\r\n\r\n");
        let _ = c.flush();
        String::from_utf8_lossy(&pet).into_owned()
    });
    (dir, h)
}

/// Una respuesta partida **letra a letra**, como la manda ollama: un objeto
/// JSON por ficha, donde un lector que esperase objetos enteros se caeria.
pub fn troceada(respuesta: &str) -> Vec<String> {
    let mut t: Vec<String> = respuesta
        .chars()
        .map(|c| {
            format!(
                "{}\n",
                serde_json::json!({ "response": c.to_string(), "done": false })
            )
        })
        .collect();
    t.push(format!(
        "{}\n",
        serde_json::json!({
            "response": "",
            "done": true,
            "done_reason": "stop",
            "prompt_eval_count": 500,
            "eval_count": 30,
        })
    ));
    t
}

pub fn config(dir: &str) -> Config {
    Config {
        servidor: dir.to_string(),
        modelo: "gemma4".into(),
        // Dicho a mano para que no se le pregunte a /api/show: el ollama de
        // mentira contesta UNA conexion y la pregunta se llevaria la buena.
        razona: Some(false),
        ve: Some(false),
        ..Config::default()
    }
}
