//! La **ventana** de LunarTerm: el terminal en pantalla.
//!
//! Junta las dos mitades que hasta ahora corrian por separado: el motor (la
//! rejilla y la pty, con las marcas y los bloques) y LunUI (la ventana
//! `xdg-shell`, el tema y las letras). Lo que sale es lo que Moebius pidio:
//! un terminal donde **cada orden es un bloque**, que se puede plegar, y con
//! el marco del escritorio como cualquier otra ventana.
//!
//! ## El bucle, y por que no es el de LunUI
//!
//! Una ventana de LunUI se atiende con `VentanaMontada::atender`, que bombea la
//! cola, reparte el raton **y reparte las teclas a FerroUI**. Un terminal no
//! puede usar eso: sus teclas no van a un control, van **a la pty**. Asi que el
//! bucle de aqui es el de LunUI con la tecla desviada:
//!
//! 1. bombear la cola de Wayland;
//! 2. repartir el raton a FerroUI (los clics son suyos: plegar un bloque);
//! 3. las teclas, **a la pty**, traducidas por [`crate::teclado`];
//! 4. leer lo que la pty haya escrito y digerirlo;
//! 5. dejar trabajar a FerroUI y entregar el fotograma.
//!
//! Que ese reparto sea del programa y no del techo es justo por lo que el trait
//! `lunui::techo::Concha` tiene tres metodos y no seis.
//!
//! ## Lo que la pantalla enseña
//!
//! Por ahora, el texto: un `TextBlock` con las filas que diga
//! [`crate::vista`], o sea la rejilla tal cual, con **una linea de resumen**
//! donde haya un bloque plegado. La familia por defecto de LunUI ya es
//! `DejaVu Sans Mono`, asi que las columnas cuadran sin pedir nada. Los
//! colores de la salida (los `ESC [ 3 1 m` que pinta `ls`) todavia no se
//! pintan: eso es pintar la rejilla celda a celda, y va en su tanda.

use std::time::Duration;

// La pila de FerroUI se nombra **por LunUI**, que la re-exporta: un `lunar*`
// depende de `lunui` y de nadie mas, para que subir FerroUI de version sea un
// solo sitio en todo el escritorio.
use lunui::base::threading::Dispatcher;
use lunui::base::{ferro_class, ferro_impl_classes, instantiate, FerroObjectImpl, Ref};
use lunui::controls::{Application, ApplicationImpl, Control, NewApplication, TextBlock};
use lunui::plataforma::Tecla;
use lunui::sistema::{ConstructorDeLunUI, Opciones, VentanaMontada};

use crate::motor::{Ajustes, Motor};
use crate::teclado;
use crate::vista::{Fila, Vista};

/// La aplicacion de LunarTerm: la de FerroUI vestida con el tema de Eclipse.
///
/// Es la misma que montan los demas `lunar*`, y por eso no tiene nada dentro:
/// lo unico que hace un programa aqui es decir que se viste con la paleta.
#[repr(C)]
pub struct AppDelTerminal {
    base: Application,
}

ferro_class!(AppDelTerminal: Application);
ferro_impl_classes!(AppDelTerminal: FerroObjectImpl);

impl NewApplication for AppDelTerminal {
    fn new_application() -> Ref<Self> {
        let app = instantiate(Self {
            base: Application::construct(),
        });
        lunui::vestir(&app.clone().upcast::<Application>(), &lunui::tecno::PALETA);
        app
    }
}

impl ApplicationImpl for AppDelTerminal {}

/// Lo que puede salir mal al abrir el terminal.
#[derive(Debug)]
pub enum Fallo {
    /// La ventana: no hay compositor, falta un protocolo, no contesto.
    Ventana(lunui::plataforma::Error),
    /// La pty o el interprete.
    Pty(std::io::Error),
}

impl std::fmt::Display for Fallo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fallo::Ventana(e) => write!(f, "la ventana: {e}"),
            Fallo::Pty(e) => write!(f, "la pty: {e}"),
        }
    }
}

impl std::error::Error for Fallo {}

impl From<lunui::plataforma::Error> for Fallo {
    fn from(e: lunui::plataforma::Error) -> Self {
        Fallo::Ventana(e)
    }
}

impl From<std::io::Error> for Fallo {
    fn from(e: std::io::Error) -> Self {
        Fallo::Pty(e)
    }
}

/// Por que ha acabado una vuelta del bucle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Vuelta {
    /// Sigue: la ventana esta abierta y el interprete vivo.
    Sigue,
    /// El compositor pidio cerrar la ventana (la cruz, o `Alt+F4`).
    Cerraron,
    /// El interprete de dentro se acabo (`exit`, o se murio).
    Acabo,
}

/// El terminal con su ventana.
pub struct Terminal {
    montada: VentanaMontada,
    motor: Motor,
    vista: Vista,
    texto: Ref<TextBlock>,
    /// Lo ultimo que se puso en la pantalla, para no repintar lo mismo. Sin
    /// esto cada vuelta del bucle marca el arbol como sucio y el hilo de
    /// render pinta 60 veces por segundo una pantalla que no ha cambiado.
    ultimo: String,
}

impl Terminal {
    /// Arranca la aplicacion de LunUI **en este hilo**, que pasa a ser el de la
    /// interfaz.
    ///
    /// Hay que llamarlo antes de [`Terminal::abrir`] y una sola vez por
    /// proceso: una aplicacion y una plataforma de FerroUI son del proceso, y
    /// ademas **FerroUI vive en el hilo que lo arranca** (aviso del hilo de
    /// Helios), asi que el bucle tiene que correr aqui mismo.
    pub fn arrancar_la_aplicacion() {
        lunui::constructor::<AppDelTerminal>()
            .use_lunar(Opciones::default())
            .setup_without_starting();
    }

    /// Abre la ventana y el interprete dentro de ella.
    pub fn abrir(titulo: &str, ajustes: Ajustes) -> Result<Terminal, Fallo> {
        let tamano = ajustes.tamano;
        let motor = Motor::arrancar(ajustes)?;

        // La medida de la ventana sale de la rejilla que se pidio, a ojo de
        // lo que mide una letra de DejaVu Sans Mono a 14 puntos. Es una
        // peticion: el compositor puede dar otra, y uno de mosaico la da
        // siempre, asi que **nada de aqui depende de que la respeten**.
        let ancho = (tamano.columnas as u32 * 9).max(320);
        let alto = (tamano.filas as u32 * 18).max(200);
        let montada = lunui::sistema::montar_ventana_con(
            titulo,
            // El `app_id` es por donde el compositor empareja la ventana con su
            // `.desktop`: el nombre del fichero sin la extension.
            "lunarterm",
            ancho,
            alto,
            lunui::ventana::Marco::DelServidor,
        )?;

        let texto = TextBlock::new();
        montada
            .raiz
            .set_content(Some(Control::boxed(texto.clone().upcast::<Control>())));

        Ok(Terminal {
            montada,
            motor,
            vista: Vista::nueva(),
            texto,
            ultimo: String::new(),
        })
    }

    /// La ventana, para lo que solo tiene una ventana: el titulo, el marco, si
    /// esta activa.
    pub fn montada(&self) -> &VentanaMontada {
        &self.montada
    }

    /// El motor, para mirar los bloques desde fuera (un test, sin ir mas
    /// lejos).
    pub fn motor(&self) -> &Motor {
        &self.motor
    }

    /// Los bloques plegados.
    pub fn vista(&mut self) -> &mut Vista {
        &mut self.vista
    }

    /// Una vuelta del bucle. Ver el orden en el encabezado del modulo: pintar
    /// es lo ultimo, y repartir va fuera de la cola de Wayland.
    pub fn vuelta(&mut self) -> Result<Vuelta, Fallo> {
        self.montada.ventana().borrow_mut().bombear(false)?;
        if self.montada.cerrada() {
            return Ok(Vuelta::Cerraron);
        }

        let punteros = self.montada.ventana().borrow_mut().eventos_del_puntero();
        self.montada.techo().repartir_entrada(&punteros);

        // Las teclas NO van a FerroUI: van a la pty.
        let teclas = self.montada.ventana().borrow_mut().eventos_de_teclas();
        self.teclear(&teclas)?;

        // Y lo que la pty haya escrito, a la rejilla. `bombear` no bloquea: si
        // no hay nada, vuelve con cero.
        self.motor.bombear()?;
        if self.motor.terminado() {
            return Ok(Vuelta::Acabo);
        }

        self.refrescar();
        Dispatcher::ui_thread().run_jobs(None);
        self.montada.presentar()?;
        Ok(Vuelta::Sigue)
    }

    /// Manda a la pty lo que se haya tecleado.
    ///
    /// Solo las pulsaciones: la suelta de una tecla no se manda nunca por una
    /// pty, porque el protocolo del terminal son bytes y no teclas, y mandar
    /// algo al soltar escribiria cada letra dos veces.
    fn teclear(&mut self, teclas: &[Tecla]) -> Result<(), Fallo> {
        // El modo se pregunta **por cada tanda de teclas**, no al arrancar: lo
        // enciende y lo apaga el programa que corre dentro.
        let modo = self.motor.modo_de_cursor();
        for tecla in teclas {
            let Tecla::Pulsa {
                simbolo,
                texto,
                modificadores,
                ..
            } = tecla
            else {
                continue;
            };
            let bytes = teclado::bytes_de_tecla(
                simbolo.map(|s| s.0),
                texto.as_deref(),
                *modificadores,
                modo,
            );
            if let Some(bytes) = bytes {
                self.motor.escribir(&bytes)?;
            }
        }
        Ok(())
    }

    /// Pone en la pantalla lo que diga la vista, si ha cambiado.
    fn refrescar(&mut self) {
        let nuevo = self.pintado();
        if nuevo == self.ultimo {
            return;
        }
        self.texto.set_text(Some(&nuevo));
        self.ultimo = nuevo;
    }

    /// El texto de la pantalla: las filas de la rejilla, con una linea de
    /// resumen donde haya un bloque plegado.
    pub fn pintado(&self) -> String {
        let (desde, hasta) = self.motor.rango_visible();
        let filas = self.vista.filas(self.motor.registro(), desde, hasta);
        let mut lineas = Vec::with_capacity(filas.len());
        for fila in filas {
            match fila {
                Fila::Rejilla(f) => lineas.push(self.motor.texto_de(f).unwrap_or_default()),
                Fila::Resumen(r) => lineas.push(r.linea()),
            }
        }
        // Las filas vacias del final no se pintan: una pantalla de 24 filas con
        // dos de texto no tiene que empujar la ventana con 22 lineas en blanco.
        while lineas.last().is_some_and(|l| l.trim().is_empty()) {
            lineas.pop();
        }
        lineas.join("\n")
    }

    /// Lo que el control de texto **enseña ahora mismo**, que no es lo mismo
    /// que [`Terminal::pintado`]: aquello es lo que tocaria enseñar y esto es
    /// lo que se le ha dado a FerroUI. Entre los dos esta `refrescar`, y es
    /// ahi donde un terminal se queda con una pantalla vieja.
    pub fn en_pantalla(&self) -> Option<String> {
        self.texto.text().map(|t| t.to_string())
    }

    /// El bucle, hasta que cierren la ventana o se acabe el interprete.
    ///
    /// La espera entre vueltas es corta y fija a proposito: quien decide
    /// cuando se pinta es el reloj de dibujo de LunUI, que va por su cuenta en
    /// el hilo de render; esto solo mira la pty y la cola de Wayland. Dormir
    /// aqui es lo que hace que un terminal parado no se coma una CPU.
    pub fn correr(&mut self) -> Result<Vuelta, Fallo> {
        loop {
            match self.vuelta()? {
                Vuelta::Sigue => std::thread::sleep(Duration::from_millis(8)),
                otra => return Ok(otra),
            }
        }
    }
}
