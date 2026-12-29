//! Lo que hay que meterle al interprete para que diga donde empieza cada orden.
//!
//! Las marcas OSC 133 **no las inventa el terminal**: las emite el interprete.
//! Sin esto, LunarTerm no puede saber donde acaba el indicador ni con que
//! codigo acabo una orden, y se queda en un terminal normal.
//!
//! El interprete de Eclipse es **bash** (`/root/.bashrc`, que escribe
//! `xtask/src/linux/mod.rs`), y bash tiene las tres piezas que hacen falta:
//! `PS1` (el indicador), `PS0` (lo que imprime justo antes de ejecutar) y
//! `PROMPT_COMMAND` (lo que corre antes de pintar el indicador, con `$?`
//! todavia a mano).
//!
//! ## La trampa del salto de linea
//!
//! El `PS1` del rootfs **tiene que acabar en salto de linea**: sin eso, todo
//! binario dinamico contesta 127 (ver el arreglo del #2475). Asi que la marca
//! `B`, que va al final del indicador, va **detras** del salto, y el salto se
//! queda donde estaba. Lo comprueba `la_marca_b_va_detras_del_salto`.
//!
//! ## La otra trampa: `\[` y `\]`
//!
//! Lo que va dentro de `PS1` y no ocupa sitio en pantalla tiene que ir entre
//! `\[` y `\]`, o bash cuenta mal el ancho del indicador y al recorrer la
//! historia con la flecha arriba la linea se pisa a si misma. Las marcas no
//! ocupan sitio, asi que van envueltas. En `PS0` **no**: ahi `\[`/`\]` no se
//! interpretan y saldrian en pantalla tal cual.

/// El trozo de arranque, para `/etc/profile.d/` o para `.bashrc`.
///
/// Se escribe entero en vez de montarlo a cachos porque es un fichero que se
/// lee a mano cuando algo no cuadra, y porque asi el test puede exigir
/// exactamente lo que va a acabar en el disco.
pub const GUION_BASH: &str = r#"# LunarTerm: marcas OSC 133 para bash (Eclipse OS).
#
# Son las que dejan al terminal separar cada orden en su bloque, con su codigo
# de salida. Cualquier otro terminal (foot, xterm) las ignora, asi que esto no
# estorba a nadie.
#
# Una sola vez por interprete: si ya estan puestas EN ESTE, no se tocan. La
# variable **no se exporta** a proposito: un bash de dentro tiene su propio PS1
# sin marcas, y si heredase la bandera se quedaria sin ellas.
if [ -z "${LUNARTERM_MARCAS:-}" ]; then
  LUNARTERM_MARCAS=1

  # D con el codigo de la orden anterior, y A para abrir el indicador nuevo.
  # `$?` se lee en la PRIMERA linea de la funcion o se pierde.
  __lunarterm_antes() {
    local codigo=$?
    printf '\033]133;D;%s\007\033]133;A\007' "$codigo"
  }

  case "${PROMPT_COMMAND:-}" in
    *__lunarterm_antes*) : ;;
    '') PROMPT_COMMAND='__lunarterm_antes' ;;
    *) PROMPT_COMMAND="__lunarterm_antes; ${PROMPT_COMMAND}" ;;
  esac

  # B cierra el indicador: lo que venga detras es lo que se teclea. Va envuelta
  # en \[ \] porque no ocupa sitio en pantalla, y DETRAS del salto de linea
  # final, que el PS1 de Eclipse tiene que conservar.
  PS1="${PS1}\[\033]133;B\007\]"

  # C se imprime justo antes de ejecutar: a partir de ahi es salida. En PS0 no
  # hay \[ \] que valgan.
  PS0="${PS0:-}\033]133;C\007"
fi
"#;

/// Donde va el guion dentro del rootfs.
///
/// `/etc/profile.d/` lo lee `/etc/profile`, y `/root/.bashrc` lo lee tambien
/// (hace `. /etc/profile`), asi que con ponerlo aqui lo cogen los dos caminos.
pub const RUTA_EN_EL_ROOTFS: &str = "/etc/profile.d/lunarterm-osc133.sh";

/// La variable que LunarTerm pone en el entorno del hijo.
///
/// Sirve para dos cosas: que un guion sepa que esta dentro de LunarTerm, y que
/// quien quiera apagar las marcas pueda hacerlo sin tocar el rootfs.
pub const VARIABLE: &str = "LUNARTERM";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn el_guion_emite_las_cuatro_marcas() {
        for marca in ["133;A", "133;B", "133;C", "133;D"] {
            assert!(GUION_BASH.contains(marca), "falta la marca {marca}");
        }
    }

    #[test]
    fn la_marca_b_va_detras_del_salto() {
        // El PS1 de Eclipse acaba en \n y tiene que seguir acabando en \n: la
        // marca se le pega DETRAS, no antes.
        assert!(
            GUION_BASH.contains(r#"PS1="${PS1}\[\033]133;B\007\]""#),
            "la B tiene que colgar del PS1 que ya haya, por detras"
        );
        assert!(
            !GUION_BASH.contains(r#"PS1="\[\033]133;B\007\]${PS1}""#),
            "si la B va delante, el salto final deja de ser el final"
        );
    }

    #[test]
    fn lo_invisible_va_envuelto_en_corchetes() {
        // En PS1 sin \[ \] bash cuenta mal el ancho y la historia se pisa.
        assert!(GUION_BASH.contains(r"\[\033]133;B\007\]"));
        // En PS0 los \[ \] saldrian impresos.
        assert!(GUION_BASH.contains(r#"PS0="${PS0:-}\033]133;C\007""#));
        assert!(!GUION_BASH.contains(r#"PS0="${PS0:-}\[\033]133;C"#));
    }

    #[test]
    fn el_codigo_se_lee_en_la_primera_linea() {
        // `local codigo=$?` tiene que ser la primera orden de la funcion: una
        // sola orden por delante y `$?` ya es el de ella.
        let cuerpo =
            GUION_BASH.split_once("__lunarterm_antes() {").expect("la funcion tiene que estar").1;
        let primera =
            cuerpo.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#')).unwrap();
        assert_eq!(primera, "local codigo=$?");
    }

    #[test]
    fn la_bandera_no_se_exporta() {
        // Un bash dentro de otro tiene su propio PS1 sin marcas; si heredase la
        // bandera, se quedaria sin ellas para siempre.
        assert!(!GUION_BASH.contains("export LUNARTERM_MARCAS"));
    }

    #[test]
    fn no_se_pone_dos_veces() {
        assert!(GUION_BASH.contains("LUNARTERM_MARCAS"));
        assert!(
            GUION_BASH.contains("*__lunarterm_antes*"),
            "si PROMPT_COMMAND ya nos lleva, no nos ponemos otra vez"
        );
    }

    #[test]
    fn respeta_el_prompt_command_que_ya_hubiera() {
        assert!(GUION_BASH.contains(r#"PROMPT_COMMAND="__lunarterm_antes; ${PROMPT_COMMAND}""#));
    }

    #[test]
    fn el_guion_es_sh_portable_salvo_lo_que_bash_necesita() {
        // No puede llevar `[[`, que busybox sh no tiene: el fichero lo lee
        // /etc/profile, que corre con sh en las imagenes sin bash.
        assert!(!GUION_BASH.contains("[["), "nada de [[ en un fichero de profile.d");
    }
}

/// Lo que hay que ponerle a bash para que emita las marcas **sin tocar la
/// maquina**: un fichero de arranque propio y el `--rcfile` que lo lee.
///
/// En la imagen de Eclipse el guion va en `/etc/profile.d/`
/// ([`RUTA_EN_EL_ROOTFS`]) y entonces esto no hace falta para nada: la variable
/// de guarda del guion impide que se ponga dos veces. Pero quien se construye
/// el terminal a mano **no tiene ese fichero**, y sin el los bloques no existen:
/// el terminal se queda en un terminal normal, que es lo que se vio al
/// probarlo. Asi que lo escribe el mismo.
pub mod arranque {
    use std::path::{Path, PathBuf};

    /// La variable que lo apaga, para quien no quiera que le toquen el bash.
    pub const SIN_MARCAS: &str = "LUNARTERM_SIN_MARCAS";

    /// El contenido del fichero de arranque que se le da a bash.
    ///
    /// **Lo primero que hace es leer el `.bashrc` de quien usa el terminal**:
    /// `--rcfile` lo sustituye, no lo añade, asi que sin esto el indicador, los
    /// alias y todo lo demas desaparecerian al abrir LunarTerm. Es la diferencia
    /// entre un terminal con bloques y un terminal que ha roto el bash de
    /// alguien.
    pub fn guion(bashrc: &Path) -> String {
        format!(
            "# LunarTerm: lo escribe el terminal al arrancar. No se edita a mano.\n# Primero, el \
             arranque de siempre: `--rcfile` SUSTITUYE al .bashrc.\nif [ -f {rc} ]; then . {rc}; \
             fi\n\n{guion}",
            rc = bashrc.display(),
            guion = super::GUION_BASH
        )
    }

    /// Si hay que meterle el guion a este interprete, y donde esta bash.
    ///
    /// Dice que no en tres casos, y los tres a proposito:
    ///
    /// - **Ya se pidio un programa** (`-e`, o un `shell` en los ajustes): quien lo pide manda, y
    ///   meterle un `--rcfile` a lo que sea seria romperlo.
    /// - **El interprete no es bash**: las marcas se montan sobre `PS0`, `PS1` y `PROMPT_COMMAND`,
    ///   que son suyos. Con otro, el terminal funciona igual pero sin bloques.
    /// - **Esta apagado** por [`SIN_MARCAS`].
    pub fn hace_falta(
        ya_hay_programa: bool,
        interprete: Option<&str>,
        apagado: bool,
    ) -> Option<PathBuf> {
        if ya_hay_programa || apagado {
            return None;
        }
        let interprete = PathBuf::from(interprete.unwrap_or("/bin/bash"));
        (interprete.file_name()?.to_str()? == "bash").then_some(interprete)
    }

    /// Donde se deja el guion: en el directorio de ejecucion de la sesion, que
    /// es de quien abre el terminal y se vacia al salir.
    pub fn donde(ejecucion: Option<&str>) -> PathBuf {
        let base = ejecucion.map_or_else(std::env::temp_dir, PathBuf::from);
        base.join("lunarterm").join("marcas.bash")
    }
}

#[cfg(test)]
mod tests_de_arranque {
    use super::arranque::*;
    use std::path::{Path, PathBuf};

    #[test]
    fn el_guion_lee_el_bashrc_de_la_persona_antes_que_nada() {
        let texto = guion(Path::new("/root/.bashrc"));
        let rc = texto.find("/root/.bashrc").expect("lee el .bashrc");
        let marcas = texto.find("LUNARTERM_MARCAS").expect("y pone las marcas");
        assert!(rc < marcas, "primero el suyo, que `--rcfile` lo SUSTITUYE:\n{texto}");
        assert!(texto.contains("133;C"), "y las marcas son las de verdad");
    }

    #[test]
    fn no_se_toca_lo_que_pidio_quien_abre_el_terminal() {
        assert_eq!(hace_falta(true, Some("/bin/bash"), false), None, "con `-e` no se toca");
        assert_eq!(hace_falta(false, Some("/bin/bash"), true), None, "ni apagado");
    }

    #[test]
    fn solo_bash_lleva_marcas() {
        assert_eq!(hace_falta(false, Some("/bin/bash"), false), Some(PathBuf::from("/bin/bash")));
        assert_eq!(
            hace_falta(false, Some("/usr/local/bin/bash"), false),
            Some(PathBuf::from("/usr/local/bin/bash")),
            "donde este"
        );
        // Un `zsh` tambien sabe OSC 133, pero con otras variables: lo que hay
        // escrito aqui es de bash, y meterselo a zsh es romperlo.
        assert_eq!(hace_falta(false, Some("/bin/zsh"), false), None);
        assert_eq!(hace_falta(false, Some("/bin/sh"), false), None);
    }

    #[test]
    fn el_guion_va_en_el_directorio_de_la_sesion() {
        assert_eq!(
            donde(Some("/run/user/1000")),
            PathBuf::from("/run/user/1000/lunarterm/marcas.bash")
        );
        // Sin directorio de ejecucion, el temporal: un fichero que no se puede
        // escribir dejaria el terminal sin bloques y sin decir por que.
        assert!(donde(None).ends_with("lunarterm/marcas.bash"));
    }
}
