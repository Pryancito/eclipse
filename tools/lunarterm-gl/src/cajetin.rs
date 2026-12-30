//! El **cajetin de la IA** dentro de la ventana del terminal.
//!
//! `Ctrl+Shift+E` explica el ultimo bloque que fallo y `Ctrl+Shift+P` pide una
//! orden para lo que se escriba. Lo que vuelve **se enseña, no se ejecuta**: una
//! propuesta se acepta con Enter y lo unico que hace es **escribir la orden en
//! el indicador**, sin salto de linea. La ejecuta el Enter de Moebius, cuando la
//! ha leido. Esa regla es de [`crate::ia::Propuesta`] y aqui no se afloja.
//!
//! **`Ctrl+Shift` y no `Ctrl` a secas**: `Ctrl+E` y `Ctrl+P` ya significan algo
//! en readline, y quitarselos a un programa de dentro seria romperlo.
//!
//! ## Por que el modelo va en otro hilo
//!
//! **Una pregunta a gemma4 cuesta del orden de quince o veinte segundos**, y el
//! bucle de la ventana tiene que seguir repintando y leyendo la pty mientras
//! tanto. Preguntar desde ahi deja el terminal congelado, y lo que parece eso es
//! una ventana colgada. Asi que la pregunta se va a un hilo y lo que vuelve son
//! [`Noticia`]s por un canal que [`Cajetin::atender`] recoge **sin bloquear**.
//!
//! ## Que hay aqui y que no
//!
//! Aqui esta el **estado** y las lineas que enseña, que se prueban sin
//! compositor y sin modelo. Pintarlas es de `display`, que las escribe con el
//! mismo `draw_string` con el que Alacritty pinta su barra de busqueda. Este es
//! el fichero hermano de `tools/lunarterm/src/cajetin.rs`: mismo estado y
//! mismas reglas, con la mitad que dibuja cambiada, porque aqui no hay FerroUI.

use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::time::Instant;

use lunacolor::Rgb;

use crate::eclipse::paleta;

use crate::bloques::Bloque;
use crate::ia::{self, Pregunta, Propuesta, Respuesta, Riesgo};

/// Lo que el hilo del modelo manda de vuelta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Noticia {
    /// Va por ahi: fichas hechas y de cuantas se espera.
    Avance { fichas: u32, de: u32 },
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
    Pensando { que: Pregunta, fichas: u32, de: u32 },
    /// Lo que contesto.
    Contesto(Box<Respuesta>),
    /// Lo que salio mal.
    Fallo(String),
}

/// Lo que el cajetin le pide al programa, que el no puede hacer solo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hacer {
    /// Nada.
    Nada,
    /// Preguntar al modelo esto, en otro hilo.
    Preguntar { que: Pregunta, frase: String },
    /// **Escribir estos bytes en la pty**, que es lo unico que hace aceptar una
    /// propuesta: dejar la orden en el indicador. Nunca lleva salto de linea.
    Teclear(Vec<u8>),
}

/// Una tecla, ya traducida a lo poco que el cajetin entiende.
///
/// El cajetin no sabe de winit a proposito: asi se prueba entero sin ventana, y
/// quien traduce es `input`, que es quien ya tiene el teclado delante.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pulsacion {
    /// Cierra.
    Escape,
    /// Manda la frase, o acepta la propuesta.
    Entrar,
    /// Borra la ultima letra de la frase.
    Retroceso,
    /// Lo que escribe.
    Texto(String),
}

/// Una linea de lo que el cajetin enseña.
///
/// Un color por linea y no por trozo: `Renderer::draw_string` pinta una cadena
/// con un frente y un fondo, asi que partir una linea en colores seria partirla
/// en varias llamadas y cuadrar columnas a mano. Lo que se gana con eso no vale
/// lo que cuesta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Linea {
    pub texto: String,
    pub frente: Rgb,
    pub negrita: bool,
}

impl Linea {
    fn de(texto: impl Into<String>, frente: Rgb) -> Self {
        Self { texto: texto.into(), frente, negrita: false }
    }

    fn titulo(texto: impl Into<String>) -> Self {
        Self { texto: texto.into(), frente: paleta().acento, negrita: true }
    }

    fn llana(texto: impl Into<String>) -> Self {
        Self::de(texto, paleta().texto)
    }

    fn tenue(texto: impl Into<String>) -> Self {
        Self::de(texto, paleta().texto_tenue)
    }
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

    /// Cuanto lleva pensando, en milisegundos.
    pub fn pensando_desde_ms(&self) -> Option<u64> {
        self.desde.map(|d| d.elapsed().as_millis() as u64)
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

    /// Abre el cajetin para explicar un bloque. Pregunta ya: no hay nada que
    /// escribir.
    pub fn explicar(&mut self) -> Hacer {
        self.canal = None;
        self.desde = Some(Instant::now());
        self.estado = Estado::Pensando { que: Pregunta::Explicar, fichas: 0, de: 0 };
        Hacer::Preguntar { que: Pregunta::Explicar, frase: String::new() }
    }

    /// Abre el cajetin para pedir una orden: primero hay que escribir que se
    /// quiere.
    pub fn proponer(&mut self) -> Hacer {
        self.canal = None;
        self.desde = None;
        self.estado = Estado::Escribiendo(String::new());
        Hacer::Nada
    }

    /// **Pregunta ya una frase que viene de fuera**, sin pasar por el estado
    /// de escribir.
    ///
    /// Es por donde entra lo que se escribe en el cajetin fijo de debajo del
    /// indicador (`crate::barra_ia`): ahi la frase ya esta escrita, y lo que
    /// hace falta del cajetin es lo que sabe hacer con la respuesta.
    pub fn preguntar(&mut self, frase: impl Into<String>) -> Hacer {
        let frase = frase.into().trim().to_string();
        if frase.is_empty() {
            return Hacer::Nada;
        }
        self.canal = None;
        self.desde = Some(Instant::now());
        self.estado = Estado::Pensando { que: Pregunta::Proponer, fichas: 0, de: 0 };
        Hacer::Preguntar { que: Pregunta::Proponer, frase }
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

    /// Recoge lo que haya mandado el hilo del modelo, **sin bloquear**.
    pub fn atender(&mut self) {
        let Some(canal) = &self.canal else {
            return;
        };
        loop {
            match canal.try_recv() {
                Ok(Noticia::Avance { fichas, de }) => {
                    if let Estado::Pensando { fichas: f, de: d, .. } = &mut self.estado {
                        *f = fichas;
                        *d = de;
                    }
                },
                Ok(Noticia::Contesto(r)) => {
                    self.estado = Estado::Contesto(r);
                    self.canal = None;
                    return;
                },
                Ok(Noticia::Fallo(f)) => {
                    self.estado = Estado::Fallo(f);
                    self.canal = None;
                    return;
                },
                Err(TryRecvError::Empty) => return,
                // El hilo se acabo sin decir nada: **es un fallo, no un
                // silencio**. Sin esto el cajetin se queda «pensando» para
                // siempre.
                Err(TryRecvError::Disconnected) => {
                    if matches!(self.estado, Estado::Pensando { .. }) {
                        self.estado =
                            Estado::Fallo("el hilo del modelo se acabo sin contestar".into());
                    }
                    self.canal = None;
                    return;
                },
            }
        }
    }

    /// Una tecla, cuando el cajetin se queda las teclas.
    pub fn tecla(&mut self, pulsacion: &Pulsacion) -> Hacer {
        match pulsacion {
            Pulsacion::Escape => {
                self.cerrar();
                Hacer::Nada
            },
            Pulsacion::Entrar => self.aceptar(),
            Pulsacion::Retroceso => {
                if let Estado::Escribiendo(frase) = &mut self.estado {
                    frase.pop();
                }
                Hacer::Nada
            },
            // Lo que escribe, **solo mientras se escribe la frase**: una tecla
            // sobre una respuesta no la cambia.
            Pulsacion::Texto(t) => {
                if let Estado::Escribiendo(frase) = &mut self.estado {
                    for c in t.chars().filter(|c| !c.is_control()) {
                        frase.push(c);
                    }
                }
                Hacer::Nada
            },
        }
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
                self.estado = Estado::Pensando { que: Pregunta::Proponer, fichas: 0, de: 0 };
                Hacer::Preguntar { que: Pregunta::Proponer, frase }
            },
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
                    },
                    // Sin orden que teclear, Enter solo cierra.
                    None => {
                        self.cerrar();
                        Hacer::Nada
                    },
                }
            },
            _ => Hacer::Nada,
        }
    }

    /// Lo que el cajetin enseña, una entrada por linea.
    pub fn lineas(&self) -> Vec<Linea> {
        match &self.estado {
            Estado::Oculto => Vec::new(),
            Estado::Escribiendo(frase) => vec![
                Linea::titulo("Pedir una orden a gemma4"),
                // El guion bajo del final es el cursor, y ademas dice que el
                // cajetin tiene las teclas: sin el no se sabe donde se escribe.
                Linea::llana(format!("> {frase}_")),
                Linea::tenue("Enter pregunta · Esc cierra"),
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
                vec![Linea::titulo(cual), Linea::tenue(cuanto)]
            },
            Estado::Contesto(respuesta) => match respuesta.as_ref() {
                Respuesta::Explicacion { causa, arreglo, propuesta } => {
                    let mut lineas = vec![Linea::titulo("Esto es lo que paso")];
                    lineas.push(Linea::llana(causa));
                    if !arreglo.trim().is_empty() {
                        lineas.push(Linea::llana(arreglo));
                    }
                    match propuesta {
                        Some(p) => lineas.extend(de_la_propuesta(p)),
                        None => lineas.push(Linea::tenue("Esc cierra")),
                    }
                    lineas
                },
                Respuesta::Orden(p) => {
                    let mut lineas = vec![Linea::titulo("gemma4 propone")];
                    lineas.extend(de_la_propuesta(p));
                    lineas
                },
                Respuesta::NoPuedo { dicho, .. } => vec![
                    Linea::titulo("gemma4 no puede"),
                    Linea::llana(dicho),
                    Linea::tenue("Esc cierra"),
                ],
            },
            Estado::Fallo(dicho) => vec![
                Linea::titulo("No se pudo preguntar"),
                Linea::de(dicho, paleta().peligro),
                Linea::tenue("Esc cierra"),
            ],
        }
    }
}

/// Las lineas de una propuesta: la orden, que hace y que toca.
///
/// **El riesgo no lo dice el modelo**, lo mira [`Riesgo::de_la_orden`]: medido
/// con gemma4 de verdad, contestaba «borra datos» para un `free -h`, y un aviso
/// que salta donde no toca enseña a no mirar los avisos.
fn de_la_propuesta(p: &Propuesta) -> Vec<Linea> {
    let mut lineas =
        vec![Linea { texto: format!("$ {}", p.orden), frente: paleta().acento, negrita: true }];
    if !p.que_hace.trim().is_empty() {
        lineas.push(Linea::llana(&p.que_hace));
    }

    let riesgo = Riesgo::de_la_orden(&p.orden);
    if riesgo != Riesgo::Ninguno {
        lineas.push(Linea::de(riesgo.dicho(), paleta().aviso));
    }

    if p.sana() {
        lineas.push(Linea::tenue("Enter la escribe en el indicador (no la ejecuta) · Esc cierra"));
    } else {
        // Una orden con bytes de control no se teclea de ninguna manera: es
        // justo lo que podria venir metido en la salida de otro programa.
        lineas.push(Linea::de(
            "esta orden no se puede escribir: lleva bytes de control",
            paleta().peligro,
        ));
    }
    lineas
}

/// Lanza la pregunta al modelo **en otro hilo** y devuelve por donde contesta.
///
/// El hilo no toca nada del terminal: lo unico que hace es preguntar y mandar
/// [`Noticia`]s. Si nadie escucha al otro lado (el cajetin se cerro), los `send`
/// fallan y el hilo acaba solo.
pub fn preguntar_en_otro_hilo(
    cfg: helios::ollama::Config,
    que: Pregunta,
    bloque: Option<Bloque>,
    frase: String,
    directorio: Option<String>,
    despertar: impl Fn() + Send + Clone + 'static,
) -> Receiver<Noticia> {
    let (manda, recibe) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let manda: Sender<Noticia> = manda;
        let aviso = manda.clone();
        let despierta = despertar.clone();
        let mut avisa = move |a: helios::ollama::Avance| {
            let _ = aviso.send(Noticia::Avance { fichas: a.fichas, de: a.de });
            // **Mandar la noticia no basta**: el bucle de la ventana duerme
            // esperando al compositor, y lo que llega por un canal no lo
            // despierta. Sin este aviso, lo que conteste el modelo no se ve
            // hasta que algo mas mueva la ventana.
            despierta();
        };
        let salida =
            ia::preguntar_en(&cfg, que, bloque.as_ref(), &frase, directorio.as_deref(), &mut avisa);
        let _ = match salida {
            Ok(r) => manda.send(Noticia::Contesto(Box::new(r))),
            Err(f) => manda.send(Noticia::Fallo(f)),
        };
        despertar();
    });
    recibe
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Todo lo que enseña el cajetin, en texto llano.
    fn visto(c: &Cajetin) -> String {
        c.lineas().into_iter().map(|l| l.texto).collect::<Vec<_>>().join("\n")
    }

    fn propuesta(orden: &str) -> Respuesta {
        Respuesta::Orden(Propuesta {
            orden: orden.to_string(),
            que_hace: "lo que sea".into(),
            riesgo: None,
        })
    }

    fn escribir(c: &mut Cajetin, frase: &str) {
        for letra in frase.chars() {
            assert_eq!(c.tecla(&Pulsacion::Texto(letra.to_string())), Hacer::Nada);
        }
    }

    #[test]
    fn uno_nuevo_no_se_ve_y_no_se_queda_las_teclas() {
        let c = Cajetin::nuevo();
        assert!(!c.se_ve());
        assert!(!c.se_queda_las_teclas());
        assert!(c.lineas().is_empty());
    }

    #[test]
    fn explicar_pregunta_ya_y_proponer_pide_la_frase_antes() {
        let mut c = Cajetin::nuevo();
        assert_eq!(c.explicar(), Hacer::Preguntar {
            que: Pregunta::Explicar,
            frase: String::new()
        });
        assert!(matches!(c.estado(), Estado::Pensando { .. }));

        let mut c = Cajetin::nuevo();
        assert_eq!(c.proponer(), Hacer::Nada);
        assert!(matches!(c.estado(), Estado::Escribiendo(_)));
    }

    #[test]
    fn se_escribe_la_frase_y_enter_la_manda() {
        let mut c = Cajetin::nuevo();
        c.proponer();
        escribir(&mut c, "borra los .tmpX");
        assert_eq!(c.tecla(&Pulsacion::Retroceso), Hacer::Nada);
        assert!(visto(&c).contains("borra los .tmp"), "lo que enseña: {}", visto(&c));
        assert_eq!(c.tecla(&Pulsacion::Entrar), Hacer::Preguntar {
            que: Pregunta::Proponer,
            frase: "borra los .tmp".into()
        });
        assert!(matches!(c.estado(), Estado::Pensando { .. }));
    }

    #[test]
    fn una_frase_vacia_no_pregunta() {
        let mut c = Cajetin::nuevo();
        c.proponer();
        assert_eq!(c.tecla(&Pulsacion::Entrar), Hacer::Nada);
        escribir(&mut c, "   ");
        assert_eq!(c.tecla(&Pulsacion::Entrar), Hacer::Nada, "espacios tampoco");
        assert!(matches!(c.estado(), Estado::Escribiendo(_)), "y sigue abierto");
    }

    #[test]
    fn escape_lo_cierra_desde_cualquier_sitio() {
        for preparar in [
            Box::new(|c: &mut Cajetin| {
                c.proponer();
            }) as Box<dyn Fn(&mut Cajetin)>,
            Box::new(|c: &mut Cajetin| {
                c.explicar();
            }),
            Box::new(|c: &mut Cajetin| c.fallo("lo que sea")),
            Box::new(|c: &mut Cajetin| {
                c.explicar();
                let (manda, recibe) = std::sync::mpsc::channel();
                c.escuchar(recibe);
                manda.send(Noticia::Contesto(Box::new(propuesta("ls")))).unwrap();
                c.atender();
            }),
        ] {
            let mut c = Cajetin::nuevo();
            preparar(&mut c);
            assert!(c.se_ve());
            assert_eq!(c.tecla(&Pulsacion::Escape), Hacer::Nada);
            assert!(!c.se_ve());
        }
    }

    #[test]
    fn aceptar_una_propuesta_escribe_la_orden_sin_salto_de_linea() {
        let mut c = Cajetin::nuevo();
        c.explicar();
        let (manda, recibe) = std::sync::mpsc::channel();
        c.escuchar(recibe);
        manda.send(Noticia::Contesto(Box::new(propuesta("rm /tmp/x.tmp")))).unwrap();
        c.atender();

        let Hacer::Teclear(bytes) = c.tecla(&Pulsacion::Entrar) else {
            panic!("aceptar escribe la orden; estado: {:?}", c.estado());
        };
        assert_eq!(bytes, b"rm /tmp/x.tmp".to_vec());
        assert!(
            !bytes.contains(&b'\n') && !bytes.contains(&b'\r'),
            "**sin salto de linea**: la ejecuta el Enter de Moebius, no esto"
        );
        assert!(!c.se_ve(), "y el cajetin suelta las teclas");
    }

    #[test]
    fn una_orden_con_bytes_de_control_no_se_teclea_y_se_dice() {
        let mut c = Cajetin::nuevo();
        c.explicar();
        let (manda, recibe) = std::sync::mpsc::channel();
        c.escuchar(recibe);
        manda.send(Noticia::Contesto(Box::new(propuesta("rm x\nreboot")))).unwrap();
        c.atender();
        assert!(visto(&c).contains("bytes de control"), "lo que enseña: {}", visto(&c));
        assert_eq!(c.tecla(&Pulsacion::Entrar), Hacer::Nada, "y Enter no escribe nada");
    }

    #[test]
    fn el_riesgo_lo_mira_el_codigo_y_sale_en_el_cajetin() {
        let mut c = Cajetin::nuevo();
        c.explicar();
        let (manda, recibe) = std::sync::mpsc::channel();
        c.escuchar(recibe);
        manda.send(Noticia::Contesto(Box::new(propuesta("rm -rf /tmp/x")))).unwrap();
        c.atender();
        assert!(
            visto(&c).contains(Riesgo::BorraDatos.dicho()),
            "el aviso lo pone `Riesgo::de_la_orden`, no el modelo: {}",
            visto(&c)
        );

        let mut c = Cajetin::nuevo();
        c.explicar();
        let (manda, recibe) = std::sync::mpsc::channel();
        c.escuchar(recibe);
        manda.send(Noticia::Contesto(Box::new(propuesta("free -h")))).unwrap();
        c.atender();
        assert!(
            !visto(&c).contains(Riesgo::BorraDatos.dicho()),
            "y no salta donde no toca: {}",
            visto(&c)
        );
    }

    #[test]
    fn el_avance_del_modelo_se_enseña_mientras_piensa() {
        let mut c = Cajetin::nuevo();
        c.explicar();
        let (manda, recibe) = std::sync::mpsc::channel();
        c.escuchar(recibe);
        assert!(visto(&c).contains("pensando"), "{}", visto(&c));

        manda.send(Noticia::Avance { fichas: 40, de: 120 }).unwrap();
        c.atender();
        assert!(visto(&c).contains("40 de 120"), "{}", visto(&c));
        assert!(c.pensando_desde_ms().is_some());

        manda.send(Noticia::Contesto(Box::new(propuesta("ls")))).unwrap();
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
            "sin esto se queda «pensando» para siempre: {:?}",
            c.estado()
        );
    }

    #[test]
    fn atender_no_bloquea_cuando_no_hay_nada() {
        let mut c = Cajetin::nuevo();
        c.explicar();
        let (_manda, recibe) = std::sync::mpsc::channel::<Noticia>();
        c.escuchar(recibe);
        let empezo = Instant::now();
        for _ in 0..1000 {
            c.atender();
        }
        assert!(
            empezo.elapsed() < std::time::Duration::from_millis(500),
            "mil vueltas de `atender` no pueden costar medio segundo: el bucle de la ventana da \
             una vuelta cada pocos milisegundos"
        );
        assert!(matches!(c.estado(), Estado::Pensando { .. }));
    }

    #[test]
    fn una_tecla_sobre_una_respuesta_no_la_cambia() {
        let mut c = Cajetin::nuevo();
        c.explicar();
        let (manda, recibe) = std::sync::mpsc::channel();
        c.escuchar(recibe);
        manda.send(Noticia::Contesto(Box::new(propuesta("ls")))).unwrap();
        c.atender();
        let antes = visto(&c);
        escribir(&mut c, "hola");
        assert_eq!(visto(&c), antes);
    }
}
