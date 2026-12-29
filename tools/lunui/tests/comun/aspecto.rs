//! Pintar un control **de verdad** y mirar sus pixeles, sin escritorio.
//!
//! Aqui no hay pantalla ni tarjeta, asi que la unica forma de ver un aspecto es
//! la plataforma sin pantalla de FerroUI: abre una ventana, la pinta con Vello
//! en un mapa de bits y lo devuelve. Lo que se comprueba son los pixeles, no que
//! un recurso tenga el valor que se le acaba de poner, que no probaria nada: si
//! el orden de busqueda fuera el contrario, el recurso estaria bien puesto y la
//! ventana saldria azul Microsoft igual.
//!
//! La paleta se elige por binario de test con [`vestir_con`], porque una
//! aplicacion de FerroUI es de proceso y se viste una sola vez.
#![allow(dead_code)]

use ferroui_base::media::Color;
use ferroui_base::threading::CancellationToken;
use ferroui_base::{ferro_class, ferro_impl_classes, instantiate, FerroObjectImpl, PixelRect, Ref};
use ferroui_controls::{
    AppBuilder, Application, ApplicationImpl, Control, NewApplication, SizeToContent, TextBlock,
    Window,
};
use ferroui_headless::{
    FerroHeadlessPlatformExtensions, FerroHeadlessPlatformOptions, HeadlessUnitTestSession,
    HeadlessWindowExtensions,
};
use std::time::Duration;

/// La paleta con la que se viste la aplicacion de este binario de test.
///
/// Es un `static` porque FerroUI construye la aplicacion por su cuenta, sin
/// pasarnos nada: el test la elige antes de arrancar la sesion.
static PALETA: std::sync::OnceLock<lunui::tema::Paleta> = std::sync::OnceLock::new();

/// Elige la paleta. Hay que llamarla antes del primer [`pintar`].
pub fn vestir_con(paleta: lunui::tema::Paleta) {
    let _ = PALETA.set(paleta);
}

/// La aplicacion de los tests: exactamente la que un lunar* construira.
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
        let paleta = PALETA.get().copied().unwrap_or(lunui::tecno::PALETA);
        lunui::vestir(&app.clone().upcast::<Application>(), &paleta);
        app
    }
}

impl ApplicationImpl for AppDePrueba {}

fn constructor() -> AppBuilder {
    lunui::constructor::<AppDePrueba>().use_headless(FerroHeadlessPlatformOptions {
        // Lo que hace el test un test: con `true` la plataforma no dibuja nada
        // y el mapa de bits sale en blanco, que es como pasaria sin mirarlo.
        use_headless_drawing: false,
        ..FerroHeadlessPlatformOptions::default()
    })
}

/// El contenido de un boton: una linea de texto.
pub fn etiqueta(texto: &str) -> Ref<TextBlock> {
    let block = TextBlock::new();
    block.set_text(Some(texto));
    block
}

/// Un fotograma de una ventana: sus pixeles en BGRA y su ancho en pixeles.
pub struct Fotograma {
    pixeles: Vec<u8>,
    pub ancho: i32,
    pub alto: i32,
}

impl Fotograma {
    pub fn en(&self, x: i32, y: i32) -> Color {
        let i = ((y * self.ancho + x) * 4) as usize;
        // La plataforma sin pantalla entrega **RGBA**, no BGRA: comprobado
        // leyendo la esquina de una ventana y viendo salir `#140b06` donde la
        // paleta dice `#060b14`.
        Color::from_argb(
            self.pixeles[i + 3],
            self.pixeles[i],
            self.pixeles[i + 1],
            self.pixeles[i + 2],
        )
    }

    /// Cuantos pixeles de la ventana estan a menos de `tolerancia` de `color`
    /// en cada canal. El antialias de Vello mueve los bordes un punto o dos,
    /// asi que la comparacion no puede ser exacta salvo en una zona plana.
    pub fn cuantos(&self, color: Color, tolerancia: i32) -> usize {
        let cerca = |a: u8, b: u8| (a as i32 - b as i32).abs() <= tolerancia;
        (0..self.alto)
            .flat_map(|y| (0..self.ancho).map(move |x| (x, y)))
            .filter(|(x, y)| {
                let p = self.en(*x, *y);
                cerca(p.r, color.r) && cerca(p.g, color.g) && cerca(p.b, color.b)
            })
            .count()
    }
}

impl Fotograma {
    /// Guarda los pixeles crudos (RGBA, `ancho` x `alto`) en un fichero.
    ///
    /// Para mirar con los ojos lo que estos tests miran por pixeles: un test
    /// dice que el relleno es `#08121c`, y eso no contesta a «¿se ve bien?».
    /// Crudo y no PNG porque aqui no hay con que comprimir sin meter una
    /// dependencia nueva en la libreria, y lo que mira la imagen es una
    /// persona con una herramienta, no la suite.
    pub fn volcar(&self, ruta: &str) {
        std::fs::write(ruta, &self.pixeles).expect("se pudo escribir el volcado");
        eprintln!("fotograma {}x{} -> {ruta}", self.ancho, self.alto);
    }
}

/// Abre una ventana con `contenido` dentro, la pinta y devuelve el fotograma.
pub fn pintar(contenido: fn() -> Ref<Control>) -> Fotograma {
    let session = HeadlessUnitTestSession::start_new(constructor);
    let fotograma = session
        .dispatch_result(
            move || {
                let window = Window::new();
                window.set_content(Some(Control::boxed(contenido())));
                window.set_size_to_content(SizeToContent::WIDTH_AND_HEIGHT);
                window.show();

                let frame = window
                    .capture_rendered_frame()
                    .expect("la ventana pinto un fotograma");
                let size = frame.pixel_size();
                let (ancho, alto) = (size.width, size.height);
                let stride = ancho * 4;
                let mut pixeles = vec![0u8; (stride * alto) as usize];
                frame.copy_pixels(PixelRect::new(0, 0, ancho, alto), &mut pixeles, stride);
                Fotograma {
                    pixeles,
                    ancho,
                    alto,
                }
            },
            CancellationToken::none(),
        )
        .wait_timeout(Duration::from_secs(60))
        .expect("el pintado no se cancelo");
    session.dispose();
    fotograma
}
