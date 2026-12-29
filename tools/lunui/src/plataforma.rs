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
use smithay_client_toolkit::seat::pointer::cursor_shape::CursorShapeManager;
use smithay_client_toolkit::seat::pointer::{AxisScroll, PointerEvent, PointerEventKind, PointerHandler};
pub use smithay_client_toolkit::reexports::protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::Shape;
use smithay_client_toolkit::reexports::protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::WpCursorShapeDeviceV1;
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
    LayerSurfaceConfigure,
};
use smithay_client_toolkit::shell::xdg::popup::{Popup, PopupConfigure, PopupHandler};
use smithay_client_toolkit::globals::{GlobalData, ProvidesBoundGlobal};
use smithay_client_toolkit::error::GlobalError;
use smithay_client_toolkit::reexports::protocols::xdg::shell::client::xdg_wm_base;
use smithay_client_toolkit::shell::xdg::XdgPositioner;
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shm::slot::SlotPool;
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use std::cell::Cell;
use std::os::unix::fs::FileExt;
use std::time::{Duration, Instant};
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};
use smithay_client_toolkit::reexports::protocols::xdg::shell::client::xdg_positioner;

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
    /// Los menus, desplegables y avisos que cuelgan del panel, en el orden en
    /// que se abrieron. Comparten la conexion, la cola y **el mismo raton**: el
    /// compositor solo tiene un `wl_pointer` por asiento, y lo que distingue un
    /// evento del panel del de un menu es la superficie que trae.
    emergentes: Vec<EstadoDeEmergente>,
    /// Con que se pide la forma del puntero (`cursor-shape-v1`). `None` en un
    /// compositor que no lo sirve: ahi el puntero se queda con la flecha que
    /// ponga el compositor, que es lo que pasaba antes de esto.
    formas: Option<CursorShapeManager>,
    /// La forma del puntero de este raton, pedida una vez por raton.
    forma_wl: Option<WpCursorShapeDeviceV1>,
    /// La forma que quiere cada superficie nuestra (`None` es el panel), y
    /// `None` dentro es «sin puntero».
    forma_de: Vec<(Option<IdEmergente>, Option<Shape>)>,
    /// Sobre que superficie esta el raton y con que serial entro. La forma
    /// solo se puede cambiar con el serial del ultimo `Enter`.
    raton_en: Option<(Option<IdEmergente>, u32)>,
    /// La ultima forma que se le pidio al compositor, para quien quiera
    /// comprobar que llego (un test). `None` es que no se ha pedido ninguna.
    forma_pedida: Cell<Option<Option<Shape>>>,
    /// El portapapeles del escritorio, por `wl_data_device`.
    portapapeles: crate::portapapeles::Portapapeles,
    /// El serial de la ultima pulsacion del raton. Es lo que `xdg_popup.grab`
    /// pide para saber que el menu lo abrio la persona y no el programa.
    ultima_pulsacion: Option<(wl_seat::WlSeat, u32)>,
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
    /// Con que se crean las superficies de los menus.
    compositor: CompositorState,
    /// `xdg_wm_base`, que es de donde salen los menus. `None` en un compositor
    /// que sirve layer-shell sin xdg-shell, que no existe en la practica pero
    /// no es motivo para no poder abrir la barra.
    xdg: Option<BaseXdg>,
    /// El numero del siguiente menu.
    siguiente: u32,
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
        // El portapapeles es opcional: sin el se copia y se pega dentro del
        // programa y nada mas, pero la concha se abre.
        let portapapeles = crate::portapapeles::Portapapeles::new(
            smithay_client_toolkit::data_device_manager::DataDeviceManagerState::bind(
                &globals, &qh,
            )
            .ok(),
        );
        // `xdg_wm_base` a pelo y no `XdgShell` de sctk: ese trae de paso el
        // gestor de decoraciones, que pide manejadores de ventana que un panel
        // no tiene. Para un menu basta con la base.
        let xdg = globals
            .bind::<xdg_wm_base::XdgWmBase, _, _>(&qh, 1..=6, GlobalData)
            .ok()
            .map(BaseXdg);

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
            emergentes: Vec::new(),
            formas: CursorShapeManager::bind(&globals, &qh).ok(),
            forma_wl: None,
            forma_de: Vec::new(),
            raton_en: None,
            forma_pedida: Cell::new(None),
            ultima_pulsacion: None,
            portapapeles,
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
            compositor,
            xdg,
            siguiente: 1,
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
        // Sin esto, en una pantalla con escala 2 el buffer del doble de grande
        // se veria al doble de tamaño en vez de al doble de nitidez.
        superficie.set_buffer_scale(self.escala());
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

    /// Duerme hasta que el compositor mande algo, avise otro hilo, venza un
    /// temporizador de FerroUI o pase `tope`, y despues atiende lo que haya
    /// llegado. Es la espera de un programa que no tiene nada que pintar.
    ///
    /// Es la espera de verdad de Wayland: `prepare_read`, `poll` y `read`. Un
    /// `blocking_dispatch` dormiria solo en la conexion, y un temporizador que
    /// vence mientras tanto no despertaria a nadie.
    pub fn esperar(
        &mut self,
        bucle: &crate::bucle::Bucle,
        tope: Option<Duration>,
    ) -> Result<(), Error> {
        esperar_cola(
            &mut self.cola,
            &self.conexion,
            &mut self.estado,
            bucle,
            tope,
        )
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

/// La espera de verdad de Wayland sobre una cola, la del panel o la de una
/// ventana: `prepare_read`, el `poll` del [`Bucle`](crate::bucle::Bucle) y
/// `read`.
pub(crate) fn esperar_cola<S: 'static>(
    cola: &mut EventQueue<S>,
    conexion: &Connection,
    estado: &mut S,
    bucle: &crate::bucle::Bucle,
    tope: Option<Duration>,
) -> Result<(), Error> {
    let fallo = |e: &dyn std::fmt::Display| Error::SinCompositor(e.to_string());
    cola.dispatch_pending(estado).map_err(|e| fallo(&e))?;
    conexion.flush().map_err(|e| fallo(&e))?;
    if let Some(lectura) = cola.prepare_read() {
        let hay = bucle
            .esperar(lectura.connection_fd(), tope)
            .map_err(|e| fallo(&e))?;
        if hay {
            match lectura.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(e))
                    if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(fallo(&e)),
            }
        }
    }
    cola.dispatch_pending(estado).map_err(|e| fallo(&e))?;
    Ok(())
}

/// El numero de un menu abierto sobre un panel. Solo vale para ese panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct IdEmergente(u32);

/// De quien cuelga un menu: del panel o de otro menu (un submenu).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Padre {
    Panel,
    Emergente(IdEmergente),
}

/// Donde quiere salir un menu, con las palabras de `xdg_positioner`.
///
/// Todo va en **pixeles logicos** y relativo al padre: el cliente no sabe
/// donde esta en la pantalla, asi que no puede pedir una posicion absoluta.
/// Pide «debajo de este rectangulo, y si no cabe, dale la vuelta», y el
/// compositor, que si sabe donde esta cada cosa, decide.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Colocacion {
    /// Lo que mide el menu, sin la sombra.
    pub ancho: i32,
    pub alto: i32,
    /// El rectangulo del padre al que se ancla (el boton que lo abrio). El
    /// protocolo lo quiere de al menos 1x1 y dentro del padre.
    pub ancla: (i32, i32, i32, i32),
    /// Que borde o esquina del rectangulo es el ancla.
    pub borde: xdg_positioner::Anchor,
    /// Hacia donde crece el menu desde el ancla.
    pub gravedad: xdg_positioner::Gravity,
    /// Que puede hacer el compositor si no cabe: moverlo, darle la vuelta,
    /// encogerlo.
    pub ajuste: xdg_positioner::ConstraintAdjustment,
    pub desplazamiento: (i32, i32),
    /// El margen de la sombra alrededor de lo que mide el menu: el buffer es
    /// mas grande que el menu, y la geometria de la ventana dice donde empieza
    /// el menu de verdad dentro de el.
    pub sombra: (i32, i32, i32, i32),
}

/// Lo que el compositor ha dicho de un menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Configuracion {
    /// Donde ha quedado, relativo a la geometria del padre.
    pub x: i32,
    pub y: i32,
    pub ancho: i32,
    pub alto: i32,
}

/// Un menu que cuelga del panel: un `xdg_popup` con su superficie.
struct EstadoDeEmergente {
    id: IdEmergente,
    padre: Padre,
    popup: Popup,
    colocacion: Colocacion,
    configuracion: Option<Configuracion>,
    /// El compositor lo ha cerrado (`popup_done`): un clic fuera, el padre se
    /// fue. Despues de esto el objeto ya no se puede usar.
    terminado: bool,
    eventos: Vec<Puntero>,
    pool: Option<SlotPool>,
}

impl Panel {
    /// Abre un menu colgado del panel o de otro menu.
    ///
    /// No se puede pintar hasta que llegue su configuracion
    /// ([`Panel::configuracion_del_emergente`]): el compositor es quien dice
    /// donde cabe.
    ///
    /// Con `agarrar` el menu se queda el raton y el teclado mientras este
    /// abierto, y un clic fuera de el lo cierra (`popup_done`), que es como se
    /// porta un menu en cualquier escritorio. Solo vale si lo abre una
    /// pulsacion reciente: el compositor lo comprueba con su serial, y si no
    /// cuadra cierra el menu en el acto.
    pub fn abrir_emergente(
        &mut self,
        padre: Padre,
        colocacion: Colocacion,
        agarrar: bool,
    ) -> Result<IdEmergente, Error> {
        let xdg = self
            .xdg
            .as_ref()
            .ok_or(Error::SinProtocolo("xdg_wm_base"))?;
        let qh = self.cola.handle();
        let posicionador = posicionador(xdg, &colocacion)?;
        let superficie = self.compositor.create_surface(&qh);
        let popup = match padre {
            Padre::Panel => {
                // Un menu de una superficie de capa nace **sin padre** y se le
                // da despues con `get_popup` de la capa; si se hace commit
                // antes, el compositor corta la conexion
                // (`invalid_popup_parent`).
                let popup = Popup::from_surface(None, &posicionador, &qh, superficie, xdg)
                    .map_err(|_| Error::SinProtocolo("xdg_wm_base"))?;
                self.estado.capa.get_popup(popup.xdg_popup());
                popup
            }
            Padre::Emergente(id) => {
                let padre = self
                    .estado
                    .emergentes
                    .iter()
                    .find(|e| e.id == id)
                    .ok_or(Error::SinProtocolo("el menu padre ya esta cerrado"))?;
                Popup::from_surface(
                    Some(padre.popup.xdg_surface()),
                    &posicionador,
                    &qh,
                    superficie,
                    xdg,
                )
                .map_err(|_| Error::SinProtocolo("xdg_wm_base"))?
            }
        };
        let (izquierda, arriba, _, _) = colocacion.sombra;
        popup.xdg_surface().set_window_geometry(
            izquierda,
            arriba,
            colocacion.ancho,
            colocacion.alto,
        );
        if agarrar {
            if let Some((seat, serial)) = &self.estado.ultima_pulsacion {
                popup.xdg_popup().grab(seat, *serial);
            }
        }
        // El primer commit va sin buffer: es lo que pide la configuracion.
        popup.wl_surface().commit();
        let id = IdEmergente(self.siguiente);
        self.siguiente += 1;
        self.estado.emergentes.push(EstadoDeEmergente {
            id,
            padre,
            popup,
            colocacion,
            configuracion: None,
            terminado: false,
            eventos: Vec::new(),
            pool: None,
        });
        self.conexion
            .flush()
            .map_err(|e| Error::SinCompositor(e.to_string()))?;
        Ok(id)
    }

    /// Mueve un menu ya abierto, porque su contenido ha cambiado de medida o
    /// porque el boton del que cuelga se ha movido.
    ///
    /// `xdg_popup.reposition` es de la version 3 de xdg-shell. En un
    /// compositor mas viejo el menu se queda donde estaba, que es mejor que
    /// cerrarlo.
    pub fn recolocar_emergente(
        &mut self,
        id: IdEmergente,
        colocacion: Colocacion,
    ) -> Result<(), Error> {
        let xdg = self
            .xdg
            .as_ref()
            .ok_or(Error::SinProtocolo("xdg_wm_base"))?;
        let posicionador = posicionador(xdg, &colocacion)?;
        let Some(emergente) = self.estado.emergentes.iter_mut().find(|e| e.id == id) else {
            return Ok(());
        };
        if emergente.terminado || emergente.colocacion == colocacion {
            return Ok(());
        }
        let (izquierda, arriba, _, _) = colocacion.sombra;
        emergente.popup.xdg_surface().set_window_geometry(
            izquierda,
            arriba,
            colocacion.ancho,
            colocacion.alto,
        );
        emergente.colocacion = colocacion;
        emergente.popup.reposition(&posicionador, id.0);
        self.conexion
            .flush()
            .map_err(|e| Error::SinCompositor(e.to_string()))
    }

    /// Cierra un menu, y antes **todos los que cuelgan de el**: xdg-shell
    /// exige cerrar los menus de arriba abajo, y cerrar un padre con un hijo
    /// abierto es un error de protocolo que corta la conexion entera.
    pub fn cerrar_emergente(&mut self, id: IdEmergente) {
        let hijos: Vec<IdEmergente> = self
            .estado
            .emergentes
            .iter()
            .filter(|e| e.padre == Padre::Emergente(id))
            .map(|e| e.id)
            .collect();
        for hijo in hijos {
            self.cerrar_emergente(hijo);
        }
        self.estado.emergentes.retain(|e| e.id != id);
        self.estado.forma_de.retain(|(d, _)| *d != Some(id));
        let _ = self.conexion.flush();
    }

    /// Lo ultimo que el compositor dijo de un menu, o `None` si todavia no ha
    /// contestado (o si el menu ya no existe).
    pub fn configuracion_del_emergente(&self, id: IdEmergente) -> Option<Configuracion> {
        self.estado
            .emergentes
            .iter()
            .find(|e| e.id == id)
            .and_then(|e| e.configuracion)
    }

    /// Si el compositor ha cerrado el menu por su cuenta (un clic fuera).
    /// Un menu que ya no existe cuenta como cerrado.
    pub fn emergente_terminado(&self, id: IdEmergente) -> bool {
        self.estado
            .emergentes
            .iter()
            .find(|e| e.id == id)
            .is_none_or(|e| e.terminado)
    }

    /// Se lleva lo que el raton ha hecho sobre un menu desde la ultima vez.
    pub fn eventos_del_emergente(&mut self, id: IdEmergente) -> Vec<Puntero> {
        self.estado
            .emergentes
            .iter_mut()
            .find(|e| e.id == id)
            .map(|e| std::mem::take(&mut e.eventos))
            .unwrap_or_default()
    }

    /// Pinta un menu y lo presenta. Como [`Panel::pintar`], con el buffer del
    /// tamaño del menu **con su sombra** y en BGRA premultiplicado.
    ///
    /// No hace nada si el compositor todavia no lo ha configurado: un buffer
    /// antes de la configuracion es un error de protocolo.
    pub fn pintar_emergente(
        &mut self,
        id: IdEmergente,
        pintor: impl FnOnce(&mut [u8], u32, u32),
    ) -> Result<(), Error> {
        let escala = self.escala();
        let shm = &self.estado.shm;
        let Some(emergente) = self.estado.emergentes.iter_mut().find(|e| e.id == id) else {
            return Ok(());
        };
        if emergente.terminado || emergente.configuracion.is_none() {
            return Ok(());
        }
        let (izquierda, arriba, derecha, abajo) = emergente.colocacion.sombra;
        let ancho = ((emergente.colocacion.ancho + izquierda + derecha).max(1) * escala) as u32;
        let alto = ((emergente.colocacion.alto + arriba + abajo).max(1) * escala) as u32;
        let paso = ancho as i32 * 4;
        let falta = (paso * alto as i32) as usize;
        let pool = match emergente.pool.as_mut() {
            Some(pool) => pool,
            None => {
                let pool = SlotPool::new(falta, shm).map_err(|e| Error::Memoria(e.to_string()))?;
                emergente.pool.insert(pool)
            }
        };
        pool.resize(falta.max(pool.len()))
            .map_err(|e| Error::Memoria(e.to_string()))?;
        let (buffer, lienzo) = pool
            .create_buffer(ancho as i32, alto as i32, paso, wl_shm::Format::Argb8888)
            .map_err(|e| Error::Memoria(e.to_string()))?;
        pintor(lienzo, ancho, alto);
        let superficie = emergente.popup.wl_surface();
        superficie.set_buffer_scale(escala);
        superficie.damage_buffer(0, 0, ancho as i32, alto as i32);
        buffer
            .attach_to(superficie)
            .map_err(|e| Error::Memoria(e.to_string()))?;
        superficie.commit();
        self.conexion
            .flush()
            .map_err(|e| Error::SinCompositor(e.to_string()))
    }
}

/// `xdg_wm_base`, en la forma que sctk pide para crear menus y posicionadores.
struct BaseXdg(xdg_wm_base::XdgWmBase);

impl<const VERSION: u32> ProvidesBoundGlobal<xdg_wm_base::XdgWmBase, VERSION> for BaseXdg {
    fn bound_global(&self) -> Result<xdg_wm_base::XdgWmBase, GlobalError> {
        Ok(self.0.clone())
    }
}

/// Un `xdg_positioner` con lo que pide una [`Colocacion`].
///
/// El protocolo rechaza un rectangulo de ancla vacio o un menu de 0x0 con un
/// error **fatal**, que corta la conexion y con ella todo el programa; por eso
/// todo lo que mide se sube a 1 aqui, que es mejor que fiarse de quien llama.
fn posicionador(xdg: &BaseXdg, colocacion: &Colocacion) -> Result<XdgPositioner, Error> {
    let posicionador = XdgPositioner::new(xdg).map_err(|_| Error::SinProtocolo("xdg_wm_base"))?;
    posicionador.set_size(colocacion.ancho.max(1), colocacion.alto.max(1));
    let (x, y, ancho, alto) = colocacion.ancla;
    posicionador.set_anchor_rect(x, y, ancho.max(1), alto.max(1));
    posicionador.set_anchor(colocacion.borde);
    posicionador.set_gravity(colocacion.gravedad);
    posicionador.set_constraint_adjustment(colocacion.ajuste);
    let (dx, dy) = colocacion.desplazamiento;
    if dx != 0 || dy != 0 {
        posicionador.set_offset(dx, dy);
    }
    Ok(posicionador)
}

impl Estado {
    /// Pone la forma que quiere la superficie sobre la que esta el raton.
    fn aplicar_forma(&self) {
        let Some((donde, serial)) = self.raton_en else {
            return;
        };
        let forma = self
            .forma_de
            .iter()
            .find(|(d, _)| *d == donde)
            .map(|(_, f)| *f)
            .unwrap_or(Some(Shape::Default));
        match (forma, &self.forma_wl, &self.puntero) {
            (Some(forma), Some(dispositivo), _) => dispositivo.set_shape(serial, forma),
            // Sin forma es sin imagen: `wl_pointer.set_cursor` sin superficie
            // esconde el puntero, y eso no necesita `cursor-shape-v1`.
            (None, _, Some(puntero)) => puntero.set_cursor(serial, None, 0, 0),
            _ => return,
        }
        self.forma_pedida.set(Some(forma));
    }
}

impl Panel {
    /// La forma que quiere una superficie nuestra para el puntero: `donde` es
    /// `None` para el panel y el menu para un menu; `forma` es `None` para
    /// esconderlo.
    ///
    /// Si el raton esta encima ahora, cambia ya; si no, cambiara cuando entre.
    /// En un compositor sin `cursor-shape-v1` no hace nada.
    pub fn poner_forma(&mut self, donde: Option<IdEmergente>, forma: Option<Shape>) {
        match self.estado.forma_de.iter_mut().find(|(d, _)| *d == donde) {
            Some(guardada) if guardada.1 == forma => return,
            Some(guardada) => guardada.1 = forma,
            None => self.estado.forma_de.push((donde, forma)),
        }
        if self.estado.raton_en.map(|(d, _)| d) == Some(donde) {
            self.estado.aplicar_forma();
            let _ = self.conexion.flush();
        }
    }

    /// La ultima forma del puntero que se le pidio al compositor: `None` si no
    /// se ha pedido ninguna, `Some(None)` si se escondio.
    pub fn forma_pedida(&self) -> Option<Option<Shape>> {
        self.estado.forma_pedida.get()
    }

    /// Copia `datos` (tipo y bytes) al portapapeles del escritorio.
    pub fn poner_portapapeles(
        &mut self,
        datos: Vec<(String, std::sync::Arc<[u8]>)>,
    ) -> Result<(), &'static str> {
        let qh = self.cola.handle();
        let hecho = self.estado.portapapeles.poner(&qh, datos);
        let _ = self.conexion.flush();
        hecho
    }

    /// El portapapeles del panel, para preguntarle.
    pub fn portapapeles(&self) -> &crate::portapapeles::Portapapeles {
        &self.estado.portapapeles
    }

    /// Si el compositor sirve `xdg_wm_base`, que es de donde salen los menus.
    pub fn sirve_emergentes(&self) -> bool {
        self.xdg.is_some()
    }

    /// Si el compositor deja pedir la forma del puntero.
    pub fn tiene_formas(&self) -> bool {
        self.estado.formas.is_some()
    }
}

impl PopupHandler for Estado {
    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        popup: &Popup,
        configuracion: PopupConfigure,
    ) {
        if let Some(emergente) = self.emergentes.iter_mut().find(|e| e.popup == *popup) {
            let (x, y) = configuracion.position;
            emergente.configuracion = Some(Configuracion {
                x,
                y,
                ancho: configuracion.width,
                alto: configuracion.height,
            });
        }
    }

    fn done(&mut self, _: &Connection, _: &QueueHandle<Self>, popup: &Popup) {
        if let Some(emergente) = self.emergentes.iter_mut().find(|e| e.popup == *popup) {
            emergente.terminado = true;
            // El raton ya no esta encima: sin esto un elemento del menu se
            // queda iluminado en un menu que ya no se ve.
            emergente.eventos.push(Puntero::Sale);
        }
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
        // El dispositivo de datos es del asiento, no del raton ni del teclado:
        // se pide con la primera capacidad que llegue.
        self.portapapeles.con_asiento(qh, &seat);
        if capability == Capability::Pointer && self.puntero.is_none() {
            self.puntero = self.seat_state.get_pointer(qh, &seat).ok();
            if let (Some(formas), Some(puntero)) = (&self.formas, &self.puntero) {
                self.forma_wl = Some(formas.get_shape_device(puntero, qh));
            }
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
            if let Some(forma) = self.forma_wl.take() {
                forma.destroy();
            }
            if let Some(puntero) = self.puntero.take() {
                puntero.release();
            }
            self.raton_en = None;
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
            match evento.kind {
                PointerEventKind::Enter { serial } | PointerEventKind::Press { serial, .. } => {
                    self.portapapeles.entrada(serial);
                }
                _ => {}
            }
            if let PointerEventKind::Press { serial, .. } = evento.kind {
                if let Some(seat) = self.seat_state.seats().next() {
                    self.ultima_pulsacion = Some((seat, serial));
                }
            }
            // Un raton puede estar sobre otra superficie nuestra (un menu) y
            // los eventos llegan por el mismo sitio: cada uno va a la cola de
            // la superficie que trae.
            let donde = if evento.surface == nuestra {
                None
            } else if let Some(emergente) = self
                .emergentes
                .iter()
                .find(|e| *e.popup.wl_surface() == evento.surface)
            {
                Some(emergente.id)
            } else {
                continue;
            };
            match evento.kind {
                PointerEventKind::Enter { serial } => {
                    self.raton_en = Some((donde, serial));
                    self.aplicar_forma();
                }
                PointerEventKind::Leave { .. } if self.raton_en.map(|(d, _)| d) == Some(donde) => {
                    self.raton_en = None;
                }
                _ => {}
            }
            let cola = match donde {
                None => &mut self.puntero_eventos,
                Some(id) => match self.emergentes.iter_mut().find(|e| e.id == id) {
                    Some(emergente) => &mut emergente.eventos,
                    None => continue,
                },
            };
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
                    dx: pasos_de_rueda(&horizontal),
                    dy: pasos_de_rueda(&vertical),
                }),
            };
            if let Some(apuntado) = apuntado {
                cola.push(apuntado);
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
                let fichero = std::fs::File::from(fd);
                // **Con `pread`, nunca con `read`**: el descriptor que manda el
                // compositor comparte el cursor con el suyo y con el de todos
                // los demas clientes (pasarlo por el socket lo duplica, y una
                // copia de un descriptor comparte la posicion). O sea que el
                // primer cliente que lea de verdad lo deja al final, y al
                // siguiente `read_exact` le contesta «failed to fill whole
                // buffer»: se queda sin mapa, y sin mapa **las teclas se tiran
                // en silencio**. Eso es lo que hacia que el primer programa que
                // se abriera escribiese y los de despues no. `read_exact_at` no
                // mira ni mueve el cursor.
                if fichero.read_exact_at(&mut mapa, 0).is_err() {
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
            wl_keyboard::Event::Key {
                key, state, serial, ..
            } => {
                estado.portapapeles.entrada(serial);
                let Some(teclado) = &mut estado.teclado else {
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
                        // Por la tabla de composicion: una tecla muerta no
                        // escribe, y la siguiente escribe la letra compuesta.
                        texto: {
                            let texto = teclado.texto(key);
                            teclado.componer(simbolo, texto)
                        },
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
            wl_keyboard::Event::Enter { serial, .. } => {
                estado.portapapeles.entrada(serial);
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
crate::portapapeles_en!(Estado);
smithay_client_toolkit::delegate_dispatch2!(Estado);

impl ProvidesRegistryState for Estado {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }

    registry_handlers![OutputState, SeatState];
}

/// Cuantos golpes de rueda trae un evento de eje, en el sentido de Wayland
/// (positivo hacia abajo).
///
/// Un `wl_seat` de version 8 o mas ya no manda `discrete` sino `value120`
/// (120 por golpe, y fracciones en las ruedas finas); un panel tactil no
/// manda ninguno de los dos, solo pixeles. Leer solo `discrete`, como antes,
/// dejaba la rueda muerta en cualquier compositor de hoy.
pub(crate) fn pasos_de_rueda(eje: &AxisScroll) -> f64 {
    if eje.value120 != 0 {
        eje.value120 as f64 / 120.0
    } else if eje.discrete != 0 {
        eje.discrete as f64
    } else {
        // libinput da 15 pixeles por golpe de una rueda normal.
        eje.absolute / 15.0
    }
}
