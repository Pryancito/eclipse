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
use ferroui_base::layout::{HorizontalAlignment, Orientation};
use ferroui_base::Thickness;
use ferroui_controls::{
    Button, CheckBox, Control, ProgressBar, Slider, StackPanel, TextBlock, TextBox, ToggleSwitch,
};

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

/// Un retrato de Corona para mirarlo con los ojos: **no es un test**, es el
/// mismo arnes usado para sacar una imagen.
///
/// Se salta salvo con `LUNUI_RETRATO=/ruta/al/volcado.raw`, porque lo que mide
/// es nada: lo que hace es pintar una columna de controles con la paleta de
/// Corona y volcar los pixeles para que alguien la mire. Un test que comprueba
/// que un relleno es `#08121c` no contesta a «¿se ve bien?», y esa pregunta la
/// contesta Moebius.
#[test]
fn retrato_de_corona() {
    let Ok(ruta) = std::env::var("LUNUI_RETRATO") else {
        return;
    };
    corona();
    let frame = pintar(|| {
        let col = StackPanel::new();
        col.set_orientation(Orientation::Vertical);
        col.set_spacing(10.0);
        col.set_margin(Thickness::uniform(20.0));
        col.set_width(360.0);

        let titulo = TextBlock::new();
        titulo.set_text(Some("CORONA"));
        titulo.set_font_size(20.0);
        col.children().add(titulo.upcast::<Control>());

        let sub = TextBlock::new();
        sub.set_text(Some("Eclipse OS - LunUI sobre FerroUI"));
        col.children().add(sub.upcast::<Control>());

        let fila = StackPanel::new();
        fila.set_orientation(Orientation::Horizontal);
        fila.set_spacing(8.0);
        let acento = Button::new();
        acento.set_content(Some(Control::boxed(etiqueta("Aceptar"))));
        acento.classes().add("accent");
        fila.children().add(acento.upcast::<Control>());
        let normal = Button::new();
        normal.set_content(Some(Control::boxed(etiqueta("Cancelar"))));
        fila.children().add(normal.upcast::<Control>());
        col.children().add(fila.upcast::<Control>());

        let campo = TextBox::new();
        campo.set_text(Some("Anadir una cuenta"));
        col.children().add(campo.upcast::<Control>());

        let casilla = CheckBox::new();
        casilla.set_content(Some(Control::boxed(etiqueta("Arrancar con la sesion"))));
        casilla.set_is_checked(Some(true));
        col.children().add(casilla.upcast::<Control>());

        let interruptor = ToggleSwitch::new();
        interruptor.set_is_checked(Some(true));
        col.children().add(interruptor.upcast::<Control>());

        let desliza = Slider::new();
        desliza.set_range_value(62.0);
        col.children().add(desliza.upcast::<Control>());

        let barra = ProgressBar::new();
        barra.set_range_value(62.0);
        col.children().add(barra.upcast::<Control>());

        col.set_horizontal_alignment(HorizontalAlignment::Center);
        col.upcast()
    });
    frame.volcar(&ruta);
}
