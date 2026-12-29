//! **La pty, pasada por el lector de marcas OSC 133.**
//!
//! Esto es lo que hace que este terminal tenga **bloques** y Alacritty no: cada
//! orden con su salida, su codigo de salida y las filas que ocupa en la
//! rejilla, que es lo que luego se puede plegar.
//!
//! ## Por que va aqui y no en el motor
//!
//! Ni `alacritty_terminal` ni `vte` entienden OSC 133: el `Handler` del motor
//! no tiene gancho para esas marcas y `vte` las tira con un
//! «[unhandled osc_dispatch]». Añadirlo pedria forkear **otras dos** crates.
//!
//! Pero no hace falta: el motor lee la pty a traves del trait `EventedPty`, asi
//! que basta con **envolver la pty**. Lo que lee este envoltorio pasa antes por
//! [`crate::marcas::Escaner`], que separa las marcas de los datos; los datos
//! siguen hacia la rejilla y las marcas van al [`crate::bloques::Registro`].
//!
//! ## La parte fina: donde esta el cursor cuando llega una marca
//!
//! Un bloque necesita saber **en que fila** de la rejilla empieza y acaba, y
//! eso solo lo sabe la rejilla. La regla que lo hace honesto es esta:
//!
//! - El envoltorio **nunca entrega bytes de mas alla de una marca sin leer**. Cuando aparece una
//!   marca, lo anterior se entrega y ahi se para.
//! - La marca se apunta **mirando la rejilla**, que en ese momento tiene parseado exactamente lo de
//!   antes de la marca: ni un byte mas.
//!
//! Y la trampa que hay debajo: `pty_read` del motor **tiene cogido el
//! arrendamiento** del cerrojo del terminal mientras lee, y a partir de la
//! segunda vuelta tiene cogido tambien el cerrojo. Asi que desde aqui **solo se
//! puede usar `try_lock_unfair`**: un `lock()` se bloquearia contra el
//! arrendamiento del propio hilo y el terminal se quedaria colgado para
//! siempre. Si no se consigue mirar la rejilla, esto contesta `WouldBlock`, que
//! corta la vuelta del motor y suelta los cerrojos; en la siguiente vuelta se
//! mira y se apunta.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::sync::Arc;
use std::time::Instant;

use alacritty_terminal::event::{OnResize, WindowSize};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::Term;
use alacritty_terminal::tty::{ChildEvent, EventedPty, EventedReadWrite};
use alacritty_terminal::vte::ansi::Handler;
use polling::{Event, PollMode, Poller};

use crate::bloques::Registro;
use crate::marcas::{Escaner, Evento, Marca};

/// Lo que el envoltorio tiene preparado para el motor, en orden.
#[derive(Debug)]
enum Trozo {
    /// Bytes que van a la rejilla tal cual.
    Datos(Vec<u8>),
    /// Una marca, todavia sin apuntar: hasta que se apunte **no se entrega ni
    /// un byte mas**, porque la fila de la rejilla dejaria de ser la suya.
    Marca(Marca),
}

/// La pty de Alacritty con el lector de marcas delante.
pub struct PtyMarcada<P, T> {
    pty: P,
    /// El registro de bloques, compartido con quien pinta.
    registro: Arc<FairMutex<Registro>>,
    /// La rejilla, para preguntarle por que fila va el cursor cuando llega una
    /// marca. Es el mismo `Term` del motor.
    terminal: Arc<FairMutex<Term<T>>>,
    escaner: Escaner,
    cola: VecDeque<Trozo>,
    arranque: Instant,
    /// El tubo con el que este envoltorio **se despierta a si mismo**.
    ///
    /// Hace falta porque el motor no vuelve a leer hasta que el `Poller` le
    /// diga que hay algo que leer, y lo que hay pendiente aqui no esta en
    /// ningun descriptor: esta en `cola`. Sin esto, una tanda que se queda a
    /// medias (porque la rejilla estaba cogida) **no se entrega nunca mas**
    /// mientras el programa de dentro no escriba otra cosa, y lo que se ve es
    /// una pantalla que se para a mitad de una orden. Medido con una foto del
    /// compositor, que es lo que lo destapo.
    aviso: Option<(std::io::PipeReader, std::io::PipeWriter)>,
    /// Si el tubo lleva ya su byte dentro. El `Poller` va por nivel, asi que
    /// mientras no se saque, el motor vuelve a leer en cada vuelta.
    avisado: bool,
}

impl<P, T> PtyMarcada<P, T> {
    pub fn nueva(
        pty: P,
        terminal: Arc<FairMutex<Term<T>>>,
        registro: Arc<FairMutex<Registro>>,
    ) -> Self {
        Self {
            pty,
            registro,
            terminal,
            escaner: Escaner::nuevo(),
            cola: VecDeque::new(),
            arranque: Instant::now(),
            aviso: None,
            avisado: false,
        }
    }

    /// La fila de la rejilla donde esta el cursor ahora mismo, si se puede
    /// mirar sin arriesgarse a un abrazo mortal.
    ///
    /// `None` significa «ahora no se puede», no «no hay fila».
    fn fila_del_cursor(&self) -> Option<usize> {
        let terminal = self.terminal.try_lock_unfair()?;
        // La fila absoluta, contando la historia: es la unica que no cambia
        // cuando la pantalla se desplaza. `Registro` apunta las filas con el
        // mismo numero con el que luego se le pregunta a la rejilla.
        let cursor = terminal.grid().cursor.point;
        let historia = terminal.grid().history_size();
        Some(historia.saturating_add(cursor.line.0.max(0) as usize))
    }

    /// Apunta la marca que haya pendiente. Devuelve `false` si no se pudo
    /// (habria que volver a intentarlo sin cerrojos cogidos).
    fn apuntar_la_marca(&mut self, marca: Marca) -> bool {
        let Some(fila) = self.fila_del_cursor() else {
            return false;
        };
        let reloj = self.arranque.elapsed().as_millis() as u64;
        self.registro.lock().marca(marca, Some(fila), Some(reloj));
        true
    }

    /// Mete en la cola lo que el escaner saque de estos bytes.
    fn digerir(&mut self, bytes: &[u8]) {
        let mut cola = std::mem::take(&mut self.cola);
        self.escaner.empujar(bytes, |evento| match evento {
            Evento::Datos(datos) => match cola.back_mut() {
                // Los datos seguidos se juntan, pero **nunca a traves de una
                // marca**: la marca es justo la frontera que no se puede
                // cruzar.
                Some(Trozo::Datos(acumulado)) => acumulado.extend_from_slice(datos),
                _ => cola.push_back(Trozo::Datos(datos.to_vec())),
            },
            Evento::Marca(marca) => cola.push_back(Trozo::Marca(marca)),
        });
        self.cola = cola;
    }

    /// Saca de la cola lo que quepa en `buf`, parando en la primera marca.
    ///
    /// `Ok(0)` significa «no hay nada que entregar todavia», que para el motor
    /// es lo mismo que una pty sin datos.
    fn servir(&mut self, buf: &mut [u8]) -> usize {
        let mut puestos = 0;
        while puestos < buf.len() {
            match self.cola.front_mut() {
                Some(Trozo::Datos(datos)) => {
                    let cuantos = datos.len().min(buf.len() - puestos);
                    buf[puestos..puestos + cuantos].copy_from_slice(&datos[..cuantos]);
                    // El registro ve los datos **cuando salen hacia la
                    // rejilla**, no cuando se leen de la pty: apuntarlos al
                    // leer pondria el texto de despues de una marca ANTES que
                    // la marca, y acabaria en el bloque de antes. El orden es
                    // lo unico que distingue un bloque del siguiente. El
                    // cerrojo del registro se coge aqui a solas: el de la
                    // rejilla solo lo coge `apuntar_la_marca`, y nunca los dos
                    // a la vez.
                    self.registro.lock().empujar_datos(&datos[..cuantos]);
                    datos.drain(..cuantos);
                    puestos += cuantos;
                    if datos.is_empty() {
                        self.cola.pop_front();
                    }
                },
                // Una marca por delante: lo de antes ya va entregado y aqui se
                // para. Apuntarla pide mirar la rejilla, y eso no se hace con
                // el motor leyendo.
                Some(Trozo::Marca(_)) | None => break,
            }
        }
        puestos
    }

    /// Pone o quita el byte del tubo del aviso segun quede algo en la cola.
    ///
    /// Con el byte dentro, el `Poller` (que va por nivel) le dice al motor que
    /// hay algo que leer en cada vuelta, asi que vuelve a llamar a `read` **con
    /// la rejilla ya soltada**, que es lo que hacia falta para apuntar la marca
    /// que quedo pendiente. En cuanto la cola se vacia se saca, o el motor se
    /// pasaria la vida dando vueltas para nada.
    fn avisarse(&mut self) {
        let Some((lectura, escritura)) = self.aviso.as_mut() else {
            return;
        };
        if self.cola.is_empty() {
            if self.avisado {
                let mut byte = [0u8; 1];
                let _ = lectura.read(&mut byte);
                self.avisado = false;
            }
        } else if !self.avisado {
            // Un solo byte, y el tubo no se llena nunca: por eso no bloquea.
            if escritura.write_all(&[1]).is_ok() {
                self.avisado = true;
            }
        }
    }

    /// El registro de bloques, para quien pinta.
    #[allow(dead_code, reason = "lo lee la tanda que pinta los bloques, y los tests de aqui")]
    pub fn registro(&self) -> &Arc<FairMutex<Registro>> {
        &self.registro
    }
}

impl<P: EventedReadWrite, T> EventedReadWrite for PtyMarcada<P, T> {
    type Reader = Self;
    type Writer = P::Writer;

    unsafe fn register(
        &mut self,
        poller: &Arc<Poller>,
        interest: Event,
        mode: PollMode,
    ) -> io::Result<()> {
        unsafe { self.pty.register(poller, interest, mode)? };
        // El tubo del aviso entra en el mismo `Poller` **con la misma clave**:
        // el motor mira la clave del evento para saber que es la pty, asi que
        // un aviso de aqui le hace leer igual que si hubiera llegado algo por
        // el descriptor de verdad. La clave es la que el motor acaba de dar, y
        // por eso no se nombra ningun numero.
        let (lectura, escritura) = std::io::pipe()?;
        self.aviso = Some((lectura, escritura));
        let (lectura, _) = self.aviso.as_ref().expect("acabo de ponerlo");
        unsafe { poller.add_with_mode(lectura, Event::readable(interest.key), mode) }
    }

    fn reregister(
        &mut self,
        poller: &Arc<Poller>,
        interest: Event,
        mode: PollMode,
    ) -> io::Result<()> {
        self.pty.reregister(poller, interest, mode)?;
        let Some((lectura, _)) = self.aviso.as_ref() else {
            return Ok(());
        };
        // Al tubo solo se le lee: la escritura es cosa de la pty de verdad.
        poller.modify_with_mode(lectura, Event::readable(interest.key), mode)
    }

    fn deregister(&mut self, poller: &Arc<Poller>) -> io::Result<()> {
        if let Some((lectura, _)) = self.aviso.as_ref() {
            poller.delete(lectura)?;
        }
        self.aviso = None;
        self.pty.deregister(poller)
    }

    fn reader(&mut self) -> &mut Self::Reader {
        self
    }

    fn writer(&mut self) -> &mut Self::Writer {
        self.pty.writer()
    }
}

impl<P: EventedPty, T> EventedPty for PtyMarcada<P, T> {
    fn next_child_event(&mut self) -> Option<ChildEvent> {
        self.pty.next_child_event()
    }
}

impl<P: OnResize, T> OnResize for PtyMarcada<P, T> {
    fn on_resize(&mut self, window_size: WindowSize) {
        self.pty.on_resize(window_size);
    }
}

impl<P: EventedReadWrite, T> Read for PtyMarcada<P, T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let leido = self.leer(buf);
        // Lo ultimo de cada lectura, pase lo que pase: dejar el aviso como diga
        // la cola. Si quedo algo sin entregar, el motor tiene que volver.
        self.avisarse();
        leido
    }
}

impl<P: EventedReadWrite, T> PtyMarcada<P, T> {
    /// La lectura de verdad. Envuelta por `Read::read`, que ademas deja puesto
    /// el aviso.
    fn leer(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // 1. Lo primero, la marca que haya quedado pendiente: hasta apuntarla no se entrega nada, o
        //    la fila dejaria de ser la suya.
        if let Some(Trozo::Marca(marca)) = self.cola.front() {
            let marca = *marca;
            if !self.apuntar_la_marca(marca) {
                // No se pudo mirar la rejilla. `WouldBlock` corta la vuelta del
                // motor, que suelta los cerrojos; se reintenta en la siguiente.
                return Err(io::Error::from(io::ErrorKind::WouldBlock));
            }
            self.cola.pop_front();
        }

        // 2. Lo que ya hubiera leido y no quepo en la entrega anterior.
        let puestos = self.servir(buf);
        if puestos > 0 {
            return Ok(puestos);
        }

        // 3. Y si no habia nada, se lee de la pty de verdad.
        let mut crudo = [0u8; 4096];
        let leidos = self.pty.reader().read(&mut crudo)?;
        if leidos == 0 {
            return Ok(0);
        }
        self.digerir(&crudo[..leidos]);

        // La marca puede haber quedado la primera de la cola: entonces no hay
        // datos que entregar todavia, y hay que volver por el paso 1.
        let puestos = self.servir(buf);
        if puestos == 0 {
            return Err(io::Error::from(io::ErrorKind::WouldBlock));
        }
        Ok(puestos)
    }
}

impl<P, T> Write for PtyMarcada<P, T>
where
    P: EventedReadWrite,
{
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.pty.writer().write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.pty.writer().flush()
    }
}

/// Para que el compilador avise si algun dia `Term` deja de ser un `Handler`:
/// toda la cuenta de filas de aqui se apoya en que la rejilla es la que parsea.
const _: fn() = || {
    fn _exige_handler<T: Handler>() {}
    fn _comprueba<T: alacritty_terminal::event::EventListener>() {
        _exige_handler::<Term<T>>();
    }
};

#[cfg(test)]
mod tests {
    use alacritty_terminal::event::{Event as EventoDelMotor, EventListener};
    use alacritty_terminal::term::test::TermSize;
    use alacritty_terminal::term::{Config, Term};

    use super::*;

    /// Un oyente que no hace nada: aqui no se mira lo que el motor anuncia.
    #[derive(Clone)]
    struct Sordo;
    impl EventListener for Sordo {
        fn send_event(&self, _: EventoDelMotor) {}
    }

    /// Una pty de mentira: lo que se le ponga dentro es lo que «llega».
    struct PtyDeMentira {
        entrada: io::Cursor<Vec<u8>>,
        salida: Vec<u8>,
    }

    impl EventedReadWrite for PtyDeMentira {
        type Reader = io::Cursor<Vec<u8>>;
        type Writer = Vec<u8>;

        unsafe fn register(&mut self, _: &Arc<Poller>, _: Event, _: PollMode) -> io::Result<()> {
            Ok(())
        }

        fn reregister(&mut self, _: &Arc<Poller>, _: Event, _: PollMode) -> io::Result<()> {
            Ok(())
        }

        fn deregister(&mut self, _: &Arc<Poller>) -> io::Result<()> {
            Ok(())
        }

        fn reader(&mut self) -> &mut Self::Reader {
            &mut self.entrada
        }

        fn writer(&mut self) -> &mut Self::Writer {
            &mut self.salida
        }
    }

    /// El terminal, la pty envuelta y el registro, listos para empujar bytes.
    fn montar(bytes: &[u8]) -> (Arc<FairMutex<Term<Sordo>>>, PtyMarcada<PtyDeMentira, Sordo>) {
        let terminal = Term::new(Config::default(), &TermSize::new(20, 10), Sordo);
        let terminal = Arc::new(FairMutex::new(terminal));
        let registro = Arc::new(FairMutex::new(Registro::nuevo()));
        let pty = PtyDeMentira { entrada: io::Cursor::new(bytes.to_vec()), salida: Vec::new() };
        (Arc::clone(&terminal), PtyMarcada::nueva(pty, terminal, registro))
    }

    /// Hace lo que hace el motor: leer de la pty y darselo al parser, hasta que
    /// no quede nada. Sin cerrojos cogidos, que es la condicion que el
    /// envoltorio necesita para poder mirar la rejilla.
    fn bombear(terminal: &Arc<FairMutex<Term<Sordo>>>, pty: &mut PtyMarcada<PtyDeMentira, Sordo>) {
        let mut parser: alacritty_terminal::vte::ansi::Processor<
            alacritty_terminal::vte::ansi::StdSyncHandler,
        > = alacritty_terminal::vte::ansi::Processor::new();
        let mut buf = [0u8; 64];
        for _ in 0..1000 {
            match pty.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let mut t = terminal.lock();
                    parser.advance(&mut *t, &buf[..n]);
                },
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
                Err(err) => panic!("la pty envuelta fallo: {err}"),
            }
        }
    }

    /// Lo que el interprete manda de verdad alrededor de una orden.
    fn rio(orden: &str, salida: &str, codigo: i32) -> Vec<u8> {
        format!(
            "\x1b]133;A\x1b\\$ \
             \x1b]133;B\x1b\\{orden}\r\n\x1b]133;C\x1b\\{salida}\x1b]133;D;{codigo}\x1b\\"
        )
        .into_bytes()
    }

    #[test]
    fn los_datos_llegan_enteros_a_la_rejilla() {
        // Lo primero que no puede romperse: las marcas se quitan del rio, pero
        // **ni un byte de los datos** se pierde por el camino.
        let (terminal, mut pty) = montar(&rio("echo hola", "hola\r\n", 0));
        bombear(&terminal, &mut pty);

        let pantalla: String = {
            let t = terminal.lock();
            (0..3)
                .map(|fila| {
                    let linea = alacritty_terminal::index::Line(fila);
                    (0..20)
                        .map(|c| t.grid()[linea][alacritty_terminal::index::Column(c)].c)
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(pantalla.contains("$ echo hola"), "la pantalla dice:\n{pantalla}");
        assert!(pantalla.contains("hola"), "la pantalla dice:\n{pantalla}");
        // Y ninguna marca se cuela como texto.
        assert!(!pantalla.contains("133"), "una marca se pinto:\n{pantalla}");
    }

    #[test]
    fn la_orden_queda_apuntada_con_su_codigo() {
        let (terminal, mut pty) = montar(&rio("ls /no-existe", "no such file\r\n", 2));
        bombear(&terminal, &mut pty);

        let registro = pty.registro().lock();
        let bloques = registro.bloques();
        assert_eq!(bloques.len(), 1, "los bloques: {bloques:?}");
        assert_eq!(bloques[0].orden.trim(), "ls /no-existe");
        assert_eq!(bloques[0].codigo, Some(2));
        assert!(bloques[0].fallo(), "un codigo 2 es un fallo");
        assert!(bloques[0].salida.contains("no such file"), "la salida: {:?}", bloques[0].salida);
    }

    #[test]
    fn la_fila_es_la_de_la_marca_y_no_la_de_despues() {
        // **Esta es la razon de ser del envoltorio.** La marca `C` dice «aqui
        // empieza la salida», y eso es una fila de la rejilla. Si el envoltorio
        // entregara de un tiron los bytes de despues de la marca, el cursor ya
        // estaria tres lineas mas abajo cuando se le preguntase, y el bloque
        // empezaria donde no es.
        let mut bytes = b"\x1b]133;A\x1b\\$ \x1b]133;B\x1b\\echo a\r\n".to_vec();
        bytes.extend_from_slice(b"\x1b]133;C\x1b\\");
        // Tres lineas de salida: el cursor acaba muy lejos de donde empezo.
        bytes.extend_from_slice(b"una\r\ndos\r\ntres\r\n");
        bytes.extend_from_slice(b"\x1b]133;D;0\x1b\\");
        let (terminal, mut pty) = montar(&bytes);
        bombear(&terminal, &mut pty);

        let registro = pty.registro().lock();
        let bloque = &registro.bloques()[0];
        // La orden se tecleo en la fila 0 y su salida empieza en la 1.
        assert_eq!(bloque.fila_inicio, Some(0), "el bloque empieza donde el indicador");
        assert_eq!(bloque.fila_fin, Some(4), "y acaba donde estaba el cursor al terminar");
    }

    #[test]
    fn una_marca_partida_en_dos_lecturas_sigue_siendo_una_marca() {
        // La pty corta por donde quiere. Esto se prueba con un bufer de
        // entrega diminuto, que es lo que obliga al envoltorio a partir.
        let (terminal, mut pty) = montar(&rio("echo b", "b\r\n", 0));
        let mut parser: alacritty_terminal::vte::ansi::Processor<
            alacritty_terminal::vte::ansi::StdSyncHandler,
        > = alacritty_terminal::vte::ansi::Processor::new();
        let mut buf = [0u8; 3];
        for _ in 0..1000 {
            match pty.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => parser.advance(&mut *terminal.lock(), &buf[..n]),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
                Err(err) => panic!("{err}"),
            }
        }
        let registro = pty.registro().lock();
        assert_eq!(registro.bloques().len(), 1, "{:?}", registro.bloques());
        assert_eq!(registro.bloques()[0].codigo, Some(0));
    }
}
