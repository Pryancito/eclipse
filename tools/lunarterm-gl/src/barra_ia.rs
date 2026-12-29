//! **El cajetin fijo de debajo del indicador**: donde se le escribe a gemma4.
//!
//! Lo pidio Moebius: «un cajetin de texto debajo del prompt para poder dar
//! ordenes a la IA». El de `cajetin` se abre con un atajo, tapa las ultimas
//! filas y se cierra; este **esta siempre**, en una fila que es suya, y lo que
//! se escribe ahi no va a la pty.
//!
//! Este fichero es la mitad **pura**: el texto, el cursor, el foco y cuando la
//! barra se esconde. No sabe de ventanas ni de teclados, asi que se prueba
//! entera sin compositor; quien la pinta es `display`, quien le traduce las
//! teclas es `input`, y quien le lleva la frase al modelo es el cajetin de al
//! lado, que es el que ya sabe enseñar lo que contesta.
//!
//! Tres decisiones que no son obvias:
//!
//! 1. **La fila se le QUITA A LA REJILLA**, no se pinta encima. Alacritty reserva filas para su
//!    barra de mensajes y para la busqueda (`SizeInfo::reserve_lines`), y por ahi va esta: el
//!    programa de dentro ve una fila menos, y la ultima linea de la salida no queda debajo del
//!    cajetin. Pintar encima habria sido mas facil y esconde la salida.
//! 2. **Con un programa ocupando la pantalla, la barra se va** y le devuelve la fila. `vim` y
//!    `htop` cuentan las filas que les dijeron que hay y dibujan su propia ultima linea; dejarle
//!    ahi un cajetin es taparles la suya. Lo que lo dice es la pantalla alternativa, que es como se
//!    sabe que un programa se ha quedado con el terminal entero.
//! 3. **El foco es explicito**: mientras la barra no lo tenga, TODAS las teclas van a la pty. Un
//!    cajetin que se queda las teclas sin que se note es un terminal que no escribe, que es justo
//!    el fallo que Moebius ya vio una vez.

/// Lo que la barra entiende de un teclado.
///
/// Las cuatro primeras son las del cajetin; las de mover el cursor son suyas,
/// porque aqui se escribe una frase entera y en el cajetin solo se añadia al
/// final.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tecla {
    /// Suelta el foco y lo devuelve al indicador.
    Escape,
    /// Manda la frase.
    Entrar,
    /// Borra la letra de antes del cursor.
    Retroceso,
    /// Borra la letra de debajo del cursor.
    Suprimir,
    /// Mueve el cursor.
    Izquierda,
    /// Mueve el cursor.
    Derecha,
    /// Al principio.
    Inicio,
    /// Al final.
    Fin,
    /// Lo que escribe.
    Texto(String),
}

/// Lo que la barra le pide al programa.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hacer {
    /// Nada.
    Nada,
    /// Preguntarle esto al modelo. La barra ya se ha vaciado.
    Preguntar(String),
    /// Devolver el foco al indicador.
    Soltar,
}

/// El cajetin de debajo del indicador.
#[derive(Debug, Default)]
pub struct BarraIa {
    /// Lo que se lleva escrito.
    texto: String,
    /// Donde esta el cursor, **en letras y no en bytes**: la frase se escribe
    /// en castellano y un byte a medias de una «ñ» no es un sitio.
    cursor: usize,
    /// Si las teclas son suyas.
    enfocada: bool,
    /// Si un programa se ha quedado la pantalla entera.
    pantalla_tomada: bool,
}

impl BarraIa {
    /// Una barra vacia, sin el foco.
    pub fn nueva() -> BarraIa {
        BarraIa::default()
    }

    /// Cuantas filas hay que quitarle a la rejilla.
    ///
    /// Una, o ninguna cuando no se ve. Es lo que se le suma a lo que Alacritty
    /// ya reserva.
    pub fn filas(&self) -> usize {
        usize::from(self.se_ve())
    }

    /// Si se ve.
    pub fn se_ve(&self) -> bool {
        !self.pantalla_tomada
    }

    /// Si las teclas son suyas.
    ///
    /// Nunca mientras no se vea: con `vim` delante, el foco se devuelve solo.
    pub fn se_queda_las_teclas(&self) -> bool {
        self.enfocada && self.se_ve()
    }

    /// Lo que se lleva escrito.
    #[allow(
        dead_code,
        reason = "lo leen sus tests, que es donde se mira que el cursor va por letras; quien \
                  pinta usa `linea`, que ya lleva la marca y el recorte"
    )]
    pub fn texto(&self) -> &str {
        &self.texto
    }

    /// Cambia el foco y dice si cambio algo.
    ///
    /// Con la barra escondida no se puede enfocar: las teclas se quedarian en
    /// un cajetin que no esta en la pantalla.
    pub fn alternar_foco(&mut self) -> bool {
        if !self.se_ve() {
            return false;
        }
        self.enfocada = !self.enfocada;
        true
    }

    /// Dice si un programa se ha quedado la pantalla entera (la alternativa).
    ///
    /// Devuelve **si eso cambia el tamaño de la rejilla**, que es lo que obliga
    /// a medir la ventana otra vez: sin eso, la fila se queda quitada (o
    /// puesta) hasta que algo mas mueva la ventana.
    pub fn pantalla_tomada(&mut self, tomada: bool) -> bool {
        if self.pantalla_tomada == tomada {
            return false;
        }
        self.pantalla_tomada = tomada;
        // Lo que se esconde no se queda las teclas: si no, el terminal dejaria
        // de escribir al abrir `vim` con el foco aqui.
        if tomada {
            self.enfocada = false;
        }
        true
    }

    /// Una tecla.
    pub fn tecla(&mut self, tecla: &Tecla) -> Hacer {
        match tecla {
            Tecla::Escape => {
                self.enfocada = false;
                Hacer::Soltar
            },
            Tecla::Entrar => {
                let frase = self.texto.trim().to_string();
                if frase.is_empty() {
                    return Hacer::Nada;
                }
                self.texto.clear();
                self.cursor = 0;
                Hacer::Preguntar(frase)
            },
            Tecla::Retroceso => {
                if self.cursor > 0 {
                    self.cursor -= 1;
                    self.quitar_letra(self.cursor);
                }
                Hacer::Nada
            },
            Tecla::Suprimir => {
                if self.cursor < self.letras() {
                    self.quitar_letra(self.cursor);
                }
                Hacer::Nada
            },
            Tecla::Izquierda => {
                self.cursor = self.cursor.saturating_sub(1);
                Hacer::Nada
            },
            Tecla::Derecha => {
                self.cursor = (self.cursor + 1).min(self.letras());
                Hacer::Nada
            },
            Tecla::Inicio => {
                self.cursor = 0;
                Hacer::Nada
            },
            Tecla::Fin => {
                self.cursor = self.letras();
                Hacer::Nada
            },
            Tecla::Texto(t) => {
                // **Sin bytes de control**: lo que llega de un teclado puede
                // traer un escape, y esto es una frase, no una orden.
                for c in t.chars().filter(|c| !c.is_control()) {
                    let en = self.byte_de(self.cursor);
                    self.texto.insert(en, c);
                    self.cursor += 1;
                }
                Hacer::Nada
            },
        }
    }

    /// Cuantas letras lleva.
    fn letras(&self) -> usize {
        self.texto.chars().count()
    }

    /// El byte por donde empieza esa letra.
    fn byte_de(&self, letra: usize) -> usize {
        self.texto.char_indices().nth(letra).map_or(self.texto.len(), |(i, _)| i)
    }

    /// Quita esa letra.
    fn quitar_letra(&mut self, letra: usize) {
        let en = self.byte_de(letra);
        if en < self.texto.len() {
            self.texto.remove(en);
        }
    }

    /// Lo que se pinta, y por que columna va el cursor.
    ///
    /// Devuelve la linea entera, ya con su marca delante, y la columna del
    /// cursor contada en celdas desde el borde: quien pinta no tiene que saber
    /// cuanto mide la marca.
    ///
    /// `columnas` es el ancho de la ventana. La frase se corta por la IZQUIERDA
    /// cuando no cabe, porque lo que se esta escribiendo es el final.
    pub fn linea(&self, columnas: usize) -> (String, usize) {
        let marca = if self.se_queda_las_teclas() { MARCA_CON_FOCO } else { MARCA };
        let ancho_marca = marca.chars().count();
        // Una ventana mas estrecha que la propia marca: se corta la marca y ya.
        if columnas <= ancho_marca {
            return (marca.chars().take(columnas).collect(), columnas.saturating_sub(1));
        }
        let sitio = columnas - ancho_marca;
        let letras: Vec<char> = self.texto.chars().collect();
        // Una celda del sitio es para el cursor, que puede estar al final.
        let desde = (self.cursor + 1).saturating_sub(sitio);
        let hasta = letras.len().min(desde + sitio);
        let trozo: String = letras[desde..hasta].iter().collect();
        (format!("{marca}{trozo}"), ancho_marca + (self.cursor - desde))
    }
}

/// Lo que va delante de la frase cuando la barra NO tiene el foco.
///
/// Dice lo que hay que pulsar, porque un cajetin vacio al pie de la pantalla no
/// explica solo para que es.
pub const MARCA: &str = " ia (ctrl+may+i) ";

/// Y cuando lo tiene: corto, que ya se esta escribiendo.
pub const MARCA_CON_FOCO: &str = " ia > ";

#[cfg(test)]
mod tests {
    use super::*;

    fn escribe(b: &mut BarraIa, que: &str) {
        b.tecla(&Tecla::Texto(que.to_string()));
    }

    /// Lo que se escribe se queda, y Enter lo manda y deja la barra vacia.
    #[test]
    fn enter_manda_la_frase_y_vacia_la_barra() {
        let mut b = BarraIa::nueva();
        assert!(b.alternar_foco());
        escribe(&mut b, "borra los .tmp");
        assert_eq!(b.texto(), "borra los .tmp");
        assert_eq!(b.tecla(&Tecla::Entrar), Hacer::Preguntar("borra los .tmp".into()));
        assert_eq!(b.texto(), "");
        // Y el foco se queda aqui: lo normal es pedir otra cosa detras.
        assert!(b.se_queda_las_teclas());
        // Enter sobre una barra vacia no pregunta nada.
        assert_eq!(b.tecla(&Tecla::Entrar), Hacer::Nada);
    }

    /// **Mientras no tenga el foco, ninguna tecla es suya.** Es lo que separa
    /// este cajetin de un terminal que no escribe.
    #[test]
    fn sin_foco_las_teclas_son_del_terminal() {
        let mut b = BarraIa::nueva();
        assert!(!b.se_queda_las_teclas());
        assert!(b.alternar_foco());
        assert!(b.se_queda_las_teclas());
        assert_eq!(b.tecla(&Tecla::Escape), Hacer::Soltar);
        assert!(!b.se_queda_las_teclas());
    }

    /// Un programa que se queda la pantalla se lleva la barra, su fila y el
    /// foco; al salir, la barra vuelve y el foco NO, que el terminal es suyo
    /// otra vez.
    #[test]
    fn con_un_programa_a_pantalla_completa_la_barra_devuelve_la_fila_y_el_foco() {
        let mut b = BarraIa::nueva();
        b.alternar_foco();
        assert_eq!(b.filas(), 1);
        assert!(b.pantalla_tomada(true), "el tamaño de la rejilla cambia");
        assert_eq!(b.filas(), 0);
        assert!(!b.se_ve());
        assert!(!b.se_queda_las_teclas());
        // Y con la pantalla tomada no se puede coger el foco.
        assert!(!b.alternar_foco());
        assert!(!b.se_queda_las_teclas());
        // Decir dos veces lo mismo no vuelve a medir la ventana.
        assert!(!b.pantalla_tomada(true));
        assert!(b.pantalla_tomada(false));
        assert_eq!(b.filas(), 1);
        assert!(!b.se_queda_las_teclas());
    }

    /// El cursor se mueve por LETRAS: con acentos, por bytes se partiria una.
    #[test]
    fn el_cursor_va_por_letras_y_no_por_bytes() {
        let mut b = BarraIa::nueva();
        b.alternar_foco();
        escribe(&mut b, "añade");
        b.tecla(&Tecla::Izquierda);
        b.tecla(&Tecla::Izquierda);
        b.tecla(&Tecla::Izquierda);
        escribe(&mut b, "X");
        assert_eq!(b.texto(), "añXade");
        b.tecla(&Tecla::Retroceso);
        assert_eq!(b.texto(), "añade", "el cursor se quedo detras de la X");
        // Y ahora la de antes del cursor es la ñ, que son dos bytes: por bytes
        // se borraria medio caracter y la cadena dejaria de ser UTF-8.
        b.tecla(&Tecla::Retroceso);
        assert_eq!(b.texto(), "aade", "la ñ se borra entera");
        b.tecla(&Tecla::Inicio);
        b.tecla(&Tecla::Suprimir);
        assert_eq!(b.texto(), "ade");
        b.tecla(&Tecla::Fin);
        escribe(&mut b, "!");
        assert_eq!(b.texto(), "ade!");
    }

    /// Un escape que se cuele en lo tecleado no entra en la frase.
    #[test]
    fn los_bytes_de_control_no_entran_en_la_frase() {
        let mut b = BarraIa::nueva();
        b.alternar_foco();
        escribe(&mut b, "ls\x1b[31m\u{7}");
        assert_eq!(b.texto(), "ls[31m");
    }

    /// La linea lleva su marca, y la marca DICE la tecla mientras no haya foco.
    #[test]
    fn la_marca_dice_que_tecla_abre_el_cajetin() {
        let mut b = BarraIa::nueva();
        let (linea, columna) = b.linea(80);
        assert!(linea.starts_with(MARCA), "{linea}");
        assert!(linea.contains("ctrl+may+i"), "{linea}");
        assert_eq!(columna, MARCA.chars().count());
        b.alternar_foco();
        escribe(&mut b, "hola");
        let (linea, columna) = b.linea(80);
        assert_eq!(linea, format!("{MARCA_CON_FOCO}hola"));
        assert_eq!(
            columna,
            MARCA_CON_FOCO.chars().count() + 4,
            "el cursor va detras de lo escrito"
        );
    }

    /// Una frase mas larga que la ventana se corta por la IZQUIERDA: lo que se
    /// esta escribiendo es el final, y el cursor tiene que seguir dentro.
    #[test]
    fn una_frase_mas_larga_que_la_ventana_enseña_el_final() {
        let mut b = BarraIa::nueva();
        b.alternar_foco();
        escribe(&mut b, &"a".repeat(40));
        escribe(&mut b, "Z");
        let columnas = 20;
        let (linea, columna) = b.linea(columnas);
        assert!(linea.chars().count() <= columnas, "{linea:?} no cabe en {columnas}");
        assert!(linea.ends_with('Z'), "{linea:?}");
        assert!(columna < columnas, "el cursor se sale de la ventana: {columna}");
    }

    /// Y una ventana absurdamente estrecha no revienta: ni se sale la linea,
    /// ni se sale el cursor.
    #[test]
    fn una_ventana_mas_estrecha_que_la_marca_no_revienta() {
        let mut b = BarraIa::nueva();
        b.alternar_foco();
        escribe(&mut b, "hola");
        for columnas in
            [0, 1, 5, MARCA_CON_FOCO.chars().count(), MARCA_CON_FOCO.chars().count() + 1]
        {
            let (linea, columna) = b.linea(columnas);
            assert!(linea.chars().count() <= columnas, "{linea:?} no cabe en {columnas}");
            assert!(columna <= columnas, "el cursor se sale: {columna} de {columnas}");
        }
    }
}
