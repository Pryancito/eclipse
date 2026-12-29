//! **LunarTerm**: el terminal principal de Eclipse.
//!
//! La idea es la de [Wave](https://github.com/wavetermdev/waveterm), que es de
//! donde salio el encargo, pero sin Electron: aqui no cabe un navegador entero
//! por programa, y el ultimo que lo intento (claude-desktop) se muere
//! desmontando la tarjeta. Asi que el motor es
//! [`alacritty_terminal`](https://crates.io/crates/alacritty_terminal)
//! (Apache-2.0, Rust), el dibujo es **LunUI** y la IA es el `gemma4` de la
//! 2060, el mismo que hablan Helios y LunarAI.
//!
//! `foot` se queda de secundario y de respaldo: LunarTerm no se pone de
//! terminal por defecto hasta que Moebius lo haya probado en su maquina.
//!
//! ## Las piezas
//!
//! | modulo | que hace |
//! |---|---|
//! | [`marcas`] | separa las marcas OSC 133 del rio de la pty |
//! | [`bloques`] | la lista de ordenes, cada una con su salida y su codigo |
//! | [`motor`] | la rejilla de `alacritty_terminal` y la pty |
//! | [`medida`] | de lo que mide la ventana a filas y columnas |
//! | [`interprete`] | lo que hay que meterle a bash para que emita las marcas |
//! | [`vista`] | que filas se pintan y cual es un bloque plegado |
//! | [`ia`] | gemma4: explica un error o PROPONE una orden, que no se ejecuta sola |
//! | [`teclado`] | de una tecla a los bytes que van por la pty |
//! | [`ventana`] | el terminal en su ventana de LunUI, con su bucle |
//!
//! Lo que **no** hay todavia: los colores de la salida (pintar la rejilla celda
//! a celda, no una linea de texto), los paneles de al lado y el cajetin de la
//! IA dentro de la ventana. Van en sus tandas.
//!
//! ## Como se prueba esto donde no hay escritorio
//!
//! Los tres modulos de logica no necesitan terminal: se les dan bytes y se les
//! pregunta. El motor si abre una pty de verdad, que en este contenedor
//! funciona, y la pantalla se lee como texto con [`motor::Motor::texto`].
//! El binario corre de las dos formas: `lunarterm --orden "..."` escupe los
//! bloques en la consola, que es lo que se puede mirar en un contenedor sin
//! escritorio, y `lunarterm --ventana` abre el terminal de verdad. **Y la
//! ventana tambien se prueba aqui**: `tests/terminal_en_sway.rs` levanta sway
//! sin pantalla, teclea con un teclado virtual y mira lo que la ventana
//! enseña.

pub mod bloques;
pub mod cajetin;
pub mod ia;
pub mod interprete;
pub mod marcas;
pub mod medida;
pub mod motor;
pub mod pintura;
pub mod teclado;
pub mod ventana;
pub mod vista;

pub use bloques::{Bloque, Fase, Registro};
pub use ia::{Pregunta, Propuesta, Respuesta};
pub use marcas::{Escaner, Marca};
pub use motor::{Ajustes, Motor, Tamano};
pub use vista::{Fila, Resumen, Vista};
