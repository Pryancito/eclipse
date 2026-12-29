//! El cajetin al servicio de otro programa: `helios --para PROGRAMA`.
//!
//! LunarAI necesitaba donde escribirle, y un segundo cajetin habria sido otro
//! cliente de `wlr-layer-shell` igual que este. Asi que el cajetin es el mismo
//! y lo que cambia es a quien va lo escrito. **Se habla por tuberias y no por
//! una funcion**: `lunarai` ya depende de esta crate, y al reves no se puede.
//!
//! # Lo que se dicen
//!
//! Helios lanza `PROGRAMA --cajetin` y le escribe **una linea**: lo que se ha
//! tecleado. Nunca va por argumento, donde un texto que empieza por `-` seria
//! una bandera. El programa contesta por su salida, linea a linea:
//!
//! - `% 42`: por donde va.
//! - `? texto`: una pregunta. Se le contesta con otra linea, `si` o `no`.
//! - cualquier otra cosa: se enseña tal cual.
//!
//! Salir con cero es haber acabado bien. Si el cajetin se cierra a medias se
//! cierra su entrada, que es un «no» a lo que pregunte, y **se le sigue
//! escuchando hasta que acabe**: matarlo, o dejarle la salida rota, podria
//! pillarlo a mitad de cambiar algo.

use std::io::{BufRead, BufReader, Write};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, TryRecvError};

/// Lo mas que se lee de una linea: el cajetin no enseña mas.
const MAX_LINEA: usize = 600;

/// Lo que cuenta el programa.
#[derive(Clone, Debug, PartialEq)]
pub enum Aviso {
    Avance(u8),
    Pregunta(String),
    Dice(String),
    /// Ha acabado, y si fue bien.
    Fin(bool),
}

/// Lo que dice una linea suya. Una vacia no dice nada.
pub fn lee(linea: &str) -> Option<Aviso> {
    let linea: String = linea
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_LINEA)
        .collect();
    if let Some(n) = linea.strip_prefix("% ") {
        if let Ok(n) = n.trim().parse::<u8>() {
            return Some(Aviso::Avance(n.min(100)));
        }
    }
    match linea.strip_prefix("? ") {
        Some(p) => Some(Aviso::Pregunta(p.trim().to_string())),
        None if linea.is_empty() => None,
        None => Some(Aviso::Dice(linea)),
    }
}

/// Un programa trabajando en lo que se le ha escrito.
pub struct Encargo {
    entrada: Option<ChildStdin>,
    avisos: Receiver<Aviso>,
}

impl Encargo {
    /// Lanza `programa` y le da lo escrito.
    pub fn manda(programa: &str, texto: &str) -> std::io::Result<Encargo> {
        // `Command` y no un interprete: lo escrito es de la persona y no pasa
        // ni cerca de `/bin/sh`.
        let mut hijo = Command::new(programa)
            .arg("--cajetin")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut entrada = hijo.stdin.take();
        if let Some(e) = entrada.as_mut() {
            // Uno que se va sin leer ya lo dira al salir.
            let _ = writeln!(e, "{}", texto.replace(['\n', '\r'], " "));
        }
        let salida = hijo.stdout.take();
        let (tx, avisos) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for linea in salida
                .into_iter()
                .flat_map(|s| BufReader::new(s).split(b'\n'))
            {
                let Ok(linea) = linea else { break };
                if let Some(a) = lee(&String::from_utf8_lossy(&linea)) {
                    let _ = tx.send(a);
                }
            }
            let bien = hijo.wait().is_ok_and(|s| s.success());
            let _ = tx.send(Aviso::Fin(bien));
        });
        Ok(Encargo { entrada, avisos })
    }

    /// Lo siguiente que haya dicho, si ha dicho algo.
    pub fn aviso(&mut self) -> Option<Aviso> {
        match self.avisos.try_recv() {
            Ok(a) => Some(a),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Aviso::Fin(false)),
        }
    }

    /// La respuesta a su pregunta.
    pub fn contesta(&mut self, si: bool) {
        if let Some(e) = self.entrada.as_mut() {
            let _ = writeln!(e, "{}", if si { "si" } else { "no" });
        }
    }

    /// El cajetin se cierra: se le deja acabar.
    pub fn acaba(mut self) {
        self.entrada = None;
        while let Ok(a) = self.avisos.recv() {
            if matches!(a, Aviso::Fin(_)) {
                return;
            }
        }
    }
}

#[cfg(test)]
#[path = "encargo_tests.rs"]
mod tests;
