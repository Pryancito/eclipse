//! El motor: la rejilla del terminal y la pty donde corre el interprete.
//!
//! La emulacion no se escribe a mano: la pone **`alacritty_terminal`**
//! (Apache-2.0, el mismo motor de Alacritty), que es Rust y trae tambien la pty.
//! Lo que se escribe aqui es lo que ese motor no hace:
//!
//! - cruzar el rio de la pty por [`crate::marcas`] antes de la rejilla, para
//!   sacar las marcas OSC 133;
//! - anclar cada marca a la fila donde cayo, que es lo que luego permite plegar
//!   un bloque en pantalla;
//! - llevar el [`crate::bloques::Registro`] al dia.
//!
//! ## Por que el rio pasa dos veces
//!
//! Los mismos bytes van al lector de marcas **y** a la rejilla. No es derroche:
//! `alacritty_terminal` no entiende OSC 133 (su `Handler` no tiene gancho y
//! `vte` las descarta), asi que si no se sacan antes se pierden. Y la rejilla
//! tiene que recibir los datos **en trozos cortados por las marcas**, porque es
//! al llegar la marca cuando se le pregunta por que fila va el cursor.
//!
//! ## Que no hace este fichero
//!
//! No dibuja. La ventana, las letras y los colores son de LunUI, y van en su
//! tanda. Aqui la pantalla se lee como texto ([`Motor::texto`]), que es lo unico
//! que se puede comprobar en un contenedor sin escritorio ni tarjeta.

use std::io::{ErrorKind, Read, Write};
use std::sync::Arc;
use std::time::Instant;

use alacritty_terminal::event::{Event, EventListener, OnResize, WindowSize};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::tty::{self, EventedPty, EventedReadWrite, Options, Shell};
use alacritty_terminal::vte::ansi::Processor;

use crate::bloques::Registro;
use crate::marcas::{Escaner, Evento as EventoMarca};

/// El tamaño de la rejilla, en filas y columnas.
///
/// `alacritty_terminal` pide un `Dimensions` propio y el suyo de pares solo
/// existe bajo `cfg(test)`, asi que este es el nuestro.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tamano {
    pub filas: usize,
    pub columnas: usize,
    /// Ancho de celda en pixeles; solo viaja hasta el `TIOCSWINSZ`, que es de
    /// donde lo leen los programas que dibujan imagenes.
    pub ancho_celda: u16,
    /// Alto de celda en pixeles, igual.
    pub alto_celda: u16,
}

impl Tamano {
    /// Un tamaño de rejilla con celdas de un tamaño cualquiera pero sano.
    pub fn nuevo(filas: usize, columnas: usize) -> Self {
        Self {
            filas: filas.max(1),
            columnas: columnas.max(1),
            ancho_celda: 8,
            alto_celda: 16,
        }
    }
}

impl Dimensions for Tamano {
    fn total_lines(&self) -> usize {
        self.filas
    }

    fn screen_lines(&self) -> usize {
        self.filas
    }

    fn columns(&self) -> usize {
        self.columnas
    }
}

impl From<Tamano> for WindowSize {
    fn from(t: Tamano) -> Self {
        WindowSize {
            num_lines: t.filas as u16,
            num_cols: t.columnas as u16,
            cell_width: t.ancho_celda,
            cell_height: t.alto_celda,
        }
    }
}

/// El oyente de eventos que pide `Term`.
///
/// Guarda lo que llega en una cola en vez de tirarlo: el titulo de la ventana,
/// la campana y las peticiones de portapapeles son cosa de quien dibuja, que
/// todavia no existe.
#[derive(Debug, Clone, Default)]
pub struct Cola(Arc<parking_lot::Mutex<Vec<Event>>>);

impl Cola {
    /// Saca todo lo acumulado y la deja vacia.
    pub fn vaciar(&self) -> Vec<Event> {
        std::mem::take(&mut *self.0.lock())
    }
}

impl EventListener for Cola {
    fn send_event(&self, evento: Event) {
        self.0.lock().push(evento);
    }
}

/// Lo que hay que decirle al motor para arrancar.
#[derive(Debug, Clone)]
pub struct Ajustes {
    /// El programa que se arranca en la pty. `None` es el interprete de quien
    /// entra (`/etc/passwd`), que es lo que hace un terminal normal.
    pub interprete: Option<(String, Vec<String>)>,
    /// El directorio donde arranca.
    pub directorio: Option<std::path::PathBuf>,
    /// El tamaño inicial de la rejilla.
    pub tamano: Tamano,
    /// Cuantas filas de historia se guardan.
    pub historia: usize,
    /// Variables de entorno de mas.
    pub entorno: Vec<(String, String)>,
}

impl Default for Ajustes {
    fn default() -> Self {
        Self {
            interprete: None,
            directorio: None,
            tamano: Tamano::nuevo(24, 80),
            historia: 10_000,
            entorno: Vec::new(),
        }
    }
}

/// La rejilla, la pty y el registro de bloques de UNA pestaña.
pub struct Motor {
    term: Term<Cola>,
    parser: Processor,
    pty: tty::Pty,
    escaner: Escaner,
    registro: Registro,
    cola: Cola,
    tamano: Tamano,
    arranque: Instant,
    /// Si el hijo ya murio.
    terminado: bool,
}

impl Motor {
    /// Arranca el interprete en una pty nueva.
    pub fn arrancar(ajustes: Ajustes) -> std::io::Result<Self> {
        let mut entorno: std::collections::HashMap<String, String> =
            ajustes.entorno.iter().cloned().collect();
        // Que un guion pueda saber donde esta. No decide nada del motor.
        entorno
            .entry(crate::interprete::VARIABLE.to_string())
            .or_insert_with(|| "1".into());

        let opciones = Options {
            shell: ajustes
                .interprete
                .clone()
                .map(|(programa, argumentos)| Shell::new(programa, argumentos)),
            working_directory: ajustes.directorio.clone(),
            drain_on_exit: true,
            env: entorno,
        };

        let tamano = ajustes.tamano;
        let pty = tty::new(&opciones, tamano.into(), 0)?;

        let cola = Cola::default();
        let config = Config {
            scrolling_history: ajustes.historia,
            ..Config::default()
        };
        let term = Term::new(config, &tamano, cola.clone());

        Ok(Self {
            term,
            parser: Processor::new(),
            pty,
            escaner: Escaner::nuevo(),
            registro: Registro::nuevo(),
            cola,
            tamano,
            arranque: Instant::now(),
            terminado: false,
        })
    }

    /// El registro de bloques.
    pub fn registro(&self) -> &Registro {
        &self.registro
    }

    /// La rejilla, para quien la dibuje.
    pub fn term(&self) -> &Term<Cola> {
        &self.term
    }

    /// Los eventos que el motor ha ido guardando (titulo, campana, ...).
    pub fn eventos(&self) -> Vec<Event> {
        self.cola.vaciar()
    }

    /// Si el programa de la pty ya murio.
    pub fn terminado(&self) -> bool {
        self.terminado
    }

    /// Mete bytes **como si** vinieran de la pty.
    ///
    /// Es el unico camino por el que los datos llegan a la rejilla, y lo usan
    /// los tests para no necesitar un interprete de verdad.
    pub fn digerir(&mut self, bytes: &[u8]) {
        // El lector sale de `self` mientras dura esto: el cierre de abajo toca
        // la rejilla y el registro, y con el lector dentro serian dos prestamos
        // mutables de `self` a la vez. Vuelve a su sitio al acabar.
        let mut escaner = std::mem::take(&mut self.escaner);
        let ms = self.arranque.elapsed().as_millis() as u64;
        let registro = &mut self.registro;
        let parser = &mut self.parser;
        let term = &mut self.term;

        escaner.empujar(bytes, |evento| match evento {
            EventoMarca::Datos(datos) => {
                registro.empujar_datos(datos);
                parser.advance(term, datos);
            }
            EventoMarca::Marca(marca) => {
                registro.marca(marca, Some(fila_absoluta(term)), Some(ms));
            }
        });

        self.escaner = escaner;
    }

    /// Escribe en la pty lo que se teclea.
    pub fn escribir(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.pty.writer().write_all(bytes)?;
        self.pty.writer().flush()
    }

    /// Lee lo que haya en la pty sin quedarse esperando y lo digiere.
    ///
    /// Devuelve cuantos bytes entraron. La pty esta en modo no bloqueante desde
    /// que la abre `alacritty_terminal`, asi que esto vuelve en seguida.
    pub fn bombear(&mut self) -> std::io::Result<usize> {
        let mut total = 0usize;
        let mut bufer = [0u8; 65536];
        loop {
            match self.pty.reader().read(&mut bufer) {
                Ok(0) => {
                    self.terminado = true;
                    break;
                }
                Ok(n) => {
                    let trozo: Vec<u8> = bufer[..n].to_vec();
                    self.digerir(&trozo);
                    total += n;
                    if n < bufer.len() {
                        break;
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                // Cuando el hijo muere, el maestro de la pty contesta EIO en
                // Linux, no un fin de fichero limpio. No es un error.
                Err(e) if e.raw_os_error() == Some(libc::EIO) => {
                    self.terminado = true;
                    break;
                }
                Err(e) => return Err(e),
            }
        }
        if let Some(alacritty_terminal::tty::ChildEvent::Exited(_)) = self.pty.next_child_event() {
            self.terminado = true;
        }
        Ok(total)
    }

    /// Cambia el tamaño de la rejilla y se lo dice al hijo.
    pub fn redimensionar(&mut self, tamano: Tamano) {
        self.tamano = tamano;
        self.term.resize(tamano);
        let ventana: WindowSize = tamano.into();
        self.pty.on_resize(ventana);
    }

    /// El tamaño de ahora.
    pub fn tamano(&self) -> Tamano {
        self.tamano
    }

    /// La pantalla visible como texto, una cadena por fila, sin espacios de
    /// relleno al final.
    ///
    /// Es la lupa de los tests y del modo sin ventana: sin esto, en este
    /// contenedor no hay forma de ver que pinto el terminal.
    pub fn texto(&self) -> Vec<String> {
        let rejilla = self.term.grid();
        (0..rejilla.screen_lines())
            .map(|f| {
                let linea = &rejilla[alacritty_terminal::index::Line(f as i32)];
                let mut s = String::new();
                for c in 0..rejilla.columns() {
                    s.push(linea[alacritty_terminal::index::Column(c)].c);
                }
                s.trim_end().to_string()
            })
            .collect()
    }

    /// Que filas absolutas se estan viendo: la primera y la ultima mas una.
    ///
    /// Es lo que pide [`crate::vista::Vista::filas`], que trabaja en filas
    /// absolutas porque un bloque tiene que seguir señalando a su sitio cuando
    /// la pantalla se desplaza.
    pub fn rango_visible(&self) -> (usize, usize) {
        let rejilla = self.term.grid();
        let desde = rejilla.history_size();
        (desde, desde + rejilla.screen_lines())
    }

    /// Como pide el terminal las teclas de movimiento ahora mismo.
    ///
    /// Lo enciende el programa que corre dentro con `DECCKM` (`ESC [ ? 1 h`),
    /// y lo encienden readline, vim y casi todo. Mandar siempre `ESC [ A`
    /// hace que una flecha escriba una letra dentro de un editor, asi que
    /// quien traduce la tecla tiene que preguntarlo **en cada tecla**, no al
    /// arrancar.
    pub fn modo_de_cursor(&self) -> crate::teclado::Modo {
        if self.term.mode().contains(TermMode::APP_CURSOR) {
            crate::teclado::Modo::Aplicacion
        } else {
            crate::teclado::Modo::Normal
        }
    }

    /// El texto de una fila **absoluta**, si cae en lo que se esta viendo.
    pub fn texto_de(&self, fila: usize) -> Option<String> {
        let (desde, hasta) = self.rango_visible();
        if fila < desde || fila >= hasta {
            return None;
        }
        self.texto().get(fila - desde).cloned()
    }

    /// Los trozos de color de una fila **absoluta**, si cae en lo que se ve.
    ///
    /// Es la hermana en color de [`Motor::texto_de`]: la misma fila, pero con
    /// el color y las banderas de cada celda juntados en trozos por
    /// [`crate::pintura`]. El texto llano sigue existiendo porque el modo sin
    /// ventana y los tests viven de el.
    pub fn trozos_de(&self, fila: usize) -> Option<Vec<crate::pintura::Trozo>> {
        let (desde, hasta) = self.rango_visible();
        if fila < desde || fila >= hasta {
            return None;
        }
        let rejilla = self.term.grid();
        let linea = &rejilla[alacritty_terminal::index::Line((fila - desde) as i32)];
        Some(crate::pintura::trozos((0..rejilla.columns()).map(|c| {
            let celda = &linea[alacritty_terminal::index::Column(c)];
            (celda.c, celda.fg, celda.bg, celda.flags)
        })))
    }

    /// La pantalla visible en una sola cadena, para comparar de un vistazo.
    pub fn pantalla(&self) -> String {
        self.texto().join("\n")
    }
}

/// La fila del cursor contada desde el principio de la historia.
///
/// La rejilla cuenta las filas visibles desde 0 y la historia en negativo, pero
/// un bloque tiene que seguir señalando a su sitio cuando la pantalla se
/// desplaza; por eso el ancla es absoluta. Funcion suelta, y no metodo, porque
/// se llama con la rejilla ya prestada aparte en [`Motor::digerir`].
fn fila_absoluta(term: &Term<Cola>) -> usize {
    let rejilla = term.grid();
    let historia = rejilla.history_size();
    let linea = rejilla.cursor.point.line.0;
    (historia as i64 + linea as i64).max(0) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    fn motor_suelto() -> Motor {
        // `true` como interprete: arranca, no escribe nada y se muere. Lo que se
        // prueba aqui es la digestion, que no necesita hijo.
        Motor::arrancar(Ajustes {
            interprete: Some(("/bin/true".into(), vec![])),
            ..Default::default()
        })
        .expect("la pty tiene que abrirse")
    }

    #[test]
    fn el_texto_llega_a_la_rejilla() {
        let mut m = motor_suelto();
        m.digerir(b"hola\r\nque tal");
        let t = m.texto();
        assert_eq!(t[0], "hola");
        assert_eq!(t[1], "que tal");
    }

    #[test]
    fn las_marcas_no_se_pintan() {
        let mut m = motor_suelto();
        m.digerir(b"\x1b]133;A\x07$ \x1b]133;B\x07");
        // `texto()` recorta el relleno del final de la fila, asi que el espacio
        // del indicador no sale; lo que importa es que no hay ni `133` ni `]`.
        assert_eq!(m.texto()[0], "$");
    }

    #[test]
    fn un_bloque_entero_por_el_motor() {
        let mut m = motor_suelto();
        m.digerir(b"\x1b]133;A\x07$ \x1b]133;B\x07ls\r\n\x1b]133;C\x07a.txt\r\n");
        m.digerir(b"\x1b]133;D;0\x07");
        let b = &m.registro().bloques()[0];
        assert_eq!(b.orden, "ls");
        assert_eq!(b.salida, "a.txt\n");
        assert_eq!(b.codigo, Some(0));
        assert_eq!(m.texto()[0], "$ ls");
        assert_eq!(m.texto()[1], "a.txt");
    }

    #[test]
    fn las_marcas_se_anclan_a_su_fila() {
        let mut m = motor_suelto();
        m.digerir(b"\x1b]133;A\x07$ \x1b]133;B\x07ls\r\n\x1b]133;C\x07");
        assert_eq!(m.registro().en_curso().fila_inicio, Some(0));
        m.digerir(b"una\r\ndos\r\n\x1b]133;D;0\x07");
        assert_eq!(m.registro().bloques()[0].fila_fin, Some(3));
    }

    #[test]
    fn el_ancla_cuenta_la_historia_que_ya_se_fue() {
        let mut m = Motor::arrancar(Ajustes {
            interprete: Some(("/bin/true".into(), vec![])),
            tamano: Tamano::nuevo(4, 20),
            ..Default::default()
        })
        .unwrap();
        // Ocho saltos en una pantalla de cuatro filas: cinco se van a la
        // historia, y la marca de la novena tiene que caer en la fila 8.
        m.digerir(b"1\r\n2\r\n3\r\n4\r\n5\r\n6\r\n7\r\n8\r\n");
        m.digerir(b"\x1b]133;C\x07");
        assert_eq!(m.registro().en_curso().fila_inicio, Some(8));
    }

    #[test]
    fn el_tamano_llega_a_la_rejilla() {
        let mut m = motor_suelto();
        m.redimensionar(Tamano::nuevo(10, 40));
        assert_eq!(m.texto().len(), 10);
        assert_eq!(m.tamano().columnas, 40);
        m.digerir(b"x".repeat(45).as_slice());
        // A la columna 41 se dobla la linea, no se pierde.
        assert_eq!(m.texto()[0].len(), 40);
        assert_eq!(m.texto()[1].len(), 5);
    }

    #[test]
    fn una_fila_absoluta_se_puede_leer_suelta() {
        let mut m = Motor::arrancar(Ajustes {
            interprete: Some(("/bin/true".into(), vec![])),
            tamano: Tamano::nuevo(4, 20),
            ..Default::default()
        })
        .unwrap();
        m.digerir(b"1\r\n2\r\n3\r\n4\r\n5\r\n6\r\n");
        let (desde, hasta) = m.rango_visible();
        assert_eq!(hasta - desde, 4, "cuatro filas a la vista");
        assert_eq!(m.texto_de(desde).as_deref(), Some("4"));
        assert_eq!(
            m.texto_de(desde - 1),
            None,
            "lo que ya se fue arriba no se lee de aqui"
        );
    }

    #[test]
    fn los_colores_no_ensucian_el_texto() {
        let mut m = motor_suelto();
        m.digerir(b"\x1b[1;31mrojo\x1b[0m");
        assert_eq!(m.texto()[0], "rojo");
    }
}
