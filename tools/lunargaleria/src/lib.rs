//! **La galeria de LunUI**, como libreria: el programa (`main.rs`) y las
//! pruebas dentro de sway (`tests/`) montan la misma ventana.

pub mod color;
pub mod ficha;
pub mod muestra;
pub mod textos;
pub mod vista;

/// La aplicacion de LunUI de la galeria, vestida con el tema elegido.
pub mod aplicacion {
    use lunui::base::{ferro_class, ferro_impl_classes, instantiate, FerroObjectImpl, Ref};
    use lunui::controls::{Application, ApplicationImpl, NewApplication};
    use lunui::sistema::{ConstructorDeLunUI, Opciones};
    use lunui::tema::Paleta;
    use std::sync::OnceLock;

    /// El tema se decide antes de crear la aplicacion, y es uno por proceso:
    /// cambiarlo es abrir la galeria otra vez.
    static PALETA: OnceLock<&'static Paleta> = OnceLock::new();

    #[repr(C)]
    pub struct AppDeGaleria {
        base: Application,
    }

    ferro_class!(AppDeGaleria: Application);
    ferro_impl_classes!(AppDeGaleria: FerroObjectImpl);

    impl NewApplication for AppDeGaleria {
        fn new_application() -> Ref<Self> {
            let app = instantiate(Self {
                base: Application::construct(),
            });
            let paleta = PALETA.get().copied().unwrap_or(&lunui::corona::PALETA);
            lunui::vestir(&app.clone().upcast::<Application>(), paleta);
            app
        }
    }

    impl ApplicationImpl for AppDeGaleria {}

    pub fn paleta_de(tema: &str) -> &'static Paleta {
        if tema == "corona" {
            &lunui::corona::PALETA
        } else {
            &lunui::tecno::PALETA
        }
    }

    /// Monta la aplicacion sobre la plataforma de LunUI en este hilo.
    pub fn arrancar(paleta: &'static Paleta) {
        let _ = PALETA.set(paleta);
        lunui::constructor::<AppDeGaleria>()
            .use_lunar(Opciones::default())
            .setup_without_starting();
    }
}
