//! **Cuanto puede ejecutar el cajetin sin preguntar.** Lo decide ESTE codigo.
//!
//! Lo eligio Moebius, con estas palabras: «que ejecute sola lo que unicamente
//! mira, espere tu Enter si cambia algo y pida otra confirmacion si borra».
//!
//! Los tres niveles son [`Permiso`]. Dos reglas de las que no se mueven:
//!
//! 1. **El nivel no lo dice el modelo.** La propuesta trae una etiqueta de riesgo y esa etiqueta
//!    **no se mira aqui para nada**: ya se midio con gemma4 de verdad que contesta «borra_datos»
//!    para un `free -h`, y un aviso que salta donde no toca enseña a no mirar los avisos. Aqui se
//!    mira el texto de la orden y nada mas.
//! 2. **Ante la duda, el nivel de mas arriba.** Lo que no esta en la lista cerrada de lo que solo
//!    mira no se ejecuta solo, aunque sea inofensivo: equivocarse hacia arriba cuesta un Enter y
//!    equivocarse hacia abajo cuesta una maquina.
//!
//! La lista es corta a proposito y esta hecha para crecer: lo que falte sale en
//! el cajetin y se ejecuta con un Enter, que es exactamente lo que hacia todo
//! antes de esto.

use crate::ia::Riesgo;

/// Cuanto se puede hacer con una orden sin volver a preguntar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permiso {
    /// **Solo mira**: se ejecuta sola.
    SoloMira,
    /// **Cambia algo**: se enseña y se ejecuta con Enter.
    Cambia,
    /// **Borra o no tiene vuelta atras**: pide una confirmacion aparte.
    SinVuelta,
}

/// Lo que convierte en escritura una orden de lectura.
///
/// Con cualquiera de estos, la orden **no entra en el primer nivel aunque el
/// programa si este en la lista**: `ls > fichero` machaca un fichero, `ls |
/// tee f` escribe, `ls; rm -rf .` es otra orden detras, y `ls $(rm -rf .)`
/// ejecuta lo de dentro primero. El `*` y el `?` no estan: solo nombran
/// ficheros que ya hay.
const COMPONEN: [char; 10] = ['|', '&', ';', '>', '<', '$', '`', '(', ')', '\n'];

/// Programas que **solo miran**, por su nombre sin ruta.
///
/// Corta a proposito: cada nombre de aqui es una promesa de que, con cualquier
/// opcion y cualquier argumento, ese programa no escribe nada. Por eso no
/// estan `find` (tiene `-delete` y `-exec`), `env` (puede arrancar otro
/// programa), `journalctl` (tiene `--vacuum`), `sort` (tiene `-o`) ni `tee`.
///
/// Dos de estos SI pueden quedarse esperando: `cat` sin argumentos lee de la
/// entrada y `tail -f` no acaba. Quedarse esperando no es destruir nada y se
/// ve: la orden esta en la pantalla y Ctrl-C la corta.
const SOLO_MIRAN: [&str; 25] = [
    "ls", "pwd", "cat", "head", "tail", "wc", "df", "du", "free", "uptime", "uname", "hostname",
    "whoami", "id", "groups", "date", "ps", "stat", "file", "nproc", "lsblk", "lspci", "lsusb",
    "lsmod", "printenv",
];

/// Ordenes de `git` que solo miran. Las demas pasan al nivel de arriba.
const GIT_SOLO_MIRA: [&str; 7] = ["status", "log", "diff", "show", "blame", "describe", "shortlog"];

/// Opciones que hacen escribir a un programa que normalmente lee.
///
/// Red de seguridad por si algun dia entra en [`SOLO_MIRAN`] un programa que
/// las tenga: lo que hay ahora no las necesita.
const ESCRIBEN: [&str; 7] = ["-exec", "-delete", "-o", "--output", "--vacuum", "-w", "--write"];

/// El nivel de una orden.
pub fn de_la_orden(orden: &str) -> Permiso {
    // Lo que no se puede ni teclear no se ejecuta: un byte de control dentro de
    // la orden es una linea de readline haciendo cualquier cosa.
    //
    // **Se mira ANTES de recortar**, porque `trim` se lleva el `\r` y el `\n`
    // del final: un «ls\r» recortado parece un «ls» de los buenos, y lo que se
    // teclearia lleva el retorno de carro, o sea la orden ya ejecutada. Es la
    // misma linea que `Propuesta::sana`, que tampoco lo deja pasar.
    if orden.chars().any(char::is_control) {
        return Permiso::SinVuelta;
    }
    let orden = orden.trim();
    if orden.is_empty() {
        return Permiso::SinVuelta;
    }
    // Lo que borra, primero: es lo que mas importa acertar, y es el mismo
    // juicio que ya enseña la etiqueta de riesgo del cajetin.
    if Riesgo::de_la_orden(orden) == Riesgo::BorraDatos {
        return Permiso::SinVuelta;
    }
    if solo_mira(orden) { Permiso::SoloMira } else { Permiso::Cambia }
}

/// Si la orden entra en el primer nivel.
fn solo_mira(orden: &str) -> bool {
    if orden.chars().any(|c| COMPONEN.contains(&c)) {
        return false;
    }
    let mut palabras = orden.split_whitespace();
    let Some(programa) = palabras.next() else {
        return false;
    };
    // `/bin/ls` es `ls`. Y una ruta relativa que acabe en un nombre de la lista
    // (`./ls`) tambien cuenta: lo que se ejecuta es otro programa, pero para
    // llegar ahi hace falta haberlo puesto uno mismo en el directorio.
    let programa = programa.rsplit('/').next().unwrap_or(programa).to_lowercase();
    let resto: Vec<&str> = palabras.collect();
    if resto.iter().any(|a| ESCRIBEN.contains(a)) {
        return false;
    }
    if programa == "git" {
        return resto.first().is_some_and(|sub| GIT_SOLO_MIRA.contains(sub));
    }
    SOLO_MIRAN.contains(&programa.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lo_que_solo_mira_se_ejecuta_solo() {
        for orden in [
            "ls",
            "ls -la /tmp",
            "df -h",
            "du -sh /var/log",
            "free -h",
            "/bin/ps aux",
            "cat /etc/os-release",
            "tail -n 50 /var/log/messages",
            "git status",
            "git log --oneline -5",
            "lsblk",
            "uname -a",
        ] {
            assert_eq!(de_la_orden(orden), Permiso::SoloMira, "{orden}");
        }
    }

    /// **Lo que convierte en escritura una orden de lectura.** Es el corazon de
    /// esto: el programa es de la lista y aun asi no se ejecuta solo.
    #[test]
    fn una_tuberia_una_redireccion_o_una_orden_detras_sacan_del_primer_nivel() {
        for orden in [
            "ls | tee /tmp/lista",
            "ls >> /tmp/lista",
            "ls < /tmp/lista",
            "cat /etc/passwd | sh",
            "df -h; touch /tmp/x",
            "df -h && touch /tmp/x",
            "ls $(touch /tmp/x)",
            "ls `touch /tmp/x`",
            "cat (algo)",
        ] {
            assert_ne!(de_la_orden(orden), Permiso::SoloMira, "{orden}");
        }
        // Y `>` sobre un fichero machaca: eso es del tercer nivel, no del
        // segundo.
        assert_eq!(de_la_orden("ls > /tmp/lista"), Permiso::SinVuelta);
    }

    #[test]
    fn lo_que_cambia_algo_espera_un_enter() {
        for orden in [
            "touch /tmp/x",
            "mkdir /tmp/x",
            "apt-get install foot",
            "systemctl restart sshd",
            "git commit -m hola",
            "git push",
            "chmod 644 /tmp/x",
            // No esta en la lista, aunque solo mire: lo que falta sube de
            // nivel, no baja.
            "journalctl -u sshd",
            "find / -name hola",
            "grep -r hola .",
        ] {
            assert_eq!(de_la_orden(orden), Permiso::Cambia, "{orden}");
        }
    }

    #[test]
    fn lo_que_borra_pide_otra_confirmacion() {
        for orden in [
            "rm -rf /tmp/x",
            "rmdir /tmp/x",
            "shred /tmp/x",
            "dd if=/dev/zero of=/dev/sda",
            "mkfs.ext4 /dev/sda1",
            "truncate -s 0 /var/log/messages",
            "/bin/rm /tmp/x",
        ] {
            assert_eq!(de_la_orden(orden), Permiso::SinVuelta, "{orden}");
        }
    }

    /// Una orden vacia o con bytes de control no se ejecuta de ninguna manera.
    #[test]
    fn lo_que_no_se_puede_ni_teclear_no_se_ejecuta() {
        for orden in ["", "   ", "ls\nrm -rf /", "ls\r", "ls\u{1b}[31m"] {
            assert_eq!(de_la_orden(orden), Permiso::SinVuelta, "{orden:?}");
        }
    }

    /// **La etiqueta del modelo no cambia el nivel.** Es la regla que ya costo
    /// una vez: gemma4 contestaba «borra_datos» para un `free -h`.
    #[test]
    fn la_etiqueta_del_modelo_no_pinta_nada_aqui() {
        // La firma no la deja entrar, y esto lo deja escrito: de_la_orden solo
        // recibe el texto.
        assert_eq!(de_la_orden("free -h"), Permiso::SoloMira);
        assert_eq!(de_la_orden("rm -rf /tmp/x"), Permiso::SinVuelta);
    }

    /// Una opcion que hace escribir saca del primer nivel aunque el programa
    /// este en la lista.
    #[test]
    fn una_opcion_que_escribe_saca_del_primer_nivel() {
        assert_eq!(de_la_orden("ls -o /tmp/x"), Permiso::Cambia);
        assert_eq!(de_la_orden("du --output /tmp/x"), Permiso::Cambia);
    }
}
