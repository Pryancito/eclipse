//! Un solo uso: escupir la instruccion de explicar con un bloque de verdad
//! dentro, para medirla contra gemma4 sin gastar el terminal entero.
use lunarterm::bloques::Registro;
use lunarterm::ia::{instruccion, Pregunta};
use lunarterm::marcas::Marca;

fn main() {
    let mut r = Registro::nuevo();
    r.marca(Marca::Indicador, Some(0), Some(0));
    r.marca(Marca::Orden, Some(0), Some(0));
    r.empujar_datos(b"cargo buil\r\n");
    r.marca(Marca::Salida, Some(1), Some(1));
    r.empujar_datos(b"error: no such command: `buil`\r\n\tDid you mean `build`?\r\n");
    r.marca(Marca::Fin(Some(101)), Some(3), Some(40));
    print!(
        "{}",
        instruccion(Pregunta::Explicar, Some(&r.bloques()[0]), "")
    );
}
