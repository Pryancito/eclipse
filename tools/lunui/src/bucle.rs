//! El **bucle** del hilo de la interfaz (`IDispatcherImpl`): quien despierta a
//! FerroUI cuando vence un temporizador o cuando otro hilo le manda trabajo.
//!
//! FerroUI trae su propio bucle (`ManagedDispatcherImpl`), pero ese bucle
//! **duerme en una variable de condicion** y no sabe nada de Wayland: o se le
//! da el hilo entero, y entonces nadie lee la conexion, o no se le da, y
//! entonces **ningun temporizador vence nunca**. Lo segundo es lo que pasaba:
//! el submenu que se abre al dejar el raton encima, el cursor que parpadea en
//! un campo de texto, el aviso que sale al rato... todo eso son temporizadores
//! de FerroUI, y un `lunar*` no los veia.
//!
//! Este bucle hace lo que hace cualquier bucle de escritorio: duerme en
//! `poll` sobre **el descriptor de Wayland y un tubo propio** a la vez, con el
//! plazo del siguiente temporizador. Se despierta si el compositor manda algo,
//! si otro hilo escribe en el tubo (el de dibujo, por ejemplo) o si vence el
//! plazo; y al despertar le cuenta a FerroUI lo que toque.
//!
//! El tubo es `pipe2` con `rustix`, que es Rust puro y ya venia en el arbol por
//! `wayland-backend`: nada de C ni de bibliotecas del sistema.

use ferroui_base::threading::{
    CancellationToken, DispatcherImplEvent, IControlledDispatcherImpl, IDispatcherImpl,
    IDispatcherImplWithExplicitBackgroundProcessing, IDispatcherImplWithPendingInput,
    IDispatcherSignal,
};
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
use rustix::pipe::{pipe_with, PipeFlags};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

/// Lo que otros hilos pueden tocar: el aviso y el tubo que despierta al hilo.
struct Despertador {
    avisado: AtomicBool,
    lee: OwnedFd,
    escribe: OwnedFd,
}

impl IDispatcherSignal for Despertador {
    fn signal(&self) {
        // Un byte basta: lo que cuenta es que el `poll` se despierte. Si el
        // tubo esta lleno es que ya hay un aviso pendiente, y no hace falta
        // otro.
        if !self.avisado.swap(true, Ordering::AcqRel) {
            let _ = rustix::io::write(&self.escribe, &[1]);
        }
    }
}

/// El bucle del hilo de la interfaz.
pub struct Bucle {
    despertador: Arc<Despertador>,
    reloj: Instant,
    hilo: ThreadId,
    /// Cuando vence el siguiente temporizador, en milisegundos del reloj.
    siguiente: Cell<Option<i64>>,
    fondo_pedido: Cell<bool>,
    avisado: DispatcherImplEvent,
    temporizador: DispatcherImplEvent,
    fondo: DispatcherImplEvent,
}

impl Bucle {
    /// Un bucle para **este** hilo, que tiene que ser el de la interfaz.
    pub fn new() -> std::io::Result<Bucle> {
        let (lee, escribe) = pipe_with(PipeFlags::NONBLOCK | PipeFlags::CLOEXEC)?;
        Ok(Bucle {
            despertador: Arc::new(Despertador {
                avisado: AtomicBool::new(false),
                lee,
                escribe,
            }),
            reloj: Instant::now(),
            hilo: thread::current().id(),
            siguiente: Cell::new(None),
            fondo_pedido: Cell::new(false),
            avisado: DispatcherImplEvent::new(),
            temporizador: DispatcherImplEvent::new(),
            fondo: DispatcherImplEvent::new(),
        })
    }

    /// Cuenta a FerroUI lo que haya pasado sin esperar a nada: los avisos de
    /// otros hilos, los temporizadores vencidos y el trabajo de fondo.
    ///
    /// Da varias vueltas porque atender una cosa puede traer otra (un
    /// temporizador que pone otro ya vencido), pero no infinitas: una
    /// animacion que se pide a si misma a cada vuelta no puede colgar el hilo.
    pub fn atender(&self) {
        for _ in 0..64 {
            if self.despertador.avisado.swap(false, Ordering::AcqRel) {
                self.vaciar_tubo();
                self.avisado.raise();
                continue;
            }
            if self
                .siguiente
                .get()
                .is_some_and(|vence| vence <= self.now())
            {
                self.siguiente.set(None);
                self.temporizador.raise();
                continue;
            }
            if self.fondo_pedido.replace(false) {
                self.fondo.raise();
                continue;
            }
            return;
        }
    }

    /// Duerme hasta que el compositor mande algo por `wayland`, otro hilo
    /// avise, venza el siguiente temporizador o pase `tope`. Devuelve si
    /// `wayland` tiene algo que leer.
    pub fn esperar(
        &self,
        wayland: BorrowedFd<'_>,
        tope: Option<Duration>,
    ) -> std::io::Result<bool> {
        let hasta_temporizador = self
            .siguiente
            .get()
            .map(|vence| Duration::from_millis((vence - self.now()).max(0) as u64));
        let plazo = match (hasta_temporizador, tope) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        // Si ya hay algo pendiente no se duerme: un aviso que llego antes de
        // entrar aqui no volveria a escribir en el tubo.
        if self.despertador.avisado.load(Ordering::Acquire) || self.fondo_pedido.get() {
            return Ok(false);
        }
        let plazo = plazo.map(|p| Timespec {
            tv_sec: p.as_secs() as _,
            tv_nsec: p.subsec_nanos() as _,
        });
        let mut fds = [
            PollFd::new(&wayland, PollFlags::IN),
            PollFd::new(&self.despertador.lee, PollFlags::IN),
        ];
        match poll(&mut fds, plazo.as_ref()) {
            Ok(_) => {}
            // Una señal interrumpe el `poll`: no es un fallo, es una vuelta.
            Err(rustix::io::Errno::INTR) => return Ok(false),
            Err(e) => return Err(e.into()),
        }
        Ok(fds[0]
            .revents()
            .intersects(PollFlags::IN | PollFlags::ERR | PollFlags::HUP))
    }

    /// Si hay un temporizador pendiente, para un test.
    pub fn hay_temporizador(&self) -> bool {
        self.siguiente.get().is_some()
    }

    fn vaciar_tubo(&self) {
        let mut basura = [0u8; 64];
        while matches!(rustix::io::read(&self.despertador.lee, &mut basura), Ok(n) if n > 0) {}
    }
}

impl IDispatcherImpl for Bucle {
    fn current_thread_is_loop_thread(&self) -> bool {
        thread::current().id() == self.hilo
    }

    fn signal(&self) {
        self.despertador.signal();
    }

    fn signal_handle(&self) -> Arc<dyn IDispatcherSignal> {
        self.despertador.clone()
    }

    fn signaled(&self) -> &DispatcherImplEvent {
        &self.avisado
    }

    fn timer(&self) -> &DispatcherImplEvent {
        &self.temporizador
    }

    fn now(&self) -> i64 {
        self.reloj.elapsed().as_millis() as i64
    }

    fn update_timer(&self, vence: Option<i64>) {
        self.siguiente.set(vence);
        // Desde otro hilo no se puede tocar la celda... y FerroUI no lo hace:
        // los temporizadores son del hilo de la interfaz. Si alguna vez lo
        // hiciera, el aviso es lo que despierta el `poll` para recalcular.
        if !self.current_thread_is_loop_thread() {
            self.despertador.signal();
        }
    }

    fn as_pending_input(&self) -> Option<&dyn IDispatcherImplWithPendingInput> {
        Some(self)
    }

    fn as_explicit_background_processing(
        &self,
    ) -> Option<&dyn IDispatcherImplWithExplicitBackgroundProcessing> {
        Some(self)
    }

    fn as_controlled(&self) -> Option<&dyn IControlledDispatcherImpl> {
        Some(self)
    }
}

/// La entrada no pasa por aqui: la reparte el panel desde su cola, asi que el
/// bucle no puede decir si hay alguna pendiente.
impl IDispatcherImplWithPendingInput for Bucle {
    fn can_query_pending_input(&self) -> bool {
        false
    }

    fn has_pending_input(&self) -> bool {
        false
    }
}

impl IDispatcherImplWithExplicitBackgroundProcessing for Bucle {
    fn ready_for_background_processing(&self) -> &DispatcherImplEvent {
        &self.fondo
    }

    fn request_background_processing(&self) {
        self.fondo_pedido.set(true);
    }
}

/// Un bucle sin Wayland, para quien llame a `Dispatcher::main_loop` (un
/// dialogo modal, por ejemplo): duerme solo en el tubo y en los
/// temporizadores. Un panel de LunUI no pasa por aqui: su bucle es
/// [`crate::sistema::PanelMontado::atender`].
impl IControlledDispatcherImpl for Bucle {
    fn run_loop(&self, fin: CancellationToken) {
        while !fin.is_cancelled() {
            self.atender();
            if fin.is_cancelled() {
                break;
            }
            // Sin descriptor de Wayland, el tubo hace los dos papeles.
            let _ = self.esperar(
                self.despertador.lee.as_fd(),
                Some(Duration::from_millis(100)),
            );
        }
    }
}
