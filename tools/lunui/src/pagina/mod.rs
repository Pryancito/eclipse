//! **La interfaz como datos**: paginas escritas en un fichero XAML, que LunUI
//! lee mientras el programa esta abierto y rehace cuando el fichero cambia.
//!
//! - [`datos`]: lo que leen sus `{Binding ...}`.
//! - [`viva`]: la pagina leida de un fichero, que se rehace al guardarlo.
//! - [`controles`]: `Pagina`, `Tabla`, `Columna`, `Detalle`, `Pie`, `Cuenta`, `Boton`.
//! - [`ajustes`]: los de editar: `Interruptor`, `Desplegable`, `Opciones`,
//!   `Deslizador`, `Interruptores`, `Seccion`, `Campo` y `Fichas`.
//! - [`identidad`]: `Cabecera` (un QR y sus `Dato` al lado) y `Botones` (una
//!   fila de botones dentro de la pagina).

pub mod ajustes;
pub mod controles;
pub mod datos;
pub mod identidad;
pub mod viva;

pub use ajustes::{
    Campo, Deslizador, Desplegable, Fichas, Interruptor, Interruptores, Llave, Opciones, Riel,
    Seccion,
};
pub use controles::{registrar, Boton, Columna, Cuenta, Detalle, Pagina, Pie, Tabla, XMLNS};
pub use datos::{AccesoADatos, Datos, Lista, Valor};
pub use identidad::{Botones, Cabecera, Dato};
pub use viva::{leer, PaginaViva};
