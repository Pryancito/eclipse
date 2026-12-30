//! **Que fila de la pantalla es la cabecera de un bloque, y de que color.**
//!
//! Es la mitad **pura** de pintar los bloques: aqui no hay OpenGL ni rejilla,
//! solo cuentas. Lo que entra son los bloques que apunto
//! [`crate::bloques::Registro`] (cada uno con su fila ABSOLUTA, contada desde
//! el principio de la historia) y que trozo de esa historia se esta viendo; lo
//! que sale es, para cada fila de la pantalla, si es cabecera y con que fondo.
//!
//! **Por que absoluto y no la fila de la pantalla**: la pantalla se desplaza.
//! Un bloque tiene que seguir señalando a su sitio cuando sale media hora de
//! salida por encima, asi que el ancla se apunta contando la historia y se
//! traduce a fila de pantalla en cada fotograma, que es lo que hace esto.
//!
//! La cabecera es **la fila del indicador con la orden tecleada**, la misma que
//! en `tools/lunarterm`: ir sobre la placa del tema es lo que hace que una
//! pantalla de salida se lea como una lista de ordenes y no como un chorro.

use crate::bloques::Bloque;
use crate::display::color::Rgb;
use crate::eclipse::de;

/// El fondo de la cabecera de un bloque.
///
/// La PLACA del tema, la misma sobre la que van los paneles del escritorio: se
/// despega del fondo de la ventana sin tapar el texto.
pub fn fondo() -> Rgb {
    de(crate::eclipse::paleta().placa)
}

/// La barra de la izquierda de un bloque que fallo.
///
/// **Solo la primera columna**, no el fondo entero: teñir de rojo la fila de
/// una orden que fallo la vuelve lo mas llamativo de la pantalla, cuando lo que
/// hay que leer es la salida. Un bloque que fallo se busca con el rabillo del
/// ojo, y para eso basta una marca en el margen.
pub fn barra_de_fallo() -> Rgb {
    de(crate::eclipse::paleta().peligro)
}

/// Lo que hay que pintar en una fila de la pantalla.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Franja {
    /// El fondo de toda la fila.
    pub fondo: Rgb,
    /// El color de la primera columna, cuando lleva barra.
    pub barra: Option<Rgb>,
}

/// Para cada fila de la pantalla, su franja si es cabecera de un bloque.
///
/// `primera` es la fila absoluta que se esta viendo arriba del todo y `filas`
/// cuantas caben. Una fila que no es cabecera de nada sale `None`, que es el
/// caso de casi todas: lo normal es que una pantalla tenga una o dos.
///
/// Un bloque sin anclar (sin `fila_inicio`, porque su marca no llego) no pinta
/// nada: **no hay fila que sea la suya**, y pintar la que mas se le parezca
/// seria señalar a la orden de al lado.
pub fn franjas(bloques: &[Bloque], primera: usize, filas: usize) -> Vec<Option<Franja>> {
    let mut franjas = vec![None; filas];
    for bloque in bloques {
        let Some(fila) = bloque.fila_inicio else {
            continue;
        };
        // Lo de encima de la pantalla se resta a secas, asi que hay que
        // comprobar ANTES de restar: con `usize`, `primera` mayor que la fila
        // daria la vuelta y pintaria una franja al final de la pantalla.
        let Some(en_pantalla) = fila.checked_sub(primera) else {
            continue;
        };
        if en_pantalla >= filas {
            continue;
        }
        let barra = bloque.fallo().then_some(barra_de_fallo());
        franjas[en_pantalla] = Some(Franja { fondo: fondo(), barra });
    }
    franjas
}

/// La primera fila absoluta que se esta viendo.
///
/// `total` son todas las filas que tiene la rejilla (historia mas pantalla) y
/// `desplazamiento` cuantas se ha subido el que mira. Con el desplazamiento a
/// cero, la primera que se ve es justo donde acaba la historia.
pub fn primera_fila(total: usize, filas: usize, desplazamiento: usize) -> usize {
    total.saturating_sub(filas).saturating_sub(desplazamiento)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bloques::Registro;
    use crate::marcas::Marca;

    /// Un registro con una orden apuntada en la fila que se diga.
    fn bloque_en(fila: usize, codigo: i32) -> Bloque {
        let mut registro = Registro::nuevo();
        registro.marca(Marca::Indicador, Some(fila), None);
        registro.marca(Marca::Orden, Some(fila), None);
        registro.empujar_datos(b"echo hola");
        registro.marca(Marca::Salida, Some(fila + 1), None);
        registro.marca(Marca::Fin(Some(codigo)), Some(fila + 2), None);
        registro.bloques()[0].clone()
    }

    #[test]
    fn la_cabecera_cae_en_la_fila_del_indicador() {
        let franjas = franjas(&[bloque_en(3, 0)], 0, 10);
        assert_eq!(franjas[3], Some(Franja { fondo: fondo(), barra: None }));
        assert!(franjas.iter().filter(|f| f.is_some()).count() == 1, "solo una fila");
    }

    #[test]
    fn con_la_pantalla_desplazada_la_fila_se_corre() {
        // La misma fila absoluta, con la historia por encima: lo que cambia es
        // donde cae en la pantalla, no donde esta el bloque.
        let bloque = bloque_en(100, 0);
        let arriba = franjas(std::slice::from_ref(&bloque), 98, 10);
        assert_eq!(arriba[2].map(|f| f.fondo), Some(fondo()));
        let abajo = franjas(std::slice::from_ref(&bloque), 95, 10);
        assert_eq!(abajo[5].map(|f| f.fondo), Some(fondo()));
    }

    #[test]
    fn lo_que_ya_no_se_ve_no_pinta_nada() {
        // Por encima de la pantalla: la resta daria la vuelta con `usize` y
        // pintaria una franja donde no hay bloque.
        let encima = franjas(&[bloque_en(2, 0)], 50, 10);
        assert!(encima.iter().all(Option::is_none), "nada se pinta: {encima:?}");
        // Y por debajo.
        let debajo = franjas(&[bloque_en(80, 0)], 50, 10);
        assert!(debajo.iter().all(Option::is_none), "nada se pinta: {debajo:?}");
    }

    #[test]
    fn el_que_fallo_lleva_barra_y_el_que_no_no() {
        let con_fallo = franjas(&[bloque_en(1, 2)], 0, 5);
        assert_eq!(con_fallo[1].and_then(|f| f.barra), Some(barra_de_fallo()));
        let sin_fallo = franjas(&[bloque_en(1, 0)], 0, 5);
        assert_eq!(sin_fallo[1].and_then(|f| f.barra), None);
    }

    #[test]
    fn un_bloque_sin_anclar_no_pinta_nada() {
        let mut suelto = bloque_en(1, 0);
        suelto.fila_inicio = None;
        assert!(franjas(&[suelto], 0, 5).iter().all(Option::is_none));
    }

    #[test]
    fn varios_bloques_son_varias_cabeceras() {
        let unos = [bloque_en(0, 0), bloque_en(4, 1), bloque_en(7, 0)];
        let franjas = franjas(&unos, 0, 10);
        assert_eq!(franjas.iter().filter(|f| f.is_some()).count(), 3);
        assert_eq!(franjas[4].and_then(|f| f.barra), Some(barra_de_fallo()));
    }

    #[test]
    fn la_primera_fila_sale_de_la_historia_y_del_desplazamiento() {
        // 100 filas en total con 30 de pantalla: la historia son 70, asi que
        // sin desplazar se ve de la 70 a la 99.
        assert_eq!(primera_fila(100, 30, 0), 70);
        assert_eq!(primera_fila(100, 30, 10), 60);
        // Y una rejilla mas corta que la pantalla (recien abierta) no da la
        // vuelta: se ve desde el principio.
        assert_eq!(primera_fila(5, 30, 0), 0);
        assert_eq!(primera_fila(5, 30, 99), 0);
    }
}
