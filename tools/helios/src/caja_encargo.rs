//! El cajetin cuando lo escrito va a otro programa: ver [`helios::encargo`].

use super::*;
use helios::encargo::{Aviso, Encargo};

/// Lo que se puede leer de lo que contesta: mas que un fallo de ollama, porque
/// aqui la respuesta es para leerla.
const LINEAS: usize = 16;

/// Para quien es lo que se escribe, y como va.
pub(super) struct Para {
    programa: String,
    encargo: Option<Encargo>,
    /// Lo que ha dicho desde que se le mando lo ultimo.
    dicho: Vec<String>,
}

impl Para {
    pub(super) fn nuevo(programa: String) -> Para {
        Para {
            programa,
            encargo: None,
            dicho: Vec::new(),
        }
    }
}

/// Lo que se deja leer una respuesta antes de quitarse de en medio: el cajetin
/// se queda con el teclado, y «abre el navegador» no puede dejarlo delante.
fn para_leer(texto: &str) -> Duration {
    Duration::from_millis(3000 + 80 * texto.chars().count() as u64)
}

impl Caja {
    /// El titulo del cajetin: el programa con el que se habla.
    pub(super) fn titulo(&self) -> String {
        let Some(p) = &self.para else {
            return "HELIOS".to_string();
        };
        let nombre = std::path::Path::new(&p.programa).file_stem();
        nombre.map_or_else(String::new, |n| n.to_string_lossy().to_uppercase())
    }

    pub(super) fn manda_el_encargo(&mut self) {
        let Some(p) = self.para.as_mut() else { return };
        p.dicho.clear();
        match Encargo::manda(&p.programa, self.texto.trim()) {
            Ok(e) => {
                p.encargo = Some(e);
                self.fase = Fase::Componiendo(Instant::now(), None);
            }
            Err(e) => self.fase = Fase::Fallo(format!("{}: {e}", p.programa)),
        }
    }

    /// Lo que haya dicho el programa desde la ultima vuelta.
    pub(super) fn escucha_el_encargo(&mut self) {
        if let Fase::Dicho(hasta) = self.fase {
            self.hecho |= Instant::now() >= hasta;
        }
        let Some(p) = self.para.as_mut() else { return };
        // Con una pregunta en pantalla no se mira nada mas: lo que venga detras
        // es de despues de contestarla.
        while !matches!(self.fase, Fase::Pregunta(_)) {
            let Some(a) = p.encargo.as_mut().and_then(Encargo::aviso) else {
                return;
            };
            match a {
                Aviso::Avance(pc) => {
                    if let Fase::Componiendo(_, cuanto) = &mut self.fase {
                        *cuanto = Some(pc);
                    }
                }
                Aviso::Dice(s) => p.dicho.push(s),
                Aviso::Pregunta(s) => self.fase = Fase::Pregunta(s),
                Aviso::Fin(bien) => {
                    p.encargo = None;
                    let todo = p.dicho.join("\n");
                    self.fase = match (bien, todo.is_empty()) {
                        (true, true) => Fase::Dicho(Instant::now()),
                        (true, false) => Fase::Dicho(Instant::now() + para_leer(&todo)),
                        (false, _) => {
                            p.dicho.clear();
                            let nada = self.lang.s(Key::helios_ask_failed);
                            Fase::Fallo(if todo.is_empty() { nada.into() } else { todo })
                        }
                    };
                }
            }
        }
    }

    /// Una tecla mientras hay algo que contestar o que leer. Dice si era para
    /// eso.
    pub(super) fn tecla_del_encargo(&mut self, code: u32) -> bool {
        let intro = [KEY_ENTER_WL, KEY_KPENTER_WL].contains(&code);
        match self.fase {
            Fase::Pregunta(_) => {
                if intro || code == KEY_ESC_WL {
                    if let Some(e) = self.para.as_mut().and_then(|p| p.encargo.as_mut()) {
                        e.contesta(intro);
                    }
                    self.fase = Fase::Componiendo(Instant::now(), None);
                }
                true
            }
            Fase::Dicho(_) => {
                if intro || code == KEY_ESC_WL {
                    self.hecho = true;
                    return true;
                }
                // Seguir escribiendo es pedir otra cosa.
                self.texto.clear();
                self.fase = Fase::Escribiendo;
                false
            }
            _ => false,
        }
    }

    /// El cajetin ya no esta en pantalla, y al programa se le deja acabar.
    pub(super) fn acaba_el_encargo(&mut self) {
        if let Some(e) = self.para.as_mut().and_then(|p| p.encargo.take()) {
            e.acaba();
        }
    }

    /// Lo que va debajo de lo escrito, ya partido en renglones.
    pub(super) fn renglones(&self) -> Vec<String> {
        let celdas = self.celdas();
        let Some(p) = &self.para else {
            return en_lineas(&self.pista(), celdas, PISTA_LINEAS);
        };
        let mut todo: Vec<String> = match self.fase {
            Fase::Escribiendo | Fase::Fallo(_) => Vec::new(),
            _ => p.dicho.clone(),
        };
        todo.extend(self.pista().lines().map(str::to_string));
        let mut v: Vec<String> = todo
            .iter()
            .flat_map(|l| en_lineas(l, celdas, LINEAS))
            .collect();
        // Lo ultimo es lo que importa: la pregunta, o como acabo.
        v.drain(..v.len().saturating_sub(LINEAS));
        v
    }
}
