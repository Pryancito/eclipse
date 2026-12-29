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
        let cuerpo = GUION_BASH
            .split_once("__lunarterm_antes() {")
            .expect("la funcion tiene que estar")
            .1;
        let primera = cuerpo
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#'))
            .unwrap();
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
        assert!(
            !GUION_BASH.contains("[["),
            "nada de [[ en un fichero de profile.d"
        );
    }
}
