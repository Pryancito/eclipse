//! La aplicacion de los tests que corren sobre la plataforma de LunUI.
//!
//! Es exactamente la que montara un `lunar*`: la misma clase de aplicacion, el
//! mismo constructor y el mismo vestido. Si un test tuviera su propia
//! aplicacion de mentira, lo que probaria seria la de mentira.
//!
//! Vive aqui, y no en cada fichero de test, porque cada fichero es un **binario
//! aparte**: una aplicacion y una plataforma son de proceso, asi que dos tests
//! que las monten no pueden compartir binario sin que el orden decida cual gana.
//! Por eso mismo, lo que use solo uno de ellos sobra en los demas.
#![allow(dead_code)]

use ferroui_base::threading::Dispatcher;
use ferroui_base::{ferro_class, ferro_impl_classes, instantiate, FerroObjectImpl, Ref};
use ferroui_controls::{Application, ApplicationImpl, Button, Control, NewApplication, TextBlock};
use lunui::sistema::{ConstructorDeLunUI, Opciones};

#[repr(C)]
pub struct AppDePrueba {
    base: Application,
}

ferro_class!(AppDePrueba: Application);
ferro_impl_classes!(AppDePrueba: FerroObjectImpl);

impl NewApplication for AppDePrueba {
    fn new_application() -> Ref<Self> {
        let app = instantiate(Self {
            base: Application::construct(),
        });
        lunui::vestir(&app.clone().upcast::<Application>(), &lunui::tecno::PALETA);
        app
    }
}

impl ApplicationImpl for AppDePrueba {}

/// Arranca la aplicacion sobre la plataforma de LunUI en **este** hilo, que
/// pasa a ser el hilo de la interfaz. Lo que devuelve hay que guardarlo
/// mientras dure el test: al soltarlo se va el despachador.
#[must_use]
pub fn arrancar() -> impl Sized {
    let ambito = Dispatcher::unit_test_scope();
    lunui::constructor::<AppDePrueba>()
        .use_lunar(Opciones::default())
        .setup_without_starting();
    ambito
}

/// Un boton con una etiqueta dentro, que es el control con el que se comprueban
/// las dos cosas a la vez: que se pinta y que se puede pulsar.
pub fn boton(texto: &str) -> Ref<Button> {
    let boton = Button::new();
    let etiqueta = TextBlock::new();
    etiqueta.set_text(Some(texto));
    boton.set_content(Some(Control::boxed(etiqueta.upcast::<Control>())));
    boton
}
