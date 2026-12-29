//! El **cajetin de la IA** dentro de la ventana del terminal.
//!
//! Es por donde se le habla a gemma4 sin salir del terminal: `Ctrl+Shift+E`
//! explica el ultimo bloque que fallo y `Ctrl+Shift+P` pide una orden para lo
//! que se escriba. Lo que vuelve **se enseña, no se ejecuta**: una propuesta se
//! acepta con Enter y lo unico que hace es **escribir la orden en el
//! indicador**, sin salto de linea. La ejecuta el Enter de Moebius, en su
//! terminal, cuando la ha leido. Esa regla es de [`crate::ia::Propuesta`] y
//! aqui no se afloja.
//!
//! ## Por que el modelo va en otro hilo
//!
//! **Una pregunta a gemma4 cuesta del orden de quince o veinte segundos.** El
//! bucle de la ventana da una vuelta cada 8 ms: bombea Wayland, reparte las
//! teclas y entrega el fotograma. Preguntar desde ahi dejaria el terminal
//! **congelado veinte segundos**, sin repintar ni aceptar una tecla, y lo que
//! parece eso es una ventana colgada. Asi que la pregunta se va a un hilo y lo
//! que vuelve son [`Noticia`]s por un canal, que el bucle recoge sin bloquear.
//!
//! El avance tambien viaja por ese canal, y por eso el cajetin puede decir
//! «pensando, 40 de 120 fichas» en vez de quedarse mudo: es el mismo aviso que
//! enseña el cajetin de Helios.
//!
//! ## Que hay aqui y que no
//!
//! Aqui esta el **estado** del cajetin y lo que enseña, en trozos de
//! [`crate::pintura`], que es lo mismo con lo que se pinta la salida del
//! terminal. Todo eso se prueba sin compositor y sin modelo. Lo que no esta
//! aqui es el arbol de controles: lo cuelga `src/ventana.rs`, igual que las
//! filas de la rejilla.

use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::time::Instant;

use lunacolor::tecno;

use crate::bloques::Bloque;
use crate::ia::{self, Pregunta, Respuesta, Riesgo};
use crate::pintura::{Aspecto, Trozo};

/// Lo que el hilo del modelo manda de vuelta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Noticia {
    /// Va por ahi: fichas hechas y de cuantas se espera.
    Avance {
        /// Fichas que lleva.
        fichas: u32,
        /// De cuantas se espera, de la ultima vez que funciono.
        de: u32,
    },
    /// Contesto.
    Contesto(Box<Respuesta>),
    /// No se pudo preguntar, o lo que volvio no se pudo leer.
    Fallo(String),
}

/// En que esta el cajetin.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Estado {
    /// No se ve.
    #[default]
    Oculto,
    /// Pidiendo la frase: lo que se lleva escrito.
    Escribiendo(String),
    /// Esperando al modelo.
    Pensando {
        /// Que se le pidio.
        que: Pregunta,
        /// Fichas que lleva.
        fichas: u32,
        /// De cuantas se espera.
        de: u32,
    },
    /// Lo que contesto.
    Contesto(Box<Respuesta>),
    /// Lo que salio mal.
    Fallo(String),
}

/// Lo que el cajetin le pide al programa que haga, que el no puede hacer solo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hacer {
    /// Nada.
    Nada,
    /// Preguntar al modelo esto, en otro hilo.
    Preguntar {
        /// Que se le pide.
        que: Pregunta,
        /// La frase, si la hay (al proponer).
        frase: String,
    },
    /// **Escribir estos bytes en la pty**, que es lo unico que hace aceptar una
    /// propuesta: dejar la orden en el indicador. Nunca lleva salto de linea.
    Teclear(Vec<u8>),
}

/// El cajetin.
#[derive(Debug, Default)]
pub struct Cajetin {
    estado: Estado,
    /// Por donde llegan las noticias del hilo del modelo.
    canal: Option<Receiver<Noticia>>,
    /// Cuando empezo a pensar, para poder decir cuanto lleva.
    desde: Option<Instant>,
}

impl Cajetin {
    /// Uno cerrado.
    pub fn nuevo() -> Cajetin {
        Cajetin::default()
    }

    /// En que esta.
    pub fn estado(&self) -> &Estado {
        &self.estado
    }

    /// Si hay que pintarlo.
    pub fn se_ve(&self) -> bool {
        !matches!(self.estado, Estado::Oculto)
    }

    /// Si se queda las teclas: mientras se ve, el terminal **no** las recibe.
    ///
    /// Si no, escribir la frase «borra los .tmp» la escribiria ademas en el
    /// indicador de bash, y el Enter de aceptar la ejecutaria.
    pub fn se_queda_las_teclas(&self) -> bool {
        self.se_ve()
    }

    /// Cuanto lleva pensando, en milisegundos.
    pub fn pensando_desde_ms(&self) -> Option<u64> {
        self.desde.map(|d| d.elapsed().as_millis() as u64)
    }

    /// Abre el cajetin para explicar un bloque. Pregunta ya: no hay nada que
    /// escribir.
    pub fn explicar(&mut self) -> Hacer {
        self.canal = None;
        self.desde = Some(Instant::now());
        self.estado = Estado::Pensando {
            que: Pregunta::Explicar,
            fichas: 0,
            de: 0,
        };
        Hacer::Preguntar {
            que: Pregunta::Explicar,
            frase: String::new(),
        }
    }

    /// Abre el cajetin para pedir una orden: primero hay que escribir que se
    /// quiere.
    pub fn proponer(&mut self) -> Hacer {
        self.canal = None;
        self.desde = None;
        self.estado = Estado::Escribiendo(String::new());
        Hacer::Nada
    }

    /// Lo cierra.
    pub fn cerrar(&mut self) {
        self.estado = Estado::Oculto;
        self.canal = None;
        self.desde = None;
    }

    /// Lo abre diciendo que algo no se pudo hacer.
    ///
    /// Es para lo que el cajetin no puede saber solo: que no hay ningun bloque
    /// que explicar todavia, o que no se pudo arrancar el hilo.
    pub fn fallo(&mut self, dicho: impl Into<String>) {
        self.canal = None;
        self.desde = None;
        self.estado = Estado::Fallo(dicho.into());
    }

    /// Le da el canal por donde contestara el hilo del modelo.
    pub fn escuchar(&mut self, canal: Receiver<Noticia>) {
        self.canal = Some(canal);
    }

    /// Recoge lo que haya mandado el hilo del modelo, sin bloquear.
    ///
    /// **Sin bloquear es el requisito**: esto corre dentro del bucle de la
    /// ventana, que tiene que seguir repintando y leyendo la pty mientras el
    /// modelo piensa.
    pub fn atender(&mut self) {
        let Some(canal) = &self.canal else {
            return;
        };
        loop {
            match canal.try_recv() {
                Ok(Noticia::Avance { fichas, de }) => {
                    if let Estado::Pensando {
                        fichas: f, de: d, ..
                    } = &mut self.estado
                    {
                        *f = fichas;
                        *d = de;
                    }
                }
                Ok(Noticia::Contesto(r)) => {
                    self.estado = Estado::Contesto(r);
                    self.canal = None;
                    return;
                }
                Ok(Noticia::Fallo(f)) => {
                    self.estado = Estado::Fallo(f);
                    self.canal = None;
                    return;
                }
                Err(TryRecvError::Empty) => return,
                // El hilo se acabo sin decir nada: es un fallo, no un silencio.
                // Sin esto el cajetin se quedaria «pensando» para siempre.
                Err(TryRecvError::Disconnected) => {
                    if matches!(self.estado, Estado::Pensando { .. }) {
                        self.estado =
                            Estado::Fallo("el hilo del modelo se acabo sin contestar".into());
                    }
                    self.canal = None;
                    return;
                }
            }
        }
    }

    /// Una tecla, cuando el cajetin se queda las teclas.
    ///
    /// `simbolo` y `texto` son los de LunUI, los mismos que recibe
    /// [`crate::teclado::bytes_de_tecla`].
    pub fn tecla(&mut self, simbolo: Option<u32>, texto: Option<&str>) -> Hacer {
        use crate::teclado::simbolos;
        match simbolo {
            Some(simbolos::ESCAPE) => {
                self.cerrar();
                return Hacer::Nada;
            }
            Some(simbolos::RETORNO) | Some(simbolos::RETORNO_NUMERICO) => return self.aceptar(),
            Some(simbolos::RETROCESO) => {
                if let Estado::Escribiendo(frase) = &mut self.estado {
                    frase.pop();
                }
                return Hacer::Nada;
            }
            _ => {}
        }

        // Lo que escribe, solo mientras se esta escribiendo la frase: una tecla
        // sobre una respuesta no la cambia.
        if let (Estado::Escribiendo(frase), Some(t)) = (&mut self.estado, texto) {
            for c in t.chars().filter(|c| !c.is_control()) {
                frase.push(c);
            }
        }
        Hacer::Nada
    }

    /// Enter: manda la frase, o acepta la propuesta.
    ///
    /// Aceptar **escribe la orden en el indicador y nada mas**: los bytes salen
    /// de [`crate::ia::Propuesta::teclear`], que no lleva salto de linea y
    /// rechaza cualquier byte de control. Y el cajetin se cierra, para que la
    /// siguiente tecla vaya al terminal: la que ejecuta es la de Moebius.
    fn aceptar(&mut self) -> Hacer {
        match &self.estado {
            Estado::Escribiendo(frase) => {
                let frase = frase.trim().to_string();
                if frase.is_empty() {
                    return Hacer::Nada;
                }
                self.desde = Some(Instant::now());
                self.estado = Estado::Pensando {
                    que: Pregunta::Proponer,
                    fichas: 0,
                    de: 0,
                };
                Hacer::Preguntar {
                    que: Pregunta::Proponer,
                    frase,
                }
            }
            Estado::Contesto(respuesta) => {
                let propuesta = match respuesta.as_ref() {
                    Respuesta::Orden(p) => Some(p),
                    Respuesta::Explicacion { propuesta, .. } => propuesta.as_ref(),
                    Respuesta::NoPuedo { .. } => None,
                };
                match propuesta.and_then(|p| p.teclear()) {
                    Some(bytes) => {
                        self.cerrar();
                        Hacer::Teclear(bytes)
                    }
                    // Sin orden que teclear, Enter solo cierra.
                    None => {
                        self.cerrar();
                        Hacer::Nada
                    }
                }
            }
            _ => Hacer::Nada,
        }
    }

    /// Lo que el cajetin enseña, en trozos de color, una fila por linea.
    ///
    /// Los mismos trozos con los que se pinta la salida del terminal: asi el
    /// cajetin y la pantalla se pintan con el mismo codigo, y lo que se enseña
    /// se puede mirar en un test sin compositor.
    pub fn trozos(&self) -> Vec<Vec<Trozo>> {
        match &self.estado {
            Estado::Oculto => Vec::new(),
            Estado::Escribiendo(frase) => vec![
                titulo("Pedir una orden a gemma4"),
                vec![
                    tenue("> "),
                    Trozo {
                        texto: frase.clone(),
                        aspecto: Aspecto {
                            frente: tecno::TEXTO,
                            ..Aspecto::default()
                        },
                    },
                    // El cursor, que ademas dice que el cajetin tiene las
                    // teclas: sin el no se sabe donde se esta escribiendo.
                    Trozo {
                        texto: "_".into(),
                        aspecto: Aspecto {
                            frente: tecno::ACENTO,
                            ..Aspecto::default()
                        },
                    },
                ],
                vec![tenue("Enter pregunta · Esc cierra")],
            ],
            Estado::Pensando { que, fichas, de } => {
                let cual = match que {
                    Pregunta::Explicar => "Explicando el ultimo fallo",
                    Pregunta::Proponer => "Pensando la orden",
                };
                let cuanto = match (fichas, de) {
                    (0, _) => "pensando...".to_string(),
                    (f, 0) => format!("{f} fichas"),
                    (f, d) => format!("{f} de {d} fichas"),
                };
                vec![titulo(cual), vec![tenue(&cuanto)]]
            }
            Estado::Contesto(respuesta) => match respuesta.as_ref() {
                Respuesta::Explicacion {
                    causa,
                    arreglo,
                    propuesta,
                } => {
                    let mut filas = vec![titulo("Esto es lo que paso")];
                    filas.push(vec![texto(causa)]);
                    if !arreglo.trim().is_empty() {
                        filas.push(vec![texto(arreglo)]);
                    }
                    if let Some(p) = propuesta {
                        filas.extend(de_la_propuesta(p));
                    } else {
                        filas.push(vec![tenue("Esc cierra")]);
                    }
                    filas
                }
                Respuesta::Orden(p) => {
                    let mut filas = vec![titulo("gemma4 propone")];
                    filas.extend(de_la_propuesta(p));
                    filas
                }
                Respuesta::NoPuedo { dicho, .. } => vec![
                    titulo("gemma4 no puede"),
                    vec![texto(dicho)],
                    vec![tenue("Esc cierra")],
                ],
            },
            Estado::Fallo(dicho) => vec![
                titulo("No se pudo preguntar"),
                vec![Trozo {
                    texto: dicho.clone(),
                    aspecto: Aspecto {
                        frente: tecno::PELIGRO,
                        ..Aspecto::default()
                    },
                }],
                vec![tenue("Esc cierra")],
            ],
        }
    }
}

/// Las filas de una propuesta: la orden, que hace y que toca.
///
/// **El riesgo no lo dice el modelo**, lo mira [`Riesgo::de_la_orden`]: medido
/// con gemma4 de verdad, contestaba «borra datos» para un `free -h`, y un aviso
/// que salta donde no toca enseña a no mirar los avisos.
fn de_la_propuesta(p: &crate::ia::Propuesta) -> Vec<Vec<Trozo>> {
    let mut filas = Vec::new();
    filas.push(vec![
        tenue("$ "),
        Trozo {
            texto: p.orden.clone(),
            aspecto: Aspecto {
                frente: tecno::ACENTO,
                negrita: true,
                ..Aspecto::default()
            },
        },
    ]);
    if !p.que_hace.trim().is_empty() {
        filas.push(vec![texto(&p.que_hace)]);
    }

    let riesgo = Riesgo::de_la_orden(&p.orden);
    if riesgo != Riesgo::Ninguno {
        filas.push(vec![Trozo {
            texto: riesgo.dicho().to_string(),
            aspecto: Aspecto {
                frente: tecno::AVISO,
                ..Aspecto::default()
            },
        }]);
    }

    if p.sana() {
        filas.push(vec![tenue(
            "Enter la escribe en el indicador (no la ejecuta) · Esc cierra",
        )]);
    } else {
        // Una orden con bytes de control no se teclea de ninguna manera: es
        // justo lo que podria venir metido en la salida de otro programa.
        filas.push(vec![Trozo {
            texto: "esta orden no se puede escribir: lleva bytes de control".into(),
            aspecto: Aspecto {
                frente: tecno::PELIGRO,
                ..Aspecto::default()
            },
        }]);
    }
    filas
}

fn titulo(t: &str) -> Vec<Trozo> {
    vec![Trozo {
        texto: t.to_string(),
        aspecto: Aspecto {
            frente: tecno::ACENTO,
            negrita: true,
            ..Aspecto::default()
        },
    }]
}

fn texto(t: &str) -> Trozo {
    Trozo {
        texto: t.to_string(),
        aspecto: Aspecto::default(),
    }
}

fn tenue(t: &str) -> Trozo {
    Trozo {
        texto: t.to_string(),
        aspecto: Aspecto {
            frente: tecno::TEXTO_TENUE,
            ..Aspecto::default()
        },
    }
}

/// Lanza la pregunta al modelo **en otro hilo** y devuelve por donde contesta.
///
/// El hilo no toca nada del terminal: lo unico que hace es preguntar y mandar
/// [`Noticia`]s. Si nadie escucha al otro lado (el cajetin se cerro), los
/// `send` fallan y el hilo acaba solo.
pub fn preguntar_en_otro_hilo(
    cfg: helios::ollama::Config,
    que: Pregunta,
    bloque: Option<Bloque>,
    frase: String,
    directorio: Option<String>,
) -> Receiver<Noticia> {
    let (manda, recibe) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let manda: Sender<Noticia> = manda;
        let aviso = manda.clone();
        let mut avisa = move |a: helios::ollama::Avance| {
            let _ = aviso.send(Noticia::Avance {
                fichas: a.fichas,
                de: a.de,
            });
        };
        let salida = ia::preguntar_en(
            &cfg,
            que,
            bloque.as_ref(),
            &frase,
            directorio.as_deref(),
            &mut avisa,
        );
        let _ = match salida {
            Ok(r) => manda.send(Noticia::Contesto(Box::new(r))),
            Err(f) => manda.send(Noticia::Fallo(f)),
        };
    });
    recibe
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ia::Propuesta;
    use crate::pintura::texto_de;
    use crate::teclado::simbolos;

    /// Todo lo que enseña el cajetin, en texto llano.
    fn visto(c: &Cajetin) -> String {
        c.trozos()
            .iter()
            .map(|f| texto_de(f))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn propuesta(orden: &str) -> Respuesta {
        Respuesta::Orden(Propuesta {
            orden: orden.to_string(),
            que_hace: "lo que sea".into(),
            riesgo: None,
        })
    }

    #[test]
    fn uno_nuevo_no_se_ve_y_no_se_queda_las_teclas() {
        let c = Cajetin::nuevo();
        assert!(!c.se_ve());
        assert!(!c.se_queda_las_teclas());
        assert!(c.trozos().is_empty());
    }

    #[test]
    fn explicar_pregunta_ya_y_proponer_pide_la_frase_antes() {
        let mut c = Cajetin::nuevo();
        assert_eq!(
            c.explicar(),
            Hacer::Preguntar {
                que: Pregunta::Explicar,
                frase: String::new()
            }
        );
        assert!(matches!(c.estado(), Estado::Pensando { .. }));

        let mut c = Cajetin::nuevo();
        assert_eq!(
            c.proponer(),
            Hacer::Nada,
            "primero hay que escribir que se quiere"
        );
        assert!(matches!(c.estado(), Estado::Escribiendo(_)));
    }

    #[test]
    fn se_escribe_la_frase_y_enter_la_manda() {
        let mut c = Cajetin::nuevo();
        c.proponer();
        for letra in ["b", "o", "r", "r", "a", "x"] {
            assert_eq!(c.tecla(None, Some(letra)), Hacer::Nada);
        }
        assert_eq!(c.tecla(Some(simbolos::RETROCESO), None), Hacer::Nada);
        assert!(visto(&c).contains("borra"), "lo que enseña: {}", visto(&c));

        assert_eq!(
            c.tecla(Some(simbolos::RETORNO), None),
            Hacer::Preguntar {
                que: Pregunta::Proponer,
                frase: "borra".into()
            }
        );
    }

    #[test]
    fn una_frase_vacia_no_pregunta() {
        let mut c = Cajetin::nuevo();
        c.proponer();
        assert_eq!(c.tecla(Some(simbolos::RETORNO), None), Hacer::Nada);
        assert_eq!(c.tecla(None, Some("   ")), Hacer::Nada);
        assert_eq!(
            c.tecla(Some(simbolos::RETORNO), None),
            Hacer::Nada,
            "ni con espacios: preguntar cuesta veinte segundos"
        );
    }

    #[test]
    fn escape_lo_cierra_desde_cualquier_sitio() {
        for preparar in [
            (|c: &mut Cajetin| {
                c.proponer();
            }) as fn(&mut Cajetin),
            |c: &mut Cajetin| {
                c.explicar();
            },
            |c: &mut Cajetin| {
                c.estado = Estado::Contesto(Box::new(propuesta("ls")));
            },
            |c: &mut Cajetin| {
                c.estado = Estado::Fallo("lo que sea".into());
            },
        ] {
            let mut c = Cajetin::nuevo();
            preparar(&mut c);
            assert!(c.se_ve());
            c.tecla(Some(simbolos::ESCAPE), None);
            assert!(!c.se_ve());
        }
    }

    #[test]
    fn aceptar_una_propuesta_escribe_la_orden_sin_salto_de_linea() {
        let mut c = Cajetin::nuevo();
        c.estado = Estado::Contesto(Box::new(propuesta("rm /tmp/x.tmp")));
        let hecho = c.tecla(Some(simbolos::RETORNO), None);
        let Hacer::Teclear(bytes) = hecho else {
            panic!("tendria que teclear la orden, y dijo {hecho:?}");
        };
        assert_eq!(bytes, b"rm /tmp/x.tmp".to_vec());
        assert!(
            !bytes.contains(&b'\n') && !bytes.contains(&b'\r'),
            "quien la ejecuta es el Enter de Moebius, no esto"
        );
        assert!(!c.se_ve(), "y el cajetin suelta las teclas");
    }

    #[test]
    fn una_orden_con_bytes_de_control_no_se_teclea_y_se_dice() {
        let mut c = Cajetin::nuevo();
        c.estado = Estado::Contesto(Box::new(propuesta("ls\nrm -rf /")));
        assert!(
            visto(&c).contains("bytes de control"),
            "lo que enseña: {}",
            visto(&c)
        );
        assert_eq!(
            c.tecla(Some(simbolos::RETORNO), None),
            Hacer::Nada,
            "aceptar una orden con un salto dentro seria ejecutarla"
        );
    }

    #[test]
    fn el_riesgo_lo_mira_el_codigo_y_sale_en_el_cajetin() {
        let mut c = Cajetin::nuevo();
        c.estado = Estado::Contesto(Box::new(propuesta("rm -rf /tmp/x")));
        let ensena = visto(&c);
        assert!(
            ensena.contains(Riesgo::BorraDatos.dicho()),
            "lo que enseña: {ensena}"
        );

        // Y uno que no toca nada no lleva aviso: un aviso que salta donde no
        // toca enseña a no mirar los avisos.
        let mut c = Cajetin::nuevo();
        c.estado = Estado::Contesto(Box::new(propuesta("free -h")));
        assert!(!visto(&c).contains(Riesgo::BorraDatos.dicho()));
    }

    #[test]
    fn el_avance_del_modelo_se_enseña_mientras_piensa() {
        let mut c = Cajetin::nuevo();
        c.explicar();
        let (manda, recibe) = std::sync::mpsc::channel();
        c.escuchar(recibe);
        assert!(visto(&c).contains("pensando"), "{}", visto(&c));

        manda
            .send(Noticia::Avance {
                fichas: 40,
                de: 120,
            })
            .expect("el cajetin escucha");
        c.atender();
        assert!(visto(&c).contains("40 de 120"), "{}", visto(&c));
        assert!(c.pensando_desde_ms().is_some());

        manda
            .send(Noticia::Contesto(Box::new(propuesta("ls"))))
            .expect("sigue escuchando");
        c.atender();
        assert!(matches!(c.estado(), Estado::Contesto(_)));
        assert!(visto(&c).contains("ls"));
    }

    #[test]
    fn un_hilo_que_muere_sin_contestar_es_un_fallo_y_no_un_silencio() {
        let mut c = Cajetin::nuevo();
        c.explicar();
        let (manda, recibe) = std::sync::mpsc::channel::<Noticia>();
        c.escuchar(recibe);
        drop(manda);
        c.atender();
        assert!(
            matches!(c.estado(), Estado::Fallo(_)),
            "sin esto el cajetin se queda «pensando» para siempre: {:?}",
            c.estado()
        );
    }

    #[test]
    fn atender_no_bloquea_cuando_no_hay_nada() {
        let mut c = Cajetin::nuevo();
        c.explicar();
        let (manda, recibe) = std::sync::mpsc::channel::<Noticia>();
        c.escuchar(recibe);
        let empezo = Instant::now();
        for _ in 0..1000 {
            c.atender();
        }
        assert!(
            empezo.elapsed() < std::time::Duration::from_secs(1),
            "esto corre dentro del bucle de la ventana"
        );
        assert!(matches!(c.estado(), Estado::Pensando { .. }));
        drop(manda);
    }

    #[test]
    fn una_tecla_sobre_una_respuesta_no_la_cambia() {
        let mut c = Cajetin::nuevo();
        c.estado = Estado::Contesto(Box::new(propuesta("ls")));
        let antes = visto(&c);
        c.tecla(None, Some("x"));
        assert_eq!(visto(&c), antes);
    }
}
