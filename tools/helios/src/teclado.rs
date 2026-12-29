//! Lo que ESCRIBE una tecla, con el teclado que tenga puesto el escritorio.
//!
//! Una caja de escribir sin «ñ», sin acentos y sin mayusculas no sirve para
//! una lista de la compra. [`lunarbar::keys`] traduce a ciegas, que basta para
//! un buscador; esto le pregunta a libxkbcommon con el mapa que manda el
//! compositor. Se abre al vuelo (ya esta en la imagen, la pide labwc) y si no
//! esta se vuelve a lo de siempre.

use xkbcommon_dl::{
    xkb_context, xkb_context_flags, xkb_keymap, xkb_keymap_compile_flags, xkb_keymap_format,
    xkb_state, xkbcommon_option, XkbCommon,
};

/// El mapa de teclas del compositor y como estan ahora Mayusculas, AltGr…
pub struct Teclado {
    xkb: &'static XkbCommon,
    contexto: *mut xkb_context,
    mapa: *mut xkb_keymap,
    estado: *mut xkb_state,
    /// Un acento esperando a su letra.
    muerta: Option<u32>,
}

impl Teclado {
    /// Con el mapa que mando el compositor, en texto.
    pub fn nuevo(mapa: &str) -> Option<Teclado> {
        let xkb = xkbcommon_option()?;
        let mapa = std::ffi::CString::new(mapa.trim_end_matches('\0')).ok()?;
        // SAFETY: cada puntero se mira antes de usarlo y lo suelta `Drop`, que
        // tambien corre en las salidas de en medio.
        unsafe {
            let mut t = Teclado {
                xkb,
                contexto: (xkb.xkb_context_new)(xkb_context_flags::XKB_CONTEXT_NO_FLAGS),
                mapa: std::ptr::null_mut(),
                estado: std::ptr::null_mut(),
                muerta: None,
            };
            if t.contexto.is_null() {
                return None;
            }
            t.mapa = (xkb.xkb_keymap_new_from_string)(
                t.contexto,
                mapa.as_ptr(),
                xkb_keymap_format::XKB_KEYMAP_FORMAT_TEXT_V1,
                xkb_keymap_compile_flags::XKB_KEYMAP_COMPILE_NO_FLAGS,
            );
            if t.mapa.is_null() {
                return None;
            }
            t.estado = (xkb.xkb_state_new)(t.mapa);
            (!t.estado.is_null()).then_some(t)
        }
    }

    /// Lo que dice `wl_keyboard.modifiers`.
    pub fn modificadores(&mut self, puestos: u32, pegados: u32, fijos: u32, grupo: u32) {
        // SAFETY: `estado` no es nulo desde `nuevo`.
        unsafe {
            (self.xkb.xkb_state_update_mask)(self.estado, puestos, pegados, fijos, 0, 0, grupo);
        }
    }

    /// Lo que escribe esta tecla, que puede no ser nada: un acento espera.
    pub fn escribe(&mut self, tecla: u32) -> Option<String> {
        // Los codigos de xkb van ocho por delante de los de evdev.
        let tecla = tecla + 8;
        let mut b = [0u8; 16];
        // SAFETY: `b` mide lo que se dice, y xkb acaba siempre en cero.
        let (sym, n) = unsafe {
            (
                (self.xkb.xkb_state_key_get_one_sym)(self.estado, tecla),
                (self.xkb.xkb_state_key_get_utf8)(self.estado, tecla, b.as_mut_ptr().cast(), 16),
            )
        };
        if (0xfe50..=0xfe57).contains(&sym) {
            self.muerta = Some(sym);
            return None;
        }
        let s = std::str::from_utf8(b.get(..n.max(0) as usize)?).ok()?;
        if s.is_empty() || s.chars().any(char::is_control) {
            return None;
        }
        let Some(acento) = self.muerta.take() else {
            return Some(s.to_string());
        };
        let letra = s.chars().next()?;
        Some(con_acento(acento, letra).map_or_else(|| s.to_string(), String::from))
    }
}

impl Drop for Teclado {
    fn drop(&mut self) {
        // SAFETY: son nuestros, y los nulos no se sueltan.
        unsafe {
            if !self.estado.is_null() {
                (self.xkb.xkb_state_unref)(self.estado);
            }
            if !self.mapa.is_null() {
                (self.xkb.xkb_keymap_unref)(self.mapa);
            }
            if !self.contexto.is_null() {
                (self.xkb.xkb_context_unref)(self.contexto);
            }
        }
    }
}

/// La letra con su acento: los de las teclas muertas de un teclado europeo.
fn con_acento(acento: u32, letra: char) -> Option<char> {
    let (desde, hasta) = match acento {
        0xfe50 => ("aeiouAEIOU", "àèìòùÀÈÌÒÙ"),
        0xfe51 => ("aeiouyAEIOUY ", "áéíóúýÁÉÍÓÚÝ´"),
        0xfe52 => ("aeiouAEIOU ", "âêîôûÂÊÎÔÛ^"),
        0xfe53 => ("anoANO ", "ãñõÃÑÕ~"),
        0xfe57 => ("aeiouAEIOU", "äëïöüÄËÏÖÜ"),
        _ => return None,
    };
    desde
        .chars()
        .zip(hasta.chars())
        .find(|(d, _)| *d == letra)
        .map(|(_, h)| h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn un_acento_espera_a_su_letra() {
        assert_eq!(con_acento(0xfe51, 'o'), Some('ó'));
        assert_eq!(con_acento(0xfe57, 'u'), Some('ü'));
        assert_eq!(con_acento(0xfe51, 't'), None);
    }

    /// Con un mapa español de verdad, si esta maquina tiene xkb y sus mapas.
    #[test]
    fn un_teclado_espanol_escribe_en_espanol() {
        let Some(mapa) = mapa_espanol() else {
            eprintln!("no xkb data here: skipped");
            return;
        };
        let mut t = Teclado::nuevo(&mapa).expect("un mapa que xkb acaba de escribir");
        assert_eq!(t.escribe(39).as_deref(), Some("ñ"));
        assert_eq!(t.escribe(40), None, "la tecla del acento espera");
        assert_eq!(t.escribe(24).as_deref(), Some("ó"));
        t.modificadores(1, 0, 0, 0);
        assert_eq!(t.escribe(30).as_deref(), Some("A"));
    }

    fn mapa_espanol() -> Option<String> {
        use xkbcommon_dl::{xkb_keymap_format::*, xkb_rule_names};
        let x = xkbcommon_option()?;
        let vacio = std::ptr::null();
        let nombres = xkb_rule_names {
            rules: vacio,
            model: vacio,
            layout: c"es".as_ptr(),
            variant: vacio,
            options: vacio,
        };
        // SAFETY: los nulos se miran, y lo que se pierde aqui es un test.
        unsafe {
            let c = (x.xkb_context_new)(xkb_context_flags::XKB_CONTEXT_NO_FLAGS);
            if c.is_null() {
                return None;
            }
            let no = xkb_keymap_compile_flags::XKB_KEYMAP_COMPILE_NO_FLAGS;
            let m = (x.xkb_keymap_new_from_names)(c, &nombres, no);
            if m.is_null() {
                return None;
            }
            let s = (x.xkb_keymap_get_as_string)(m, XKB_KEYMAP_FORMAT_TEXT_V1);
            Some(std::ffi::CStr::from_ptr(s).to_str().ok()?.to_string())
        }
    }
}
