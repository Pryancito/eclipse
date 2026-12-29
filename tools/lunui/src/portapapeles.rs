//! El **portapapeles**: copiar y pegar entre un `lunar*` y cualquier otro
//! programa del escritorio, con `wl_data_device`.
//!
//! Tiene dos mitades, y van en el mismo fichero porque una no tiene sentido
//! sin la otra:
//!
//! * [`Portapapeles`]: la de Wayland. Vive dentro del estado de cada concha
//!   (panel o ventana), porque los eventos de la seleccion llegan por la misma
//!   cola que el raton y el teclado.
//! * [`PortapapelesDeFerroUI`]: el `IClipboardImpl` que FerroUI pide. Es el que
//!   usa un `TextBox` con `Ctrl+C` y `Ctrl+V`, y habla con la concha que este
//!   en pantalla.
//!
//! Tres cosas de Wayland que mandan aqui, y que no se ven si no se dicen:
//!
//! * **Los datos no viajan por el compositor, viajan por un tubo.** Quien pega
//!   pide un tipo (`text/plain;charset=utf-8`) y quien copio lo escribe en un
//!   descriptor que le pasan. Por eso se escribe y se lee en **otro hilo**: un
//!   programa que tarda en leer no puede congelar la interfaz del que copio.
//! * **Leerse a uno mismo por el tubo es un abrazo mortal**: el que pide espera
//!   los datos y el que tiene que escribirlos es el mismo hilo, esperando. Si
//!   la seleccion es nuestra, los datos salen de la memoria y no del tubo.
//! * **Poner la seleccion pide el serial de una entrada reciente** (una tecla,
//!   un clic, el raton entrando): el compositor no deja a un programa cambiar
//!   el portapapeles por su cuenta. Y **solo el que tiene el teclado se entera
//!   de la seleccion**: una barra sin teclado no puede pegar.

use crate::techo::Concha;
use ferroui_base::input::platform::{ClipboardError, IClipboardImpl, IOwnedClipboardImpl};
use ferroui_base::input::{
    AsyncDataTransferExtensions, DataFormat, DataTransfer, DataTransferItem, IAsyncDataTransfer,
    LocalBoxFuture,
};
use smithay_client_toolkit::data_device_manager::data_device::DataDevice;
use smithay_client_toolkit::data_device_manager::data_offer::SelectionOffer;
use smithay_client_toolkit::data_device_manager::data_source::CopyPasteSource;
use smithay_client_toolkit::data_device_manager::{DataDeviceManagerState, WritePipe};
use std::cell::RefCell;
use std::future::Future;
use std::io::{Read, Write};
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;
use wayland_client::protocol::{wl_data_device, wl_data_source, wl_seat};
use wayland_client::{Dispatch, QueueHandle};

/// Los nombres del texto que se ofrecen al copiar, del mejor al peor. El
/// primero es el de hoy; los otros dos son los que piden los programas de X11
/// a traves de Xwayland.
pub const TIPOS_DE_TEXTO: [&str; 4] = [
    "text/plain;charset=utf-8",
    "text/plain",
    "UTF8_STRING",
    "STRING",
];

/// Lo mas que se espera a que el otro programa escriba lo que se pego. Un
/// programa colgado no puede colgar tambien al que pega.
const PLAZO_DE_LECTURA: Duration = Duration::from_secs(5);

/// La mitad de Wayland del portapapeles de una concha.
#[derive(Default)]
pub struct Portapapeles {
    gestor: Option<DataDeviceManagerState>,
    dispositivo: Option<DataDevice>,
    /// Lo que copiamos nosotros, mientras siga siendo la seleccion.
    fuente: Option<CopyPasteSource>,
    datos: Vec<(String, Arc<[u8]>)>,
    /// Lo que copio otro, si nos lo han anunciado.
    oferta: Option<SelectionOffer>,
    /// El serial de la ultima entrada que nos llego. Es lo que pide el
    /// compositor para dejarnos poner la seleccion.
    serial: Option<u32>,
}

impl Portapapeles {
    /// Con el gestor de `wl_data_device`, si el compositor lo sirve.
    pub fn new(gestor: Option<DataDeviceManagerState>) -> Portapapeles {
        Portapapeles {
            gestor,
            ..Portapapeles::default()
        }
    }

    /// Pide el dispositivo de datos del asiento, una vez.
    pub fn con_asiento<D>(&mut self, qh: &QueueHandle<D>, asiento: &wl_seat::WlSeat)
    where
        D: Dispatch<
                wl_data_device::WlDataDevice,
                smithay_client_toolkit::data_device_manager::data_device::DataDeviceData,
            > + 'static,
    {
        if self.dispositivo.is_none() {
            if let Some(gestor) = &self.gestor {
                self.dispositivo = Some(gestor.get_data_device(qh, asiento));
            }
        }
    }

    /// Apunta el serial de una entrada (tecla, clic, entrada del raton).
    pub fn entrada(&mut self, serial: u32) {
        self.serial = Some(serial);
    }

    /// Si el compositor sirve el portapapeles.
    pub fn sirve(&self) -> bool {
        self.dispositivo.is_some()
    }

    /// Pone `datos` (tipo y bytes) como la seleccion del escritorio. Con
    /// `datos` vacio, la vacia.
    ///
    /// `Err` si no se puede: sin dispositivo, o sin ninguna entrada todavia
    /// (el compositor la rechazaria sin decir nada, que es peor).
    pub fn poner<D>(
        &mut self,
        qh: &QueueHandle<D>,
        datos: Vec<(String, Arc<[u8]>)>,
    ) -> Result<(), &'static str>
    where
        D: Dispatch<
                wl_data_source::WlDataSource,
                smithay_client_toolkit::data_device_manager::data_source::DataSourceData<()>,
            > + 'static,
    {
        let (Some(gestor), Some(dispositivo)) = (&self.gestor, &self.dispositivo) else {
            return Err("el compositor no sirve wl_data_device");
        };
        let serial = self.serial.ok_or("todavia no ha llegado ninguna entrada")?;
        if datos.is_empty() {
            dispositivo.unset_selection(serial);
            self.fuente = None;
            self.datos.clear();
            return Ok(());
        }
        let fuente =
            gestor.create_copy_paste_source(qh, datos.iter().map(|(tipo, _)| tipo.clone()));
        fuente.set_selection(dispositivo, serial);
        self.fuente = Some(fuente);
        self.datos = datos;
        Ok(())
    }

    /// Si la seleccion de ahora es la nuestra.
    pub fn es_nuestro(&self) -> bool {
        self.fuente.is_some()
    }

    /// Los tipos de lo que hay en el portapapeles.
    pub fn tipos(&self) -> Vec<String> {
        if self.fuente.is_some() {
            return self.datos.iter().map(|(tipo, _)| tipo.clone()).collect();
        }
        self.oferta
            .as_ref()
            .map(|oferta| oferta.with_mime_types(|tipos| tipos.to_vec()))
            .unwrap_or_default()
    }

    /// Lee lo que hay en el portapapeles con el tipo `tipo`.
    ///
    /// Si es nuestro sale de la memoria (ver el principio del modulo). Si es
    /// de otro, se pide por el tubo y se lee en otro hilo: lo que devuelve es
    /// una lectura que acaba cuando el otro programa cierra su lado.
    pub fn leer(&self, tipo: &str) -> Option<Lectura> {
        if self.fuente.is_some() {
            let (_, bytes) = self.datos.iter().find(|(t, _)| t == tipo)?;
            return Some(Lectura::lista(Some(bytes.to_vec())));
        }
        let tubo = self.oferta.as_ref()?.receive(tipo.to_string()).ok()?;
        let lectura = Lectura::pendiente();
        let compartida = lectura.compartida.clone();
        std::thread::spawn(move || {
            let mut tubo = tubo;
            let mut bytes = Vec::new();
            let resultado = leer_con_plazo(&mut tubo, &mut bytes, PLAZO_DE_LECTURA);
            terminar(&compartida, resultado.ok().map(|()| bytes));
        });
        Some(lectura)
    }

    /// El compositor anuncia una seleccion nueva (o ninguna).
    pub fn seleccion(&mut self) {
        self.oferta = self
            .dispositivo
            .as_ref()
            .and_then(|d| d.data().selection_offer());
    }

    /// Otro programa quiere lo que copiamos: se le escribe en otro hilo.
    pub fn mandar(&self, fuente: &wl_data_source::WlDataSource, tipo: &str, tubo: WritePipe) {
        if self.fuente.as_ref().map(|f| f.inner()) != Some(fuente) {
            return;
        }
        let Some((_, bytes)) = self.datos.iter().find(|(t, _)| t == tipo) else {
            return;
        };
        let bytes = bytes.clone();
        std::thread::spawn(move || {
            let mut tubo = tubo;
            // Si el otro cierra antes de leerlo todo, no es asunto nuestro.
            let _ = tubo.write_all(&bytes);
        });
    }

    /// Otro programa ha copiado algo: lo nuestro ya no es la seleccion.
    pub fn cancelada(&mut self, fuente: &wl_data_source::WlDataSource) {
        if self.fuente.as_ref().map(|f| f.inner()) == Some(fuente) {
            self.fuente = None;
            self.datos.clear();
        }
    }
}

/// Lee hasta el final del tubo, o hasta que pase `plazo`.
///
/// El tubo de sctk es bloqueante, y un programa que no cierra su lado dejaria
/// este hilo colgado para siempre; con `poll` el plazo se cumple.
fn leer_con_plazo(
    tubo: &mut smithay_client_toolkit::data_device_manager::ReadPipe,
    bytes: &mut Vec<u8>,
    plazo: Duration,
) -> std::io::Result<()> {
    use rustix::event::{poll, PollFd, PollFlags, Timespec};
    let fin = std::time::Instant::now() + plazo;
    let mut trozo = [0u8; 8192];
    loop {
        let queda = fin.saturating_duration_since(std::time::Instant::now());
        if queda.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        let espera = Timespec {
            tv_sec: queda.as_secs() as _,
            tv_nsec: queda.subsec_nanos() as _,
        };
        let mut fds = [PollFd::new(&*tubo, PollFlags::IN)];
        poll(&mut fds, Some(&espera))?;
        if fds[0].revents().is_empty() {
            continue;
        }
        match tubo.read(&mut trozo) {
            Ok(0) => return Ok(()),
            Ok(n) => bytes.extend_from_slice(&trozo[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// Lo que se comparte entre el hilo que lee y el futuro que espera.
#[derive(Default)]
struct EstadoDeLectura {
    hecho: bool,
    bytes: Option<Vec<u8>>,
    despertar: Option<Waker>,
}

fn terminar(compartida: &Arc<Mutex<EstadoDeLectura>>, bytes: Option<Vec<u8>>) {
    let despertar = {
        let mut estado = compartida.lock().unwrap_or_else(|e| e.into_inner());
        estado.hecho = true;
        estado.bytes = bytes;
        estado.despertar.take()
    };
    // Despertar el futuro es mandarle trabajo al hilo de la interfaz, y eso
    // despierta el `poll` del bucle: por eso un pegado no espera a que el
    // raton se mueva.
    if let Some(despertar) = despertar {
        despertar.wake();
    }
}

/// Una lectura del portapapeles: un futuro que acaba con los bytes, o `None`
/// si el otro programa no los dio.
pub struct Lectura {
    compartida: Arc<Mutex<EstadoDeLectura>>,
}

impl Lectura {
    fn lista(bytes: Option<Vec<u8>>) -> Lectura {
        Lectura {
            compartida: Arc::new(Mutex::new(EstadoDeLectura {
                hecho: true,
                bytes,
                despertar: None,
            })),
        }
    }

    fn pendiente() -> Lectura {
        Lectura {
            compartida: Arc::new(Mutex::new(EstadoDeLectura::default())),
        }
    }
}

impl Future for Lectura {
    type Output = Option<Vec<u8>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut estado = self.compartida.lock().unwrap_or_else(|e| e.into_inner());
        if estado.hecho {
            return Poll::Ready(estado.bytes.take());
        }
        estado.despertar = Some(cx.waker().clone());
        Poll::Pending
    }
}

/// Implementa los tres manejadores de datos de sctk sobre el estado de una
/// concha, mandandolo todo a su campo `portapapeles`.
///
/// Es una macro y no un trait generico porque los manejadores de sctk se
/// implementan sobre el tipo del estado, y el panel y la ventana tienen cada
/// uno el suyo.
#[macro_export]
#[doc(hidden)]
macro_rules! portapapeles_en {
    ($estado:ty) => {
        impl smithay_client_toolkit::data_device_manager::data_device::DataDeviceHandler
            for $estado
        {
            fn enter(
                &mut self,
                _: &wayland_client::Connection,
                _: &wayland_client::QueueHandle<Self>,
                _: &wayland_client::protocol::wl_data_device::WlDataDevice,
                _: f64,
                _: f64,
                _: &wayland_client::protocol::wl_surface::WlSurface,
            ) {
            }

            fn leave(
                &mut self,
                _: &wayland_client::Connection,
                _: &wayland_client::QueueHandle<Self>,
                _: &wayland_client::protocol::wl_data_device::WlDataDevice,
            ) {
            }

            fn motion(
                &mut self,
                _: &wayland_client::Connection,
                _: &wayland_client::QueueHandle<Self>,
                _: &wayland_client::protocol::wl_data_device::WlDataDevice,
                _: f64,
                _: f64,
            ) {
            }

            fn selection(
                &mut self,
                _: &wayland_client::Connection,
                _: &wayland_client::QueueHandle<Self>,
                _: &wayland_client::protocol::wl_data_device::WlDataDevice,
            ) {
                self.portapapeles.seleccion();
            }

            fn drop_performed(
                &mut self,
                _: &wayland_client::Connection,
                _: &wayland_client::QueueHandle<Self>,
                _: &wayland_client::protocol::wl_data_device::WlDataDevice,
            ) {
            }
        }

        impl smithay_client_toolkit::data_device_manager::data_offer::DataOfferHandler for $estado {
            fn source_actions(
                &mut self,
                _: &wayland_client::Connection,
                _: &wayland_client::QueueHandle<Self>,
                _: &mut smithay_client_toolkit::data_device_manager::data_offer::DragOffer,
                _: wayland_client::protocol::wl_data_device_manager::DndAction,
            ) {
            }

            fn selected_action(
                &mut self,
                _: &wayland_client::Connection,
                _: &wayland_client::QueueHandle<Self>,
                _: &mut smithay_client_toolkit::data_device_manager::data_offer::DragOffer,
                _: wayland_client::protocol::wl_data_device_manager::DndAction,
            ) {
            }
        }

        impl smithay_client_toolkit::data_device_manager::data_source::DataSourceHandler
            for $estado
        {
            fn accept_mime(
                &mut self,
                _: &wayland_client::Connection,
                _: &wayland_client::QueueHandle<Self>,
                _: &wayland_client::protocol::wl_data_source::WlDataSource,
                _: Option<String>,
            ) {
            }

            fn send_request(
                &mut self,
                _: &wayland_client::Connection,
                _: &wayland_client::QueueHandle<Self>,
                fuente: &wayland_client::protocol::wl_data_source::WlDataSource,
                tipo: String,
                tubo: smithay_client_toolkit::data_device_manager::WritePipe,
            ) {
                self.portapapeles.mandar(fuente, &tipo, tubo);
            }

            fn cancelled(
                &mut self,
                _: &wayland_client::Connection,
                _: &wayland_client::QueueHandle<Self>,
                fuente: &wayland_client::protocol::wl_data_source::WlDataSource,
            ) {
                self.portapapeles.cancelada(fuente);
            }

            fn dnd_dropped(
                &mut self,
                _: &wayland_client::Connection,
                _: &wayland_client::QueueHandle<Self>,
                _: &wayland_client::protocol::wl_data_source::WlDataSource,
            ) {
            }

            fn dnd_finished(
                &mut self,
                _: &wayland_client::Connection,
                _: &wayland_client::QueueHandle<Self>,
                _: &wayland_client::protocol::wl_data_source::WlDataSource,
            ) {
            }

            fn action(
                &mut self,
                _: &wayland_client::Connection,
                _: &wayland_client::QueueHandle<Self>,
                _: &wayland_client::protocol::wl_data_source::WlDataSource,
                _: wayland_client::protocol::wl_data_device_manager::DndAction,
            ) {
            }
        }
    };
}

// ---------------------------------------------------------------------------
// La mitad de FerroUI.
// ---------------------------------------------------------------------------

ferroui_base::ferro_thread_local! {
    /// La concha cuyo portapapeles usa FerroUI: la ultima que se monto. Un
    /// programa de LunUI es un panel o una ventana, asi que es la suya.
    static CONCHA: RefCell<Option<Weak<RefCell<dyn Concha>>>> = const { RefCell::new(None) };
}

/// Apunta la concha cuyo portapapeles usa FerroUI. La llama `crate::sistema`
/// al montar un panel o una ventana.
pub(crate) fn usar(concha: Weak<RefCell<dyn Concha>>) {
    CONCHA.with(|slot| *slot.borrow_mut() = Some(concha));
}

fn concha() -> Option<Rc<RefCell<dyn Concha>>> {
    CONCHA.with(|slot| slot.borrow().as_ref().and_then(Weak::upgrade))
}

/// El `IClipboardImpl` de LunUI: hoy texto, que es lo que copian y pegan un
/// campo y un terminal.
pub struct PortapapelesDeFerroUI;

impl IClipboardImpl for PortapapelesDeFerroUI {
    fn try_get_data_async(
        &self,
    ) -> LocalBoxFuture<Result<Option<Rc<dyn IAsyncDataTransfer>>, ClipboardError>> {
        // Se elige el tipo y se pide la lectura aqui, en el hilo de la
        // interfaz, que es donde vive la concha; esperar los bytes es lo unico
        // que va en el futuro.
        let lectura = concha().and_then(|concha| {
            let concha = concha.borrow();
            let tipos = concha.tipos_del_portapapeles();
            let tipo = TIPOS_DE_TEXTO
                .iter()
                .find(|t| tipos.iter().any(|o| o == *t))?;
            concha.leer_portapapeles(tipo)
        });
        Box::pin(async move {
            let Some(lectura) = lectura else {
                return Ok(None);
            };
            let Some(bytes) = lectura.await else {
                return Ok(None);
            };
            let texto = String::from_utf8_lossy(&bytes).into_owned();
            let elemento = DataTransferItem::new();
            elemento.set(&DataFormat::text(), Some(texto));
            let datos = DataTransfer::new();
            datos.add(elemento);
            Ok(Some(datos as Rc<dyn IAsyncDataTransfer>))
        })
    }

    fn set_data_async(
        &self,
        datos: Rc<dyn IAsyncDataTransfer>,
    ) -> LocalBoxFuture<Result<(), ClipboardError>> {
        Box::pin(async move {
            let texto = datos.try_get_text_async().await?;
            let Some(concha) = concha() else {
                return Ok(());
            };
            let ofrecido: Vec<(String, Arc<[u8]>)> = match texto {
                Some(texto) => {
                    let bytes: Arc<[u8]> = Arc::from(texto.into_bytes());
                    TIPOS_DE_TEXTO
                        .iter()
                        .map(|tipo| (tipo.to_string(), bytes.clone()))
                        .collect()
                }
                None => Vec::new(),
            };
            // Que no se pueda (sin entrada todavia) no es un error de FerroUI:
            // el texto se queda sin copiar, como en cualquier escritorio que
            // no deja copiar a un programa sin foco.
            concha.borrow_mut().poner_portapapeles(ofrecido);
            Ok(())
        })
    }

    fn clear_async(&self) -> LocalBoxFuture<Result<(), ClipboardError>> {
        if let Some(concha) = concha() {
            concha.borrow_mut().poner_portapapeles(Vec::new());
        }
        Box::pin(async { Ok(()) })
    }

    fn as_owned_clipboard_impl(&self) -> Option<&dyn IOwnedClipboardImpl> {
        Some(self)
    }
}

impl IOwnedClipboardImpl for PortapapelesDeFerroUI {
    fn is_current_owner_async(&self) -> LocalBoxFuture<Result<bool, ClipboardError>> {
        let nuestro = concha().is_some_and(|c| c.borrow().portapapeles_es_nuestro());
        Box::pin(async move { Ok(nuestro) })
    }
}
