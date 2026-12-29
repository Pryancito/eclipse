//! Lo que se le dice al modelo, construido **de las mismas tablas que la
//! gramatica**.
//!
//! Que el esquema y la instruccion salgan de un sitio no es tidiness: en
//! Helios se separaron una vez y el resultado fue una instruccion que pedia
//! campos que la gramatica ya no permitia, lo cual no se ve desde fuera — lo
//! que se ve es un modelo que «no obedece». Aqui los temas, los idiomas y los
//! programas se nombran una sola vez, en [`crate::catalogo`] y
//! [`crate::programas`], y de ahi salen los dos.
//!
//! El idioma de la instruccion es ingles **a proposito**, como la de Helios:
//! es la lengua en la que estos modelos siguen instrucciones mejor. Lo que
//! tiene que salir en castellano es `entendido`, que es lo que lee la persona,
//! y eso se le pide explicitamente.

use eclipse_i18n::Lang;

use crate::catalogo::{IDIOMAS, MAX_ACCIONES, TEMAS};
use crate::esquema::MOTIVOS;

/// La instruccion entera.
///
/// `programas` son los nombres instalados, los mismos que van en la gramatica.
/// `lang` es el idioma de la sesion, que decide en que lengua tiene que
/// escribir lo que ha entendido.
pub fn de(peticion: &str, programas: &[String], imagenes: &[String], lang: Lang) -> String {
    let mut s = String::new();
    s.push_str(
        "You are LunarAI, the assistant of the Eclipse OS desktop. The person \
         asks for something and you decide WHICH SETTINGS TO CHANGE.\n\n\
         You do not write commands and you do not write code. You pick actions \
         from a fixed list, and the desktop carries them out. Answer with JSON \
         and nothing else.\n\n",
    );
    s.push_str("The actions, and what each one takes:\n");
    s.push_str(&format!(
        "- «tema»: the desktop look, which is also the WALLPAPER. One of: {}. \
         `tecno` is dark with cyan instruments, `eclipse` is the dark blue \
         default, `kde` and `win11` imitate those two desktops, `gnome` is \
         labwc's own theme.\n",
        TEMAS.join(", ")
    ));
    s.push_str(
        // La frontera entre «tema» y los tres «fondo»: sin decirla, «ponlo
        // oscuro» y «pon el fondo azul» acaban en la misma accion. El tema
        // cambia el escritorio entero (y con el el fondo); un fondo propio
        // cambia SOLO el fondo y lo deja puesto con cualquier tema.
        // **«escrito como #rrggbb» se lee como «solo valen los colores que se
        // dicen en hexadecimal»**: con esa frase sola, gemma4 contesto a «pon
        // el fondo blanco» que no podia, «solo colores hexadecimales o
        // imagenes predefinidas». Cualquier color se puede: lo que hay que
        // decirle no es la forma, es que lo TRADUZCA el, y con ejemplos.
        "- «fondo_de_color»: paint the background a FLAT COLOUR. Any colour \
         they name works: YOU write it in hexadecimal, as «#rrggbb» and \
         nothing else. White is «#ffffff», black «#000000», dark blue \
         «#102030». If they name a colour, this is the action: never say you \
         cannot do a colour.\n",
    );
    if !imagenes.is_empty() {
        s.push_str(&format!(
            "- «fondo_de_imagen»: put one of the pictures THIS MACHINE HAS on \
             the background. Only these, spelled exactly like this: {}.\n  \
             **If the picture they name is not in that list, do not use a \
             different one.** Answer «lo_que_no_puedo» with \
             «esa_imagen_no_esta_en_la_maquina». A background they did not \
             ask for is worse than no background.\n",
            imagenes.join(", ")
        ));
    }
    s.push_str(
        "- «fondo_del_tema»: put the background back to the one the look \
         draws, which is what the machine ships with.\n\
         \x20 A request about how the desktop LOOKS in general («make it \
         dark», «make it pretty») is «tema», not a background: the look \
         changes the panel, the windows and the background together.\n",
    );
    s.push_str(&format!(
        "- «idioma»: the language of the session. One of: {}.\n",
        IDIOMAS.join(", ")
    ));
    s.push_str(&format!(
        "- «teclado»: the keyboard layout. One of: {}.\n",
        IDIOMAS.join(", ")
    ));
    s.push_str(
        "- «zona_horaria»: the timezone, as a country («ES», «US») or as an \
         area and a city («Europe/Madrid»).\n\
         - «volumen»: the output volume, 0 to 100.\n\
         - «silencio»: mute (true) or unmute (false).\n",
    );
    if !programas.is_empty() {
        s.push_str(&format!(
            "- «abre»: start one of the programs INSTALLED on this machine. \
             Only these, spelled exactly like this: {}.\n  \
             **If the program they name is not in that list, do not open a \
             different one.** Answer «lo_que_no_puedo» with \
             «ese_programa_no_esta_instalado». Opening something else is \
             worse than opening nothing.\n",
            programas.join(", ")
        ));
    }
    s.push_str(
        // **Ni una palabra de que esta no cambia nada**, que es lo que la
        // convertia en la salida barata: con «it changes nothing» escrito aqui,
        // gemma4 la elegia para «hazme un cafe» y para «sube el brillo». Es la
        // leccion de Helios otra vez -- lo que sale barato de ofrecer, no se
        // ofrece -- y aqui la ofrecia la propia instruccion.
        "- «por_que_va_lento»: ONLY for a question about the machine being \
         slow, or about load, memory or what is eating the processor. Never \
         for anything else.\n\
         - «apaga»: shut down (reinicia false) or reboot (reinicia true). The \
         person is asked before this happens.\n\n",
    );
    s.push_str(&format!(
        "Rules:\n\
         - At most {MAX_ACCIONES} actions, and only the ones that were asked \
         for. «Make it dark and the keyboard Spanish» is two actions; one \
         request is usually one.\n\
         - **Pick nothing you were not asked for.** Changing a setting is not \
         free: the person's desktop changes.\n\
         - If what is asked cannot be done with the list above, do NOT pick \
         the closest thing: answer with «lo_que_no_puedo» instead.\n\
         \x20 «lo_que_no_puedo» is A SENTENCE for the person, never one of the \
         names below: «No puedo cambiar el brillo de la pantalla».\n\
         \x20 «porque» is where one of those names goes, and only there. One \
         of: {}.\n",
        MOTIVOS.join(", ")
    ));
    s.push_str(match lang {
        // `entendido` es lo unico que lee la persona, asi que va en su lengua.
        // Y se le dice con un ejemplo, no solo con el nombre del idioma:
        // «in Spanish» a secas lo cumplen a medias.
        Lang::Es => {
            "- «entendido» is the one sentence the person reads. Write it IN \
             SPANISH, in the first person, saying what you are about to do: \
             «Voy a poner el tema tecno».\n"
        }
        _ => {
            "- «entendido» is the one sentence the person reads. Write it in \
             English, in the first person, saying what you are about to do: \
             «I am going to set the tecno look».\n"
        }
    });
    // **La ultima regla, y la mas concreta: de que clave empieza.** La rama la
    // decide la PRIMERA clave que escribe, antes de haber razonado nada, asi
    // que de poco vale decirselo en abstracto a mitad de la instruccion. Se
    // mide: sin esta linea, «hazme un cafe» salia por la rama de acciones con
    // la disculpa metida en «entendido».
    s.push_str(
        "- If nothing above does what they asked, the FIRST key you write is \
         «lo_que_no_puedo». Do not start with «acciones» and apologise inside \
         «entendido»: that would change settings nobody asked for.\n",
    );
    s.push_str("\nWhat the person asked for:\n");
    s.push_str(peticion.trim());
    s.push('\n');
    s
}

#[cfg(test)]
#[path = "instruccion_tests.rs"]
mod tests;
