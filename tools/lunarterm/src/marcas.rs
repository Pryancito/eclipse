//! El lector de **marcas OSC 133** (el «indicador semantico» de FinalTerm, el
//! mismo que hablan kitty, WezTerm, foot y Wave).
//!
//! Es lo que convierte un rio de bytes de la pty en «aqui empieza una orden,
//! aqui su salida, y aqui acabo con el codigo 2». Sin estas marcas un terminal
//! no tiene forma de saber donde acaba el indicador y donde empieza lo que
//! tecleaste: es el interprete quien lo dice.
//!
//! Las cuatro marcas, tal como las emite `src/interprete.rs`:
//!
//! | secuencia            | significa                                        |
//! |----------------------|--------------------------------------------------|
//! | `ESC ] 133 ; A ST`   | empieza el indicador (el *prompt*)                |
//! | `ESC ] 133 ; B ST`   | acaba el indicador: lo que venga es lo que tecleas |
//! | `ESC ] 133 ; C ST`   | empieza la SALIDA de la orden                     |
//! | `ESC ] 133 ; D ; N ST` | la orden acabo con el codigo N                  |
//!
//! `ST` es el terminador de la cadena: `ESC \` (0x1b 0x5c) o `BEL` (0x07). Los
//! dos se ven en la practica, asi que los dos valen aqui.
//!
//! ## Por que hace falta un lector propio
//!
//! `alacritty_terminal` es el motor de la rejilla y no entiende OSC 133: su
//! `Handler` no tiene gancho para estas marcas y `vte` las descarta por el
//! camino. Asi que el rio de la pty pasa ANTES por aqui, que separa las marcas
//! de los datos, y los datos siguen hacia la rejilla.
//!
//! ## Lo que no se puede dar por hecho
//!
//! Los bytes llegan **partidos por donde quieran**: una lectura de la pty puede
//! acabar en mitad de `ESC ] 1`. Por eso esto es una maquina de estados con
//! memoria entre llamadas, y no un `split` sobre el bufer.
//!
//! Y una secuencia que empieza como una marca puede no serlo (`ESC ] 0 ; titulo`
//! es el titulo de la ventana, que SI va a la rejilla): mientras no se sepa, los
//! bytes se guardan, y en cuanto se sabe que no es una marca **se devuelven
//! enteros como datos**, en orden. Un terminal que se coma el titulo de la
//! ventana esta roto.

/// Lo que el lector va sacando del rio de la pty, en orden.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Evento<'a> {
    /// Bytes que van a la rejilla tal cual.
    Datos(&'a [u8]),
    /// Una marca OSC 133.
    Marca(Marca),
}

/// Una marca OSC 133 ya leida.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Marca {
    /// `A`: empieza el indicador.
    Indicador,
    /// `B`: acaba el indicador; empieza lo que teclea quien usa el terminal.
    Orden,
    /// `C`: empieza la salida de la orden.
    Salida,
    /// `D`: la orden termino, con su codigo de salida si lo dijo.
    ///
    /// El codigo es `None` cuando el interprete emite `D` a secas, que la
    /// especificacion permite y algunos emiten al cancelar con Ctrl-C.
    Fin(Option<i32>),
}

/// Cuanto se deja crecer el bufer de una secuencia sin terminador antes de
/// soltarlo como datos.
///
/// Es la red contra un programa que escupe `ESC ] 133 ;` y nunca cierra: sin
/// este tope, el bufer crece con todo lo que salga por la pty y el terminal se
/// queda mudo. 64 bytes sobran para la marca mas larga que existe
/// (`ESC ] 133 ; D ; -2147483648 ESC \`, 23 bytes).
const TOPE: usize = 64;

/// El prefijo que distingue una marca de cualquier otro OSC.
const PREFIJO: &[u8] = b"\x1b]133;";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Estado {
    /// Fuera de toda secuencia: los bytes van directos a la rejilla.
    #[default]
    Texto,
    /// Se vio algo que podria ser el principio de una marca y se esta
    /// acumulando en `pendiente` hasta poder decidir.
    Quizas,
    /// Ya se sabe que es una marca: se acumula su cuerpo hasta el terminador.
    Cuerpo,
    /// Dentro del cuerpo se vio un `ESC`, que puede ser la primera mitad del
    /// terminador `ESC \`.
    CuerpoEsc,
}

/// Separa las marcas OSC 133 del resto del rio de la pty.
///
/// Se le van dando los trozos que se leen de la pty con [`Escaner::empujar`] y
/// el va llamando a `emitir` con los datos que tienen que pintarse y con cada
/// marca, **en el mismo orden en que venian**, que es lo que permite anclar una
/// marca a la fila donde estaba el cursor en ese momento.
#[derive(Debug, Default)]
pub struct Escaner {
    estado: Estado,
    /// Los bytes de la secuencia en curso, con su `ESC` inicial dentro.
    pendiente: Vec<u8>,
}

impl Escaner {
    /// Un lector nuevo, fuera de toda secuencia.
    pub fn nuevo() -> Self {
        Self::default()
    }

    /// Mete un trozo de lo leido de la pty.
    ///
    /// `emitir` recibe [`Evento::Datos`] con lo que va a la rejilla (puede
    /// llamarse varias veces, o ninguna) y [`Evento::Marca`] con cada marca
    /// reconocida. **Un solo cierre y no dos** para que quien lo llame pueda
    /// tocar sus dos destinos dentro: con dos cierres harian falta dos prestamos
    /// mutables a la vez.
    pub fn empujar(&mut self, entrada: &[u8], mut emitir: impl FnMut(Evento<'_>)) {
        // El indice del primer byte del tramo de texto que todavia no se ha
        // entregado. Mientras se esta en `Texto` se avanza sin copiar nada: el
        // camino de cada dia es un `datos(entrada)` y nada mas.
        let mut desde = 0usize;

        for (i, &b) in entrada.iter().enumerate() {
            match self.estado {
                Estado::Texto => {
                    if b == 0x1b {
                        if desde < i {
                            emitir(Evento::Datos(&entrada[desde..i]));
                        }
                        desde = i + 1;
                        self.pendiente.clear();
                        self.pendiente.push(b);
                        self.estado = Estado::Quizas;
                    }
                }
                Estado::Quizas => {
                    self.pendiente.push(b);
                    let n = self.pendiente.len();
                    if self.pendiente[..] == PREFIJO[..n.min(PREFIJO.len())] {
                        if n == PREFIJO.len() {
                            // Es una marca: a partir de aqui solo interesa su
                            // cuerpo, asi que el prefijo se tira.
                            self.pendiente.clear();
                            self.estado = Estado::Cuerpo;
                        }
                        // Si no, sigue pudiendo serlo: a esperar mas bytes.
                    } else {
                        // No era una marca. Todo lo guardado es texto, y el byte
                        // que lo descarto puede ser el `ESC` de la siguiente
                        // secuencia, asi que se vuelve a mirar como tal.
                        self.pendiente.pop();
                        let guardado = std::mem::take(&mut self.pendiente);
                        emitir(Evento::Datos(&guardado));
                        self.pendiente = guardado;
                        self.pendiente.clear();
                        self.estado = Estado::Texto;
                        if b == 0x1b {
                            self.pendiente.push(b);
                            self.estado = Estado::Quizas;
                        } else {
                            emitir(Evento::Datos(&entrada[i..=i]));
                        }
                        desde = i + 1;
                    }
                }
                Estado::Cuerpo | Estado::CuerpoEsc => {
                    let esc = self.estado == Estado::CuerpoEsc;
                    match b {
                        0x07 => {
                            // BEL cierra. Si venia un ESC suelto, era parte del
                            // cuerpo y no un terminador.
                            if esc {
                                self.pendiente.push(0x1b);
                            }
                            self.terminar(&mut emitir);
                            desde = i + 1;
                        }
                        b'\\' if esc => {
                            self.terminar(&mut emitir);
                            desde = i + 1;
                        }
                        0x1b => {
                            if esc {
                                // Dos ESC seguidos: el primero era cuerpo.
                                self.pendiente.push(0x1b);
                            }
                            self.estado = Estado::CuerpoEsc;
                        }
                        _ => {
                            if esc {
                                self.pendiente.push(0x1b);
                                self.estado = Estado::Cuerpo;
                            }
                            self.pendiente.push(b);
                            if self.pendiente.len() > TOPE {
                                // Nadie va a cerrar esto. Se suelta como datos
                                // con su prefijo delante, que es lo que vio el
                                // programa que lo escribio.
                                let cuerpo = std::mem::take(&mut self.pendiente);
                                emitir(Evento::Datos(PREFIJO));
                                emitir(Evento::Datos(&cuerpo));
                                self.pendiente = cuerpo;
                                self.pendiente.clear();
                                self.estado = Estado::Texto;
                                desde = i + 1;
                            }
                        }
                    }
                }
            }
        }

        if self.estado == Estado::Texto && desde < entrada.len() {
            emitir(Evento::Datos(&entrada[desde..]));
        }
    }

    /// Cierra el cuerpo acumulado y emite la marca si se reconoce.
    ///
    /// Recibe el mismo cierre de salida que [`Escaner::empujar`], envuelto ya en
    /// su `Evento`, porque los dos caminos salen por el mismo sitio y en orden.
    fn terminar(&mut self, emitir: &mut impl FnMut(Evento<'_>)) {
        if let Some(m) = interpretar(&self.pendiente) {
            emitir(Evento::Marca(m));
        }
        self.pendiente.clear();
        self.estado = Estado::Texto;
    }

    /// Si hay una secuencia a medias (la lectura de la pty corto por en medio).
    ///
    /// Solo para los tests y para decidir si merece la pena esperar mas bytes
    /// antes de repintar.
    pub fn a_medias(&self) -> bool {
        self.estado != Estado::Texto
    }
}

/// Lee el cuerpo de una marca ya sin prefijo ni terminador.
///
/// Lo que no se reconoce se descarta en silencio y **no** vuelve como datos: un
/// `ESC ] 133 ; P ; k=i ST` (kitty dice ahi donde esta el cursor) pintado en la
/// rejilla seria basura en pantalla.
fn interpretar(cuerpo: &[u8]) -> Option<Marca> {
    let texto = core::str::from_utf8(cuerpo).ok()?;
    let mut campos = texto.split(';');
    let tipo = campos.next()?;
    match tipo {
        "A" => Some(Marca::Indicador),
        "B" => Some(Marca::Orden),
        "C" => Some(Marca::Salida),
        "D" => {
            // `D` lleva el codigo en el segundo campo, y detras puede venir
            // `aid=...` y demas, que no se miran. El codigo puede faltar.
            let codigo = campos
                .next()
                .filter(|c| !c.is_empty())
                .and_then(|c| c.parse::<i32>().ok());
            Some(Marca::Fin(codigo))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pasa `entrada` por el lector y devuelve (datos, marcas).
    fn pasar(trozos: &[&[u8]]) -> (Vec<u8>, Vec<Marca>) {
        let mut e = Escaner::nuevo();
        let mut datos = Vec::new();
        let mut marcas = Vec::new();
        for t in trozos {
            e.empujar(t, |evento| match evento {
                Evento::Datos(d) => datos.extend_from_slice(d),
                Evento::Marca(m) => marcas.push(m),
            });
        }
        (datos, marcas)
    }

    #[test]
    fn el_texto_sin_marcas_pasa_tal_cual() {
        let (datos, marcas) = pasar(&[b"hola\r\nque tal"]);
        assert_eq!(datos, b"hola\r\nque tal");
        assert!(marcas.is_empty());
    }

    #[test]
    fn las_cuatro_marcas_con_bel() {
        let (datos, marcas) = pasar(&[
            b"\x1b]133;A\x07$ \x1b]133;B\x07ls\r\n\x1b]133;C\x07fichero\r\n\x1b]133;D;0\x07",
        ]);
        assert_eq!(datos, b"$ ls\r\nfichero\r\n");
        assert_eq!(
            marcas,
            vec![
                Marca::Indicador,
                Marca::Orden,
                Marca::Salida,
                Marca::Fin(Some(0))
            ]
        );
    }

    #[test]
    fn el_terminador_tambien_puede_ser_esc_barra() {
        let (datos, marcas) = pasar(&[b"\x1b]133;A\x1b\\x"]);
        assert_eq!(datos, b"x");
        assert_eq!(marcas, vec![Marca::Indicador]);
    }

    #[test]
    fn una_marca_partida_byte_a_byte_se_reconoce_igual() {
        let entrada = b"ab\x1b]133;D;127\x07cd";
        let trozos: Vec<&[u8]> = entrada.iter().map(std::slice::from_ref).collect();
        let (datos, marcas) = pasar(&trozos);
        assert_eq!(datos, b"abcd");
        assert_eq!(marcas, vec![Marca::Fin(Some(127))]);
    }

    #[test]
    fn el_codigo_puede_ser_negativo_o_faltar() {
        let (_, marcas) = pasar(&[b"\x1b]133;D\x07\x1b]133;D;\x07\x1b]133;D;-1\x07"]);
        assert_eq!(
            marcas,
            vec![Marca::Fin(None), Marca::Fin(None), Marca::Fin(Some(-1))]
        );
    }

    #[test]
    fn los_campos_de_mas_de_la_d_no_estorban() {
        let (_, marcas) = pasar(&[b"\x1b]133;D;3;aid=7\x07"]);
        assert_eq!(marcas, vec![Marca::Fin(Some(3))]);
    }

    #[test]
    fn el_titulo_de_la_ventana_llega_entero_a_la_rejilla() {
        // `ESC ] 0 ; ...` se parece a una marca hasta el tercer byte y no lo es.
        let (datos, marcas) = pasar(&[b"\x1b]0;Eclipse\x07hola"]);
        assert_eq!(datos, b"\x1b]0;Eclipse\x07hola");
        assert!(marcas.is_empty());
    }

    #[test]
    fn un_osc_que_empieza_igual_que_la_marca_no_se_pierde() {
        // `ESC ] 1337 ;` (iTerm2) comparte los tres primeros digitos.
        let (datos, marcas) = pasar(&[b"\x1b]1337;File=:AA\x07"]);
        assert_eq!(datos, b"\x1b]1337;File=:AA\x07");
        assert!(marcas.is_empty());
    }

    #[test]
    fn un_esc_suelto_no_se_come_el_byte_de_detras() {
        let (datos, marcas) = pasar(&[b"\x1b[1;32mverde\x1b[0m"]);
        assert_eq!(datos, b"\x1b[1;32mverde\x1b[0m");
        assert!(marcas.is_empty());
    }

    #[test]
    fn dos_esc_seguidos_salen_los_dos() {
        let (datos, _) = pasar(&[b"\x1b\x1b[A"]);
        assert_eq!(datos, b"\x1b\x1b[A");
    }

    #[test]
    fn una_marca_sin_cerrar_acaba_soltandose_como_datos() {
        let mut largo = b"\x1b]133;".to_vec();
        largo.extend(std::iter::repeat_n(b'x', TOPE + 1));
        let (datos, marcas) = pasar(&[&largo]);
        assert!(marcas.is_empty());
        assert_eq!(datos, largo);
        // Y el lector vuelve a estar en texto, no atascado.
        let (datos2, marcas2) = pasar(&[&largo, b"\x1b]133;A\x07"]);
        assert_eq!(marcas2, vec![Marca::Indicador]);
        assert_eq!(datos2, largo);
    }

    #[test]
    fn un_cuerpo_desconocido_no_se_pinta() {
        // kitty manda `P;k=s` por este mismo canal; no es nuestro, pero pintarlo
        // seria basura en pantalla.
        let (datos, marcas) = pasar(&[b"a\x1b]133;P;k=s\x07b"]);
        assert_eq!(datos, b"ab");
        assert!(marcas.is_empty());
    }

    #[test]
    fn un_esc_dentro_del_cuerpo_no_cierra_solo() {
        let (datos, marcas) = pasar(&[b"\x1b]133;D;0\x1b\\resto"]);
        assert_eq!(datos, b"resto");
        assert_eq!(marcas, vec![Marca::Fin(Some(0))]);
    }

    #[test]
    fn el_lector_dice_cuando_esta_a_medias() {
        let mut e = Escaner::nuevo();
        e.empujar(b"\x1b]133;", |_| {});
        assert!(e.a_medias());
        e.empujar(b"A\x07", |_| {});
        assert!(!e.a_medias());
    }
}
