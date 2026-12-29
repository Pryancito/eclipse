//! El panel anclado: la superficie de Wayland sobre la que pinta un `lunar*`.
//!
//! Esto es lo que `ferroui-wayland` **no** puede darnos. Su plataforma habla
//! `xdg-shell`, que son ventanas y menus, y una barra de escritorio no es una
//! ventana: es una superficie de **`wlr-layer-shell`**, anclada a un borde de
//! la pantalla, con su zona exclusiva, y el compositor le reserva ese sitio y
//! no la deja mover. Ademas carga libwayland con `dlopen`, que un musl
//! estatico no puede hacer.
//!
//! Lo de aqui esta sobre **smithay-client-toolkit**, del mismo equipo que
//! smithay -- que es lo que Moebius pidio usar --, sin sus features por
//! defecto: `xkbcommon` es C y `calloop` es un bucle de eventos que sobra,
//! porque el que manda es el despachador de FerroUI. Asi la crate es Rust puro
//! y cruza a musl.
//!
//! Esta tanda llega hasta **pintar el panel**: la conexion, el anclaje, el
//! buffer de memoria compartida y el bombeo de eventos. Colgar de aqui el
//! `ITopLevelImpl` de FerroUI, para que lo que se pinte sean sus controles y no
//! un color plano, es la tanda siguiente.

use crate::teclas::Teclado;
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState};
use smithay_client_toolkit::delegate_registry;
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::registry_handlers;
use smithay_client_toolkit::seat::pointer::{PointerEvent, PointerEventKind, PointerHandler};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
    LayerSurfaceConfigure,
};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shm::slot::SlotPool;
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use std::io::Read;
use std::time::{Duration, Instant};
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};

/// Que borde de la pantalla ocupa el panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Borde {
    Arriba,
    Abajo,
    Izquierda,
    Derecha,
}

impl Borde {
    /// El anclaje de layer-shell: el borde propio **y los dos de al lado**, que
    /// es lo que hace que la barra mida todo el ancho (o todo el alto) en vez
    /// de quedarse del tamaño que pida.
    fn anclaje(self) -> Anchor {
        match self {
            Borde::Arriba => Anchor::TOP | Anchor::LEFT | Anchor::RIGHT,
            Borde::Abajo => Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
            Borde::Izquierda => Anchor::LEFT | Anchor::TOP | Anchor::BOTTOM,
            Borde::Derecha => Anchor::RIGHT | Anchor::TOP | Anchor::BOTTOM,
        }
    }

    /// Si el grosor del panel es su alto (bordes horizontales) o su ancho.
    fn es_horizontal(self) -> bool {
        matches!(self, Borde::Arriba | Borde::Abajo)
    }
}

/// Un boton del raton, con los nombres de Wayland traducidos.
///
/// Wayland los numera con los codigos de `linux/input-event-codes.h`
/// (`BTN_LEFT` es 0x110), que no son los de ningun otro sitio, asi que se
/// traducen aqui una vez.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Boton {
    Izquierdo,
    Central,
    Derecho,
    /// El de «atras» del lateral.
    Atras,
    /// El de «adelante» del lateral.
    Adelante,
}

impl Boton {
    const IZQUIERDO: u32 = 0x110;
    const DERECHO: u32 = 0x111;
    const CENTRAL: u32 = 0x112;
    const ATRAS: u32 = 0x113;
    const ADELANTE: u32 = 0x114;

    /// El boton de un codigo de Wayland, o `None` si es uno que no usamos (un
    /// raton de juegos puede tener diez).
    fn de_codigo(codigo: u32) -> Option<Boton> {
        match codigo {
            Self::IZQUIERDO => Some(Boton::Izquierdo),
            Self::DERECHO => Some(Boton::Derecho),
            Self::CENTRAL => Some(Boton::Central),
            Self::ATRAS => Some(Boton::Atras),
            Self::ADELANTE => Some(Boton::Adelante),
            _ => None,
        }
    }
}

/// Lo que el raton hace sobre el panel.
///
/// Las posiciones vienen en **pixeles logicos**, que es como las manda el
/// compositor y como las quiere FerroUI; el panel no las escala.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Puntero {
    /// El raton entra en el panel.
    Entra {
        x: f64,
        y: f64,
    },
    /// El raton se va a otra superficie. No trae posicion: ya no esta aqui.
    Sale,
    Mueve {
        x: f64,
        y: f64,
    },
    Pulsa {
        x: f64,
        y: f64,
        boton: Boton,
    },
    Suelta {
        x: f64,
        y: f64,
        boton: Boton,
    },
    /// La rueda, en pasos logicos: `dy` positivo es hacia abajo.
    Rueda {
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
    },
}

/// Si el panel quiere teclado, y con que ganas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Teclas {
    /// Ninguno: un clic en la barra no le roba las teclas a la ventana en la
    /// que se estaba escribiendo. Es lo que quiere `lunarbar`.
    No,
    /// El compositor le da el teclado **cuando se le pulsa**. Para una ventana
    /// que ya esta ahi y a la que se va con el raton.
    CuandoHagaFalta,
    /// El panel se queda el teclado desde que aparece, y nadie mas escribe
    /// mientras este. Es lo que hace un lanzador tipo dmenu, y lo que quiere
    /// `lunarrun`: se abre, se escribe, se cierra.
    Siempre,
}

impl Teclas {
    fn interactividad(self) -> KeyboardInteractivity {
        match self {
            Teclas::No => KeyboardInteractivity::None,
            Teclas::CuandoHagaFalta => KeyboardInteractivity::OnDemand,
            Teclas::Siempre => KeyboardInteractivity::Exclusive,
        }
    }
}

/// Lo que el teclado hace sobre el panel.
///
/// El codigo es el de evdev, el mismo que usa `wl_keyboard.key`; el simbolo y el
/// texto salen ya resueltos con el mapa del compositor
/// ([`crate::teclas`]), porque resolverlos necesita los modificadores de **ese**
/// momento y guardar el evento para luego los perderia.
#[derive(Clone, Debug, PartialEq)]
pub enum Tecla {
    Pulsa {
        codigo: u32,
        simbolo: Option<kbvm::Keysym>,
        /// Lo que escribe, si escribe algo.
        texto: Option<String>,
        modificadores: u32,
    },
    Suelta {
        codigo: u32,
        simbolo: Option<kbvm::Keysym>,
        modificadores: u32,
    },
    /// El compositor nos ha dado o quitado el teclado.
    Foco(bool),
}

/// Lo que puede salir mal al abrir un panel.
#[derive(Debug)]
pub enum Error {
    /// No hay compositor al que conectarse (`WAYLAND_DISPLAY` sin socket).
    SinCompositor(String),
    /// El compositor no ofrece un protocolo que el panel necesita. El caso que
    /// importa es `zwlr_layer_shell_v1`: GNOME no lo sirve, asi que ahi un
    /// `lunar*` no puede anclar su barra y hay que decirlo, no fallar raro.
    SinProtocolo(&'static str),
    /// El compositor no contesto a tiempo.
    SinRespuesta,
    /// Memoria compartida: no se pudo reservar o mapear el buffer.
    Memoria(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::SinCompositor(e) => write!(f, "no hay compositor de Wayland: {e}"),
            Error::SinProtocolo(p) => write!(f, "el compositor no ofrece {p}"),
            Error::SinRespuesta => write!(f, "el compositor no contesto a tiempo"),
            Error::Memoria(e) => write!(f, "la memoria compartida del panel: {e}"),
        }
    }
}

impl std::error::Error for Error {}

/// El estado que los manejadores de smithay-client-toolkit van rellenando.
struct Estado {
    registry_state: RegistryState,
    output_state: OutputState,
    seat_state: SeatState,
    shm: Shm,
    /// El raton del asiento, mientras el asiento tenga uno.
    puntero: Option<wl_pointer::WlPointer>,
    /// El teclado del asiento, si el panel lo pidio.
    teclado_wl: Option<wl_keyboard::WlKeyboard>,
    /// El mapa de teclado que mando el compositor, ya leido.
    teclado: Option<Teclado>,
    /// Lo que el teclado ha hecho desde el ultimo bombeo.
    teclas: Vec<Tecla>,
    /// Si el panel pidio teclado.
    quiere_teclas: bool,
    /// Si el compositor nos ha dado **el teclado**, que no es lo mismo que
    /// tener su mapa: el mapa llega al crear el objeto y el foco cuando el
    /// compositor decide, y **una tecla pulsada sin foco se pierde**.
    foco_de_teclas: bool,
    /// Lo que el raton ha hecho desde el ultimo bombeo, en orden. Lo vacia
    /// quien lo atiende: aqui solo se apunta, porque un manejador de sctk no
    /// puede llamar a FerroUI (no tiene el techo a mano, y FerroUI puede querer
    /// pintar, que es justo lo que no se puede hacer en mitad de la cola).
    puntero_eventos: Vec<Puntero>,
    capa: LayerSurface,
    /// La medida que el compositor ha dicho, en pixeles. `None` hasta la
    /// primera configuracion, que es lo que hay que esperar antes de pintar:
    /// el panel pide un grosor y el ancho lo pone la pantalla.
    medida: Option<(u32, u32)>,
    /// La escala de la salida, para una pantalla densa.
    escala: i32,
    cerrado: bool,
}

/// Un panel anclado a un borde de la pantalla.
pub struct Panel {
    conexion: Connection,
    cola: EventQueue<Estado>,
    estado: Estado,
    pool: Option<SlotPool>,
    borde: Borde,
}

impl Panel {
    /// Abre el panel y **espera a que el compositor lo configure**, que es
    /// cuando se sabe cuanto mide.
    ///
    /// `nombre` es el que el compositor enseña en sus registros; `grosor` es el
    /// alto de una barra horizontal o el ancho de una vertical, y la otra
    /// medida la pone la pantalla.
    pub fn abrir(nombre: &str, borde: Borde, grosor: u32) -> Result<Panel, Error> {
        Panel::abrir_con(nombre, borde, grosor, Teclas::No)
    }

    /// Como [`Panel::abrir`], diciendo ademas si el panel quiere teclado.
    pub fn abrir_con(
        nombre: &str,
        borde: Borde,
        grosor: u32,
        teclas: Teclas,
    ) -> Result<Panel, Error> {
        let conexion =
            Connection::connect_to_env().map_err(|e| Error::SinCompositor(e.to_string()))?;
        let (globals, cola) = registry_queue_init::<Estado>(&conexion)
            .map_err(|e| Error::SinCompositor(e.to_string()))?;
        let qh = cola.handle();

        let compositor = CompositorState::bind(&globals, &qh)
            .map_err(|_| Error::SinProtocolo("wl_compositor"))?;
        let shell = LayerShell::bind(&globals, &qh)
            .map_err(|_| Error::SinProtocolo("zwlr_layer_shell_v1"))?;
        let shm = Shm::bind(&globals, &qh).map_err(|_| Error::SinProtocolo("wl_shm"))?;

        let superficie = compositor.create_surface(&qh);
        // `Layer::Top`, no `Overlay`: una barra se tapa con una ventana a
        // pantalla completa, y `Overlay` se quedaria encima del video.
        let capa = shell.create_layer_surface(&qh, superficie, Layer::Top, Some(nombre), None);
        capa.set_anchor(borde.anclaje());
        if borde.es_horizontal() {
            capa.set_size(0, grosor);
        } else {
            capa.set_size(grosor, 0);
        }
        // La zona exclusiva es lo que hace que las ventanas maximizadas no se
        // metan debajo de la barra. Es el grosor, no la medida entera.
        capa.set_exclusive_zone(grosor as i32);
        // Quien se queda el teclado lo decide el programa: una barra no debe
        // robarle las teclas a la ventana en la que se estaba escribiendo, y un
        // cajetin donde se escribe no sirve de nada sin ellas.
        capa.set_keyboard_interactivity(teclas.interactividad());
        // Un primer commit SIN buffer es lo que mapea la superficie; el
        // compositor contesta con la configuracion, y solo entonces se pinta.
        capa.commit();

        let estado = Estado {
            registry_state: RegistryState::new(&globals),
            output_state: OutputState::new(&globals, &qh),
            seat_state: SeatState::new(&globals, &qh),
            shm,
            puntero: None,
            puntero_eventos: Vec::new(),
            teclado_wl: None,
            teclado: None,
            teclas: Vec::new(),
            quiere_teclas: teclas != Teclas::No,
            foco_de_teclas: false,
            capa,
            medida: None,
            escala: 1,
            cerrado: false,
        };

        let mut panel = Panel {
            conexion,
            cola,
            estado,
            pool: None,
            borde,
        };
        panel.esperar_configuracion(Duration::from_secs(5))?;
        Ok(panel)
    }

    /// Da vueltas a la cola de eventos hasta que llega la primera
    /// configuracion, o se acaba el plazo.
    fn esperar_configuracion(&mut self, plazo: Duration) -> Result<(), Error> {
        let empezo = Instant::now();
        while self.estado.medida.is_none() {
            if empezo.elapsed() > plazo {
                return Err(Error::SinRespuesta);
            }
            self.cola
                .blocking_dispatch(&mut self.estado)
                .map_err(|e| Error::SinCompositor(e.to_string()))?;
        }
        Ok(())
    }

    /// Lo que mide el panel en pixeles, ya con la escala de la pantalla
    /// aplicada: es el tamaño del buffer que hay que pintar.
    pub fn medida(&self) -> (u32, u32) {
        let (ancho, alto) = self.estado.medida.unwrap_or((0, 0));
        let escala = self.estado.escala.max(1) as u32;
        (ancho * escala, alto * escala)
    }

    /// La escala de la pantalla donde esta el panel.
    pub fn escala(&self) -> i32 {
        self.estado.escala.max(1)
    }

    /// El borde al que esta anclado.
    pub fn borde(&self) -> Borde {
        self.borde
    }

    /// Si el compositor ha pedido cerrarlo.
    pub fn cerrado(&self) -> bool {
        self.estado.cerrado
    }

    /// Pinta el panel y lo presenta.
    ///
    /// `pintor` recibe los pixeles del buffer en **BGRA premultiplicado**, que
    /// es lo que `wl_shm` llama `Argb8888` y lo que ya pinta `lunarbar`: en
    /// memoria el byte 0 es el azul. El buffer se pide del tamaño que el
    /// compositor dijo, asi que `pintor` puede contar con que mide
    /// [`Panel::medida`].
    pub fn pintar(&mut self, pintor: impl FnOnce(&mut [u8], u32, u32)) -> Result<(), Error> {
        let (ancho, alto) = self.medida();
        if ancho == 0 || alto == 0 {
            return Ok(());
        }
        let paso = ancho as i32 * 4;
        let falta = (paso * alto as i32) as usize;

        // El pool se reserva una vez y crece solo si el panel crece: una barra
        // se repinta muchas veces por segundo y reservar memoria compartida en
        // cada fotograma seria un syscall por fotograma.
        let pool = match self.pool.as_mut() {
            Some(pool) => pool,
            None => {
                let pool = SlotPool::new(falta, &self.estado.shm)
                    .map_err(|e| Error::Memoria(e.to_string()))?;
                self.pool.insert(pool)
            }
        };
        pool.resize(falta.max(pool.len()))
            .map_err(|e| Error::Memoria(e.to_string()))?;

        let (buffer, lienzo) = pool
            .create_buffer(ancho as i32, alto as i32, paso, wl_shm::Format::Argb8888)
            .map_err(|e| Error::Memoria(e.to_string()))?;

        pintor(lienzo, ancho, alto);

        let superficie = self.estado.capa.wl_surface();
        superficie.damage_buffer(0, 0, ancho as i32, alto as i32);
        buffer
            .attach_to(superficie)
            .map_err(|e| Error::Memoria(e.to_string()))?;
        self.estado.capa.commit();
        self.conexion
            .flush()
            .map_err(|e| Error::SinCompositor(e.to_string()))?;
        Ok(())
    }

    /// Atiende lo que el compositor haya mandado sin quedarse esperando.
    ///
    /// Es lo que hay que llamar desde el bucle del programa; `bloquear` espera
    /// a que llegue algo, que es lo que se quiere cuando no hay nada que
    /// repintar.
    pub fn bombear(&mut self, bloquear: bool) -> Result<(), Error> {
        let resultado = if bloquear {
            self.cola.blocking_dispatch(&mut self.estado).map(|_| ())
        } else {
            self.cola.roundtrip(&mut self.estado).map(|_| ())
        };
        resultado.map_err(|e| Error::SinCompositor(e.to_string()))
    }

    /// Si el asiento nos ha dado un raton.
    ///
    /// En un escritorio es que si desde el principio, pero no se puede dar por
    /// hecho: un compositor anuncia la capacidad cuando hay un raton, y hasta
    /// que no llega ese anuncio **los clics se pierden**, porque no hay objeto
    /// al que mandarlos. Por eso se puede preguntar.
    pub fn tiene_puntero(&self) -> bool {
        self.estado.puntero.is_some()
    }

    /// Se lleva lo que el teclado ha hecho desde la ultima vez.
    pub fn eventos_de_teclas(&mut self) -> Vec<Tecla> {
        std::mem::take(&mut self.estado.teclas)
    }

    /// Si ya tenemos el mapa de teclado del compositor.
    ///
    /// Tener el mapa **no** es tener el teclado: para saber si las teclas van a
    /// llegar, [`Panel::tiene_foco_de_teclas`].
    pub fn tiene_teclado(&self) -> bool {
        self.estado.teclado.is_some()
    }

    /// Si el compositor nos ha dado el teclado ahora mismo.
    ///
    /// Lo que se pulse antes de esto **se pierde**, sin error y sin rastro, asi
    /// que un programa que abre una ventana para escribir tiene que esperar a
    /// que esto sea cierto antes de dar por hecho que llega nada.
    pub fn tiene_foco_de_teclas(&self) -> bool {
        self.estado.foco_de_teclas
    }

    /// Se lleva lo que el raton ha hecho desde la ultima vez.
    ///
    /// Se vacia: quien lo pide es quien lo va a repartir, y dejarlo detras solo
    /// serviria para repartir dos veces el mismo clic.
    pub fn eventos_del_puntero(&mut self) -> Vec<Puntero> {
        std::mem::take(&mut self.estado.puntero_eventos)
    }
}

impl CompositorHandler for Estado {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        nueva: i32,
    ) {
        self.escala = nueva.max(1);
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }

    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for Estado {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}

    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}

    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl LayerShellHandler for Estado {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.cerrado = true;
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &LayerSurface,
        configuracion: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        // El compositor puede contestar 0 en una dimension: significa «la que
        // tu quieras». Para un panel anclado a sus tres bordes eso no pasa en
        // la larga, pero en la corta es justo lo que pedimos, asi que un cero
        // se queda con lo que ya hubiera.
        let (ancho, alto) = configuracion.new_size;
        let (antes_ancho, antes_alto) = self.medida.unwrap_or((0, 0));
        self.medida = Some((
            if ancho == 0 { antes_ancho } else { ancho },
            if alto == 0 { antes_alto } else { alto },
        ));
    }
}

impl SeatHandler for Estado {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer && self.puntero.is_none() {
            self.puntero = self.seat_state.get_pointer(qh, &seat).ok();
        }
        // El teclado NO se pide a sctk: su modulo de teclado va por xkbcommon,
        // que es C. El objeto se pide pelado y el mapa lo lee `crate::teclas`
        // con kbvm, que es Rust puro.
        if capability == Capability::Keyboard && self.quiere_teclas && self.teclado_wl.is_none() {
            self.teclado_wl = Some(seat.get_keyboard(qh, DatosDeTeclado));
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard {
            if let Some(teclado) = self.teclado_wl.take() {
                teclado.release();
            }
            self.teclado = None;
            self.teclas.push(Tecla::Foco(false));
        }
        if capability == Capability::Pointer {
            if let Some(puntero) = self.puntero.take() {
                puntero.release();
            }
            // Sin raton no hay quien suelte el boton: se avisa de que se fue,
            // o un control se queda pulsado para siempre.
            self.puntero_eventos.push(Puntero::Sale);
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl PointerHandler for Estado {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        eventos: &[PointerEvent],
    ) {
        let nuestra = self.capa.wl_surface().clone();
        for evento in eventos {
            // Un raton puede estar sobre otra superficie nuestra (un menu) y
            // los eventos llegan por el mismo sitio.
            if evento.surface != nuestra {
                continue;
            }
            let (x, y) = evento.position;
            let apuntado = match evento.kind {
                PointerEventKind::Enter { .. } => Some(Puntero::Entra { x, y }),
                PointerEventKind::Leave { .. } => Some(Puntero::Sale),
                PointerEventKind::Motion { .. } => Some(Puntero::Mueve { x, y }),
                PointerEventKind::Press { button, .. } => {
                    Boton::de_codigo(button).map(|boton| Puntero::Pulsa { x, y, boton })
                }
                PointerEventKind::Release { button, .. } => {
                    Boton::de_codigo(button).map(|boton| Puntero::Suelta { x, y, boton })
                }
                PointerEventKind::Axis {
                    horizontal,
                    vertical,
                    ..
                } => Some(Puntero::Rueda {
                    x,
                    y,
                    dx: horizontal.discrete as f64,
                    dy: vertical.discrete as f64,
                }),
            };
            if let Some(apuntado) = apuntado {
                self.puntero_eventos.push(apuntado);
            }
        }
    }
}

/// Los datos del objeto de teclado. Son un tipo propio para que el reparto de
/// eventos de este objeto sea el de aqui abajo y no el generico de
/// smithay-client-toolkit, que es el que pediria xkbcommon.
struct DatosDeTeclado;

impl Dispatch<wl_keyboard::WlKeyboard, DatosDeTeclado> for Estado {
    fn event(
        estado: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        evento: wl_keyboard::Event,
        _: &DatosDeTeclado,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match evento {
            wl_keyboard::Event::Keymap { format, fd, size } => {
                // El unico formato que existe es el de XKB en texto; de
                // `NoKeymap` no se puede sacar nada.
                if !matches!(format.into_result(), Ok(wl_keyboard::KeymapFormat::XkbV1)) {
                    return;
                }
                let mut mapa = vec![0u8; size as usize];
                let mut fichero = std::fs::File::from(fd);
                if fichero.read_exact(&mut mapa).is_err() {
                    return;
                }
                // El mapa viene terminado en cero, y kbvm no quiere el cero.
                while mapa.last() == Some(&0) {
                    mapa.pop();
                }
                estado.teclado = Teclado::del_mapa(&mapa);
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                if let Some(teclado) = &mut estado.teclado {
                    teclado.modificadores(mods_depressed, mods_latched, mods_locked, group);
                }
            }
            wl_keyboard::Event::Key { key, state, .. } => {
                let Some(teclado) = &estado.teclado else {
                    // Sin mapa no se sabe que tecla es: callarse es mejor que
                    // inventar una letra.
                    return;
                };
                let simbolo = teclado.simbolo(key);
                let modificadores = teclado.mascara();
                let apuntado = match state.into_result() {
                    Ok(wl_keyboard::KeyState::Pressed) => Tecla::Pulsa {
                        codigo: key,
                        simbolo,
                        texto: teclado.texto(key),
                        modificadores,
                    },
                    Ok(wl_keyboard::KeyState::Released) => Tecla::Suelta {
                        codigo: key,
                        simbolo,
                        modificadores,
                    },
                    _ => return,
                };
                estado.teclas.push(apuntado);
            }
            wl_keyboard::Event::Enter { .. } => {
                estado.foco_de_teclas = true;
                estado.teclas.push(Tecla::Foco(true));
            }
            wl_keyboard::Event::Leave { .. } => {
                estado.foco_de_teclas = false;
                estado.teclas.push(Tecla::Foco(false));
            }
            // El repetido de teclas lo lleva quien pinta, no esto.
            _ => {}
        }
    }
}

impl ShmHandler for Estado {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

delegate_registry!(Estado);
smithay_client_toolkit::delegate_dispatch2!(Estado);

impl ProvidesRegistryState for Estado {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }

    registry_handlers![OutputState, SeatState];
}
