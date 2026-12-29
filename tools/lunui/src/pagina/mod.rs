//! **La interfaz como datos**: paginas escritas en un fichero XAML, que LunUI
//! lee mientras el programa esta abierto y rehace cuando el fichero cambia.
//!
//! - [`datos`]: lo que leen sus `{Binding ...}`.
//! - [`viva`]: la pagina leida de un fichero, que se rehace al guardarlo.
//! - [`controles`]: `Pagina`, `Tabla`, `Columna`, `Detalle`, `Pie`, `Cuenta`, `Boton`.

pub mod controles;
pub mod datos;
pub mod viva;

pub use controles::{registrar, Boton, Columna, Cuenta, Detalle, Pagina, Pie, Tabla, XMLNS};
pub use datos::{AccesoADatos, Datos, Lista, Valor};
pub use viva::{leer, PaginaViva};
