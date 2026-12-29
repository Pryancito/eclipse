//! **LunarAI** — el agente de Eclipse OS: le dices lo que quieres del
//! sistema y lo hace.
//!
//! «pon el tema oscuro», «el teclado en espanol», «baja el volumen a la
//! mitad», «por que va lento». Lo pidio Moebius el 29-dic, despues de Helios:
//! si un modelo en su propia tarjeta puede componer una ventana, tambien puede
//! cambiar los ajustes del escritorio.
//!
//! ## Lo que NO hace, que es lo que lo hace seguro
//!
//! **El modelo no escribe ordenes.** Ni una linea de consola, ni una ruta, ni
//! un nombre de programa inventado. Lo que escribe es un valor de
//! [`catalogo::Accion`], que es un enumerado cerrado, y la orden que eso se
//! vuelve la escribimos nosotros en [`ajustes`]. Quien lo impide no es la
//! instruccion sino **la gramatica**: el esquema que va en `format` se
//! convierte en la gramatica con la que ollama decodifica, asi que el modelo
//! **no puede** escribir nada que la lista no nombre. Es la leccion que
//! Helios aprendio tres veces y esta escrita en
//! [[el-esquema-que-se-le-da-a-ollama-es-una-gramatica]]: lo que el modelo no
//! debe poder hacer, la gramatica tiene que hacerlo imposible.
//!
//! Y lo segundo: **lo que se lee de la maquina son datos**. La foto de /proc
//! de «por que va lento» se explica en **otra pasada, con una gramatica que no
//! tiene acciones** ([`lentitud`]), asi que un proceso con un nombre
//! malintencionado no tiene por donde disparar un cambio.
//!
//! ## Los tres niveles, que los eligio el
//!
//! - **Lo hace**: tema (y con el, el fondo), idioma, teclado, zona horaria,
//!   volumen, silencio, abrir un programa, mirar por que va lento. Siempre
//!   diciendo que ha entendido y que ha cambiado, y con **deshacer** detras
//!   ([`deshacer`]).
//! - **Pregunta antes**: apagar y reiniciar.
//! - **No lo toca**: el nucleo, el arranque, las particiones y las
//!   contrasenas. En un programa eso se dice no teniendo la accion: no estan
//!   en el catalogo, asi que no hay nada que elegir.
//!
//! ## Como se reparte
//!
//! - [`catalogo`] — la lista cerrada y sus niveles. Todo cuelga de aqui.
//! - [`esquema`] — la gramatica que se le da a ollama.
//! - [`instruccion`] — lo que se le dice, **de las mismas tablas**.
//! - [`modelo`] — la peticion y la respuesta, sobre el cliente de Helios.
//! - [`ajustes`] — en que orden se convierte cada accion, y que habia antes.
//! - [`programas`] — los `.desktop` que hay, que son los valores de `abre`.
//! - [`deshacer`] — el diario de lo que habia antes.
//! - [`lentitud`] — la foto de la maquina y la pasada que la explica.
//!
//! ## Con Helios
//!
//! **El mismo ollama y el mismo `gemma4`**, cargado una sola vez en la
//! tarjeta. LunarAI no tiene servidor propio: Helios tiene el suyo porque una
//! escena se compone en segundos y se cachea, mientras que una orden es corta
//! y no se cachea nunca — **lo ultimo que se quiere es que «pon el tema
//! tecno» salga de una cache y no cambie nada**.
//!
//! ## Como se prueba
//!
//! Como Helios: a mano, sin reconstruir el rootfs ni la imagen.
//!
//! ```text
//! cd tools/lunarai
//! cargo build --release --target x86_64-unknown-linux-musl
//! ./target/x86_64-unknown-linux-musl/release/lunarai "pon el tema tecno"
//! ```
//!
//! `--dilo` ensena lo que haria sin hacerlo, `--deshaz` vuelve atras el ultimo
//! cambio y `--que-puedes` lista el catalogo con su nivel.

pub mod ajustes;
pub mod catalogo;
pub mod deshacer;
pub mod esquema;
pub mod fondos;
pub mod instruccion;
pub mod lentitud;
pub mod modelo;
pub mod programas;

/// El idioma de la sesion, que decide en que lengua se contesta.
///
/// La misma fuente que el resto del escritorio: `/etc/eclipse/locale` por
/// debajo de `LANG`, que es lo que `eclipse-locale` escribe.
pub fn lang() -> eclipse_i18n::Lang {
    eclipse_i18n::Lang::current()
}
