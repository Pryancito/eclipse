//! La **ventana** de verdad: `xdg-shell` con la decoracion del servidor.
//!
//! Es la hermana del [`Panel`](crate::plataforma::Panel) y la pieza que al
//! panel le faltaba. Un panel es una superficie de `wlr-layer-shell`: se ancla
//! a un borde, le reserva sitio a la pantalla y nadie la mueve. Una ventana es
//! lo otro: la mueve quien la usa, el compositor le pinta el marco y el titulo,
//! se maximiza, se cierra desde la cruz, y **recibe las teclas cuando tiene el
//! foco y punto**, sin pedir exclusividad a nadie. Lo primero que la necesita
//! es `lunarterm`, que es una ventana y no una barra.
//!
//! Lo que se reusa tal cual del panel, a proposito, para que un clic sea el
//! mismo clic en los dos sitios: [`Boton`], [`Puntero`], [`Tecla`] y
//! [`Error`]. Lo que cambia es solo la concha: `xdg_toplevel` en vez de
//! `zwlr_layer_surface_v1`.
//!
//! Dos cosas que hay que saber antes de tocar esto, las dos aprendidas
//! midiendo y las dos invisibles si no se dicen:
//!
//! * **Tener el mapa de teclado no es tener el teclado.** El mapa llega al
//!   crear el `wl_keyboard` y el foco cuando el compositor quiere, y lo que se
//!   pulse antes del foco **se pierde sin error y sin rastro**. Lo dice
//!   [`Ventana::tiene_foco_de_teclas`].
//! * **El compositor puede contestar «el tamaño que tu quieras»** (`new_size`
//!   a `None` en las dos dimensiones), que es justo lo que hace al abrir una
//!   ventana flotante. Por eso la ventana lleva su medida preferida y la usa
//!   cuando le dejan: sin eso se abriria de 0x0 y no se veria nada.

use crate::plataforma::{Boton, Error, Puntero, Tecla};
use crate::techo::Concha;
use crate::teclas::Teclado;
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState};
use smithay_client_toolkit::delegate_registry;
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::registry_handlers;
use smithay_client_toolkit::seat::pointer::{PointerEvent, PointerEventKind, PointerHandler};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::xdg::window::{
    DecorationMode, Window, WindowConfigure, WindowDecorations, WindowHandler,
};
use smithay_client_toolkit::shell::xdg::{XdgShell, XdgSurface};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shm::slot::SlotPool;
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use std::os::unix::fs::FileExt;
use std::time::{Duration, Instant};
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};

/// Quien pinta el marco, el titulo y los botones de la ventana.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Marco {
    /// Lo pinta el compositor (`zxdg_decoration_manager_v1` en modo servidor).
    /// Es lo que quiere Eclipse: labwc ya pinta los marcos del escritorio y
    /// una ventana nuestra tiene que parecerse a las demas, no traer su propio
    /// marco distinto.
    DelServidor,
    /// Lo pinta la ventana. **No lo pinta nadie todavia**: lo que esto hace es
    /// pedir que el servidor no ponga el suyo, para un programa que quiera
    /// dibujar su propia barra de titulo con controles de LunUI. Hasta que esa
    /// barra exista, una ventana asi sale sin marco ninguno.
    Propio,
}

impl Marco {
    fn decoracion(self) -> WindowDecorations {
        match self {
            Marco::DelServidor => WindowDecorations::RequestServer,
            Marco::Propio => WindowDecorations::RequestClient,
        }
    }
}

/// El estado que los manejadores de smithay-client-toolkit van rellenando.
///
/// Es el gemelo del estado del panel, con `Window` donde aquel tiene
/// `LayerSurface`. Los dos no se juntan en uno **a proposito**: el panel
/// espera a su primera configuracion con una medida que la pantalla decide, y
/// la ventana con una que decide ella, y mezclar las dos esperas en un solo
/// tipo es como se cuelga un arranque.
struct Estado {
    /// El portapapeles del escritorio, por `wl_data_device`.
    portapapeles: crate::portapapeles::Portapapeles,
    registry_state: RegistryState,
    output_state: OutputState,
    seat_state: SeatState,
    shm: Shm,
    puntero: Option<wl_pointer::WlPointer>,
    teclado_wl: Option<wl_keyboard::WlKeyboard>,
    /// El mapa de teclado que mando el compositor, ya leido.
    teclado: Option<Teclado>,
    teclas: Vec<Tecla>,
    /// Si el compositor nos ha dado **el teclado**, que no es tener su mapa.
    foco_de_teclas: bool,
    puntero_eventos: Vec<Puntero>,
    ventana: Window,
    /// La medida que el compositor ha dicho, en pixeles logicos. `None` hasta
    /// la primera configuracion.
    medida: Option<(u32, u32)>,
    /// La que la ventana pidio, para cuando el compositor conteste «la que tu
    /// quieras».
    preferida: (u32, u32),
    escala: i32,
    /// Quien acabo pintando el marco, que no tiene por que ser quien se pidio:
    /// un compositor sin `zxdg_decoration_manager_v1` contesta siempre que lo
    /// pinte el cliente.
    marco: Marco,
    /// Si la ventana esta activa (el foco de las ventanas, no el del teclado):
    /// es lo que decide si el cursor de un campo de texto parpadea.
    activa: bool,
    cerrada: bool,
}

/// Una ventana de escritorio.
pub struct Ventana {
    conexion: Connection,
    cola: EventQueue<Estado>,
    estado: Estado,
    pool: Option<SlotPool>,
}

impl Ventana {
    /// Abre la ventana y **espera a que el compositor la configure**, que es
    /// cuando se sabe cuanto mide y quien pinta el marco.
    ///
    /// `titulo` es lo que sale en la barra del compositor y en la lista de
    /// ventanas; `ancho` y `alto` son la medida que se pide, en pixeles
    /// logicos. El compositor puede dar otra (una ventana maximizada o en
    /// mosaico la recibe impuesta) y entonces manda la suya.
    pub fn abrir(titulo: &str, ancho: u32, alto: u32) -> Result<Ventana, Error> {
        Ventana::abrir_con(titulo, titulo, ancho, alto, Marco::DelServidor)
    }

    /// Como [`Ventana::abrir`], diciendo ademas el identificador del programa y
    /// quien pinta el marco.
    ///
    /// El `id_app` es el `app_id` de `xdg-shell`, y no es cosmetico: es por
    /// donde el compositor empareja la ventana con su `.desktop`, o sea con su
    /// icono y su nombre en el menu. El convenio es el nombre del fichero
    /// `.desktop` sin la extension (`lunarterm`).
    pub fn abrir_con(
        titulo: &str,
        id_app: &str,
        ancho: u32,
        alto: u32,
        marco: Marco,
    ) -> Result<Ventana, Error> {
        let conexion =
            Connection::connect_to_env().map_err(|e| Error::SinCompositor(e.to_string()))?;
        let (globals, cola) = registry_queue_init::<Estado>(&conexion)
            .map_err(|e| Error::SinCompositor(e.to_string()))?;
        let qh = cola.handle();

        let compositor = CompositorState::bind(&globals, &qh)
            .map_err(|_| Error::SinProtocolo("wl_compositor"))?;
        let shell =
            XdgShell::bind(&globals, &qh).map_err(|_| Error::SinProtocolo("xdg_wm_base"))?;
        let shm = Shm::bind(&globals, &qh).map_err(|_| Error::SinProtocolo("wl_shm"))?;
        // El portapapeles es opcional: sin el se copia y se pega dentro del
        // programa y nada mas, pero la concha se abre.
        let portapapeles = crate::portapapeles::Portapapeles::new(
            smithay_client_toolkit::data_device_manager::DataDeviceManagerState::bind(
                &globals, &qh,
            )
            .ok(),
        );

        let superficie = compositor.create_surface(&qh);
        let ventana = shell.create_window(superficie, marco.decoracion(), &qh);
        ventana.set_title(titulo);
        ventana.set_app_id(id_app);
        // Un minimo que no sea cero: sin el, arrastrar el borde hasta el final
        // deja una ventana de 0 pixeles de ancho, que no se puede volver a
        // agarrar porque ya no hay donde.
        ventana.set_min_size(Some((MINIMO, MINIMO)));
        // Un primer commit SIN buffer es lo que mapea la superficie; el
        // compositor contesta con la configuracion, y solo entonces se pinta.
        ventana.commit();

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
            foco_de_teclas: false,
            ventana,
            medida: None,
            preferida: (ancho.max(MINIMO), alto.max(MINIMO)),
            escala: 1,
            // Mientras no conteste el compositor, lo que hay es lo que pinta
            // el cliente: es lo que dice el protocolo cuando no hay gestor de
            // decoracion, y suponer lo contrario seria pintar una ventana sin
            // sitio para su propia barra.
            marco: Marco::Propio,
            activa: false,
            cerrada: false,
            portapapeles,
        };

        let mut ventana = Ventana {
            conexion,
            cola,
            estado,
            pool: None,
        };
        ventana.esperar_configuracion(Duration::from_secs(5))?;
        Ok(ventana)
    }

    /// Da vueltas a la cola hasta la primera configuracion, o hasta el plazo.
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

    /// Lo que mide la ventana en pixeles, ya con la escala aplicada: el tamaño
    /// del buffer que hay que pintar.
    pub fn medida(&self) -> (u32, u32) {
        let (ancho, alto) = self.estado.medida.unwrap_or(self.estado.preferida);
        let escala = self.estado.escala.max(1) as u32;
        (ancho * escala, alto * escala)
    }

    /// La escala de la pantalla donde esta la ventana.
    pub fn escala(&self) -> i32 {
        self.estado.escala.max(1)
    }

    /// Quien pinta el marco **de verdad**, que es lo que el compositor
    /// contesto y no lo que se pidio.
    pub fn marco(&self) -> Marco {
        self.estado.marco
    }

    /// Si el compositor ha pedido cerrarla (la cruz, o `Alt+F4`).
    ///
    /// Pedir no es cerrar: la ventana sigue ahi hasta que el programa la suelta,
    /// que es lo que deja preguntar «¿seguro que quieres salir?».
    pub fn cerrada(&self) -> bool {
        self.estado.cerrada
    }

    /// Si la ventana esta activa, o sea si es la que el compositor tiene por
    /// delante.
    pub fn activa(&self) -> bool {
        self.estado.activa
    }

    /// Cambia el titulo que el compositor enseña.
    pub fn titular(&self, titulo: &str) {
        self.estado.ventana.set_title(titulo);
    }

    /// Pide al compositor que la ventana pase a pantalla completa, o que
    /// vuelva.
    ///
    /// Es una peticion: la ventana no cambia de tamaño aqui, cambia cuando
    /// llega la configuracion que la contesta.
    pub fn pantalla_completa(&self, si: bool) {
        if si {
            self.estado.ventana.set_fullscreen(None);
        } else {
            self.estado.ventana.unset_fullscreen();
        }
    }

    /// Pinta la ventana y la presenta.
    ///
    /// `pintor` recibe los pixeles en **BGRA premultiplicado**, que es lo que
    /// `wl_shm` llama `Argb8888`: en memoria el byte 0 es el azul. El buffer
    /// mide [`Ventana::medida`].
    pub fn pintar(&mut self, pintor: impl FnOnce(&mut [u8], u32, u32)) -> Result<(), Error> {
        let (ancho, alto) = self.medida();
        if ancho == 0 || alto == 0 {
            return Ok(());
        }
        let paso = ancho as i32 * 4;
        let falta = (paso * alto as i32) as usize;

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

        let superficie = self.estado.ventana.wl_surface();
        superficie.damage_buffer(0, 0, ancho as i32, alto as i32);
        // La **geometria** de la ventana es lo que el compositor considera «la
        // ventana» al colocarla y al pintarle el marco. Sin decirla, lo que
        // cuenta es la caja de todo lo que hay en la superficie, sombras
        // incluidas, y el marco del servidor sale descuadrado.
        let escala = self.estado.escala.max(1);
        self.estado.ventana.xdg_surface().set_window_geometry(
            0,
            0,
            (ancho / escala as u32) as i32,
            (alto / escala as u32) as i32,
        );
        superficie.set_buffer_scale(escala);
        buffer
            .attach_to(superficie)
            .map_err(|e| Error::Memoria(e.to_string()))?;
        self.estado.ventana.commit();
        self.conexion
            .flush()
            .map_err(|e| Error::SinCompositor(e.to_string()))?;
        Ok(())
    }

    /// Atiende lo que el compositor haya mandado. Con `bloquear`, espera a que
    /// llegue algo.
    pub fn bombear(&mut self, bloquear: bool) -> Result<(), Error> {
        let resultado = if bloquear {
            self.cola.blocking_dispatch(&mut self.estado).map(|_| ())
        } else {
            self.cola.roundtrip(&mut self.estado).map(|_| ())
        };
        resultado.map_err(|e| Error::SinCompositor(e.to_string()))
    }

    /// Duerme hasta que el compositor mande algo, avise otro hilo, venza un
    /// temporizador de FerroUI o pase `tope`. Es la misma espera que la del
    /// panel: sin ella, el cursor de un campo no parpadearia en una ventana
    /// quieta.
    pub fn esperar(
        &mut self,
        bucle: &crate::bucle::Bucle,
        tope: Option<std::time::Duration>,
    ) -> Result<(), Error> {
        crate::plataforma::esperar_cola(
            &mut self.cola,
            &self.conexion,
            &mut self.estado,
            bucle,
            tope,
        )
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

    /// El portapapeles de la ventana, para preguntarle.
    pub fn portapapeles(&self) -> &crate::portapapeles::Portapapeles {
        &self.estado.portapapeles
    }

    /// Si el asiento nos ha dado un raton.
    pub fn tiene_puntero(&self) -> bool {
        self.estado.puntero.is_some()
    }

    /// Si ya tenemos el mapa de teclado del compositor.
    pub fn tiene_teclado(&self) -> bool {
        self.estado.teclado.is_some()
    }

    /// Si el compositor nos ha dado el teclado ahora mismo. Lo que se pulse
    /// antes de esto **se pierde**.
    pub fn tiene_foco_de_teclas(&self) -> bool {
        self.estado.foco_de_teclas
    }

    /// Se lleva lo que el raton ha hecho desde la ultima vez.
    pub fn eventos_del_puntero(&mut self) -> Vec<Puntero> {
        std::mem::take(&mut self.estado.puntero_eventos)
    }

    /// Se lleva lo que el teclado ha hecho desde la ultima vez.
    pub fn eventos_de_teclas(&mut self) -> Vec<Tecla> {
        std::mem::take(&mut self.estado.teclas)
    }
}

/// La ventana, vista como la concha que el techo de FerroUI pide debajo.
///
/// Es una capa de traduccion y nada mas: cada metodo es el de la ventana con
/// el nombre que usa el techo, igual que el del panel. Lo propio de una
/// ventana -- el titulo, el marco, la cruz, la pantalla completa -- no esta
/// aqui a proposito: se pide por `techo.concha()`.
impl Concha for Ventana {
    fn poner_portapapeles(&mut self, datos: Vec<(String, std::sync::Arc<[u8]>)>) {
        let _ = Ventana::poner_portapapeles(self, datos);
    }

    fn tipos_del_portapapeles(&self) -> Vec<String> {
        self.estado.portapapeles.tipos()
    }

    fn leer_portapapeles(&self, tipo: &str) -> Option<crate::portapapeles::Lectura> {
        self.estado.portapapeles.leer(tipo)
    }

    fn portapapeles_es_nuestro(&self) -> bool {
        self.estado.portapapeles.es_nuestro()
    }

    fn escala(&self) -> i32 {
        Ventana::escala(self)
    }

    fn medida(&self) -> (u32, u32) {
        Ventana::medida(self)
    }

    fn pintar(&mut self, pintor: &mut dyn FnMut(&mut [u8], u32, u32)) -> Result<(), Error> {
        Ventana::pintar(self, |lienzo, ancho, alto| pintor(lienzo, ancho, alto))
    }
}

/// El ancho y el alto minimos de una ventana, en pixeles logicos.
const MINIMO: u32 = 64;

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

impl WindowHandler for Estado {
    /// La cruz del marco, o `Alt+F4`. **No cierra nada**: lo apunta, y quien
    /// decide es el programa.
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        self.cerrada = true;
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &Window,
        configuracion: WindowConfigure,
        _serial: u32,
    ) {
        // «La que tu quieras» es `None`, no cero, y es lo que contesta un
        // compositor al abrir una ventana flotante: ahi vale la preferida. Si
        // ya habia una medida, se conserva, porque una configuracion sin
        // medida (un cambio de estado, por ejemplo) no es una orden de
        // encogerse a lo que se pidio al nacer.
        let (ancho, alto) = configuracion.new_size;
        let (antes_ancho, antes_alto) = self.medida.unwrap_or(self.preferida);
        self.medida = Some((
            ancho.map(|a| a.get()).unwrap_or(antes_ancho).max(MINIMO),
            alto.map(|a| a.get()).unwrap_or(antes_alto).max(MINIMO),
        ));
        self.marco = match configuracion.decoration_mode {
            DecorationMode::Server => Marco::DelServidor,
            DecorationMode::Client => Marco::Propio,
        };
        self.activa = configuracion.is_activated();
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
        }
        // El teclado **siempre**, al reves que en el panel: una ventana no
        // elige si quiere teclas, las recibe cuando tiene el foco. Y no se
        // pide a sctk, porque su modulo de teclado es xkbcommon, que es C: el
        // objeto va pelado y el mapa lo lee `crate::teclas` con kbvm.
        if capability == Capability::Keyboard && self.teclado_wl.is_none() {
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
            self.foco_de_teclas = false;
            self.teclas.push(Tecla::Foco(false));
        }
        if capability == Capability::Pointer {
            if let Some(puntero) = self.puntero.take() {
                puntero.release();
            }
            // Sin raton no hay quien suelte el boton: se avisa de que se fue, o
            // un control se queda pulsado para siempre.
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
        let nuestra = self.ventana.wl_surface().clone();
        for evento in eventos {
            // El raton puede estar sobre otra superficie nuestra (un menu, el
            // marco en algunos compositores) y todo llega por el mismo sitio.
            if evento.surface != nuestra {
                continue;
            }
            if let PointerEventKind::Enter { serial } | PointerEventKind::Press { serial, .. } =
                evento.kind
            {
                self.portapapeles.entrada(serial);
            }
            let (x, y) = evento.position;
            let apuntado = match evento.kind {
                PointerEventKind::Enter { .. } => Some(Puntero::Entra { x, y }),
                PointerEventKind::Leave { .. } => Some(Puntero::Sale),
                PointerEventKind::Motion { .. } => Some(Puntero::Mueve { x, y }),
                PointerEventKind::Press { button, .. } => {
                    boton_de_codigo(button).map(|boton| Puntero::Pulsa { x, y, boton })
                }
                PointerEventKind::Release { button, .. } => {
                    boton_de_codigo(button).map(|boton| Puntero::Suelta { x, y, boton })
                }
                PointerEventKind::Axis {
                    horizontal,
                    vertical,
                    ..
                } => Some(Puntero::Rueda {
                    x,
                    y,
                    dx: crate::plataforma::pasos_de_rueda(&horizontal),
                    dy: crate::plataforma::pasos_de_rueda(&vertical),
                }),
            };
            if let Some(apuntado) = apuntado {
                self.puntero_eventos.push(apuntado);
            }
        }
    }
}

/// El boton de LunUI de un codigo de Wayland.
///
/// Wayland los numera con los codigos de `linux/input-event-codes.h`
/// (`BTN_LEFT` es 0x110). El panel tiene esta misma tabla en su propio
/// `Boton::de_codigo`, que es privado; cuando se pueda tocar
/// `plataforma.rs`, las dos se quedan en una.
fn boton_de_codigo(codigo: u32) -> Option<Boton> {
    match codigo {
        0x110 => Some(Boton::Izquierdo),
        0x111 => Some(Boton::Derecho),
        0x112 => Some(Boton::Central),
        0x113 => Some(Boton::Atras),
        0x114 => Some(Boton::Adelante),
        _ => None,
    }
}

/// Los datos del objeto de teclado, para que sus eventos los reparta lo de
/// aqui abajo y no el manejador generico de smithay-client-toolkit, que es el
/// que pediria xkbcommon.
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

#[cfg(test)]
mod pruebas {
    use super::*;

    #[test]
    fn el_marco_del_servidor_se_pide_como_tal() {
        assert_eq!(
            Marco::DelServidor.decoracion(),
            WindowDecorations::RequestServer
        );
        assert_eq!(Marco::Propio.decoracion(), WindowDecorations::RequestClient);
    }

    #[test]
    fn los_botones_son_los_mismos_que_los_del_panel() {
        // Los codigos de `linux/input-event-codes.h`, que es lo que manda
        // Wayland. Si esta tabla se desvia de la del panel, un clic derecho en
        // una ventana no es un clic derecho en la barra.
        assert_eq!(boton_de_codigo(0x110), Some(Boton::Izquierdo));
        assert_eq!(boton_de_codigo(0x111), Some(Boton::Derecho));
        assert_eq!(boton_de_codigo(0x112), Some(Boton::Central));
        assert_eq!(boton_de_codigo(0x113), Some(Boton::Atras));
        assert_eq!(boton_de_codigo(0x114), Some(Boton::Adelante));
        // Un raton de juegos tiene mas botones de los que nombramos.
        assert_eq!(boton_de_codigo(0x115), None);
    }
}
