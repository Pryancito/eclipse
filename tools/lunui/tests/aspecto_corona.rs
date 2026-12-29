//! Que **Corona** es un tema de verdad: otra tabla, el mismo codigo.
//!
//! El valor de estos dos tests no son los colores, es la propiedad que los hace
//! posibles: cambiar de tema en LunUI es cambiar **una tabla de diez colores**,
//! y todo lo demas -- los 1059 alias de WinUI, el reparto, el radio de las
//! esquinas -- sale igual. Si manana Corona necesitara su propio reparto, o su
//! propio diccionario, dejaria de ser un tema y seria otra libreria, y estos
//! tests se caerian antes que eso pase.
//!
//! Binario aparte porque una aplicacion de FerroUI se viste una sola vez por
//! proceso.

mod comun;

use comun::aspecto::{etiqueta, pintar, vestir_con};
use ferroui_base::Thickness;
use ferroui_controls::{Button, Control};

fn corona() {
    vestir_con(lunui::corona::PALETA);
}

/// Un boton normal de Corona sale con **la placa de Corona**, no con la de
/// `tecno` ni con el gris de WinUI.
#[test]
fn un_boton_de_corona_sale_con_su_placa_y_su_texto() {
    corona();
    let frame = pintar(|| {
        let button = Button::new();
        button.set_content(Some(Control::boxed(etiqueta("Aceptar"))));
        button.set_margin(Thickness::uniform(12.0));
        button.upcast()
    });

    let placa = frame.cuantos(lunui::corona::PLACA, 2);
    assert!(
        placa > 500,
        "el relleno deberia ser la placa de Corona #08121c, y solo hay {placa} pixeles"
    );

    let texto = frame.cuantos(lunui::corona::TEXTO, 2);
    assert!(
        texto > 10,
        "las letras deberian ser #e8f6fc, y solo hay {texto} pixeles"
    );

    // Y ninguna de las dos cosas que significarian que el tema no llego: ni la
    // placa de tecno ni el gris translucido de Microsoft.
    assert_eq!(frame.cuantos(lunui::tecno::PLACA, 1), 0);
    assert_eq!(
        frame.cuantos(ferroui_base::media::Color::from_rgb(0x15, 0x1a, 0x22), 2),
        0
    );
}

/// El fondo de una ventana de Corona es **su cielo**, mas oscuro que el de
/// `tecno`.
///
/// La esquina es lo unico que se puede dar por fondo pase lo que pase con el
/// contenido, y de paso comprueba que el radio de 4 px de Corona no se come la
/// esquina entera.
#[test]
fn el_fondo_de_corona_es_su_cielo() {
    corona();
    let frame = pintar(|| {
        let button = Button::new();
        button.set_content(Some(Control::boxed(etiqueta("Aceptar"))));
        button.set_margin(Thickness::uniform(12.0));
        button.upcast()
    });

    let esquina = frame.en(1, 1);
    assert_eq!(
        (esquina.r, esquina.g, esquina.b),
        (
            lunui::corona::FONDO.r,
            lunui::corona::FONDO.g,
            lunui::corona::FONDO.b
        ),
        "la esquina deberia ser el cielo de Corona #03060b, y es #{:02x}{:02x}{:02x}",
        esquina.r,
        esquina.g,
        esquina.b
    );
}
