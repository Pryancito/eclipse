//! Shared internals of Eclipse OS's native desktop clients.
//!
//! Five binaries live on top of this library, and they all exist for the same
//! reason: everything off-the-shelf in this space is a GTK or Qt application
//! that registers on the session D-Bus at startup, and Eclipse OS has no
//! session bus (see `DBUS_SESSION_BUS_ADDRESS` in the labwc session
//! environment) — waybar prints "Could not connect: Connection refused" and
//! exits before it maps, and Plasma's krunner *is* a D-Bus service.
//!
//! - `lunarbar` — the panel (taskbar, clock, indicators, app menu).
//! - `lunarrun` — the KRunner stand-in: a centred search overlay, plus
//!   `--toggle-desktop` (KDE's Super+D) over wlr-foreign-toplevel-management.
//! - `lunarfile` — the file browser behind Super+E, and the `--pick` chooser
//!   the XDG portal shows.
//! - `lunarclip` — the clipboard manager over wlr-data-control: the daemon
//!   that keeps a copy alive after the window that made it closes, and the
//!   Super+V history picker.
//! - `lunarhunter` — hunter's window, opened from the bar's shield menu:
//!   configuration, the event ring, scans, quarantine and signatures.
//! - `lunarburner` — «Grabar ISO en un USB»: an image, the sticks that are
//!   plugged in, and pop-os/popsicle's engine writing and checking them.
//!
//! All of them are single static musl binaries with their own text renderer and
//! /proc readers — the first three over wlr-layer-shell + wl_shm, lunarclip
//! over wlr-data-control, lunarhunter over xdg-shell + wl_shm: no GTK, no
//! D-Bus, no gdk-pixbuf, no fontconfig, no locale.

pub mod acento;
pub mod apps;
pub mod avisos;
pub mod barra;
pub mod clip;
pub mod calc;
pub mod claves;
pub mod aperturas;
pub mod dispositivos;
pub mod eshell;
pub mod servicios;
pub mod draw;
pub mod faro;
pub mod files;
pub mod fileops;
pub mod helios;
pub mod hunter;
pub mod identidad;
pub mod llaves;
pub mod hunter_export;
pub mod hunter_notify;
pub mod hunter_media;
pub mod hunter_net;
pub mod hunter_firewall;
pub mod hunter_report;
pub mod hunter_scan;
pub mod hunter_schedule;
pub mod fill_guard;
pub mod glass;
pub mod grid;
pub mod i18n;
pub mod icons;
pub mod keys;
pub mod list;
pub mod look;
pub mod meter;
pub mod netconf;
pub mod sysmon;
pub mod notes;
pub mod obmenu;
pub mod open;
pub mod par;
pub mod preview;
pub mod proc;
pub mod runhist;
pub mod servers;
pub mod sysinfo;
pub mod usb;
pub mod vtext;
pub mod wl;
