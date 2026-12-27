//! Reading ollama's answer **while it is still arriving**.
//!
//! Until now Helios asked with `"stream": false` and read to the end of the
//! connection: one answer, one JSON object, and no way to say how it was
//! going. Moebius asked for a percentage, and a percentage needs something
//! that moves, so the request is now streamed and this module is what reads
//! it: the headers once, then the body in pieces, handing out whole lines as
//! soon as they are whole.
//!
//! Streaming is why this cannot reuse `ollama::separar`. That one takes the
//! WHOLE answer and undoes `Transfer-Encoding: chunked` in one pass; a reader
//! that is fed sixteen kilobytes at a time has to keep a piece that stopped in
//! the middle and finish it when the rest comes, which is a state machine and
//! not a function. Both still have to exist: a one-shot answer (`/api/show`,
//! the preload) is simpler read whole.
//!
//! What it does NOT do: trailers, `Content-Encoding`, or anything else HTTP
//! has that ollama does not send. This reads one server's answers, and the day
//! it stops being enough it should fail loudly rather than guess.

/// The ceiling on everything read through here, in bytes.
pub const MAX_CUERPO: usize = 8 << 20;

/// How the body of an answer is framed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Marco {
    /// `Transfer-Encoding: chunked`, which is what Go uses for a handler that
    /// writes a stream without a length -- so it is what ollama sends.
    Trozos,
    /// `Content-Length`, as the stand-in ollama of the tests also sends.
    Cuenta(usize),
    /// Neither: the body is whatever arrives until the connection closes.
    Cierre,
}

/// Where the reader is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Donde {
    /// Still collecting the headers.
    Cabeceras,
    /// In the body.
    Cuerpo,
    /// The body ended (a zero-length chunk, or the count was reached).
    Fin,
}

/// An HTTP answer read as it arrives, line by line.
///
/// Feed it whatever `read` returned with [`Corriente::alimenta`], which gives
/// back the lines of the body that are now complete. The status code and the
/// headers are there once [`Corriente::cabeceras`] stops returning `None`.
pub struct Corriente {
    donde: Donde,
    marco: Marco,
    /// Bytes read and not yet understood: headers, or a piece of the body.
    resto: Vec<u8>,
    /// Body bytes with their framing undone, up to the last complete line.
    linea: Vec<u8>,
    /// The headers, once they are all in.
    cabeceras: Option<String>,
    /// The status code of the answer, once it is known.
    codigo: u16,
    /// Body bytes delivered so far, for the ceiling.
    leidos: usize,
}

impl Default for Corriente {
    fn default() -> Self {
        Corriente::nueva()
    }
}

impl Corriente {
    pub fn nueva() -> Corriente {
        Corriente {
            donde: Donde::Cabeceras,
            marco: Marco::Cierre,
            resto: Vec::new(),
            linea: Vec::new(),
            cabeceras: None,
            codigo: 0,
            leidos: 0,
        }
    }

    /// The headers, once they have all arrived.
    pub fn cabeceras(&self) -> Option<&str> {
        self.cabeceras.as_deref()
    }

    /// The status code, or 0 while the status line has not arrived.
    pub fn codigo(&self) -> u16 {
        self.codigo
    }

    /// Whether the body has ended by its own framing, without waiting for the
    /// connection to close.
    pub fn acabada(&self) -> bool {
        self.donde == Donde::Fin
    }

    /// Hand over bytes as they were read; get back the lines of the body that
    /// are now complete, in order.
    ///
    /// A line is returned without its newline, and empty lines are dropped:
    /// ollama's stream is one JSON object per line, and an empty one carries
    /// nothing.
    pub fn alimenta(&mut self, datos: &[u8]) -> Result<Vec<String>, String> {
        self.resto.extend_from_slice(datos);
        if self.donde == Donde::Cabeceras {
            let Some(corte) = ventana(&self.resto, b"\r\n\r\n") else {
                if self.resto.len() > MAX_CUERPO {
                    return Err("ollama's headers are longer than Helios accepts".into());
                }
                return Ok(Vec::new());
            };
            let cabeceras = String::from_utf8_lossy(&self.resto[..corte]).into_owned();
            let estado = cabeceras.lines().next().unwrap_or("");
            self.codigo = estado
                .split_whitespace()
                .nth(1)
                .and_then(|c| c.parse().ok())
                .unwrap_or(0);
            self.marco = marco(&cabeceras);
            self.cabeceras = Some(cabeceras);
            self.resto.drain(..corte + 4);
            self.donde = Donde::Cuerpo;
        }
        if self.donde == Donde::Cuerpo {
            self.desenmarca()?;
        }
        self.saca_lineas()
    }

    /// Move what is understood of `resto` into `linea`, by the framing.
    fn desenmarca(&mut self) -> Result<(), String> {
        match self.marco {
            Marco::Cierre => {
                let n = self.resto.len();
                self.linea.append(&mut self.resto);
                self.leidos += n;
            }
            Marco::Cuenta(total) => {
                let falta = total.saturating_sub(self.leidos);
                let n = falta.min(self.resto.len());
                self.linea.extend_from_slice(&self.resto[..n]);
                self.resto.drain(..n);
                self.leidos += n;
                if self.leidos >= total {
                    self.donde = Donde::Fin;
                }
            }
            // A piece whose length line has not arrived whole is left alone:
            // this is the case a one-pass reader cannot have.
            Marco::Trozos => {
                while let Some(fin) = ventana(&self.resto, b"\r\n") {
                    let linea = String::from_utf8_lossy(&self.resto[..fin]).into_owned();
                    // `;` starts a chunk extension, part of the line and not of
                    // the number.
                    let hex = linea.split(';').next().unwrap_or("").trim();
                    let n = usize::from_str_radix(hex, 16).map_err(|_| {
                        format!("«{hex}» is not the length of a piece of ollama's answer")
                    })?;
                    if n == 0 {
                        self.donde = Donde::Fin;
                        self.resto.clear();
                        break;
                    }
                    // The piece itself plus the CRLF behind it. If it is not all
                    // here yet, wait: half a JSON object is not a line.
                    if self.resto.len() < fin + 2 + n + 2 {
                        break;
                    }
                    self.linea
                        .extend_from_slice(&self.resto[fin + 2..fin + 2 + n]);
                    self.resto.drain(..fin + 2 + n + 2);
                    self.leidos += n;
                }
            }
        }
        if self.leidos > MAX_CUERPO {
            return Err("ollama's answer is longer than Helios accepts".into());
        }
        Ok(())
    }

    /// Every complete line in `linea`, leaving any tail behind.
    fn saca_lineas(&mut self) -> Result<Vec<String>, String> {
        let mut fuera = Vec::new();
        while let Some(i) = self.linea.iter().position(|&b| b == b'\n') {
            let l = String::from_utf8_lossy(&self.linea[..i]).trim().to_string();
            self.linea.drain(..i + 1);
            if !l.is_empty() {
                fuera.push(l);
            }
        }
        Ok(fuera)
    }

    /// What is left when the connection closed: the last line, if the answer
    /// ended without a newline behind it.
    pub fn cola(&mut self) -> Option<String> {
        let l = String::from_utf8_lossy(&self.linea).trim().to_string();
        self.linea.clear();
        (!l.is_empty()).then_some(l)
    }
}

/// How the headers say the body is framed.
fn marco(cabeceras: &str) -> Marco {
    if cabecera(cabeceras, "transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    {
        return Marco::Trozos;
    }
    if let Some(n) = cabecera(cabeceras, "content-length").and_then(|v| v.parse::<usize>().ok()) {
        return Marco::Cuenta(n);
    }
    Marco::Cierre
}

/// The value of a header, by name, case ignored: HTTP header names are
/// case-insensitive and Go does not spell them the way this file does.
fn cabecera<'a>(cabeceras: &'a str, nombre: &str) -> Option<&'a str> {
    cabeceras.lines().skip(1).find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case(nombre).then(|| v.trim())
    })
}

/// The first place `aguja` appears in `pajar`.
fn ventana(pajar: &[u8], aguja: &[u8]) -> Option<usize> {
    if aguja.is_empty() || pajar.len() < aguja.len() {
        return None;
    }
    (0..=pajar.len() - aguja.len()).find(|&i| &pajar[i..i + aguja.len()] == aguja)
}

#[cfg(test)]
#[path = "corriente_tests.rs"]
mod tests;
