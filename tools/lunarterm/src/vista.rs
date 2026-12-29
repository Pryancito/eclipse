//! Los **bloques plegables**: que filas se pintan y cual se sustituye por una
//! linea de resumen.
//!
//! Es la otra mitad de la idea de Wave. Una orden que escupio cuatrocientas
//! lineas y salio bien no tiene por que seguir ocupando la pantalla: se pliega y
//! queda una linea que dice que orden fue, como acabo y cuanto se oculto. Y al
//! reves, lo que fallo se queda abierto, que es lo que se quiere mirar.
//!
//! Aqui no se dibuja nada. Esto decide **que** hay que pintar y en que orden;
//! con que letras y colores es cosa de LunUI. Por eso se puede probar entero en
//! un contenedor sin escritorio, que es donde estamos.
//!
//! ## El indice de un bloque es absoluto
//!
//! El registro tira los bloques mas viejos cuando pasa de su tope, asi que la
//! posicion dentro de la lista **cambia sola**. Si lo plegado se apuntara por
//! posicion, tirar un bloque viejo plegaria otro que nadie toco. Lo que se
//! apunta es el indice absoluto, contando los que ya se fueron, que es lo que
//! devuelve [`Registro::indice_absoluto`](crate::bloques::Registro::indice_absoluto).

use std::collections::BTreeSet;

use crate::bloques::{Fase, Registro};

/// Lo que ocupa una fila de la pantalla.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fila {
    /// Esa fila de la rejilla, tal como esta.
    Rejilla(usize),
    /// Un bloque plegado, en una linea.
    Resumen(Resumen),
}

/// La linea que sustituye a un bloque plegado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resumen {
    /// El indice absoluto del bloque, el mismo con el que se pliega.
    pub bloque: usize,
    /// La orden, para saber que se plego.
    pub orden: String,
    /// Su codigo de salida, si lo hubo.
    pub codigo: Option<i32>,
    /// Cuantas filas de la rejilla se estan ocultando.
    pub ocultas: usize,
    /// Lo que tardo, si se midio.
    pub duracion_ms: Option<u64>,
}

impl Resumen {
    /// La linea en texto, para el modo sin ventana y para los tests.
    ///
    /// Quien pinte con LunUI no tiene por que usarla: tiene los campos sueltos y
    /// puede poner la orden de un color y el codigo de otro.
    pub fn linea(&self) -> String {
        let estado = match self.codigo {
            Some(0) => "ok".to_string(),
            Some(c) => format!("FALLO {c}"),
            None => "sin codigo".to_string(),
        };
        let mut s = format!("▸ {} · {estado} · {} lineas", self.orden, self.ocultas);
        if let Some(ms) = self.duracion_ms {
            s.push_str(&format!(" · {ms} ms"));
        }
        s
    }
}

/// Que bloques estan plegados.
#[derive(Debug, Default, Clone)]
pub struct Vista {
    /// Indices **absolutos** de los bloques plegados.
    plegados: BTreeSet<usize>,
}

impl Vista {
    /// Una vista con todo desplegado.
    pub fn nueva() -> Self {
        Self::default()
    }

    /// Pliega un bloque.
    pub fn plegar(&mut self, bloque: usize) {
        self.plegados.insert(bloque);
    }

    /// Lo despliega.
    pub fn desplegar(&mut self, bloque: usize) {
        self.plegados.remove(&bloque);
    }

    /// Lo pliega si estaba desplegado y al reves. Devuelve si quedo plegado.
    pub fn alternar(&mut self, bloque: usize) -> bool {
        if self.plegados.contains(&bloque) {
            self.plegados.remove(&bloque);
            false
        } else {
            self.plegados.insert(bloque);
            true
        }
    }

    /// Si ese bloque esta plegado.
    pub fn plegado(&self, bloque: usize) -> bool {
        self.plegados.contains(&bloque)
    }

    /// Cuantos hay plegados.
    pub fn cuantos_plegados(&self) -> usize {
        self.plegados.len()
    }

    /// Pliega todo lo que acabo bien y deja abierto lo que fallo.
    ///
    /// Es la vista que se quiere cuando algo salio mal en una tanda larga: de un
    /// vistazo queda en pantalla lo unico que hay que mirar.
    pub fn plegar_los_que_fueron_bien(&mut self, registro: &Registro) {
        for (pos, b) in registro.bloques().iter().enumerate() {
            if b.fase == Fase::Terminado && !b.fallo() && b.codigo.is_some() {
                self.plegados.insert(registro.indice_absoluto(pos));
            }
        }
    }

    /// Despliega todo.
    pub fn desplegar_todo(&mut self) {
        self.plegados.clear();
    }

    /// Olvida los bloques que ya no estan en el registro.
    ///
    /// Sin esto, una sesion larga va dejando indices de bloques tirados dentro
    /// del conjunto para siempre.
    pub fn olvidar_los_tirados(&mut self, registro: &Registro) {
        let primero = registro.indice_absoluto(0);
        self.plegados.retain(|&i| i >= primero);
    }

    /// Que se pinta, de arriba abajo, para una rejilla de `total_filas` filas
    /// contadas desde el principio de la historia.
    ///
    /// `desde` es la primera fila absoluta que se ve (el desplazamiento de la
    /// pantalla); `total_filas` la ultima mas una.
    pub fn filas(&self, registro: &Registro, desde: usize, total_filas: usize) -> Vec<Fila> {
        // Los tramos que tapa cada bloque plegado, ya resueltos a filas.
        let mut tapados: Vec<(usize, usize, Resumen)> = Vec::new();
        for (pos, b) in registro.bloques().iter().enumerate() {
            let absoluto = registro.indice_absoluto(pos);
            if !self.plegados.contains(&absoluto) {
                continue;
            }
            // El bloque abierto NO se pliega aunque se pida: taparia lo que se
            // esta tecleando ahora mismo, y el cursor se quedaria debajo de un
            // resumen.
            if b.fase != Fase::Terminado {
                continue;
            }
            let (Some(a), Some(z)) = (b.fila_inicio, b.fila_fin) else {
                // Sin ancla no hay nada que tapar: pasa con los bloques de una
                // sesion sin marcas.
                continue;
            };
            if z < a {
                continue;
            }
            tapados.push((
                a,
                z,
                Resumen {
                    bloque: absoluto,
                    orden: b.orden.clone(),
                    codigo: b.codigo,
                    ocultas: z - a + 1,
                    duracion_ms: b.duracion_ms,
                },
            ));
        }
        tapados.sort_by_key(|(a, _, _)| *a);

        let mut filas = Vec::new();
        let mut f = desde;
        while f < total_filas {
            // El primer tramo que empieza en esta fila o que la contiene. Dos
            // bloques no deberian solaparse, pero si el interprete manda marcas
            // raras pueden: gana el que empieza antes, y el otro se pierde, que
            // es mejor que pintar la fila dos veces.
            match tapados.iter().find(|(a, z, _)| f >= *a && f <= *z) {
                Some((_, z, resumen)) => {
                    filas.push(Fila::Resumen(resumen.clone()));
                    f = z + 1;
                }
                None => {
                    filas.push(Fila::Rejilla(f));
                    f += 1;
                }
            }
        }
        filas
    }
}

/// El bloque que se pliega al pulsar en esta fila de la rejilla, si hay alguno.
///
/// Solo la **primera fila** de un bloque terminado: es la de la orden, que es
/// donde uno pulsa para plegar lo que salio de ella, y es ademas la unica que
/// sigue viendose cuando el bloque esta plegado. Las filas de la salida no
/// valen: al plegar desaparecen, asi que pulsar ahi seria pulsar algo que se va
/// de debajo del raton.
///
/// Un bloque sin terminar no se pliega, por lo mismo que en [`Vista::filas`]:
/// taparia lo que se esta tecleando y dejaria el cursor debajo de un resumen.
pub fn plegable_en_fila(registro: &Registro, fila: usize) -> Option<usize> {
    registro
        .bloques()
        .iter()
        .enumerate()
        .find(|(_, b)| {
            b.fase == Fase::Terminado
                && b.fila_inicio == Some(fila)
                && b.fila_fin.is_some_and(|z| z >= fila)
        })
        .map(|(pos, _)| registro.indice_absoluto(pos))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::marcas::Marca;

    /// Tres ordenes seguidas, cada una con sus filas, la segunda fallando.
    ///
    /// Filas: la 0 es el indicador y la orden de la primera, 1-2 su salida; la 3
    /// la segunda orden, 4 su salida; la 5 la tercera, 6-8 su salida.
    fn tres_ordenes() -> Registro {
        let mut r = Registro::nuevo();
        let mut fila = 0usize;
        for (orden, lineas, codigo) in [("ls", 2usize, 0i32), ("cat falta", 1, 1), ("find /", 3, 0)]
        {
            r.marca(Marca::Indicador, Some(fila), Some(fila as u64));
            r.empujar_datos(b"$ ");
            r.marca(Marca::Orden, Some(fila), Some(fila as u64));
            r.empujar_datos(format!("{orden}\r\n").as_bytes());
            r.marca(Marca::Salida, Some(fila), Some(fila as u64));
            for n in 0..lineas {
                r.empujar_datos(format!("linea{n}\r\n").as_bytes());
            }
            fila += lineas;
            r.marca(Marca::Fin(Some(codigo)), Some(fila), Some(fila as u64 + 10));
            fila += 1;
        }
        r
    }

    #[test]
    fn sin_plegar_nada_se_pintan_todas_las_filas() {
        let r = tres_ordenes();
        let v = Vista::nueva();
        let filas = v.filas(&r, 0, 9);
        assert_eq!(filas.len(), 9);
        assert_eq!(filas[0], Fila::Rejilla(0));
        assert_eq!(filas[8], Fila::Rejilla(8));
    }

    #[test]
    fn un_bloque_plegado_deja_una_linea_en_su_sitio() {
        let r = tres_ordenes();
        let mut v = Vista::nueva();
        v.plegar(0);
        let filas = v.filas(&r, 0, 9);
        // El primer bloque ocupaba las filas 0 a 2: tres filas por una.
        assert_eq!(filas.len(), 7);
        match &filas[0] {
            Fila::Resumen(res) => {
                assert_eq!(res.orden, "ls");
                assert_eq!(res.ocultas, 3);
                assert_eq!(res.codigo, Some(0));
                assert_eq!(res.bloque, 0);
            }
            otro => panic!("la primera fila tenia que ser el resumen, y fue {otro:?}"),
        }
        assert_eq!(
            filas[1],
            Fila::Rejilla(3),
            "detras del resumen sigue la fila 3"
        );
    }

    #[test]
    fn la_linea_del_resumen_dice_lo_que_hay_que_saber() {
        let res = Resumen {
            bloque: 2,
            orden: "cargo test".into(),
            codigo: Some(101),
            ocultas: 420,
            duracion_ms: Some(1234),
        };
        assert_eq!(
            res.linea(),
            "▸ cargo test · FALLO 101 · 420 lineas · 1234 ms"
        );
    }

    #[test]
    fn plegar_lo_que_fue_bien_deja_a_la_vista_lo_que_fallo() {
        let r = tres_ordenes();
        let mut v = Vista::nueva();
        v.plegar_los_que_fueron_bien(&r);
        let filas = v.filas(&r, 0, 9);
        // Quedan: resumen del 0, las filas 3 y 4 (el que fallo) y el resumen del 2.
        assert_eq!(filas.len(), 4);
        assert!(matches!(&filas[0], Fila::Resumen(res) if res.orden == "ls"));
        assert_eq!(filas[1], Fila::Rejilla(3));
        assert_eq!(filas[2], Fila::Rejilla(4));
        assert!(matches!(&filas[3], Fila::Resumen(res) if res.orden == "find /"));
    }

    #[test]
    fn el_bloque_abierto_no_se_pliega_aunque_se_pida() {
        let mut r = tres_ordenes();
        r.marca(Marca::Indicador, Some(9), Some(99));
        r.marca(Marca::Orden, Some(9), Some(99));
        r.empujar_datos(b"sleep 9");
        r.marca(Marca::Salida, Some(9), Some(99));
        let abierto = r.indice_absoluto(r.bloques().len() - 1);
        let mut v = Vista::nueva();
        v.plegar(abierto);
        let filas = v.filas(&r, 9, 10);
        assert_eq!(
            filas,
            vec![Fila::Rejilla(9)],
            "lo que corre ahora no se tapa"
        );
    }

    #[test]
    fn alternar_pliega_y_despliega() {
        let mut v = Vista::nueva();
        assert!(v.alternar(3));
        assert!(v.plegado(3));
        assert!(!v.alternar(3));
        assert!(!v.plegado(3));
    }

    #[test]
    fn el_indice_plegado_no_se_mueve_al_tirar_los_viejos() {
        // El tope tira los mas antiguos: si lo plegado se apuntara por posicion,
        // al tirar el primero se plegaria el que ocupa su hueco.
        let mut r = Registro::con_tope(3);
        for n in 0..3 {
            r.marca(Marca::Indicador, Some(n), Some(n as u64));
            r.marca(Marca::Orden, Some(n), Some(n as u64));
            r.empujar_datos(format!("orden{n}\r\n").as_bytes());
            r.marca(Marca::Salida, Some(n), Some(n as u64));
            r.marca(Marca::Fin(Some(0)), Some(n), Some(n as u64));
        }
        let mut v = Vista::nueva();
        v.plegar(r.indice_absoluto(2)); // el tercero
        assert!(v.plegado(2));

        // Dos ordenes mas: el tope tira los dos primeros.
        for n in 3..5 {
            r.marca(Marca::Indicador, Some(n), Some(n as u64));
            r.marca(Marca::Orden, Some(n), Some(n as u64));
            r.empujar_datos(format!("orden{n}\r\n").as_bytes());
            r.marca(Marca::Salida, Some(n), Some(n as u64));
            r.marca(Marca::Fin(Some(0)), Some(n), Some(n as u64));
        }
        let pos = r
            .bloques()
            .iter()
            .position(|b| b.orden == "orden2")
            .expect("sigue ahi");
        assert_eq!(r.indice_absoluto(pos), 2, "el indice absoluto no se mueve");
        assert!(
            v.plegado(r.indice_absoluto(pos)),
            "sigue plegado el mismo bloque"
        );
    }

    #[test]
    fn olvidar_los_tirados_no_deja_basura() {
        let mut r = Registro::con_tope(1);
        for n in 0..5 {
            r.marca(Marca::Indicador, Some(n), Some(n as u64));
            r.marca(Marca::Orden, Some(n), Some(n as u64));
            r.empujar_datos(b"x\r\n");
            r.marca(Marca::Salida, Some(n), Some(n as u64));
            r.marca(Marca::Fin(Some(0)), Some(n), Some(n as u64));
        }
        let mut v = Vista::nueva();
        for i in 0..5 {
            v.plegar(i);
        }
        v.olvidar_los_tirados(&r);
        assert_eq!(v.cuantos_plegados(), r.bloques().len());
    }

    #[test]
    fn un_bloque_sin_ancla_no_tapa_nada() {
        // Una sesion sin marcas no tiene filas apuntadas: plegar no puede
        // esconder la pantalla entera.
        let mut r = Registro::nuevo();
        r.empujar_datos(b"salida suelta\r\n");
        let mut v = Vista::nueva();
        v.plegar(0);
        assert_eq!(
            v.filas(&r, 0, 3),
            vec![Fila::Rejilla(0), Fila::Rejilla(1), Fila::Rejilla(2)]
        );
    }

    #[test]
    fn se_pliega_tambien_viendo_solo_el_final_de_la_historia() {
        let r = tres_ordenes();
        let mut v = Vista::nueva();
        v.plegar(2);
        // La pantalla empieza en la fila 5: el tercer bloque (5-8) cabe entero.
        let filas = v.filas(&r, 5, 9);
        assert_eq!(filas.len(), 1);
        assert!(matches!(&filas[0], Fila::Resumen(res) if res.ocultas == 4));
    }

    #[test]
    fn una_fila_no_se_pinta_dos_veces_aunque_dos_bloques_se_solapen() {
        let r = tres_ordenes();
        let mut v = Vista::nueva();
        v.plegar(0);
        v.plegar(1);
        v.plegar(2);
        let filas = v.filas(&r, 0, 9);
        assert_eq!(filas.len(), 3, "tres bloques plegados, tres lineas");
        let mut ocultas = 0;
        for f in &filas {
            match f {
                Fila::Resumen(r) => ocultas += r.ocultas,
                Fila::Rejilla(_) => panic!("no tenia que quedar ninguna fila suelta"),
            }
        }
        assert_eq!(
            ocultas, 9,
            "entre los tres tapan las nueve filas, ni una mas"
        );
    }

    #[test]
    fn se_pliega_pulsando_en_la_fila_de_la_orden_y_no_en_su_salida() {
        let r = tres_ordenes();
        // La fila 3 es la orden del segundo bloque; la 4 es su salida.
        assert_eq!(plegable_en_fila(&r, 3), Some(1), "la fila de la orden");
        assert_eq!(
            plegable_en_fila(&r, 4),
            None,
            "pulsar en la salida seria pulsar algo que se va de debajo del raton"
        );
        assert_eq!(plegable_en_fila(&r, 0), Some(0));
        assert_eq!(plegable_en_fila(&r, 99), None);
    }

    #[test]
    fn el_bloque_sin_terminar_no_se_pliega_al_pulsar() {
        let mut r = Registro::nuevo();
        r.marca(Marca::Indicador, Some(0), Some(0));
        r.marca(Marca::Orden, Some(0), Some(0));
        r.empujar_datos(b"sleep 100\r\n");
        r.marca(Marca::Salida, Some(0), Some(0));
        assert_eq!(
            plegable_en_fila(&r, 0),
            None,
            "taparia lo que se esta tecleando"
        );
    }
}
