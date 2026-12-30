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
//! ## Lo que la pantalla enseña, y en color
//!
//! Una pila vertical de filas, y cada fila una pila horizontal de **trozos**:
//! el texto seguido que comparte color, negrita y fondo, tal como los junta
//! [`crate::pintura`]. Asi es como salen en su color los `ESC [ 3 1 m` de
//! `ls`, el verde de `git`, la barra invertida de `vim` y la linea de resumen
//! de un bloque plegado (la orden en negrita, el `ok` en verde y el `FALLO` en
//! rojo). La familia por defecto de LunUI ya es `DejaVu Sans Mono`, asi que
//! las columnas cuadran sin pedir nada.
//!
//! Tres cosas que se aprendieron pintando esto:
//!
//! 1. **Una fila vacia tiene que llevar algo dentro**, aunque sea un espacio:
//!    una pila horizontal sin hijos mide cero de alto y las lineas en blanco
//!    de en medio desaparecerian, con lo que el hueco entre dos bloques se
//!    cerraria y la pantalla bailaria a cada orden.
//! 2. **El arbol se rehace solo cuando los trozos cambian**, no cuando cambia
//!    la pantalla: la comparacion es sobre los trozos, que es justo lo que se
//!    pinta. Sin eso, cada vuelta del bucle ensucia el arbol y el hilo de
//!    render repinta sesenta veces por segundo lo mismo.
//! 3. **Las brochas se guardan por color**: una pantalla de `ls` son cientos
//!    de trozos y un puñado de colores, y cada brocha nueva es un objeto de
//!    FerroUI que hay que registrar en el servidor de composicion.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

// La pila de FerroUI se nombra **por LunUI**, que la re-exporta: un `lunar*`
// depende de `lunui` y de nadie mas, para que subir FerroUI de version sea un
// solo sitio en todo el escritorio.
use lunacolor::tecno;
use lunui::base::layout::Orientation;
use lunui::base::media::immutable::ImmutableSolidColorBrush;
use lunui::base::media::{FontStyle, FontWeight, IBrush, TextDecorations};
use lunui::base::threading::Dispatcher;
use lunui::base::{ferro_class, ferro_impl_classes, instantiate, FerroObjectImpl, Ref};
use lunui::controls::{
    Application, ApplicationImpl, Border, Control, NewApplication, StackPanel, TextBlock,
};
use lunui::plataforma::Tecla;
use lunui::sistema::{ConstructorDeLunUI, Opciones, VentanaMontada};
use lunui::tema::de;

use crate::cajetin::{Cajetin, Hacer};
use crate::medida::{Celda, Muestra};
use crate::motor::{Ajustes, Motor};
use crate::pintura::{self, Trozo};
use crate::teclado::{self, Atajo};
use crate::vista::{self, Fila, Vista};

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

/// Una fila de la pantalla, ya pintada.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilaPintada {
    /// Lo que se pinta.
    pub trozos: Vec<Trozo>,
    /// El bloque que se pliega al pulsar en ella, si se puede pulsar. Es la
    /// fila de la orden de un bloque terminado, o la linea de resumen de uno ya
    /// plegado.
    pub plegable: Option<usize>,
}

/// El terminal con su ventana.
pub struct Terminal {
    montada: VentanaMontada,
    motor: Motor,
    vista: Vista,
    /// La pila vertical de filas, que es el contenido de la ventana.
    pantalla: Ref<StackPanel>,
    /// Los controles de texto que hay puestos ahora mismo, fila por fila: es
    /// por donde [`Terminal::en_pantalla`] lee lo que de verdad se enseña.
    puestos: Vec<Vec<Ref<TextBlock>>>,
    /// Lo ultimo que se puso en la pantalla, para no repintar lo mismo. Sin
    /// esto cada vuelta del bucle marca el arbol como sucio y el hilo de
    /// render pinta 60 veces por segundo una pantalla que no ha cambiado.
    ultimo: Vec<FilaPintada>,
    /// Una brocha por color, para no fabricar una por trozo y fotograma.
    brochas: HashMap<(u8, u8, u8), Rc<dyn IBrush>>,
    /// El cajetin de la IA, que mientras se ve **se queda las teclas**.
    cajetin: Cajetin,
    /// Como se habla con ollama. Sale de `HELIOS_OLLAMA`/`HELIOS_MODELO` como
    /// en Helios y en LunarAI: mismo servidor y mismo gemma4, cargado una vez.
    ollama: helios::ollama::Config,
    /// En que directorio corre el terminal, que es lo que le falta al modelo
    /// para que «borra los .tmp de este directorio» no sea `me_falta_un_dato`.
    directorio: Option<String>,
    /// La caja del cajetin, para no rehacerla cuando no cambia.
    ultimo_cajetin: Vec<Vec<Trozo>>,
    /// El control de cada fila, en el mismo orden que `puestos`: es por donde
    /// un test pregunta **donde puso FerroUI** una fila, que es lo unico que
    /// sabe de verdad donde esta.
    contenedores: Vec<Ref<Control>>,
    /// Los bloques en los que se ha pulsado y todavia no se han plegado.
    ///
    /// **Un manejador de FerroUI no puede tocar el terminal**: corre mientras
    /// se reparte la entrada, o sea con la ventana prestada, asi que lo unico
    /// que hace es apuntar aqui el bloque. Quien lo pliega es la vuelta del
    /// bucle, un paso despues.
    pulsados: Rc<RefCell<Vec<usize>>>,
    /// Lo que mide una celda, **medido** sobre el texto ya puesto, y con que
    /// escala se midio. Se guarda porque no cambia mientras no cambie la letra
    /// ni la pantalla, y medirla es mirar la caja de cada control.
    celda: Option<(Celda, i32)>,
    /// La ultima medida de ventana con la que se repartio la rejilla, para no
    /// rehacer la cuenta en cada vuelta.
    ultima_ventana: Option<(u32, u32, i32)>,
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
        let directorio = ajustes
            .directorio
            .clone()
            .or_else(|| std::env::current_dir().ok())
            .map(|d| d.to_string_lossy().into_owned());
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

        let pantalla = StackPanel::new();
        pantalla.set_orientation(Orientation::Vertical);
        // Sin hueco entre filas: las lineas de un terminal van pegadas, y el
        // alto de cada una lo da la letra.
        pantalla.set_spacing(0.0);
        montada
            .raiz
            .set_content(Some(Control::boxed(pantalla.clone().upcast::<Control>())));

        Ok(Terminal {
            montada,
            motor,
            vista: Vista::nueva(),
            pantalla,
            puestos: Vec::new(),
            ultimo: Vec::new(),
            brochas: HashMap::new(),
            cajetin: Cajetin::nuevo(),
            ollama: helios::ollama::Config::default(),
            directorio,
            ultimo_cajetin: Vec::new(),
            contenedores: Vec::new(),
            pulsados: Rc::new(RefCell::new(Vec::new())),
            celda: None,
            ultima_ventana: None,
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

        // Y lo que se haya pulsado, **despues** de repartir: el manejador solo
        // apunta el bloque, porque mientras se reparte no se puede tocar el
        // terminal.
        for bloque in self.pulsados.borrow_mut().drain(..) {
            self.vista.alternar(bloque);
        }

        // Las teclas NO van a FerroUI: van a la pty.
        let teclas = self.montada.ventana().borrow_mut().eventos_de_teclas();
        self.teclear(&teclas)?;

        // Lo que haya mandado el hilo del modelo, sin bloquear: puede llegar un
        // avance, la respuesta o un fallo.
        self.cajetin.atender();

        // Y lo que la pty haya escrito, a la rejilla. `bombear` no bloquea: si
        // no hay nada, vuelve con cero.
        self.motor.bombear()?;
        if self.motor.terminado() {
            return Ok(Vuelta::Acabo);
        }

        // Y al final, pintar: rehacer la pantalla es lo que tira los controles
        // viejos, asi que va cuando ya nadie los necesita.
        self.refrescar();
        Dispatcher::ui_thread().run_jobs(None);
        // Con las cajas ya medidas: la rejilla sigue a la ventana, y lo que
        // salga de aqui se pinta en la vuelta siguiente.
        self.ajustar_la_rejilla();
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
            let simbolo = simbolo.map(|s| s.0);

            // 1. Los atajos del terminal, **antes que nada**: lo que es un
            //    atajo no llega a la pty ni al cajetin.
            if let Some(atajo) = teclado::atajo(simbolo, *modificadores) {
                let hacer = match atajo {
                    Atajo::Explicar => self.cajetin.explicar(),
                    Atajo::Proponer => self.cajetin.proponer(),
                };
                self.hacer(hacer)?;
                continue;
            }

            // 2. Mientras el cajetin se ve, las teclas son suyas. Si no,
            //    escribir la frase la escribiria ademas en el indicador de
            //    bash, y el Enter de aceptar la ejecutaria.
            if self.cajetin.se_queda_las_teclas() {
                let hacer = self.cajetin.tecla(simbolo, texto.as_deref());
                self.hacer(hacer)?;
                continue;
            }

            // 3. Y lo demas, a la pty.
            let bytes = teclado::bytes_de_tecla(simbolo, texto.as_deref(), *modificadores, modo);
            if let Some(bytes) = bytes {
                self.motor.escribir(&bytes)?;
            }
        }
        Ok(())
    }

    /// Hace lo que el cajetin pide.
    ///
    /// Las dos cosas que el cajetin no puede hacer solo: arrancar el hilo del
    /// modelo (le hace falta el bloque y la configuracion) y **escribir en la
    /// pty**. Lo segundo es lo unico que hace aceptar una propuesta: dejar la
    /// orden en el indicador, sin salto de linea.
    fn hacer(&mut self, hacer: Hacer) -> Result<(), Fallo> {
        match hacer {
            Hacer::Nada => {}
            Hacer::Teclear(bytes) => self.motor.escribir(&bytes)?,
            Hacer::Preguntar { que, frase } => {
                let bloque = match que {
                    // Explicar es explicar **el ultimo que fallo**: es lo que
                    // uno quiere decir con «que ha pasado».
                    crate::ia::Pregunta::Explicar => {
                        let ultimo = self.motor.registro().bloques().iter().rev().find(|b| {
                            b.fase == crate::bloques::Fase::Terminado
                                && b.codigo.is_some_and(|c| c != 0)
                        });
                        match ultimo {
                            Some(b) => Some(b.clone()),
                            None => {
                                self.cajetin
                                    .fallo("todavia no ha fallado ninguna orden que explicar");
                                return Ok(());
                            }
                        }
                    }
                    crate::ia::Pregunta::Proponer => None,
                };
                let canal = crate::cajetin::preguntar_en_otro_hilo(
                    self.ollama.clone(),
                    que,
                    bloque,
                    frase,
                    self.directorio.clone(),
                );
                self.cajetin.escuchar(canal);
            }
        }
        Ok(())
    }

    /// Pone en la pantalla lo que diga la vista, si ha cambiado.
    /// Escribe bytes en la pty, como si los hubiera tecleado alguien.
    ///
    /// Es la misma puerta por la que el cajetin acepta una propuesta, abierta
    /// para quien empotre el terminal y para un test que quiera mandarle una
    /// orden a bash sin depender de que teclas hacen falta para escribirla.
    pub fn escribir_en_la_pty(&mut self, bytes: &[u8]) -> Result<(), Fallo> {
        self.motor.escribir(bytes)?;
        Ok(())
    }

    /// Lo que mide una celda de la rejilla, si ya se ha podido medir.
    ///
    /// `None` mientras FerroUI no haya medido ningun texto, que es lo que pasa
    /// antes del primer fotograma.
    pub fn medida_de_la_celda(&self) -> Option<Celda> {
        self.celda.map(|(celda, _)| celda)
    }

    /// Las muestras de texto ya puesto que sirven para medir una celda.
    ///
    /// **Solo texto de un solo ancho**: un emoji o un ideograma ocupan dos
    /// celdas, asi que dividir su caja entre sus letras daria una celda del
    /// doble de ancha y la rejilla saldria con la mitad de columnas. Lo de
    /// ASCII es la forma barata y segura de decir eso.
    fn muestras(&self) -> Vec<Muestra> {
        let mut muestras = Vec::new();
        for fila in &self.puestos {
            for texto in fila {
                let Some(letra) = texto.text() else { continue };
                if letra.is_empty() || !letra.is_ascii() {
                    continue;
                }
                let Some(caja) = texto.get_transformed_bounds() else {
                    continue;
                };
                let r = caja.bounds.transform_to_aabb(caja.transform);
                muestras.push(Muestra {
                    letras: letra.chars().count(),
                    ancho: f64::from(r.width),
                    alto: f64::from(r.height),
                });
            }
        }
        muestras
    }

    /// Reparte la ventana en celdas y, si sale otra rejilla, se la dice al
    /// motor y a la pty.
    ///
    /// Va **despues** de que FerroUI haya trabajado, que es cuando las cajas
    /// estan medidas: antes del primer fotograma no hay ni una, y repartir con
    /// una celda inventada daria una rejilla que no cuadra con lo que se ve.
    ///
    /// Y no hay realimentacion que temer: la medida de la ventana la manda el
    /// compositor (`xdg_toplevel.configure`), no el contenido, asi que cambiar
    /// la rejilla no cambia lo que mide la ventana. Si la mandara el contenido,
    /// esto seria un bucle de crecer y encoger.
    fn ajustar_la_rejilla(&mut self) {
        let (medida, escala) = {
            let ventana = self.montada.ventana().borrow();
            (ventana.medida(), ventana.escala())
        };

        // La letra se mide una vez: no cambia mientras no cambie la escala de
        // la pantalla, y recorrer las cajas de cientos de trozos cada vuelta
        // seria trabajo por nada.
        if self.celda.map(|(_, e)| e) != Some(escala) {
            if let Some(celda) = Celda::de(&self.muestras()) {
                self.celda = Some((celda, escala));
                // Con otra letra, la rejilla de antes ya no vale.
                self.ultima_ventana = None;
            }
        }
        let Some((celda, _)) = self.celda else { return };

        if self.ultima_ventana == Some((medida.0, medida.1, escala)) {
            return;
        }
        self.ultima_ventana = Some((medida.0, medida.1, escala));

        let (ancho, alto) = crate::medida::en_logicos(medida, escala);
        let rejilla = celda.rejilla(ancho, alto);
        if rejilla.filas != self.motor.tamano().filas
            || rejilla.columnas != self.motor.tamano().columnas
        {
            self.motor.redimensionar(rejilla);
        }
    }

    fn refrescar(&mut self) {
        let nuevo = self.en_color();
        let caja = self.cajetin.trozos();
        if nuevo == self.ultimo && caja == self.ultimo_cajetin {
            return;
        }
        self.rehacer(&nuevo, &caja);
        self.ultimo = nuevo;
        self.ultimo_cajetin = caja;
    }

    /// Cambia con quien se habla: el servidor, el modelo y si razona.
    ///
    /// Por defecto sale de `HELIOS_OLLAMA`/`HELIOS_MODELO`, como Helios y
    /// LunarAI. Esta puerta es para quien tenga que decirlo a mano: un test con
    /// un ollama de mentira (que contesta **una sola conexion**, asi que la
    /// pregunta a `/api/show` se llevaria la buena) y, el dia que lo haya, un
    /// fichero de ajustes.
    pub fn ajustar_ollama(&mut self, cfg: helios::ollama::Config) {
        self.ollama = cfg;
    }

    /// El cajetin de la IA, para mirarlo desde fuera (un test, sin ir mas
    /// lejos).
    pub fn cajetin(&self) -> &Cajetin {
        &self.cajetin
    }

    /// Rehace el arbol de controles con estos trozos.
    ///
    /// De un tiron, sin reusar lo que habia: una fila de un terminal cambia
    /// entera (se desplaza la pantalla) mucho mas a menudo de lo que cambia un
    /// trozo suelto, asi que casar lo viejo con lo nuevo costaria mas de lo que
    /// ahorra. Lo que si se reusa es la brocha de cada color.
    fn rehacer(&mut self, filas: &[FilaPintada], caja: &[Vec<Trozo>]) {
        self.pantalla.children().clear();
        self.puestos.clear();
        self.contenedores.clear();

        let de_la_pantalla = filas.iter().map(|f| (&f.trozos, f.plegable));
        let del_cajetin = caja.iter().map(|t| (t, None));
        let cuantas_de_la_pantalla = filas.len();
        for (numero, (trozos, plegable)) in de_la_pantalla.chain(del_cajetin).enumerate() {
            let es_del_cajetin = numero >= cuantas_de_la_pantalla;
            let fila = StackPanel::new();
            fila.set_orientation(Orientation::Horizontal);
            fila.set_spacing(0.0);
            let mut textos = Vec::with_capacity(trozos.len().max(1));

            // Trampa 1: una fila vacia tiene que llevar un espacio, o mide
            // cero de alto y la linea en blanco desaparece.
            if trozos.is_empty() {
                let hueco = TextBlock::new();
                hueco.set_text(Some(" "));
                fila.children().add(hueco.clone().upcast::<Control>());
                textos.push(hueco);
            }

            for trozo in trozos {
                let texto = TextBlock::new();
                texto.set_text(Some(&trozo.texto));
                texto.set_foreground(Some(self.brocha(trozo.aspecto.frente)));
                if trozo.aspecto.negrita {
                    texto.set_font_weight(FontWeight::Bold);
                }
                if trozo.aspecto.cursiva {
                    texto.set_font_style(FontStyle::Italic);
                }
                if trozo.aspecto.subrayado {
                    texto.set_text_decorations(Some(TextDecorations::underline()));
                } else if trozo.aspecto.tachado {
                    texto.set_text_decorations(Some(TextDecorations::strikethrough()));
                }

                match trozo.aspecto.fondo {
                    // Un fondo es un `Border` con la brocha puesta y el texto
                    // dentro: no se pinta un rectangulo del color que ya hay
                    // debajo, que en una pantalla normal es casi todo.
                    Some(fondo) => {
                        let caja = Border::new();
                        caja.set_background(Some(self.brocha(fondo)));
                        caja.set_child(texto.clone().upcast::<Control>());
                        fila.children().add(caja.upcast::<Control>());
                    }
                    None => fila.children().add(texto.clone().upcast::<Control>()),
                }
                textos.push(texto);
            }

            // El cajetin va sobre la **placa** del tema, para que se vea que
            // es otra cosa que la salida del terminal, no una linea mas. Y la
            // fila de la orden de un bloque va igual: es su cabecera, y asi se
            // ve donde empieza cada bloque antes de pulsar en el.
            let contenedor: Ref<Control> = match (es_del_cajetin, plegable) {
                (true, _) => {
                    let caja = Border::new();
                    caja.set_background(Some(self.brocha(tecno::PLACA)));
                    caja.set_child(fila.upcast::<Control>());
                    caja.upcast::<Control>()
                }
                // La cabecera de un bloque lleva la placa del tema debajo: es
                // donde se pulsa para plegarlo, y asi se ve donde empieza cada
                // bloque antes de pulsar. **El fondo es ademas lo que la hace
                // pulsable**: un control sin brocha de fondo no entra en la
                // prueba de impacto y el clic se cuela hasta la ventana.
                (false, Some(bloque)) => {
                    let caja = Border::new();
                    caja.set_background(Some(self.brocha(tecno::PLACA)));
                    let pulsados = self.pulsados.clone();
                    caja.pointer_pressed(move |_, _| pulsados.borrow_mut().push(bloque));
                    caja.set_child(fila.upcast::<Control>());
                    caja.upcast::<Control>()
                }
                (false, None) => fila.upcast::<Control>(),
            };
            self.pantalla.children().add(contenedor.clone());
            self.contenedores.push(contenedor);
            self.puestos.push(textos);
        }
    }

    /// Donde ha puesto FerroUI una fila, en coordenadas de la ventana: la
    /// esquina y la medida, en pixeles logicos.
    ///
    /// Es lo unico honesto para un test que quiera **pulsar en una fila**: el
    /// alto de una linea sale de la fuente, y la ventana que da un compositor
    /// de mosaico es la pantalla entera, asi que dividir el alto entre las
    /// filas da un punto que no esta ni cerca.
    ///
    /// `None` si esa fila no esta puesta, o si todavia no se ha medido.
    pub fn donde_esta_la_fila(&self, fila: usize) -> Option<(f64, f64, f64, f64)> {
        let caja = self.contenedores.get(fila)?.get_transformed_bounds()?;
        let r = caja.bounds.transform_to_aabb(caja.transform);
        Some((r.x, r.y, r.width, r.height))
    }

    /// Lo que el cajetin enseña, en texto llano: la lupa de los tests.
    pub fn cajetin_en_pantalla(&self) -> String {
        self.cajetin
            .trozos()
            .iter()
            .map(|f| pintura::texto_de(f))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// La brocha de un color, fabricada una sola vez.
    fn brocha(&mut self, color: lunacolor::Rgb) -> Rc<dyn IBrush> {
        self.brochas
            .entry(color.tupla())
            .or_insert_with(|| Rc::new(ImmutableSolidColorBrush::new(de(color))) as Rc<dyn IBrush>)
            .clone()
    }

    /// La pantalla en trozos de color: las filas de la rejilla con su color, y
    /// una linea de resumen donde haya un bloque plegado.
    pub fn en_color(&self) -> Vec<FilaPintada> {
        let (desde, hasta) = self.motor.rango_visible();
        let filas = self.vista.filas(self.motor.registro(), desde, hasta);
        let mut salida: Vec<FilaPintada> = Vec::with_capacity(filas.len());
        for fila in filas {
            salida.push(match fila {
                Fila::Rejilla(f) => FilaPintada {
                    trozos: self.motor.trozos_de(f).unwrap_or_default(),
                    plegable: vista::plegable_en_fila(self.motor.registro(), f),
                },
                // Un resumen SIEMPRE se puede pulsar: es como se despliega lo
                // que se plego.
                Fila::Resumen(r) => FilaPintada {
                    trozos: pintura::trozos_de_resumen(&r),
                    plegable: Some(r.bloque),
                },
            });
        }
        // Las filas vacias del final no se pintan: una pantalla de 24 filas con
        // dos de texto no tiene que empujar la ventana con 22 lineas en blanco.
        while salida
            .last()
            .is_some_and(|f| pintura::texto_de(&f.trozos).trim().is_empty())
        {
            salida.pop();
        }
        salida
    }

    /// El texto de la pantalla, sin colores: lo que se pinta, leido en llano.
    pub fn pintado(&self) -> String {
        self.en_color()
            .iter()
            .map(|f| pintura::texto_de(&f.trozos))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Lo que los controles de texto **enseñan ahora mismo**, que no es lo
    /// mismo que [`Terminal::pintado`]: aquello es lo que tocaria enseñar y
    /// esto es lo que se le ha dado a FerroUI. Entre los dos esta `refrescar`,
    /// y es ahi donde un terminal se queda con una pantalla vieja.
    pub fn en_pantalla(&self) -> Option<String> {
        if self.puestos.is_empty() {
            return None;
        }
        Some(
            self.puestos
                .iter()
                .map(|fila| {
                    fila.iter()
                        .filter_map(|t| t.text().map(|t| t.to_string()))
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n"),
        )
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
