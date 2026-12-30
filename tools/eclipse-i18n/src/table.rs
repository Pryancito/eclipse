//! Every UI string, one row each.
//!
//! A row is either a PAIR (`es:` and `en:`, which must differ) or `both:` for a
//! string that is deliberately the same in both languages -- a protocol name
//! like `DHCP`, or a label that is a word Spanish borrowed whole. Writing those
//! two cases differently is what lets
//! `every_pair_differs_in_the_two_languages` be strict: the alternative is an
//! allow-list kept somewhere else, which is one more thing to forget, and a row
//! whose English column was copied from the Spanish one is invisible until
//! somebody runs the client in English.
//!
//! A row may carry `{}` where a name, a count or an error text goes, and the
//! caller fills it in with `str::replace`. That is for a value in the MIDDLE of
//! a sentence, where the two languages do not agree on the order: the English
//! of `nada abre un .{ext}` puts the extension in the same place, but
//! `{prog} no está instalado` and `{prog} is not installed` would not survive
//! being cut into "before" and "after" fragments in every language. A row with
//! a value at one END of it is still written as the fragment and formatted by
//! the caller. `every_row_fills_the_same_holes_in_both_languages` checks that
//! the two columns of a row hold the same number of `{}`.

macro_rules! strings {
    ($(
        $(#[$doc:meta])*
        $key:ident => { $($row:tt)* }
    ),* $(,)?) => {
        /// Every string an Eclipse client can draw.
        ///
        /// A value rather than a method per string: the set of keys has to be
        /// walkable for the tests to check every row, and at this many strings
        /// a method each is a file nobody reads.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        #[allow(non_camel_case_types)]
        pub enum Key {
            $($(#[$doc])* $key,)*
        }

        impl Key {
            /// Every key, in the order the table declares them.
            pub const ALL: &'static [Key] = &[$(Key::$key,)*];

            /// The key's own name, for a test that has to say which row.
            pub fn name(self) -> &'static str {
                match self {
                    $(Key::$key => stringify!($key),)*
                }
            }

            /// `(Spanish, English)`.
            pub(crate) fn pair(self) -> (&'static str, &'static str) {
                match self {
                    $(Key::$key => strings!(@pair $($row)*),)*
                }
            }

            /// Whether the row is deliberately one string for both languages.
            pub fn is_shared(self) -> bool {
                match self {
                    $(Key::$key => strings!(@shared $($row)*),)*
                }
            }
        }
    };

    (@pair es: $es:expr, en: $en:expr $(,)?) => { ($es, $en) };
    (@pair both: $both:expr $(,)?) => { ($both, $both) };
    (@shared es: $es:expr, en: $en:expr $(,)?) => { false };
    (@shared both: $both:expr $(,)?) => { true };
}

strings! {
    // ── the application menu and the runner ──────────────────────────────
    apps_title => { es: "aplicaciones", en: "applications" },
    apps_search => { es: "buscar aplicaciones", en: "search apps" },
    apps_other => { es: "Otros", en: "Other" },
    apps_empty => { es: "Sin aplicaciones", en: "No applications" },
    apps_back => { es: "Volver", en: "Back" },
    run_title => { es: "ejecutar", en: "run" },
    /// The runner's shortcut, as labwc's rc.xml binds it (`A-space`).
    run_key => { es: "ALT+ESPACIO", en: "ALT+SPACE" },
    /// The key the selected launcher row answers to, in caps (tecno).
    enter_key => { es: "INTRO", en: "ENTER" },
    run_hint => { es: "escribe para buscar o ejecutar", en: "type to search or run" },
    run_command => { es: "ejecutar orden", en: "run command" },
    run_empty => { es: "sin resultados", en: "no results" },
    run_keys => { es: "Intro ejecuta   Esc cierra", en: "Enter runs   Esc closes" },
    run_reload => { es: "recargar labwc", en: "reload labwc" },
    run_copies => { es: "Intro copia", en: "Enter copies" },

    // ── the power menu ───────────────────────────────────────────────────
    power_lock => { es: "bloquear", en: "lock" },
    power_logout => { es: "cerrar sesión", en: "log out" },
    power_reboot => { es: "reiniciar", en: "reboot" },
    power_shutdown => { es: "apagar", en: "shut down" },

    // ── the calendar ─────────────────────────────────────────────────────
    /// Header of the week-number column, one letter.
    cal_week => { es: "s", en: "w" },
    /// The calendar's today button, and lunarfile's date column (`hoy
    /// 10:40`). Shared for the reason `word_of` is: one word, one row.
    word_today => { es: "hoy", en: "today" },
    /// `día 203` / `day 203`, the day-of-year label.
    cal_day_of_year => { es: "día", en: "day" },

    // ── the lock screen ──────────────────────────────────────────────────
    lock_state => { es: "BLOQUEADO", en: "LOCKED" },
    lock_hint => {
        es: "pulsa una tecla o haz clic para volver",
        en: "press a key or click to return",
    },
    /// `desde las 10:24 · hace 12 min` / `since 10:24 · for 12 min`.
    lock_since => { es: "desde las {} · {}", en: "since {} · {}" },
    lock_just_now => { es: "ahora mismo", en: "just now" },
    /// `jueves 5 de noviembre de 2026` / `Thursday 5 November 2026`: el día,
    /// el mes y el año, que no van en el mismo orden en los dos idiomas.
    lock_date => { es: "{} de {} de {}", en: "{} {} {}" },
    /// `hace 1 h 05 min` / `for 1 h 05 min`.
    lock_for => { es: "hace {}", en: "for {}" },

    // ── screenshots ──────────────────────────────────────────────────────
    /// The pictures folder. This is a PATH component -- it has to match
    /// whatever `xdg-user-dirs` wrote for the language -- and it is also the
    /// label lunarfile's rail puts on that folder, which is why it is one row
    /// rather than two saying the same word.
    pictures_folder => { es: "Imágenes", en: "Pictures" },
    /// The filename stem: `captura-2026-11-05-053112.png`.
    shot_stem => { es: "captura", en: "screenshot" },
    shot_saved => { es: "Captura guardada", en: "Screenshot saved" },
    shot_open_folder => { es: "Abrir carpeta", en: "Open folder" },
    shot_copied => { es: "copiada al portapapeles", en: "copied to the clipboard" },

    // ── lunarclip: the clipboard picker ──────────────────────────────────
    clip_title => { es: "portapapeles", en: "clipboard" },
    /// `12 entradas` / `12 entries` -- the number goes before it.
    clip_entries => { es: "entradas", en: "entries" },
    /// `3 de 12` / `3 of 12`, when the filter is narrowing the list -- and
    /// `90 M de 200 M` in lunarfile's progress line. Shared, hence the name:
    /// it is one word, and two rows holding it would be two places to change.
    word_of => { es: "de", en: "of" },
    clip_filter => { es: "filtrar...", en: "filter..." },
    clip_empty => { es: "el historial está vacío", en: "the history is empty" },
    clip_no_match => { es: "nada coincide", en: "nothing matches" },
    clip_keys => {
        es: "Intro copia  ^/v elige  Esc cierra",
        en: "Enter copies  ^/v picks  Esc closes",
    },
    clip_read_only => {
        es: "sin lunarclip --watch: solo lectura",
        en: "no lunarclip --watch: read only",
    },
    clip_unreadable => { es: "no se puede leer", en: "cannot be read" },
    clip_image => { es: "imagen", en: "image" },

    // ── lunarclip: what it says in a terminal ────────────────────────────
    // The `OK` and `ERR` that start a daemon answer are PROTOCOL -- the other
    // end matches on them with `starts_with(b"OK")` -- so they stay as they
    // are. What follows an `ERR ` is the reason, which is printed to whoever
    // ran the command, so that part is translated.
    clip_one_mode => { es: "solo un modo a la vez", en: "only one mode at a time" },
    clip_dump_needs => {
        es: "--dump necesita RUTA[:ANCHOxALTO]",
        en: "--dump needs PATH[:WIDTHxHEIGHT]",
    },
    /// The option goes after it.
    clip_unknown_option => { es: "opción desconocida", en: "unknown option" },
    /// The words go before it.
    clip_no_bare_args => {
        es: "no toma argumentos sueltos",
        en: "takes no bare arguments",
    },
    clip_source_silent => { es: "la fuente no contestó", en: "the source did not answer" },
    clip_no_seat => {
        es: "no hay wl_seat; sin asiento no hay selección",
        en: "no wl_seat; without a seat there is no selection",
    },
    clip_out_of_range => { es: "fuera de rango", en: "out of range" },
    clip_nothing_to_copy => { es: "nada que copiar", en: "nothing to copy" },
    clip_already_watching => {
        es: "ya hay un lunarclip --watch escuchando",
        en: "a lunarclip --watch is already listening",
    },
    clip_no_compositor => { es: "no encuentro el compositor", en: "cannot find the compositor" },
    /// Added to [`Key::clip_no_compositor`] when the session may simply be down.
    clip_session_up => { es: "(¿está la sesión arriba?)", en: "(is the session up?)" },
    /// `vigilando (socket X, historial Y con N entradas)`.
    clip_watching => { es: "vigilando", en: "watching" },
    clip_history => { es: "historial", en: "history" },
    clip_control_withdrawn => {
        es: "el compositor retiró el control de datos; saliendo",
        en: "the compositor withdrew data control; exiting",
    },
    clip_connection_lost => {
        es: "se perdió la conexión con el compositor",
        en: "lost the connection to the compositor",
    },
    clip_stdin_failed => {
        es: "no se pudo leer la entrada estándar",
        en: "could not read standard input",
    },
    /// What the daemon answered, when it was not an `OK`.
    clip_daemon_said => { es: "el demonio dijo", en: "the daemon said" },

    // ── lunarnet: the window ─────────────────────────────────────────────
    net_title => { es: "RED", en: "NETWORK" },
    /// The three things the window edits. The same in both: these are
    /// protocol names.
    net_subtitle => { both: "IPv4 · IPv6 · DNS" },
    net_keys => {
        es: "Tab campo · ←→ modo · Intro aplicar · Esc cerrar",
        en: "Tab field · ←→ mode · Enter applies · Esc closes",
    },
    net_no_ifaces => { es: "no hay interfaces de red", en: "no network interfaces" },

    // ── lunarnet: what an interface is doing now ─────────────────────────
    net_state_up => { es: "conectada", en: "connected" },
    net_state_dormant => { es: "en espera", en: "dormant" },
    net_state_down => { es: "sin conexión", en: "no link" },
    net_state_unknown => { es: "sin estado", en: "no state" },

    // ── lunarburner: writing an image to a USB stick ─────────────────────
    /// The window's title.
    burner_title => { es: "GRABAR USB", en: "BURN USB" },
    /// What it writes, beside the title. The same in both: file extensions.
    burner_subtitle => { both: "ISO · IMG" },
    /// The keys, in the head of the window.
    burner_keys => {
        es: "Tab mover · Espacio marcar · Intro grabar · Esc salir",
        en: "Tab move · Space mark · Enter burn · Esc close",
    },
    /// The button that opens the file chooser.
    burner_choose => { es: "Elegir…", en: "Choose…" },
    /// What the field says while no image has been chosen.
    burner_no_image => { es: "ninguna imagen elegida", en: "no image chosen" },
    /// An image that is named but is not there (it was moved, or mistyped).
    burner_image_missing => { es: "esa imagen no existe", en: "that image is not there" },
    /// The section with the sticks that are plugged in.
    burner_sticks => { es: "Pendrives", en: "USB sticks" },
    /// Said when nothing is marked: the window has an image and a list, and
    /// is waiting to be told where it goes.
    burner_pick_sticks => {
        es: "Marca el pendrive que se va a grabar",
        en: "Mark the stick to write to",
    },
    /// Said when the image is bigger than the smallest marked stick.
    burner_too_small => {
        es: "La imagen no cabe en un pendrive marcado",
        en: "The image does not fit on a marked stick",
    },
    /// Where the list says there is nothing to write to.
    burner_none => {
        es: "No hay ningún pendrive enchufado",
        en: "No USB stick is plugged in",
    },
    /// Under that: how a disk says it is one.
    burner_none_how => {
        es: "ningún disco de /sys/block dice removable=1",
        en: "no disk of /sys/block says removable=1",
    },
    /// Beside a stick that has something mounted: it is unmounted first.
    burner_mounted => { es: "montado", en: "mounted" },
    /// The button that looks at the list again.
    burner_rescan => { es: "Actualizar", en: "Refresh" },
    /// The button that starts writing, and the one that goes on from the
    /// question.
    burner_burn => { es: "Grabar", en: "Burn" },
    /// The question before anything is written.
    burner_confirm => {
        es: "Se borrará todo lo que haya en:",
        en: "Everything on these is lost:",
    },
    /// Its answers.
    burner_confirm_yes => { es: "Sí, grabar", en: "Yes, burn" },
    /// The phases of a disk, in its row.
    burner_writing => { es: "Escribiendo", en: "Writing" },
    burner_checking => { es: "Comprobando", en: "Checking" },
    /// How a disk ends.
    burner_ok => { es: "Grabado y comprobado", en: "Burnt and checked" },
    burner_failed => { es: "Falló", en: "Failed" },
    /// The button once it is done. While it writes, the one that stops it
    /// is `file_btn_cancel`, the same word the rest of the desktop uses.
    burner_close => { es: "Cerrar", en: "Close" },
    /// Said once a stick is written: its partitions are the new ones.
    burner_reread => {
        es: "Tabla de particiones releída",
        en: "Partition table read again",
    },
    /// And when that could not be done, which is why a stick may have to be
    /// pulled out and put back before it can be mounted.
    burner_reread_failed => {
        es: "No se pudo releer la tabla: desenchúfalo y vuelve a enchufarlo",
        en: "The partition table could not be read again: unplug it and plug it back",
    },
    net_unapplied => { es: "sin aplicar", en: "not applied" },
    net_no_address => { es: "sin dirección", en: "no address" },
    /// ` · vía 192.168.1.1`, the gateway an address goes out through.
    net_via => { es: "vía", en: "via" },
    /// Prefix of the read-only value beside a section's title, with its
    /// trailing space: `ahora 192.168.1.20/24`.
    net_now => { es: "ahora ", en: "now " },

    // ── lunarnet: the modes ──────────────────────────────────────────────
    net_mode => { es: "Modo", en: "Mode" },
    /// Protocol names, the same in both languages.
    net_mode_dhcp => { both: "DHCP" },
    net_mode_dhcpv6 => { both: "DHCPV6" },
    /// Spanish borrowed this one whole, and it is a mode name in caps.
    net_mode_manual => { both: "MANUAL" },
    net_mode_off => { es: "APAGADO", en: "OFF" },
    net_mode_auto => { es: "AUTOMÁTICO", en: "AUTOMATIC" },

    // ── lunarnet: the fields ─────────────────────────────────────────────
    net_addr_prefix => { es: "Dirección / prefijo", en: "Address / prefix" },
    net_gateway => { es: "Puerta de enlace", en: "Gateway" },
    net_ph_dhcp => { es: "la da el servidor DHCP", en: "the DHCP server gives it" },
    net_ph_no_v4 => { es: "sin IPv4", en: "no IPv4" },
    net_ph_slaac => { es: "automática (SLAAC)", en: "automatic (SLAAC)" },
    net_ph_router => { es: "la anuncia el router", en: "the router announces it" },
    net_ph_dhcpv6 => { es: "la da el servidor DHCPv6", en: "the DHCPv6 server gives it" },
    net_dns_none => { es: "ninguno", en: "none" },
    net_dns_servers => { es: "Servidores", en: "Servers" },
    net_dns_ph => {
        es: "vacío: los que dé DHCP  (1.1.1.1 2606:4700::1111)",
        en: "empty: whatever DHCP gives  (1.1.1.1 2606:4700::1111)",
    },
    /// `192.168.1.1  (opcional)` -- the parenthesis beside an example
    /// address, which is the only part of the placeholder that is a word.
    net_optional => { es: "opcional", en: "optional" },
    net_dns_hint => {
        es: "separados por espacios; IPv4 e IPv6 mezclados",
        en: "space-separated; IPv4 and IPv6 mixed",
    },

    // ── lunarnet: the footer ─────────────────────────────────────────────
    net_apply => { es: "Aplicar", en: "Apply" },
    net_apply_caps => { es: "APLICAR", en: "APPLY" },
    net_undo_caps => { es: "DESHACER", en: "UNDO" },
    net_saved_in => {
        es: "los cambios se guardan en /etc/eclipse/network",
        en: "changes are saved in /etc/eclipse/network",
    },
    net_saved_applied => { es: "guardado y aplicado", en: "saved and applied" },
    net_saved_no_service => {
        es: "guardado; el servicio de red no arranca, se aplicará al arrancar",
        en: "saved; the network service will not start, it will be applied at boot",
    },
    /// `wlan0: vuelve a lo que dice el archivo` -- the interface name goes
    /// before it.
    net_reverted => {
        es: "vuelve a lo que dice el archivo",
        en: "back to what the file says",
    },
    /// The error text goes after it.
    net_save_failed => {
        es: "no se pudo guardar /etc/eclipse/network",
        en: "could not save /etc/eclipse/network",
    },

    // ── lunarnet: why a field does not make sense ────────────────────────
    // These are `netconf::check`'s answers. They live here and not there so
    // that the validation stays language-free: it says WHICH field and WHY by
    // key, and the window renders it in the language the session is in.
    net_bad_v4_cidr => {
        es: "no es una dirección IPv4 con prefijo (192.168.1.20/24)",
        en: "not an IPv4 address with a prefix (192.168.1.20/24)",
    },
    net_bad_v6_cidr => {
        es: "no es una dirección IPv6 con prefijo (2001:db8::20/64)",
        en: "not an IPv6 address with a prefix (2001:db8::20/64)",
    },
    net_bad_addr_reserved => {
        es: "esa dirección no se puede dar a una interfaz",
        en: "that address cannot be given to an interface",
    },
    net_bad_prefix4 => {
        es: "el prefijo tiene que estar entre 1 y 32",
        en: "the prefix has to be between 1 and 32",
    },
    net_bad_prefix6 => {
        es: "el prefijo tiene que estar entre 1 y 128",
        en: "the prefix has to be between 1 and 128",
    },
    net_bad_gw4 => { es: "no es una dirección IPv4", en: "not an IPv4 address" },
    net_bad_gw6 => { es: "no es una dirección IPv6", en: "not an IPv6 address" },
    net_bad_gw_is_self => {
        es: "la puerta de enlace no puede ser la propia dirección",
        en: "the gateway cannot be the address itself",
    },
    net_bad_gw_offnet => {
        es: "la puerta de enlace no está en la red de la dirección",
        en: "the gateway is not on the address's network",
    },
    net_bad_dns => {
        es: "hay un servidor DNS que no es una dirección",
        en: "one of the DNS servers is not an address",
    },
    // ── lunarfile: the browser and the file chooser ──────────────────────
    file_preview => { es: "Vista previa", en: "Preview" },
    file_places => { es: "Lugares", en: "Places" },
    file_col_name => { es: "Nombre", en: "Name" },
    file_col_size => { es: "Tamaño", en: "Size" },
    /// Also `Modificado 3 oct` under the preview, with the date after it.
    file_col_modified => { es: "Modificado", en: "Modified" },
    /// The header chip of `--pick`. Capitals in both languages: it is a chip.
    file_chip_pick => { es: "SELECTOR", en: "CHOOSER" },
    file_chip_save => { es: "GUARDAR", en: "SAVE" },
    file_title_save => { es: "Guardar en", en: "Save in" },
    file_title_browse => { es: "Archivos", en: "Files" },
    file_title_pick => { es: "Elegir archivo", en: "Choose file" },
    file_label_rename => { es: "Renombrar:", en: "Rename:" },
    file_label_newdir => { es: "Carpeta:", en: "Folder:" },
    file_label_name => { es: "Nombre:", en: "Name:" },
    file_label_filter => { es: "Filtro:", en: "Filter:" },
    file_btn_cancel => { es: "Cancelar", en: "Cancel" },
    /// The primary button, and the menu's first action. `--multiple` puts the
    /// number of marked files after it.
    file_btn_open => { es: "Abrir", en: "Open" },
    file_btn_replace => { es: "Reemplazar", en: "Replace" },
    file_btn_save => { es: "Guardar", en: "Save" },

    // ── lunarfile: the preview column ────────────────────────────────────
    /// A folder with nothing in it, and one whose only entries are dotfiles.
    file_dir_empty => { es: "Carpeta vacía", en: "Empty folder" },
    file_dir_hidden_only => { es: "Sólo ocultos", en: "Hidden only" },
    file_unreadable => { es: "No se puede leer", en: "Cannot be read" },
    file_no_preview => { es: "Sin vista previa", en: "No preview" },
    /// `+12 más`: the count goes before it.
    file_more => { es: "más", en: "more" },
    /// What something is, as the preview names it. `file_folder` is also the
    /// rail's and the details' word for a directory.
    file_folder => { es: "Carpeta", en: "Folder" },
    file_kind_image => { es: "Imagen", en: "Image" },
    file_kind_document => { es: "Documento", en: "Document" },
    file_kind_archive => { es: "Archivo comprimido", en: "Compressed archive" },
    file_kind_disk => { es: "Imagen de disco", en: "Disk image" },
    file_kind_driver => { es: "Driver de dispositivo", en: "Device driver" },
    file_kind_media => { es: "Multimedia", en: "Media" },
    file_kind_code => { es: "Código", en: "Code" },
    file_kind_other => { es: "Archivo", en: "File" },
    /// Counted: `3 carpetas · 12 archivos`.
    file_n_folder => { es: "carpeta", en: "folder" },
    file_n_folders => { es: "carpetas", en: "folders" },
    file_n_file => { es: "archivo", en: "file" },
    file_n_files => { es: "archivos", en: "files" },

    // ── lunarfile: the footer ────────────────────────────────────────────
    file_hint_save => {
        es: "Intro guardar  Esc cancelar  <- subir  . ocultos",
        en: "Enter save  Esc cancel  <- up  . hidden",
    },
    file_hint_many => {
        es: "Espacio marcar  Intro aceptar  Esc cancelar  <- subir",
        en: "Space mark  Enter accept  Esc cancel  <- up",
    },
    file_hint_open => {
        es: "Intro elegir  Esc cancelar  <- subir  . ocultos",
        en: "Enter choose  Esc cancel  <- up  . hidden",
    },
    file_hint_edit => {
        es: "Intro aceptar  Esc cancelar",
        en: "Enter accept  Esc cancel",
    },
    file_hint_browse => {
        es: "Intro abrir  F2 renombrar  F5/F6 copiar/cortar  Insert pegar  F7 carpeta  Supr papelera  Menú acciones",
        en: "Enter open  F2 rename  F5/F6 copy/cut  Insert paste  F7 folder  Del trash  Menu actions",
    },
    /// `3 marcados`, `12 elementos`: the count goes before them.
    file_marked => { es: "marcados", en: "marked" },
    file_items => { es: "elementos", en: "items" },
    file_cut => { es: "Cortado", en: "Cut" },
    file_copied => { es: "Copiado", en: "Copied" },
    file_paste_here => { es: "Insert pega aquí", en: "Insert pastes here" },

    // ── lunarfile: what it says went wrong ───────────────────────────────
    /// The filename goes before these three.
    file_exists_enter => {
        es: "ya existe: Intro para reemplazarlo",
        en: "already exists: Enter to replace it",
    },
    file_exists_enter_again => {
        es: "ya existe: Intro otra vez para reemplazarlo",
        en: "already exists: Enter again to replace it",
    },
    file_is_a_folder => {
        es: "es una carpeta: -> para entrar",
        en: "is a folder: -> to enter it",
    },
    file_type_a_name => { es: "escribe un nombre", en: "type a name" },
    /// `como mucho 64 archivos`: the count and `file_n_files` go after it.
    file_at_most => { es: "como mucho", en: "at most" },
    file_no_opener => {
        es: "nada abre un .{} (ver /etc/eclipse/openers)",
        en: "nothing opens a .{} (see /etc/eclipse/openers)",
    },
    file_no_extension => {
        es: "sin extensión: nada sabe abrirlo",
        en: "no extension: nothing knows how to open it",
    },
    file_not_installed => { es: "{} no está instalado", en: "{} is not installed" },

    // ── lunarfile: the action menu ───────────────────────────────────────
    file_op_rename => { es: "Renombrar", en: "Rename" },
    /// Also the browser's context menu, which Servo hands over in English.
    word_copy => { es: "Copiar", en: "Copy" },
    word_cut => { es: "Cortar", en: "Cut" },
    file_op_paste => { es: "Pegar aquí", en: "Paste here" },
    file_op_newdir => { es: "Nueva carpeta", en: "New folder" },
    /// Also `A la papelera: notas.txt` once it is gone.
    file_op_trash => { es: "A la papelera", en: "To the trash" },
    /// The keycaps the menu prints beside the actions. The function keys are
    /// named the same in both languages; these two are not.
    file_key_enter => { es: "Intro", en: "Enter" },
    file_key_del => { es: "Supr", en: "Del" },
    /// `No se pudo mover a la papelera: ...` / `No se pudo: ...`: what failed
    /// and the error go after it.
    file_could_not => { es: "No se pudo", en: "Could not" },
    file_what_trash => { es: "mover a la papelera", en: "move to the trash" },
    file_nothing_to_paste => {
        es: "Nada que pegar: copia o corta algo antes (F5, F6)",
        en: "Nothing to paste: copy or cut something first (F5, F6)",
    },
    file_pick_something => {
        es: "Elige un archivo o una carpeta primero",
        en: "Choose a file or a folder first",
    },
    file_rename_prompt => {
        es: "Escribe el nombre nuevo · Intro renombra · Esc cancela",
        en: "Type the new name · Enter renames · Esc cancels",
    },
    file_newdir_prompt => {
        es: "Nombre de la carpeta · Intro la crea · Esc cancela",
        en: "The folder's name · Enter creates it · Esc cancels",
    },
    /// The name the new-folder field is filled with, which the user then
    /// edits. A name on disk, so it is written in the session's language and
    /// not translated afterwards: the folder keeps the name it was made with.
    file_new_folder_name => { es: "Carpeta nueva", en: "New folder" },
    /// `Copiado: notas.txt · ve a otra carpeta e Insert lo pega`.
    file_held_tail => {
        es: "ve a otra carpeta e Insert lo pega",
        en: "go to another folder and Insert pastes it",
    },
    file_renamed => { es: "Renombrado", en: "Renamed" },
    file_dir_created => { es: "Carpeta creada", en: "Folder created" },

    // ── lunarfile: the paste that runs in the background ─────────────────
    file_job_cancelling => { es: "Cancelando", en: "Cancelling" },
    file_job_moving => { es: "Moviendo", en: "Moving" },
    file_job_copying => { es: "Copiando", en: "Copying" },
    file_job_esc => { es: "Esc cancela", en: "Esc cancels" },
    /// Before the time a paste still needs: `quedan 24 s`.
    file_job_left => { es: "quedan", en: "left" },
    file_job_wait => {
        es: "Espera a que termine la copia en curso (Esc la cancela)",
        en: "Wait for the copy in progress to finish (Esc cancels it)",
    },
    /// The name goes after these two.
    file_pasted => { es: "Pegado", en: "Pasted" },
    file_cancelled => { es: "Cancelado", en: "Cancelled" },
    /// The error goes after it.
    file_paste_failed => { es: "No se pudo pegar", en: "Could not paste" },
    file_copy_error => {
        es: "La copia se detuvo por un error",
        en: "The copy stopped on an error",
    },

    // ── lunarfile: what `fileops` itself refuses ─────────────────────────
    // These are the errors fileops RAISES, as opposed to the system's. They
    // live here for the reason the `net_bad_*` rows do: the file operations
    // stay language-free, and `fileops::message` renders them in the
    // session's language.
    file_err_cancelled => { es: "cancelado", en: "cancelled" },
    file_err_bad_name => { es: "nombre no válido", en: "not a valid name" },
    file_err_self_nest => {
        es: "una carpeta no cabe dentro de sí misma",
        en: "a folder does not fit inside itself",
    },
    file_err_exists => {
        es: "ese nombre ya existe",
        en: "that name is already taken",
    },

    // ── lunarfile: the places rail ───────────────────────────────────────
    // The LABEL only. Which directory each one is stays a list of names in
    // `files::XDG_PLACES`, and that list holds both languages' spellings
    // whatever the session is in: an imported home has `Pictures` in it and a
    // Spanish session still has to find it.
    /// The rail's first entry, and the browser's link back to `about:home`.
    word_home => { es: "Inicio", en: "Home" },
    file_place_root => { es: "Raíz /", en: "Root /" },
    file_place_documents => { es: "Documentos", en: "Documents" },
    /// The folder in the rail, and the title of `about:downloads`.
    word_downloads => { es: "Descargas", en: "Downloads" },
    file_place_music => { es: "Música", en: "Music" },

    // ── lunarfile: the date column (`hoy 10:40` is `word_today`) ─────────
    word_yesterday => { es: "ayer", en: "yesterday" },
    // ── lunarhunter: the schedule section ────────────────────────────────
    www_history => { es: "Historial", en: "History" },
    // ── lunarbg: the tecno wallpaper's readout ───────────────────────────
    // The eight phases of the Moon, as the instrument panel prints them.
    // Written in capitals in both columns because the face has no lower
    // case: it draws capitals the height of a 5x7 cell and nothing else.
    moon_new => { es: "LUNA NUEVA", en: "NEW MOON" },
    moon_waxing_crescent => { es: "LUNA CRECIENTE", en: "WAXING CRESCENT" },
    moon_first_quarter => { es: "CUARTO CRECIENTE", en: "FIRST QUARTER" },
    moon_waxing_gibbous => { es: "GIBOSA CRECIENTE", en: "WAXING GIBBOUS" },
    moon_full => { es: "LUNA LLENA", en: "FULL MOON" },
    moon_waning_gibbous => { es: "GIBOSA MENGUANTE", en: "WANING GIBBOUS" },
    moon_last_quarter => { es: "CUARTO MENGUANTE", en: "LAST QUARTER" },
    moon_waning_crescent => { es: "LUNA MENGUANTE", en: "WANING CRESCENT" },

    // ── lunardesk: the desktop switcher ──────────────────────────────────
    desk_desktops => { es: "ESCRITORIOS", en: "DESKTOPS" },
    desk_keys => {
        es: "1–9 o ←→ elegir · Intro ir · clic en una ventana · Esc cerrar",
        en: "1–9 or ←→ pick · Enter go · click a window · Esc close",
    },
    /// Un escritorio sin ninguna ventana.
    desk_empty => { es: "vacío", en: "empty" },

    // ── lunarnotes: the notification history ─────────────────────────────
    notes_notifications => { es: "AVISOS", en: "NOTIFICATIONS" },
    notes_no_notifications_yet => {
        es: "no ha llegado ningún aviso",
        en: "no notifications yet",
    },
    notes_keys => {
        es: "↑↓ recorrer · Supr borrar todo · Esc cerrar",
        en: "↑↓ scroll · Del clear all · Esc close",
    },
    /// `7 · 2 nuevos` / `7 · 2 new`: el número va delante.
    notes_new => { es: "nuevos", en: "new" },

    // ── lunarhunter: the security panel ──────────────────────────────────
    // Its tabs, the seven domains and their switches, the network tab, the
    // scheduled scans, and what each firewall mode does.
    // Los escaneos programados: el nombre del trabajo, lo que dio y de dónde
    // salió la ejecución.
    hunt_sched_quick => { es: "Rápido", en: "Quick" },
    hunt_sched_full => { es: "Completo", en: "Full" },
    hunt_sched_clean => { es: "limpio", en: "clean" },
    /// `amenazas: 3` / `threats: 3`: el número va detrás.
    hunt_sched_threats => { es: "amenazas:", en: "threats:" },
    hunt_sched_quarantined => { es: "aisladas:", en: "quarantined:" },
    hunt_sched_failed => { es: "falló", en: "failed" },
    /// Quién lanzó la ejecución.
    hunt_sched_manual => { es: "a mano", en: "manual" },
    hunt_sched_clock => { es: "reloj", en: "clock" },
    /// `1.204 arch.` / `1,204 files`: cortado porque la tarjeta no da más.
    hunt_sched_files => { es: "arch.", en: "files" },
    /// Los dos destinos del escaneo que no son una carpeta del usuario.
    hunt_target_all => { es: "Todo (/)", en: "All (/)" },
    /// `3 rutas` / `3 paths`: el número va delante.
    hunt_target_paths => { es: "rutas", en: "paths" },
    hunt_fw_off => { es: "Apagado: no se comprueba nada.", en: "Off: nothing is checked." },
    hunt_fw_report => {
        es: "Aviso: deja pasar y pregunta.",
        en: "Report: lets it through and asks.",
    },
    hunt_net_no_network_monitor => {
        es: "Este núcleo no tiene monitor de red",
        en: "This kernel has no network monitor",
    },
    hunt_net_no_netmon_proc_file => {
        es: "No hay /proc/hunter_net: hace falta un hunter más nuevo.",
        en: "No /proc/hunter_net: a newer hunter is needed.",
    },
    hunt_net_listening => { es: "en escucha", en: "listening" },
    hunt_net_unexpected => { es: "inesperados", en: "unexpected" },
    hunt_net_connections => { es: "conexiones", en: "connections" },
    hunt_net_alerts_on => { es: "Avisos: activados", en: "Alerts: on" },
    hunt_net_alerts_off => { es: "Avisos: desactivados", en: "Alerts: off" },
    hunt_net_loopback_does_not_alert => {
        es: "Los puertos solo de 127.0.0.1 no avisan: no se ven desde la red.",
        en: "Ports on 127.0.0.1 only do not alert: the network cannot reach them.",
    },
    hunt_net_loopback_alerts_too => {
        es: "También avisan los puertos solo de 127.0.0.1.",
        en: "Ports on 127.0.0.1 only alert too.",
    },
    hunt_net_connections_by_process => {
        es: "Conexiones por proceso",
        en: "Connections by process",
    },
    hunt_net_no_socket_held => {
        es: "ningún proceso tiene sockets de red",
        en: "no process holds a network socket",
    },
    hunt_net_alert => { es: "¡ALERTA!", en: "ALERT!" },
    hunt_net_listen => { es: "escucha", en: "listen" },
    hunt_net_connected => { es: "conexión", en: "connected" },
    hunt_net_expected_ports_etc_hunter_ports => {
        es: "Puertos esperados (/etc/hunter/ports)",
        en: "Expected ports (/etc/hunter/ports)",
    },
    hunt_net_remove => { es: "Quitar", en: "Remove" },
    hunt_net_more_hunterctl_net => { es: "más (hunterctl net)", en: "more (hunterctl net)" },
    hunt_net_alerts_since_boot => { es: "avisos desde el arranque", en: "alerts since boot" },
    hunt_sched_schedule_saved => { es: "programación guardada", en: "schedule saved" },
    hunt_sched_no_etc_hunter_schedule => {
        es: "No hay /etc/hunter/schedule",
        en: "No /etc/hunter/schedule",
    },
    hunt_sched_image_predates_scans => {
        es: "Esta imagen es anterior a los escaneos programados.",
        en: "This image predates scheduled scans.",
    },
    hunt_sched_service_runs_them => {
        es: "Los lanza el servicio hunter-scheduler, sin esta ventana.",
        en: "The hunter-scheduler service runs them, window or not.",
    },
    hunt_sched_runs_when_back => {
        es: "Si el equipo está apagado a esa hora, se hacen al volver.",
        en: "If the machine is off then, they run when it is back.",
    },
    hunt_sched_scheduled_scan_running => {
        es: "escaneo programado en curso",
        en: "scheduled scan running",
    },
    hunt_sched_none_has_run_yet => {
        es: "todavía no se ha hecho ninguno",
        en: "none has run yet",
    },
    hunt_sched_run_now => { es: "Ejecutar ahora", en: "Run now" },
    hunt_sched_disabled => { es: "desactivado", en: "disabled" },
    hunt_sched_next_now => { es: "próximo: ahora", en: "next: now" },
    hunt_sched_next => { es: "próximo:", en: "next:" },
    hunt_sched_off => { es: "no", en: "off" },
    hunt_sched_daily => { es: "diario", en: "daily" },
    hunt_sched_weekly => { es: "semanal", en: "weekly" },
    hunt_sched_on_a_finding => { es: "Si encuentra algo:", en: "On a finding:" },
    hunt_sched_alert => { es: "avisar", en: "alert" },
    hunt_sched_quarantine => { es: "cuarentena", en: "quarantine" },

    hunt_tab_overview => { es: "Resumen", en: "Overview" },
    hunt_tab_protection => { es: "Protección", en: "Protection" },
    hunt_tab_events => { es: "Eventos", en: "Events" },
    hunt_tab_scan => { es: "Escaneo", en: "Scan" },
    hunt_tab_quarantine => { es: "Cuarentena", en: "Quarantine" },
    hunt_tab_signatures => { es: "Firmas", en: "Signatures" },
    hunt_tab_programs => { es: "Programas", en: "Programs" },
    hunt_tab_scheduled => { es: "Programados", en: "Scheduled" },
    hunt_tab_network => { es: "Red", en: "Network" },
    hunt_tab_firewall => { es: "Cortafuegos", en: "Firewall" },
    hunt_dom_per_process_system_calls => {
        es: "llamadas al sistema por proceso",
        en: "per-process system calls",
    },
    hunt_dom_writable_executable_memory_w_x => {
        es: "memoria escribible y ejecutable (W^X)",
        en: "writable + executable memory (W^X)",
    },
    hunt_dom_which_programs_may_run => {
        es: "qué programas pueden ejecutarse",
        en: "which programs may run",
    },
    hunt_dom_heuristics_floods_fork_bombs => {
        es: "heurísticas: floods, fork-bombs",
        en: "heuristics: floods, fork bombs",
    },
    hunt_dom_sha_256_of_pinned_programs => {
        es: "SHA-256 de los programas fijados",
        en: "SHA-256 of pinned programs",
    },
    hunt_dom_signature_antivirus_at_exec => {
        es: "antivirus por firmas al ejecutar",
        en: "signature antivirus at exec",
    },
    hunt_dom_ransomware_and_process_injection => {
        es: "ransomware e inyección en procesos",
        en: "ransomware and process injection",
    },
    hunt_sw_learning => { es: "aprendizaje", en: "learning" },
    hunt_sw_trust_new_programs_on_first_use => {
        es: "confiar en lo nuevo al primer uso",
        en: "trust new programs on first use",
    },
    hunt_sw_anomaly_detection => { es: "detección de anomalías", en: "anomaly detection" },
    hunt_sw_flood_and_fork_bomb_counters => {
        es: "contadores de floods y fork-bombs",
        en: "flood and fork-bomb counters",
    },
    hunt_sw_privileged_deny => { es: "denegar privilegiadas", en: "privileged deny" },
    hunt_sw_modules_bpf_kexec_ptrace => {
        es: "módulos, bpf, kexec, ptrace",
        en: "modules, bpf, kexec, ptrace",
    },
    hunt_sw_require_hash => { es: "exigir hash", en: "require hash" },
    hunt_sw_an_unpinned_program_is_a_violation => {
        es: "un programa sin fijar es una violación",
        en: "an unpinned program is a violation",
    },
    hunt_sw_scan_usb => { es: "escanear USB", en: "scan USB" },
    hunt_sw_scan_every_stick_on_mount => {
        es: "escanear cada pendrive al montarlo",
        en: "scan every stick or disk when mounted",
    },
    hunt_sw_lock_usb => { es: "bloquear USB", en: "lock USB" },
    hunt_sw_nothing_runs_from_usb_unscanned => {
        es: "nada se ejecuta del USB sin escanear",
        en: "nothing runs from USB until scanned",
    },

    hunt_root_required => { es: "hace falta root", en: "root required" },
    hunt_proc_hunter_not_responding => {
        es: "/proc/hunter no responde",
        en: "/proc/hunter not responding",
    },
    hunt_sealed_cannot_relax => {
        es: "sellado: no se puede relajar",
        en: "sealed: cannot relax",
    },
    hunt_applied => { es: "aplicado", en: "applied" },
    hunt_scan_cancelled => { es: "escaneo cancelado", en: "scan cancelled" },
    hunt_no_threats_in => { es: "sin amenazas en", en: "no threats in" },
    hunt_threats_found => { es: "amenazas encontradas", en: "threats found" },
    hunt_click_again_to_confirm => {
        es: "pulsa otra vez para confirmar",
        en: "click again to confirm",
    },
    hunt_sealed_cannot_allow => {
        es: "sellado: no se puede permitir",
        en: "sealed: cannot allow",
    },
    hunt_there_is_no_hunter_to_read => {
        es: "no hay hunter que leer",
        en: "there is no hunter to read",
    },
    hunt_report_saved_to => { es: "informe guardado en", en: "report saved to" },
    hunt_sure => { es: "¿seguro?", en: "sure?" },
    hunt_exposed => { es: "Expuesto:", en: "Exposed:" },
    hunt_domain_s_off => { es: "dominio(s) apagado(s)", en: "domain(s) off" },
    hunt_protected_everything_enforces => {
        es: "Protegido: todo bloquea",
        en: "Protected: everything enforces",
    },
    hunt_watching => { es: "Vigilando:", en: "Watching:" },
    hunt_domain_s_only_report => { es: "dominio(s) solo avisan", en: "domain(s) only report" },
    hunt_sealed => { es: "sellado", en: "sealed" },
    hunt_read_only_not_root => {
        es: "solo lectura (no eres root)",
        en: "read only (not root)",
    },
    hunt_this_kernel_has_no_hunter => {
        es: "Este núcleo no tiene hunter",
        en: "This kernel has no hunter",
    },
    hunt_exec_allowlist => { es: "lista de ejecución", en: "exec allowlist" },
    hunt_active => { es: "activa", en: "active" },
    hunt_inactive => { es: "inactiva", en: "inactive" },
    hunt_seal => { es: "sello", en: "seal" },
    hunt_events => { es: "eventos", en: "events" },
    hunt_blocked => { es: "bloqueos", en: "blocked" },
    hunt_warnings => { es: "avisos", en: "warnings" },
    hunt_critical => { es: "críticos", en: "critical" },
    hunt_signatures => { es: "firmas", en: "signatures" },
    hunt_detections => { es: "detecciones", en: "detections" },
    hunt_pinned_programs => { es: "programas fijados", en: "pinned programs" },
    hunt_quarantined => { es: "en cuarentena", en: "quarantined" },
    hunt_quick_actions => { es: "Acciones rápidas", en: "Quick actions" },
    hunt_scan_home => { es: "Escanear inicio", en: "Scan home" },
    hunt_update_signatures => { es: "Actualizar firmas", en: "Update signatures" },
    hunt_lockdown => { es: "Blindar", en: "Lockdown" },
    hunt_export_report => { es: "Exportar informe", en: "Export report" },
    hunt_latest_alerts => { es: "Últimas alertas", en: "Latest alerts" },
    hunt_no_alerts => { es: "sin alertas", en: "no alerts" },
    hunt_removable_devices => { es: "Dispositivos extraíbles", en: "Removable devices" },
    hunt_scan => { es: "Escanear", en: "Scan" },
    hunt_domains => { es: "Dominios", en: "Domains" },
    hunt_switches => { es: "Interruptores", en: "Switches" },
    hunt_save_as_boot_policy => {
        es: "Guardar como política de arranque",
        en: "Save as boot policy",
    },
    hunt_apply_policy_conf => { es: "Aplicar policy.conf", en: "Apply policy.conf" },
    hunt_seal_2 => { es: "Sellar", en: "Seal" },
    hunt_all => { es: "Todos", en: "All" },
    hunt_alerts => { es: "Alertas", en: "Alerts" },
    hunt_critical_2 => { es: "Críticos", en: "Critical" },
    hunt_dropped => { es: "descartados", en: "dropped" },
    hunt_in_the_ring => { es: "en el anillo", en: "in the ring" },
    hunt_no_events => { es: "sin eventos", en: "no events" },
    hunt_what_to_scan => { es: "Qué escanear:", en: "What to scan:" },
    hunt_automatic_quarantine => { es: "Cuarentena automática", en: "Automatic quarantine" },
    hunt_listing_files => { es: "listando archivos...", en: "listing files..." },
    hunt_threats => { es: "amenazas", en: "threats" },
    hunt_unreadable => { es: "ilegibles", en: "unreadable" },
    hunt_quarantine_all => { es: "Cuarentena a todo", en: "Quarantine all" },
    hunt_the_quarantine_is_empty => {
        es: "la cuarentena está vacía",
        en: "the quarantine is empty",
    },
    hunt_restore => { es: "Restaurar", en: "Restore" },
    hunt_signatures_loaded => { es: "firmas cargadas", en: "signatures loaded" },
    hunt_by_sha_256_hash => { es: "por hash SHA-256", en: "by SHA-256 hash" },
    hunt_byte_patterns => { es: "patrones de bytes", en: "byte patterns" },
    hunt_update_now => { es: "Actualizar ahora", en: "Update now" },
    hunt_feeds_etc_hunter_feeds => {
        es: "Fuentes (/etc/hunter/feeds)",
        en: "Feeds (/etc/hunter/feeds)",
    },
    hunt_none => { es: "ninguna", en: "none" },
    hunt_trusted => { es: "de confianza", en: "trusted" },
    hunt_learned => { es: "aprendidos", en: "learned" },
    hunt_blacklisted => { es: "lista negra", en: "blacklisted" },
    hunt_pinned_kernel_disk => { es: "fijados núcleo/disco", en: "pinned kernel/disk" },
    hunt_verify_integrity => { es: "Verificar integridad", en: "Verify integrity" },
    hunt_enforce_waits_for_you => {
        es: "Bloqueo: espera tu respuesta",
        en: "Enforce: waits for you",
    },
    hunt_then_blocks => { es: ", si no, bloquea.", en: ", then blocks." },
    hunt_questions => { es: "Preguntas", en: "Questions" },
    hunt_allow => { es: "¿Permitir que", en: "Allow" },
    hunt_to_connect_to_the_network => {
        es: "se conecte a la red?",
        en: "to connect to the network?",
    },
    hunt_to_listen_on_port => { es: "escuche en el puerto", en: "to listen on port" },
    hunt_block => { es: "Bloquear", en: "Block" },
    hunt_allow_2 => { es: "Permitir", en: "Allow" },
    hunt_ignore => { es: "Ignorar", en: "Ignore" },
    hunt_attempt_s => { es: "intento(s)", en: "attempt(s)" },
    hunt_ago => { es: "hace", en: "ago" },
    hunt_and => { es: "y", en: "and" },
    hunt_rules => { es: "Reglas", en: "Rules" },
    hunt_allowed => { es: "permitido", en: "allowed" },
    hunt_blocked_2 => { es: "bloqueado", en: "blocked" },
    hunt_both => { es: "ambas", en: "both" },
    hunt_out => { es: "salida", en: "out" },
    hunt_in => { es: "entrada", en: "in" },
    hunt_forget => { es: "Olvidar", en: "Forget" },
    hunt_hunter_rejected_the_change => {
        es: "hunter rechazó el cambio; no se aplicó nada",
        en: "hunter rejected the change; nothing was applied",
    },
    hunt_the_command_failed_see_the_console => {
        es: "la orden falló (ver la consola)",
        en: "the command failed (see the console)",
    },
    hunt_fw_applied_and_saved => {
        es: "aplicado y guardado en /etc/hunter/firewall",
        en: "applied and saved to /etc/hunter/firewall",
    },
    hunt_saved_applied_at_boot => {
        es: "guardado en /etc/hunter/policy.conf: se aplicará al arrancar",
        en: "saved to /etc/hunter/policy.conf: applied at boot",
    },
    hunt_no_hunter_proc_file => {
        es: "No hay /proc/hunter. lunarhunter necesita el núcleo de Eclipse OS.",
        en: "No /proc/hunter. lunarhunter needs the Eclipse OS kernel.",
    },
    hunt_no_device_mounted_they_are_scanned => {
        es: "ningún dispositivo montado: se escanean al conectarlos",
        en: "no device mounted: they are scanned when plugged in",
    },
    hunt_no_device_mounted_scan_usb_is_off => {
        es: "ningún dispositivo montado (escanear USB está apagado)",
        en: "no device mounted (scan USB is off)",
    },
    hunt_sealing_is_one_way => {
        es: "Sellar es de un solo sentido: hasta reiniciar solo se puede endurecer.",
        en: "Sealing is one way: until reboot, settings can only tighten.",
    },
    hunt_quarantine_dir_and_mode => {
        es: "Los archivos están en /var/lib/hunter/quarantine, con permisos 000.",
        en: "Files live in /var/lib/hunter/quarantine, mode 000.",
    },
    hunt_restore_keeps_the_deny => {
        es: "Restaurar no quita la denegación de su ruta hasta reiniciar.",
        en: "Restoring does not lift the deny on its path until reboot.",
    },
    hunt_signature_files_loaded_at_boot => {
        es: "Archivos de firmas (se cargan al arrancar)",
        en: "Signature files (loaded at boot)",
    },
    hunt_save_learned_to_the_whitelist => {
        es: "Guardar aprendidos en la whitelist",
        en: "Save learned to the whitelist",
    },
    hunt_learned_programs_section => {
        es: "Programas aprendidos (confiados al primer uso)",
        en: "Learned programs (trusted on first use)",
    },
    hunt_this_kernel_has_no_firewall => {
        es: "Este núcleo no tiene cortafuegos",
        en: "This kernel has no firewall",
    },
    hunt_no_firewall_proc_file => {
        es: "No hay /proc/hunter_firewall: hace falta un hunter más nuevo.",
        en: "No /proc/hunter_firewall: a newer hunter is needed.",
    },
    hunt_no_program_awaits_an_answer => {
        es: "Ningún programa espera respuesta.",
        en: "No program is waiting for an answer.",
    },
    hunt_no_rules_yet => {
        es: "Todavía no hay reglas: se crean al responder.",
        en: "No rules yet: answering a question makes one.",
    },


    // ── lunarmon: the system monitor ──────────────────────────────────────
    /// `firefox es parte del escritorio: pulsa otra vez para confirmar`. The
    /// name goes FIRST in both languages, so the row is the rest of the
    /// sentence and the caller puts the name in front of it.
    mon_part_of_the_desktop => {
        es: "es parte del escritorio: pulsa otra vez para confirmar",
        en: "is part of the desktop: press again to confirm",
    },
    /// Same shape: the service's name goes first.
    mon_runs_once_at_boot => {
        es: "se ejecuta una vez al arrancar: no se inicia ni se para",
        en: "runs once at boot: it is not started or stopped",
    },
    mon_applications_with_a_window => {
        es: "APLICACIONES · con ventana",
        en: "APPLICATIONS · with a window",
    },
    mon_system => { es: "SISTEMA", en: "SYSTEM" },
    mon_could_not => { es: "no se pudo", en: "could not" },
    mon_pick_a_process_from_the_list => {
        es: "elige un proceso de la lista",
        en: "pick a process from the list",
    },
    mon_eclipse_init_is_not_ended_here => {
        es: "eclipse-init no se termina desde aquí",
        en: "eclipse-init is not ended from here",
    },
    mon_disks => { es: "discos", en: "disks" },
    mon_asked_to_end => { es: "pedido que termine", en: "asked to end" },
    mon_killed => { es: "terminado a la fuerza", en: "killed" },
    mon_eclipse_init_asked_to_start_it => {
        es: "pedido a eclipse-init que lo inicie",
        en: "eclipse-init asked to start it",
    },
    mon_stopped_until_next_boot => {
        es: "parado hasta que se inicie o se reinicie el equipo",
        en: "stopped until started again or the next boot",
    },
    mon_restarting => { es: "reiniciando", en: "restarting" },
    mon_processes => { es: "PROCESOS", en: "PROCESSES" },
    mon_services => { es: "SERVICIOS", en: "SERVICES" },
    mon_up => { es: "encendido", en: "up" },
    mon_load => { es: "carga", en: "load" },
    mon_services_2 => { es: "servicios", en: "services" },
    mon_running => { es: "en marcha", en: "running" },
    mon_in_trouble => { es: "con problemas", en: "in trouble" },
    mon_memory => { es: "MEMORIA", en: "MEMORY" },
    mon_cached => { es: "en caché", en: "cached" },
    mon_free => { es: "libre", en: "free" },
    mon_swap => { es: "intercambio", en: "swap" },
    mon_no_swap => { es: "sin intercambio", en: "no swap" },
    mon_in => { es: "▼ recibe", en: "▼ in" },
    mon_out => { es: "▲ envía", en: "▲ out" },
    mon_no_ipv4_address => { es: "sin dirección IPv4", en: "no IPv4 address" },
    mon_disk => { es: "DISCO", en: "DISK" },
    mon_no_proc_diskstats => {
        es: "el kernel no da /proc/diskstats",
        en: "the kernel gives no /proc/diskstats",
    },
    mon_read => { es: "lee", en: "read" },
    mon_write => { es: "escribe", en: "write" },
    mon_search => { es: "Buscar", en: "Search" },
    mon_type_a_name_or_a_pid => {
        es: "escribe un nombre o un PID",
        en: "type a name or a PID",
    },
    mon_name => { es: "nombre", en: "name" },
    mon_memory_2 => { es: "memoria", en: "memory" },
    mon_sort => { es: "orden", en: "sort" },
    mon_processes_2 => { es: "procesos", en: "processes" },
    mon_with_a_window => { es: "con ventana", en: "with a window" },
    mon_name_2 => { es: "NOMBRE", en: "NAME" },
    mon_threads => { es: "HILOS", en: "THREADS" },
    mon_state => { es: "ESTADO", en: "STATE" },
    mon_time => { es: "TIEMPO", en: "TIME" },
    mon_no_process_matches => { es: "ningún proceso coincide", en: "no process matches" },
    mon_footer_processes_keys => {
        es: "↑↓ elegir · Supr terminar · Mayús+Supr matar · Tab servicios",
        en: "↑↓ pick · Del end · Shift+Del kill · Tab services",
    },
    mon_end => { es: "TERMINAR", en: "END" },
    mon_kill => { es: "MATAR", en: "KILL" },
    mon_service => { es: "SERVICIO", en: "SERVICE" },
    mon_kind => { es: "TIPO", en: "KIND" },
    mon_starts => { es: "ARRANQUES", en: "STARTS" },
    mon_for => { es: "DESDE", en: "FOR" },
    mon_no_services_file_yet => {
        es: "eclipse-init no ha escrito /run/eclipse-init/services",
        en: "eclipse-init has not written /run/eclipse-init/services",
    },
    mon_respawn => { es: "continuo", en: "respawn" },
    mon_once => { es: "una vez", en: "once" },
    mon_respawn_restarted_when_it_ends => {
        es: "continuo: se reinicia si termina",
        en: "respawn: restarted when it ends",
    },
    mon_once_at_boot => { es: "una vez, al arrancar", en: "once, at boot" },
    mon_runs => { es: "ejecuta", en: "runs" },
    mon_kind_2 => { es: "tipo", en: "kind" },
    mon_log => { es: "registro", en: "log" },
    mon_cpu_memory => { es: "CPU · memoria", en: "CPU · memory" },
    mon_last_lines_of_the_log => {
        es: "ÚLTIMAS LÍNEAS DEL REGISTRO",
        en: "LAST LINES OF THE LOG",
    },
    mon_this_service_keeps_no_log => {
        es: "este servicio no guarda registro",
        en: "this service keeps no log",
    },
    mon_the_log_is_empty => { es: "el registro está vacío", en: "the log is empty" },
    mon_footer_services_keys => {
        es: "↑↓ elegir · I iniciar · R reiniciar · P parar (hasta el próximo arranque) · Tab servidores",
        en: "↑↓ pick · I start · R restart · P stop (until the next boot) · Tab servers",
    },
    // The SERVIDORES list: the microkernel's servers, the processes that
    // drive a device the kernel left to userspace.
    mon_servers => { es: "SERVIDORES", en: "SERVERS" },
    mon_servers_2 => { es: "servidores", en: "servers" },
    mon_server => { es: "SERVIDOR", en: "SERVER" },
    mon_device => { es: "DISPOSITIVO", en: "DEVICE" },
    mon_gives => { es: "DA", en: "GIVES" },
    mon_restarts => { es: "REINICIOS", en: "RESTARTS" },
    mon_no_servers => {
        es: "ningún servidor: el núcleo lleva todos sus dispositivos (arranca con udriver= para dejarle uno a un proceso)",
        en: "no servers: the kernel drives all its devices (boot with udriver= to leave one to a process)",
    },
    mon_service_2 => { es: "servicio", en: "service" },
    // The HEAP tab: the kernel heap, from /proc/kheap.
    mon_heap => { both: "HEAP" },
    mon_kernel_heap => { es: "heap del núcleo", en: "kernel heap" },
    // eshell --wayland's viewer bar.
    esh_waiting => { es: "esperando la primera imagen…", en: "waiting for the first frame…" },
    esh_release_kbd => { es: "Ctrl+Alt+Fin suelta el teclado · F11 pantalla completa", en: "Ctrl+Alt+End releases the keyboard · F11 full screen" },
    esh_click_capture => { es: "teclado suelto · clic en la pantalla para devolverlo", en: "keyboard released · click the screen to send it again" },
    // The monitor's ACCESOS tab: who came in by eshell.
    mon_access => { es: "ACCESOS", en: "ACCESS" },
    mon_access_open => { es: "SESIONES ABIERTAS", en: "OPEN SESSIONS" },
    mon_access_open_2 => { es: "abiertas", en: "open" },
    mon_access_open_word => { es: "abierta", en: "open" },
    mon_access_in_today => { es: "entradas hoy", en: "in today" },
    mon_access_refused_today => { es: "rechazadas hoy", en: "refused today" },
    mon_access_record => { es: "REGISTRO", en: "RECORD" },
    mon_access_none_open => { es: "ninguna máquina dentro ahora", en: "no machine inside now" },
    mon_access_none => {
        es: "nadie ha llamado por eshell (el servidor se enciende en Panel › Servicios)",
        en: "nobody has called by eshell (the server is turned on in Panel › Services)",
    },
    mon_access_in => { es: "entra", en: "in" },
    mon_access_out => { es: "sale", en: "out" },
    mon_access_refused => { es: "rechazada", en: "refused" },
    mon_access_cut => { es: "cortada", en: "cut" },
    mon_heap_in_use => { es: "EN USO", en: "IN USE" },
    mon_heap_rounded => { es: "redondeado", en: "rounded" },
    mon_heap_growth => { es: "CRECIMIENTO", en: "GROWTH" },
    mon_heap_grown => { es: "crecido", en: "grown" },
    mon_heap_limit => { es: "techo", en: "ceiling" },
    mon_heap_given_back => { es: "devuelto", en: "given back" },
    mon_heap_refusals => { es: "rechazos", en: "refusals" },
    mon_heap_fragmentation => { es: "FRAGMENTACIÓN", en: "FRAGMENTATION" },
    mon_heap_largest_free => { es: "mayor bloque libre", en: "largest free block" },
    mon_heap_releasable => { es: "devolvible", en: "releasable" },
    mon_heap_front_cache => { es: "cachés por CPU", en: "per-CPU caches" },
    mon_heap_history => { es: "HISTORIA", en: "HISTORY" },
    mon_heap_free_by_size => { es: "LIBRES POR TAMAÑO", en: "FREE BY SIZE" },
    mon_heap_live_by_size => { es: "VIVOS POR TAMAÑO", en: "LIVE BY SIZE" },
    mon_heap_regions => { es: "REGIONES", en: "REGIONS" },
    mon_heap_holders => { es: "QUIEN LO TIENE", en: "WHO HOLDS IT" },
    mon_heap_arena => { both: "arena" },
    mon_heap_none => {
        es: "sin /proc/kheap: este núcleo no da cifras del heap",
        en: "no /proc/kheap: this kernel gives no heap figures",
    },
    mon_program => { es: "programa", en: "program" },
    mon_device_2 => { es: "dispositivo", en: "device" },
    mon_gives_2 => { es: "da al sistema", en: "gives" },
    mon_driver => { both: "driver" },
    mon_restarts_by_init => { es: "reinicios (init)", en: "restarts (init)" },
    mon_restarts_by_stack => { es: "reinicios (pila)", en: "restarts (stack)" },
    /// How the service's last run this boot ended, and how long ago.
    mon_last_death => { es: "última caída", en: "last death" },
    /// The kernel killed it because it stopped answering; `{}` is what it served.
    mon_death_hung => { es: "colgado ({}): lo mató el núcleo", en: "hung ({}): killed by the kernel" },
    mon_death_signal => { es: "señal {}", en: "signal {}" },
    mon_death_exit => { es: "salió con {}", en: "exited with {}" },
    /// `fue hace 3 min` / `3 min ago`.
    mon_death_ago => { es: "fue hace {}", en: "{} ago" },
    /// `eth0 · 52:54:00:12:34:56`, when no interface has the card's MAC yet.
    mon_no_interface_yet => { es: "sin interfaz todavía", en: "no interface yet" },
    mon_no_disk_node => { es: "sin nodo de disco claro", en: "no clear disk node" },
    /// A stack with an address of its own: the kernel has no interface for it.
    mon_own_stack => { es: "pila propia", en: "own stack" },
    /// The same, short, for the list: `pila 10.0.9.15/24`.
    mon_stack => { es: "pila", en: "stack" },
    mon_not_said_yet => { es: "aún no lo ha dicho", en: "not said yet" },
    mon_footer_servers_keys => {
        es: "↑↓ elegir · I iniciar · R reiniciar · P parar (hasta el próximo arranque) · Tab procesos",
        en: "↑↓ pick · I start · R restart · P stop (until the next boot) · Tab processes",
    },
    mon_start => { es: "INICIAR", en: "START" },
    mon_restart => { es: "REINICIAR", en: "RESTART" },
    mon_stop => { es: "PARAR", en: "STOP" },
    mon_system_monitor => { es: "Monitor del sistema", en: "System monitor" },

    // ── lunarpanel: the control panel ────────────────────────────────────
    panel_title => { es: "PANEL DE CONTROL", en: "CONTROL PANEL" },
    panel_keys => {
        es: "↑↓ ajuste · ←→ valor · Tab grupo · Intro aplica · Esc deshace o cierra",
        en: "↑↓ setting · ←→ value · Tab group · Enter applies · Esc undoes or closes",
    },
    /// The search field, empty: `buscar entre 8 claves`.
    panel_search_in => { es: "escribe para buscar entre {} claves", en: "type to search {} settings" },
    panel_results => { es: "resultados", en: "results" },
    panel_no_results => { es: "ninguna clave coincide", en: "no setting matches" },
    /// `8 claves · 5 grupos`.
    panel_settings => { es: "claves", en: "settings" },
    panel_groups => { es: "grupos", en: "groups" },
    panel_warnings => { es: "avisos en claves.d", en: "warnings in claves.d" },
    panel_undone => { es: "cambios deshechos", en: "changes undone" },
    panel_open_caps => { es: "ABRIR", en: "OPEN" },
    panel_on => { es: "sí", en: "on" },
    /// After applying a setting that is read at boot.
    /// While a thread mounts the volume the boot settings live on.
    panel_mounting => { es: "montando {}…", en: "mounting {}…" },
    panel_on_reboot => { es: "se verá al reiniciar", en: "takes effect after a restart" },
    /// `sin aplicar · antes: tecno`: what a held change replaces.
    panel_was => { es: "antes:", en: "was:" },
    // The "Identidad" page (tools/lunarbar/src/identidad.rs, llaves.rs).
    panel_id_identity => { es: "Identidad", en: "Identity" },
    panel_id_identity_help => {
        es: "huella SHA-384 de la raíz · fija al rotar",
        en: "SHA-384 fingerprint of the root · fixed across renewals",
    },
    panel_id_signature => { es: "Firma", en: "Signature" },
    panel_id_keys => { es: "LLAVES", en: "KEYS" },
    panel_id_root => { es: "RAÍZ", en: "ROOT" },
    panel_id_sign => { es: "FIRMA", en: "SIGNING" },
    panel_id_enc => { es: "CIFRADO", en: "ENCRYPTION" },
    panel_id_here => { es: "en este equipo", en: "on this machine" },
    panel_id_away => { es: "apartada", en: "put away" },
    panel_id_root_help => {
        es: "la identidad · solo firma las otras dos",
        en: "the identity · only signs the other two",
    },
    panel_id_sign_help => {
        es: "responde a los retos del faro · caduca a los 90 días",
        en: "answers the beacon's challenges · runs out after 90 days",
    },
    panel_id_enc_help => {
        es: "abre las sesiones eshell con las otras Eclipse",
        en: "opens the eshell sessions with the other Eclipses",
    },
    /// `serie 3`: a key's serial number.
    panel_id_serial => { es: "serie {}", en: "serial {}" },
    /// `71 días` left before a key runs out.
    panel_id_days => { es: "{} días", en: "{} days" },
    panel_id_expired => { es: "caducada", en: "expired" },
    panel_id_no_key => { es: "sin llave", en: "no key" },
    panel_id_renew_soon => {
        es: "caduca pronto: IMPORTAR la raíz y RENOVAR",
        en: "runs out soon: IMPORT the root and RENEW",
    },
    panel_id_export_caps => { es: "EXPORTAR", en: "EXPORT" },
    panel_id_import_caps => { es: "IMPORTAR", en: "IMPORT" },
    panel_id_away_caps => { es: "APARTAR", en: "PUT AWAY" },
    panel_id_renew_caps => { es: "RENOVAR", en: "RENEW" },
    panel_id_rotate_caps => { es: "ROTAR", en: "ROTATE" },
    panel_id_export_confirm => {
        es: "pulsa EXPORTAR otra vez: quien vea el código ES esta máquina · Esc cancela",
        en: "press EXPORT again: whoever sees the code IS this machine · Esc cancels",
    },
    panel_id_export_shown => {
        es: "apúntalo y guárdalo; Esc lo oculta",
        en: "write it down and keep it; Esc hides it",
    },
    panel_id_import_type => {
        es: "escribe el código de 55 letras e Intro · Esc cancela",
        en: "type the 55-letter code and Enter · Esc cancels",
    },
    panel_id_import_bad => {
        es: "el código no es válido: revisa las letras",
        en: "the code is not valid: check the letters",
    },
    panel_id_import_confirm => {
        es: "Intro otra vez: tu raíz actual se sustituye · Esc cancela",
        en: "Enter again: your current root is replaced · Esc cancels",
    },
    /// `identidad importada · huella AFD7-7756-…`.
    panel_id_imported => { es: "identidad importada · huella {}", en: "identity imported · fingerprint {}" },
    panel_id_away_first => {
        es: "antes EXPORTAR: apunta la copia de la raíz",
        en: "EXPORT first: write the root's copy down",
    },
    panel_id_away_confirm => {
        es: "pulsa APARTAR otra vez: la raíz se borra de este equipo · Esc cancela",
        en: "press PUT AWAY again: the root is erased from this machine · Esc cancels",
    },
    panel_id_away_done => {
        es: "raíz apartada: las otras llaves valen hasta que caduquen",
        en: "root put away: the other keys hold until they run out",
    },
    panel_id_away_needs => {
        es: "la raíz está apartada: impórtala para eso",
        en: "the root is put away: import it for that",
    },
    /// `pulsa RENOVAR otra vez…`.
    panel_id_renew_confirm => {
        es: "pulsa {} otra vez: serie nueva, la anterior queda revocada · Esc cancela",
        en: "press {} again: a new serial, the one before is revoked · Esc cancels",
    },
    /// `FIRMA · serie 4`, after a key is renewed.
    panel_id_renewed => { es: "{} · serie {}", en: "{} · serial {}" },
    /// `revocada (serie 1)`: a nearby machine that showed an old key.
    panel_id_revoked => { es: "revocada ({})", en: "revoked ({})" },
    panel_id_visible => { es: "Visible en la red", en: "Visible on the network" },
    panel_id_visible_help => {
        es: "se anuncia por mDNS y lo prueba con su firma; el QR no lleva dirección",
        en: "announced over mDNS and proven with its signature; the QR carries no address",
    },
    panel_id_now_visible => { es: "esta máquina se anuncia en la red local", en: "this machine announces itself on the local network" },
    panel_id_now_hidden => { es: "esta máquina ya no se anuncia", en: "this machine no longer announces itself" },
    /// `solo en la red 192.168.1.0/24`, under the switch when it is on.
    panel_id_visible_in => {
        es: "solo en la red {}",
        en: "only in the network {}",
    },
    panel_id_cloned => {
        es: "esta raíz se hizo en otra máquina",
        en: "this root was made on another machine",
    },
    panel_id_no_network => {
        es: "sin red: conéctate antes de hacerte visible",
        en: "no network: connect before turning visible",
    },
    panel_id_impostor => { es: "¡impostora!", en: "impostor!" },
    panel_id_near => { es: "MÁQUINAS CERCA", en: "MACHINES NEARBY" },
    panel_id_none => { es: "ninguna máquina Eclipse a la vista", en: "no Eclipse machine in sight" },
    panel_id_known => { es: "conocida", en: "known" },
    panel_id_new => { es: "nueva", en: "new" },
    /// `taller-rtx · conocida`, after Enter on a nearby machine.
    panel_id_marked => { es: "{} · conocida", en: "{} · known" },
    panel_id_unmarked => { es: "{} · ya no es conocida", en: "{} · no longer known" },
    panel_id_near_help => {
        es: "↑↓ elegir · Intro la marca como conocida o no · E puede entrar por eshell",
        en: "↑↓ pick · Enter marks it known or not · E may come in by eshell",
    },
    /// The cell at the end of a known machine's row: it may come in by eshell.
    panel_id_enter_caps => { es: "ENTRA", en: "ENTERS" },
    panel_id_enter_on => { es: "{} · puede entrar por eshell", en: "{} · may come in by eshell" },
    panel_id_enter_off => {
        es: "{} · ya no entra: sus sesiones abiertas se cortan",
        en: "{} · no longer comes in: its open sessions are cut",
    },
    panel_id_enter_revoked => {
        es: "{}: su llave está revocada; no puede entrar",
        en: "{}: its key is revoked; it may not come in",
    },
    panel_id_enter_known_first => {
        es: "{}: márcala antes como conocida (Intro)",
        en: "{}: mark it known first (Enter)",
    },
    // The "Dispositivos y drivers" page (tools/lunarbar/src/dispositivos.rs).
    panel_dev_col_where => { es: "DÓNDE", en: "WHERE" },
    panel_dev_col_driver => { both: "DRIVER" },
    panel_dev_user => { es: "en uso · usuario", en: "in use · userspace" },
    panel_dev_stopped => { es: "cedido, parado", en: "handed over, stopped" },
    panel_dev_kernel => { es: "en uso · núcleo", en: "in use · kernel" },
    panel_dev_free => { es: "driver sin activar", en: "driver not enabled" },
    panel_dev_none => { es: "sin driver", en: "no driver" },
    panel_dev_system => { es: "no necesita", en: "needs none" },
    panel_dev_why_user => { es: "Lo lleva su driver de usuario", en: "Its userspace driver runs it" },
    panel_dev_why_stopped => {
        es: "El núcleo lo cedió, pero su servicio no está en marcha",
        en: "The kernel handed it over, but its service is not running",
    },
    panel_dev_why_kernel => { es: "Lo lleva el núcleo", en: "The kernel runs it" },
    panel_dev_why_free => {
        es: "Tiene driver de usuario: actívalo y reinicia",
        en: "It has a userspace driver: enable it and restart",
    },
    panel_dev_why_none => {
        es: "Ningún driver lo reclama; instala uno (.drv) o copia sus ids",
        en: "No driver claims it; install one (.drv) or copy its ids",
    },
    panel_dev_why_system => { es: "No lleva driver propio", en: "It takes no driver of its own" },
    panel_dev_named => {
        es: "pedido en udriver= de rboot.conf",
        en: "asked for in rboot.conf's udriver=",
    },
    panel_dev_enable_caps => { es: "AL USUARIO", en: "TO USERSPACE" },
    panel_dev_return_caps => { es: "AL NÚCLEO", en: "TO THE KERNEL" },
    panel_dev_copy_caps => { es: "COPIAR IDS", en: "COPY IDS" },
    panel_dev_report_caps => { es: "INFORME", en: "REPORT" },
    panel_dev_devices => { es: "dispositivos", en: "devices" },
    panel_dev_with_driver => { es: "con driver", en: "with a driver" },
    panel_dev_no_names => {
        es: "sin pci.ids (hwdata-pci): solo ids",
        en: "no pci.ids (hwdata-pci): ids only",
    },
    panel_dev_no_bus => { es: "no hay bus PCI que leer", en: "no PCI bus to read" },
    panel_dev_install_caps => { es: "INSTALAR DRIVER…", en: "INSTALL DRIVER…" },
    panel_dev_remove_caps => { es: "QUITAR DRIVER", en: "REMOVE DRIVER" },
    panel_inst_title => { es: "INSTALAR DRIVER", en: "INSTALL DRIVER" },
    panel_inst_driver => { both: "Driver" },
    panel_inst_service => { es: "Servicio", en: "Service" },
    panel_inst_driver_hint => {
        es: "Un fichero .drv: el driver de Eclipse OS para este dispositivo.",
        en: "A .drv file: the Eclipse OS driver for this device.",
    },
    panel_inst_no_file => {
        es: "Ningún .drv en ~, ~/Descargas ni ~/Downloads.",
        en: "No .drv file in ~, ~/Descargas or ~/Downloads.",
    },
    panel_inst_service_hint => {
        es: "eclipse-init lo arranca con este nombre y lo relanza si cae.",
        en: "eclipse-init starts it under this name, again if it dies.",
    },
    panel_inst_will => { es: "LO QUE HARÁ", en: "WHAT IT WILL DO" },
    panel_inst_step_copy => { es: "Copia el driver a {}", en: "Copies the driver to {}" },
    panel_inst_step_service => { es: "Crea {}", en: "Creates {}" },
    panel_inst_step_boot => {
        es: "Añade {} a udriver= en rboot.conf (monta /boot/efi)",
        en: "Adds {} to udriver= in rboot.conf (mounts /boot/efi)",
    },
    panel_inst_step_reboot => {
        es: "Al reiniciar, el núcleo deja el dispositivo al driver",
        en: "After a restart, the kernel leaves the device to the driver",
    },
    panel_inst_warn1 => {
        es: "El driver tiene acceso directo al dispositivo y a su DMA: instala solo",
        en: "The driver has direct access to the device and its DMA: install only",
    },
    panel_inst_warn2 => {
        es: "drivers en los que confíes. Si se cae, el dispositivo espera al reinicio.",
        en: "drivers you trust. If it dies, the device waits for the next restart.",
    },
    panel_inst_keys => {
        es: "↑↓ dispositivo · ←→ driver · Intro · Esc",
        en: "↑↓ device · ←→ driver · Enter · Esc",
    },
    panel_inst_cancel_caps => { es: "CANCELAR", en: "CANCEL" },
    panel_inst_ok_caps => { es: "INSTALAR", en: "INSTALL" },
    panel_inst_done => { es: "driver instalado", en: "driver installed" },
    panel_inst_removed => { es: "driver quitado", en: "driver removed" },
    // The "Servicios" page (tools/lunarbar/src/servicios.rs).
    panel_svc_desktop => { es: "Escritorio", en: "Desktop" },
    panel_svc_drivers => { both: "Drivers" },
    panel_svc_stopped_filter => { es: "Parados", en: "Stopped" },
    panel_svc_col_boot => { es: "AL ARRANCAR", en: "AT BOOT" },
    panel_svc_waiting => { es: "esperando", en: "waiting" },
    panel_svc_stopped => { es: "parado", en: "stopped" },
    panel_svc_done => { es: "terminado", en: "finished" },
    panel_svc_given_up => { es: "abandonado", en: "given up" },
    panel_svc_not_loaded => { es: "sin cargar", en: "not loaded" },
    panel_svc_essential => { es: "esencial", en: "essential" },
    /// `5 reintentos`: how often a service init gave up on was started.
    panel_svc_retries => { es: "{} reintentos", en: "{} retries" },
    panel_svc_log_caps => { es: "VER REGISTRO", en: "VIEW LOG" },
    panel_svc_n_stopped => { es: "parados", en: "stopped" },
    panel_svc_n_given_up => { es: "abandonados", en: "given up" },
    panel_svc_why_running => { es: "En marcha desde hace {}", en: "Running for {}" },
    panel_svc_why_waiting => {
        es: "Espera su turno o lo que necesita",
        en: "Waiting for its turn or for what it needs",
    },
    panel_svc_why_stopped => { es: "Parado a mano", en: "Stopped by hand" },
    panel_svc_why_done => { es: "Hizo su trabajo y terminó", en: "It did its work and ended" },
    panel_svc_why_given_up => {
        es: "eclipse-init lo dejó tras caer demasiadas veces seguidas",
        en: "eclipse-init gave up after it died too often in a row",
    },
    panel_svc_why_off => {
        es: "Desactivado: eclipse-init no lo carga al arrancar",
        en: "Turned off: eclipse-init does not load it at boot",
    },
    panel_svc_why_new => {
        es: "eclipse-init no lo cargó: lo hará al reiniciar",
        en: "eclipse-init did not load it: it will after a restart",
    },
    panel_svc_boots => { es: "Arranca al iniciar", en: "Starts at boot" },
    panel_svc_log => { es: "Registro:", en: "Log:" },
    panel_svc_off_hint => {
        es: "«Al arrancar: no» lo renombra a {}.service.off; eclipse-init no lo carga más.",
        en: "“At boot: off” renames it {}.service.off; eclipse-init no longer loads it.",
    },
    panel_svc_essential_hint => {
        es: "Esencial: sin él no hay escritorio, discos o red; esta página no lo apaga.",
        en: "Essential: without it there is no desktop, disk or network; this page keeps it on.",
    },
    panel_svc_asked => { es: "pedido a eclipse-init:", en: "asked of eclipse-init:" },
    panel_svc_none => { es: "no hay servicios en {}", en: "no services in {}" },
    // The "Aperturas" page (tools/lunarbar/src/aperturas.rs).
    panel_ap_col_program => { es: "PROGRAMA", en: "PROGRAM" },
    panel_ap_col_origin => { es: "ORIGEN", en: "ORIGIN" },
    panel_ap_builtin => { es: "de serie", en: "built-in" },
    panel_ap_yours => { es: "tuyo", en: "yours" },
    panel_ap_fixed => { es: "fijo", en: "fixed" },
    panel_ap_builtin_caps => { es: "DE SERIE", en: "BUILT-IN" },
    panel_ap_kinds => { es: "tipos", en: "kinds" },
    panel_ap_changed => { es: "cambiados", en: "changed" },
    panel_ap_why_builtin => { es: "De serie: lo abre {}.", en: "Built-in: {} opens it." },
    panel_ap_why_yours => {
        es: "Cambiado por ti: de serie lo abre {}. Está en {}.",
        en: "Changed by you: built-in, {} opens it. It is in {}.",
    },
    panel_ap_why_own => { es: "Lo añadiste tú, en {}.", en: "You added it, in {}." },
    panel_ap_why_fixed => {
        es: "Lo abre un programa que esta página no cambia.",
        en: "A program this page does not change opens it.",
    },
    panel_ap_why_held => {
        es: "Sin aplicar: Intro o APLICAR lo escribe en {}.",
        en: "Not applied: Enter or APPLY writes it to {}.",
    },
    panel_ap_only => {
        es: "Solo se ofrecen los programas que trae la imagen.",
        en: "Only the programs the image has are offered.",
    },
    // Helios' box (tools/lunarbar/src/bin/helios.rs). No row here names a
    // word to type: Helios composes whatever is written and knows none of it.
    helios_prompt => { es: "escribe una palabra", en: "type a word" },
    helios_hint => {
        es: "INTRO la compone, ESC cierra",
        en: "ENTER composes it, ESC closes",
    },
    // El mismo cajetin cuando le habla a otro programa (`helios --para`).
    helios_ask_prompt => { es: "dime que quieres", en: "tell me what you want" },
    helios_ask_hint => {
        es: "INTRO lo manda, ESC cierra",
        en: "ENTER sends it, ESC closes",
    },
    helios_ask_working => { es: "en ello...", en: "working on it..." },
    helios_ask_yes_no => { es: "INTRO si, ESC no", en: "ENTER yes, ESC no" },
    helios_ask_failed => {
        es: "no ha salido, y no ha dicho por que",
        en: "it failed, and did not say why",
    },
    helios_composing => { es: "componiendo...", en: "composing..." },
    // Afinando una escena que ya esta pintada (Super++). La fila no nombra
    // ningun cambio: lo que se le pida es cosa suya, igual que la palabra.
    helios_tune_prompt => { es: "que le cambio", en: "what do I change" },
    // Imagenes adjuntas al cajetin (Ctrl+V o --imagen). Dos filas y no una con
    // un numero dentro: «1 imagenes» no se dice.
    helios_one_pic => { es: "con 1 imagen", en: "with 1 picture" },
    helios_pics => { es: "con {} imagenes", en: "with {} pictures" },
    helios_no_pic => {
        es: "no hay ninguna imagen copiada",
        en: "no picture has been copied",
    },
    helios_dont_know => {
        es: "la IA no sabe componer esto",
        en: "the model does not know how to compose this",
    },
    helios_dont_know_word => {
        es: "no entiende la palabra; explicasela o pegale una imagen",
        en: "it does not understand the word; explain it or paste a picture",
    },
    helios_dont_know_big => {
        es: "es demasiado para una vez",
        en: "it is too much for one answer",
    },
    helios_dont_know_piece => {
        es: "pide algo que una ventana dibujada no puede hacer",
        en: "it asks for something a drawn window cannot do",
    },
    helios_dont_know_model => {
        es: "el modelo no da mas de si; haria falta uno mas capaz",
        en: "the model cannot do it; a more capable one would be needed",
    },
    helios_dont_know_needs => {
        es: "le haria falta",
        en: "it would need",
    },
    // Guardar la ventana como programa del menu (Super+S). El aviso lo escribe
    // Helios en el buzon de avisos, asi que lo lee la barra.
    helios_saved => {
        es: "guardado en el menu",
        en: "saved to the menu",
    },
    helios_saved_body => {
        es: "se abre desde el menu sin volver a componerlo",
        en: "it opens from the menu without composing it again",
    },
    helios_saved_failed => {
        es: "no se pudo guardar en el menu",
        en: "it could not be saved to the menu",
    },
    // Pisar un fichero que ya esta: la pregunta y sus dos botones, y como queda.
    helios_overwrite => {
        es: "¿sobrescribo este fichero?",
        en: "shall I overwrite this file?",
    },
    helios_overwrite_yes => { es: "sobrescribir", en: "overwrite" },
    helios_overwrite_no => { es: "dejarlo", en: "leave it" },
    // Anclar una escena al escritorio como widget (Super+A), y como quitarla:
    // un widget no tiene teclado ni barra de titulo, asi que esto es lo unico
    // que dice como se quita.
    helios_anchored => {
        es: "anclado al escritorio",
        en: "anchored to the desktop",
    },
    helios_anchored_body => {
        es: "se quita con «helios --quitar-widgets»",
        en: "remove it with «helios --quitar-widgets»",
    },
    helios_anchored_failed => {
        es: "no se pudo anclar al escritorio",
        en: "it could not be anchored to the desktop",
    },
    helios_file_saved => { es: "guardado", en: "saved" },
    helios_file_failed => { es: "no se pudo guardar", en: "it could not be saved" },
    helios_tune_hint => {
        es: "INTRO la rehace, ESC la deja como esta",
        en: "ENTER redoes it, ESC leaves it as it is",
    },
    helios_no_server => {
        es: "no hay servidor de Helios; arrancalo con «heliosd»",
        en: "no Helios server; start it with “heliosd”",
    },
}
