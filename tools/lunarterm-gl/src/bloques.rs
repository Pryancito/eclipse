//! El **registro de bloques**: cada orden con su salida, su codigo de salida y
//! lo que tardo.
//!
//! Es la idea que Moebius quiso de Wave: la consola no es un rio de texto
//! plano, sino una lista de ordenes, cada una con su resultado, y se ve de un
//! vistazo cual fallo. Tambien es lo que se le puede dar a la IA sin darle la
//! pantalla entera: «explicame este error» son el texto de UN bloque.
//!
//! El registro no dibuja nada y no sabe de pty ni de rejilla: come las marcas
//! que saca [`crate::marcas`] y los datos que van entre ellas. Por eso se puede
//! probar entero sin terminal, que es lo unico que se puede hacer en este
//! contenedor.
//!
//! ## Dos textos por cada bloque, y no son el mismo
//!
//! - El que se **pinta** sale de la rejilla de `alacritty_terminal`, con sus colores y su cursor;
//!   eso lo lleva [`crate::motor`].
//! - El que se **lee** (para plegar un bloque, para copiarlo, para dárselo a la IA) sale de aqui:
//!   texto llano, sin secuencias de escape.
//!
//! Para no tener dos verdades, el bloque guarda tambien **la fila de la rejilla**
//! donde empieza y donde acaba, que es lo que permite plegarlo en pantalla.
//!
//! ## Cuando el interprete no colabora
//!
//! Un interprete sin las marcas puestas (o `busybox sh`, que no tiene `PS0`) no
//! emite nada: entonces hay **un solo bloque sin codigo de salida** con todo
//! dentro, y el terminal se comporta como `foot`. Esa es la red: LunarTerm
//! nunca es peor que un terminal normal.

use crate::marcas::Marca;

/// En que punto de su vida esta un bloque.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fase {
    /// Se esta tecleando la orden (entre `A`/`B` y `C`).
    Tecleando,
    /// La orden corre y esta escupiendo salida (entre `C` y `D`).
    Corriendo,
    /// Acabo. El codigo esta en [`Bloque::codigo`].
    Terminado,
}

/// Una orden con todo lo suyo.
#[derive(Debug, Clone)]
pub struct Bloque {
    /// El indicador tal como lo pinto el interprete, en texto llano.
    pub indicador: String,
    /// La orden tecleada, en texto llano y sin el salto final.
    pub orden: String,
    /// Lo que escribio la orden, en texto llano.
    pub salida: String,
    /// El codigo de salida, cuando el interprete lo dijo.
    pub codigo: Option<i32>,
    /// En que punto esta.
    pub fase: Fase,
    /// La fila absoluta de la rejilla donde empieza el bloque, si se anclo.
    pub fila_inicio: Option<usize>,
    /// La fila absoluta donde acaba, una vez terminado.
    pub fila_fin: Option<usize>,
    /// Milisegundos entre la marca `C` y la `D`, cuando hay reloj.
    pub duracion_ms: Option<u64>,
    /// El instante de la marca `C`, para restarlo en la `D`. No se publica: es
    /// contabilidad interna del registro.
    arranque_ms: Option<u64>,
}

impl Bloque {
    fn nuevo() -> Self {
        Self {
            indicador: String::new(),
            orden: String::new(),
            salida: String::new(),
            codigo: None,
            fase: Fase::Tecleando,
            fila_inicio: None,
            fila_fin: None,
            duracion_ms: None,
            arranque_ms: None,
        }
    }

    /// Si la orden fallo. Un bloque sin codigo **no** se da por fallado.
    pub fn fallo(&self) -> bool {
        matches!(self.codigo, Some(c) if c != 0)
    }
}

/// A donde van los datos que llegan ahora mismo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Destino {
    Indicador,
    Orden,
    Salida,
}

/// La lista de bloques de una sesion.
#[derive(Debug)]
pub struct Registro {
    bloques: Vec<Bloque>,
    destino: Destino,
    /// El filtro de secuencias de escape, con su memoria entre llamadas.
    llanador: Llanador,
    /// Cuantos bloques terminados se conservan. Los mas viejos se tiran, que
    /// una sesion de dias no puede guardar su salida entera en memoria.
    tope: usize,
    /// Cuantos se han tirado ya, para que un indice de bloque siga valiendo.
    tirados: usize,
}

/// Cuantos bloques se guardan por defecto.
///
/// Mil bloques de unos pocos kilobytes es el orden de unos megabytes, que es lo
/// que ya cuesta la historia de la rejilla.
pub const TOPE_POR_DEFECTO: usize = 1000;

impl Default for Registro {
    fn default() -> Self {
        Self::nuevo()
    }
}

impl Registro {
    /// Un registro vacio, con un primer bloque abierto.
    ///
    /// El primer bloque existe desde el principio **a proposito**: si el
    /// interprete no emite marcas, todo lo que salga cae ahi y el terminal se
    /// porta como uno normal.
    pub fn nuevo() -> Self {
        Self::con_tope(TOPE_POR_DEFECTO)
    }

    /// Igual, diciendo cuantos bloques terminados se conservan.
    pub fn con_tope(tope: usize) -> Self {
        Self {
            bloques: vec![Bloque::nuevo()],
            // Sin marcas, lo que llega es salida: es lo que hace util el
            // terminal con `busybox sh`.
            destino: Destino::Salida,
            llanador: Llanador::default(),
            tope: tope.max(1),
            tirados: 0,
        }
    }

    /// Los bloques que se conservan, del mas viejo al mas nuevo.
    pub fn bloques(&self) -> &[Bloque] {
        &self.bloques
    }

    /// El bloque abierto, que es siempre el ultimo.
    pub fn en_curso(&self) -> &Bloque {
        self.bloques.last().expect("el registro siempre tiene un bloque abierto")
    }

    /// **En que bloque va a caer la orden siguiente**, por indice absoluto.
    ///
    /// Es el abierto, si hay uno sin terminar (el indicador ya abre bloque en
    /// cuanto bash lo pinta), y si no el que se abrira. Hace falta para la
    /// investigacion de varios pasos: ahi se manda una orden y hay que saber
    /// **cual de los bloques traera su salida**, porque mirar el ultimo
    /// terminado leeria el de antes.
    pub fn donde_ira_la_orden(&self) -> usize {
        match self.bloques.last() {
            Some(b) if b.fase != Fase::Terminado => self.tirados + self.bloques.len() - 1,
            _ => self.tirados + self.bloques.len(),
        }
    }

    /// Cuantos bloques se han tirado por el tope.
    pub fn tirados(&self) -> usize {
        self.tirados
    }

    /// El indice **absoluto** del bloque que ocupa esa posicion en la lista.
    ///
    /// La posicion se mueve sola cuando el tope tira los mas viejos; el absoluto
    /// no. Es con el que [`crate::vista::Vista`] apunta lo plegado: si se
    /// apuntara la posicion, tirar un bloque viejo plegaria otro que nadie toco.
    pub fn indice_absoluto(&self, posicion: usize) -> usize {
        self.tirados + posicion
    }

    /// Donde esta ahora el bloque de ese indice absoluto, si no se ha tirado.
    pub fn posicion(&self, absoluto: usize) -> Option<usize> {
        let pos = absoluto.checked_sub(self.tirados)?;
        (pos < self.bloques.len()).then_some(pos)
    }

    /// Mete datos que van al bloque abierto.
    ///
    /// `bytes` son los que [`crate::marcas::Escaner`] dejo pasar: todavia
    /// llevan dentro secuencias de escape, que aqui se filtran.
    pub fn empujar_datos(&mut self, bytes: &[u8]) {
        let destino = self.destino;
        let bloque = self.bloques.last_mut().expect("siempre hay un bloque abierto");
        let campo = match destino {
            Destino::Indicador => &mut bloque.indicador,
            Destino::Orden => &mut bloque.orden,
            Destino::Salida => &mut bloque.salida,
        };
        self.llanador.empujar(bytes, campo);
    }

    /// Mete una marca, anclada a la fila de la rejilla donde cayo.
    ///
    /// `fila` es la fila absoluta del cursor en ese momento; `reloj_ms` el reloj
    /// monotono en milisegundos. Los dos pueden faltar: en los tests no hay ni
    /// rejilla ni reloj.
    pub fn marca(&mut self, marca: Marca, fila: Option<usize>, reloj_ms: Option<u64>) {
        match marca {
            Marca::Indicador => {
                // `A` abre bloque, pero **solo si el que hay ya se uso**: un
                // interprete que repinta el indicador (al redimensionar, o
                // despues de Ctrl-C) manda `A` otra vez sin que haya corrido
                // nada, y eso no es una orden nueva.
                if self.en_curso().usado() {
                    self.cerrar_y_abrir(fila);
                } else {
                    let b = self.bloques.last_mut().unwrap();
                    b.indicador.clear();
                    b.fila_inicio = b.fila_inicio.or(fila);
                }
                self.destino = Destino::Indicador;
            },
            Marca::Orden => {
                let b = self.bloques.last_mut().unwrap();
                b.fila_inicio = b.fila_inicio.or(fila);
                b.fase = Fase::Tecleando;
                self.destino = Destino::Orden;
            },
            Marca::Salida => {
                // Hay interpretes que mandan `C` sin `A` ni `B` delante (zsh con
                // `preexec` a mano). Si el bloque abierto ya tiene salida de
                // otra orden, se abre uno nuevo para no mezclarlas.
                if matches!(self.en_curso().fase, Fase::Terminado)
                    || !self.en_curso().salida.is_empty()
                {
                    self.cerrar_y_abrir(fila);
                }
                let b = self.bloques.last_mut().unwrap();
                b.fila_inicio = b.fila_inicio.or(fila);
                b.fase = Fase::Corriendo;
                b.arranque_ms = reloj_ms;
                // La orden que teclea quien usa el terminal acaba en el salto de
                // linea que la lanzo; sobra en el texto de la orden.
                let recortado = b.orden.trim_end_matches(['\r', '\n']).to_string();
                b.orden = recortado;
                self.destino = Destino::Salida;
            },
            Marca::Fin(codigo) => {
                // La PRIMERA `D` de la sesion no es de ninguna orden: bash corre
                // `PROMPT_COMMAND` tambien antes del primer indicador, y ahi `$?`
                // vale 0. Si se tomase en serio, toda sesion empezaria con un
                // bloque vacio «ok» que nadie ejecuto. Lo mismo vale para un
                // Ctrl-C en un indicador vacio.
                if !matches!(self.en_curso().fase, Fase::Corriendo)
                    && self.en_curso().orden.trim().is_empty()
                    && self.en_curso().salida.is_empty()
                {
                    self.destino = Destino::Salida;
                    return;
                }
                let b = self.bloques.last_mut().unwrap();
                b.codigo = codigo;
                b.fase = Fase::Terminado;
                b.fila_fin = fila;
                if let (Some(a), Some(z)) = (b.arranque_ms, reloj_ms) {
                    b.duracion_ms = Some(z.saturating_sub(a));
                }
                // Detras de `D` viene el indicador siguiente, pero no hay marca
                // que lo diga hasta la `A`: mientras tanto es salida del bloque
                // que acaba de terminar, que es donde menos estorba.
                self.destino = Destino::Salida;
            },
        }
    }

    /// Cierra el bloque abierto y abre otro.
    fn cerrar_y_abrir(&mut self, fila: Option<usize>) {
        if let Some(b) = self.bloques.last_mut() {
            if b.fase != Fase::Terminado {
                b.fase = Fase::Terminado;
            }
            if b.fila_fin.is_none() {
                b.fila_fin = fila;
            }
        }
        let mut nuevo = Bloque::nuevo();
        nuevo.fila_inicio = fila;
        self.bloques.push(nuevo);
        self.podar();
    }

    /// Tira los bloques mas viejos que pasan del tope.
    fn podar(&mut self) {
        // El tope cuenta los TERMINADOS; el abierto nunca se tira.
        while self.bloques.len() > self.tope + 1 {
            self.bloques.remove(0);
            self.tirados += 1;
        }
    }
}

impl Bloque {
    /// Si el bloque lleva ya algo que valga la pena conservar.
    ///
    /// Sirve para no abrir un bloque por cada repintado del indicador.
    fn usado(&self) -> bool {
        self.fase != Fase::Tecleando
            || !self.orden.trim().is_empty()
            || !self.salida.is_empty()
            || self.codigo.is_some()
    }
}

/// Pasa bytes de terminal a texto llano, quitando las secuencias de escape.
///
/// No es un emulador: es lo justo para que el texto de un bloque se pueda leer,
/// copiar o mandarle a la IA. Quien quiera fidelidad mira la rejilla.
///
/// - CSI (`ESC [ ... letra`), OSC (`ESC ] ... ST`) y los `ESC X` de dos bytes se tiran enteros.
/// - `\r\n` y `\r` sueltos pasan a `\n`; un `\r` a mitad de linea (las barras de progreso lo usan
///   para reescribir la linea) **borra lo escrito en esa linea**, que es lo que se ve en pantalla.
/// - El retroceso borra el ultimo caracter, que es como se ve al corregir al teclear.
/// - El resto de los bytes de control se tira.
///
/// **Tiene memoria a proposito.** Una lectura de la pty corta por donde quiere, y
/// una secuencia partida en dos lecturas tiene que seguir siendo una secuencia:
/// sin esto, el `ESC` se perdia con la primera mitad y el `[K` de la segunda
/// aparecia impreso en medio de la orden. Pasaba de verdad, en el eco de
/// readline.
#[derive(Debug, Default)]
pub struct Llanador {
    /// La secuencia a medias, desde su `ESC`, que espera al resto.
    cola: Vec<u8>,
}

/// Tope de la secuencia a medias, por lo mismo que en [`crate::marcas`]: un
/// programa que abre un OSC y no lo cierra no puede comerse la memoria.
const TOPE_COLA: usize = 4096;

impl Llanador {
    /// Mete bytes y añade a `destino` lo que de ellos es texto.
    pub fn empujar(&mut self, bytes: &[u8], destino: &mut String) {
        // Con una secuencia a medias hay que mirar los dos trozos juntos. Es el
        // camino raro: sin cola no se copia nada.
        if self.cola.is_empty() {
            let resto = llanar_hasta_donde_se_pueda(bytes, destino);
            self.cola.extend_from_slice(&bytes[resto..]);
        } else {
            let mut junto = std::mem::take(&mut self.cola);
            junto.extend_from_slice(bytes);
            let resto = llanar_hasta_donde_se_pueda(&junto, destino);
            self.cola.clear();
            self.cola.extend_from_slice(&junto[resto..]);
        }
        if self.cola.len() > TOPE_COLA {
            self.cola.clear();
        }
    }
}

/// Llana lo que pueda y devuelve el indice donde empieza la secuencia a medias
/// (o `bytes.len()` si no quedo ninguna).
fn llanar_hasta_donde_se_pueda(bytes: &[u8], destino: &mut String) -> usize {
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            0x1b => {
                let principio = i;
                match bytes.get(i + 1) {
                    // CSI: parametros e intermedios hasta un byte final.
                    Some(b'[') => {
                        let mut j = i + 2;
                        while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
                            j += 1;
                        }
                        if j >= bytes.len() {
                            return principio;
                        }
                        i = j + 1;
                    },
                    // OSC: hasta BEL o ESC \.
                    Some(b']') => {
                        let mut j = i + 2;
                        let mut cerrado = false;
                        while j < bytes.len() {
                            if bytes[j] == 0x07 {
                                j += 1;
                                cerrado = true;
                                break;
                            }
                            if bytes[j] == 0x1b {
                                if bytes.get(j + 1) == Some(&b'\\') {
                                    j += 2;
                                    cerrado = true;
                                    break;
                                }
                                if j + 1 >= bytes.len() {
                                    return principio;
                                }
                            }
                            j += 1;
                        }
                        if !cerrado {
                            return principio;
                        }
                        i = j;
                    },
                    // `ESC X` de dos bytes.
                    Some(_) => i += 2,
                    // El `ESC` era el ultimo byte: todavia no se sabe que es.
                    None => return principio,
                }
            },
            b'\r' => {
                match bytes.get(i + 1) {
                    Some(b'\n') => {
                        destino.push('\n');
                        i += 2;
                    },
                    // Un `\r` al final del bufer puede ser la primera mitad de un
                    // `\r\n`, y los dos casos no hacen lo mismo: hay que esperar.
                    None => return i,
                    Some(_) => {
                        // Vuelta al principio de la linea: lo que haya en ella se
                        // va a reescribir, asi que se borra.
                        let corte = destino.rfind('\n').map(|p| p + 1).unwrap_or(0);
                        destino.truncate(corte);
                        i += 1;
                    },
                }
            },
            b'\n' => {
                destino.push('\n');
                i += 1;
            },
            b'\t' => {
                destino.push('\t');
                i += 1;
            },
            0x08 => {
                // Retroceso: se come el ultimo caracter, nunca el salto.
                if !destino.ends_with('\n') {
                    destino.pop();
                }
                i += 1;
            },
            0x00..=0x1f | 0x7f => i += 1,
            _ => {
                // Lo demas es texto. Se copia el tramo entero de una vez; si el
                // ultimo caracter esta partido entre dos lecturas, su cola se
                // guarda para la siguiente, que es la unica forma de que una
                // «ñ» no salga rota.
                let desde = i;
                while i < bytes.len() && bytes[i] >= 0x20 && bytes[i] != 0x7f {
                    i += 1;
                }
                match core::str::from_utf8(&bytes[desde..i]) {
                    Ok(t) => destino.push_str(t),
                    Err(e) => {
                        let sano = e.valid_up_to();
                        destino.push_str(
                            core::str::from_utf8(&bytes[desde..desde + sano]).unwrap_or_default(),
                        );
                        return desde + sano;
                    },
                }
            },
        }
    }
    bytes.len()
}

/// Llana un bufer de una vez, sin memoria entre llamadas.
///
/// Para quien tiene el texto entero; el terminal usa [`Llanador`], que es el que
/// aguanta que la pty corte por en medio.
pub fn llanar(bytes: &[u8], destino: &mut String) {
    let mut l = Llanador::default();
    l.empujar(bytes, destino);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **El bloque donde cae la orden siguiente es el que ya esta abierto.**
    ///
    /// El indicador abre bloque en cuanto el interprete lo pinta, asi que contar
    /// «los que hay mas uno» apunta al de despues: un paso de la IA se quedaria
    /// esperando una salida que no llega nunca.
    #[test]
    fn la_orden_siguiente_cae_en_el_bloque_que_ya_esta_abierto() {
        let mut r = Registro::nuevo();
        // Recien nacido ya tiene su bloque abierto.
        assert_eq!(r.donde_ira_la_orden(), 0);
        r.marca(Marca::Indicador, Some(0), Some(0));
        r.marca(Marca::Orden, Some(0), Some(0));
        assert_eq!(r.donde_ira_la_orden(), 0, "el abierto es el de la orden");
        r.empujar_datos(b"ls\r\n");
        r.marca(Marca::Salida, Some(0), Some(1));
        r.marca(Marca::Fin(Some(0)), Some(0), Some(2));
        assert_eq!(r.donde_ira_la_orden(), 1, "cerrado el de antes, la siguiente abre otro");
    }

    fn llano(bytes: &[u8]) -> String {
        let mut s = String::new();
        llanar(bytes, &mut s);
        s
    }

    #[test]
    fn el_llanado_quita_los_colores() {
        assert_eq!(llano(b"\x1b[1;32mverde\x1b[0m y negro"), "verde y negro");
    }

    #[test]
    fn el_llanado_quita_el_titulo_de_la_ventana() {
        assert_eq!(llano(b"\x1b]0;Eclipse\x07hola"), "hola");
        assert_eq!(llano(b"\x1b]0;Eclipse\x1b\\hola"), "hola");
    }

    #[test]
    fn el_retorno_de_carro_solo_reescribe_la_linea() {
        assert_eq!(llano(b"10%\r50%\r100%\r\nlisto"), "100%\nlisto");
    }

    #[test]
    fn el_retroceso_borra_una_letra() {
        assert_eq!(llano(b"lss\x08 \x08"), "ls");
    }

    #[test]
    fn el_tabulador_se_conserva() {
        assert_eq!(llano(b"a\tb"), "a\tb");
    }

    #[test]
    fn los_acentos_sobreviven() {
        assert_eq!(llano("añadió".as_bytes()), "añadió");
    }

    /// Mete los bytes de uno en uno, que es el peor corte posible.
    fn llano_byte_a_byte(bytes: &[u8]) -> String {
        let mut l = Llanador::default();
        let mut s = String::new();
        for b in bytes {
            l.empujar(std::slice::from_ref(b), &mut s);
        }
        s
    }

    #[test]
    fn una_secuencia_partida_entre_dos_lecturas_no_deja_restos() {
        // El fallo de verdad: el eco de readline llegaba como `...\x1b` y
        // `[Kexit`, y el `[K` salia impreso dentro de la orden.
        let mut l = Llanador::default();
        let mut s = String::new();
        l.empujar(b"orden\x1b", &mut s);
        l.empujar(b"[Kexit", &mut s);
        assert_eq!(s, "ordenexit");
    }

    #[test]
    fn byte_a_byte_sale_lo_mismo_que_de_golpe() {
        let casos: &[&[u8]] = &[
            b"\x1b[1;32mverde\x1b[0m y negro",
            b"\x1b]0;Eclipse\x07hola",
            b"\x1b]0;Eclipse\x1b\\hola",
            b"10%\r50%\r100%\r\nlisto",
            b"lss\x08 \x08",
            "añadió\r\n".as_bytes(),
        ];
        for caso in casos {
            assert_eq!(
                llano_byte_a_byte(caso),
                llano(caso),
                "no coincide con {:?}",
                String::from_utf8_lossy(caso)
            );
        }
    }

    #[test]
    fn un_caracter_partido_en_dos_lecturas_sale_entero() {
        let mut l = Llanador::default();
        let mut s = String::new();
        let bytes = "ñ".as_bytes();
        l.empujar(&bytes[..1], &mut s);
        assert_eq!(s, "");
        l.empujar(&bytes[1..], &mut s);
        assert_eq!(s, "ñ");
    }

    #[test]
    fn un_retorno_partido_del_salto_no_borra_la_linea() {
        let mut l = Llanador::default();
        let mut s = String::new();
        l.empujar(b"hola\r", &mut s);
        l.empujar(b"\n", &mut s);
        assert_eq!(s, "hola\n", "un \\r\\n partido no puede borrar la linea");
    }

    #[test]
    fn un_csi_sin_cerrar_no_se_lleva_el_resto() {
        // Un CSI cortado al final del bufer: no se puede hacer magia, pero
        // tampoco puede entrar en bucle.
        assert_eq!(llano(b"hola\x1b[1;"), "hola");
    }

    /// Una sesion completa de una orden que va bien.
    fn sesion_ok() -> Registro {
        let mut r = Registro::nuevo();
        r.marca(Marca::Indicador, Some(0), Some(0));
        r.empujar_datos(b"\x1b[32mEclipse\x1b[0m:/root$ ");
        r.marca(Marca::Orden, Some(0), Some(0));
        r.empujar_datos(b"ls -la\r\n");
        r.marca(Marca::Salida, Some(1), Some(10));
        r.empujar_datos(b"total 4\r\nfichero\r\n");
        r.marca(Marca::Fin(Some(0)), Some(3), Some(35));
        r
    }

    #[test]
    fn un_bloque_entero_con_su_codigo() {
        let r = sesion_ok();
        assert_eq!(r.bloques().len(), 1);
        let b = &r.bloques()[0];
        assert_eq!(b.indicador, "Eclipse:/root$ ");
        assert_eq!(b.orden, "ls -la");
        assert_eq!(b.salida, "total 4\nfichero\n");
        assert_eq!(b.codigo, Some(0));
        assert_eq!(b.fase, Fase::Terminado);
        assert!(!b.fallo());
        assert_eq!(b.fila_inicio, Some(0));
        assert_eq!(b.fila_fin, Some(3));
        assert_eq!(b.duracion_ms, Some(25));
    }

    #[test]
    fn una_orden_que_falla_se_marca() {
        let mut r = sesion_ok();
        r.marca(Marca::Indicador, Some(4), Some(40));
        r.marca(Marca::Orden, Some(4), Some(40));
        r.empujar_datos(b"falsa\r\n");
        r.marca(Marca::Salida, Some(5), Some(41));
        r.empujar_datos(b"sh: falsa: not found\r\n");
        r.marca(Marca::Fin(Some(127)), Some(6), Some(42));
        assert_eq!(r.bloques().len(), 2);
        let b = &r.bloques()[1];
        assert_eq!(b.orden, "falsa");
        assert_eq!(b.codigo, Some(127));
        assert!(b.fallo());
    }

    #[test]
    fn la_d_del_arranque_no_inventa_un_bloque() {
        // bash corre PROMPT_COMMAND tambien antes del primer indicador, asi que
        // la sesion empieza con una `D;0` que no es de ninguna orden.
        let mut r = Registro::nuevo();
        r.marca(Marca::Fin(Some(0)), Some(0), Some(0));
        r.marca(Marca::Indicador, Some(0), Some(0));
        r.empujar_datos(b"$ ");
        r.marca(Marca::Orden, Some(0), Some(0));
        r.empujar_datos(b"ls\r\n");
        r.marca(Marca::Salida, Some(1), Some(1));
        r.marca(Marca::Fin(Some(0)), Some(2), Some(2));
        assert_eq!(r.bloques().len(), 1, "sobra el bloque vacio del arranque");
        assert_eq!(r.bloques()[0].orden, "ls");
    }

    #[test]
    fn un_ctrl_c_en_un_indicador_vacio_no_abre_bloque() {
        let mut r = Registro::nuevo();
        r.marca(Marca::Indicador, Some(0), Some(0));
        r.empujar_datos(b"$ ");
        r.marca(Marca::Orden, Some(0), Some(0));
        r.marca(Marca::Fin(Some(130)), Some(0), Some(1));
        assert_eq!(r.bloques().len(), 1);
        assert_eq!(r.en_curso().codigo, None);
        assert!(!r.en_curso().fallo());
    }

    #[test]
    fn sin_marcas_hay_un_solo_bloque_con_todo() {
        let mut r = Registro::nuevo();
        r.empujar_datos(b"hola\r\nadios\r\n");
        assert_eq!(r.bloques().len(), 1);
        assert_eq!(r.bloques()[0].salida, "hola\nadios\n");
        assert_eq!(r.bloques()[0].codigo, None);
        assert!(!r.bloques()[0].fallo());
    }

    #[test]
    fn repintar_el_indicador_no_abre_un_bloque_nuevo() {
        let mut r = Registro::nuevo();
        for _ in 0..5 {
            r.marca(Marca::Indicador, Some(0), Some(0));
            r.empujar_datos(b"$ ");
        }
        assert_eq!(r.bloques().len(), 1);
        // Y el indicador no se repite cinco veces.
        assert_eq!(r.bloques()[0].indicador, "$ ");
    }

    #[test]
    fn una_orden_cancelada_sin_codigo_no_cuenta_como_fallo() {
        let mut r = Registro::nuevo();
        r.marca(Marca::Indicador, Some(0), Some(0));
        r.marca(Marca::Orden, Some(0), Some(0));
        r.empujar_datos(b"sleep 9\r\n");
        r.marca(Marca::Salida, Some(1), Some(1));
        r.marca(Marca::Fin(None), Some(1), Some(900));
        let b = &r.bloques()[0];
        assert_eq!(b.codigo, None);
        assert!(!b.fallo());
        assert_eq!(b.fase, Fase::Terminado);
        assert_eq!(b.duracion_ms, Some(899));
    }

    #[test]
    fn una_c_sin_a_ni_b_abre_bloque_igual() {
        let mut r = Registro::nuevo();
        r.empujar_datos(b"arranque\r\n");
        r.marca(Marca::Salida, Some(1), Some(0));
        r.empujar_datos(b"salida\r\n");
        r.marca(Marca::Fin(Some(0)), Some(2), Some(1));
        assert_eq!(r.bloques().len(), 2);
        assert_eq!(r.bloques()[0].salida, "arranque\n");
        assert_eq!(r.bloques()[1].salida, "salida\n");
    }

    #[test]
    fn el_tope_tira_los_mas_viejos_y_los_cuenta() {
        let mut r = Registro::con_tope(3);
        for n in 0..10 {
            r.marca(Marca::Indicador, Some(n), Some(n as u64));
            r.marca(Marca::Orden, Some(n), Some(n as u64));
            r.empujar_datos(format!("orden{n}\r\n").as_bytes());
            r.marca(Marca::Salida, Some(n), Some(n as u64));
            r.marca(Marca::Fin(Some(0)), Some(n), Some(n as u64));
        }
        assert_eq!(r.bloques().len(), 4, "tres terminados mas el abierto");
        assert_eq!(r.tirados(), 6);
        assert_eq!(r.bloques()[0].orden, "orden6");
    }

    #[test]
    fn el_bloque_abierto_nunca_se_tira() {
        let mut r = Registro::con_tope(1);
        for _ in 0..4 {
            r.marca(Marca::Indicador, None, None);
            r.empujar_datos(b"x");
            r.marca(Marca::Salida, None, None);
            r.marca(Marca::Fin(Some(0)), None, None);
        }
        assert!(!r.bloques().is_empty());
        assert_eq!(r.en_curso().fase, Fase::Terminado);
    }

    #[test]
    fn los_datos_de_detras_de_la_d_no_se_pierden() {
        let mut r = sesion_ok();
        r.empujar_datos(b"colilla\r\n");
        assert!(r.bloques()[0].salida.ends_with("colilla\n"));
    }
}
