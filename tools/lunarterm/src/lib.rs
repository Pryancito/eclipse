//! **LunarTerm**: el terminal principal de Eclipse.
//!
//! La idea es la de [Wave](https://github.com/wavetermdev/waveterm), que es de
//! donde salio el encargo, pero sin Electron: aqui no cabe un navegador entero
//! por programa, y el ultimo que lo intento (claude-desktop) se muere
//! desmontando la tarjeta. Asi que el motor es
//! [`alacritty_terminal`](https://crates.io/crates/alacritty_terminal)
//! (Apache-2.0, Rust), el dibujo sera **LunUI** y la IA sera **LunarAI** sobre
//! el `gemma4` de la 2060.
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
//! | [`interprete`] | lo que hay que meterle a bash para que emita las marcas |
//! | [`vista`] | que filas se pintan y cual es un bloque plegado |
//! | [`ia`] | gemma4: explica un error o PROPONE una orden, que no se ejecuta sola |
//!
//! Lo que **no** hay todavia: ventana, letras, colores, paneles y la IA. Van en
//! sus tandas, y las dos primeras dependen de que LunUI sepa abrir una ventana
//! normal (`xdg-shell`), que hoy no sabe.
//!
//! ## Como se prueba esto donde no hay escritorio
//!
//! Los tres modulos de logica no necesitan terminal: se les dan bytes y se les
//! pregunta. El motor si abre una pty de verdad, que en este contenedor
//! funciona, y la pantalla se lee como texto con [`motor::Motor::texto`].
//! El binario `lunarterm` sin ventana ([`main`](../src/main.rs)) corre una orden
//! y escupe sus bloques, que es la unica demostracion que se puede enseñar hoy.

pub mod bloques;
pub mod ia;
pub mod interprete;
pub mod marcas;
pub mod motor;
pub mod vista;

pub use bloques::{Bloque, Fase, Registro};
pub use ia::{Pregunta, Propuesta, Respuesta};
pub use marcas::{Escaner, Marca};
pub use motor::{Ajustes, Motor, Tamano};
pub use vista::{Fila, Resumen, Vista};
