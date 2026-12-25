//! The bridge between the spool's alerts and the engine's notifications.
//!
//! `crate::hunter_notify::Alert` is what a producer writes and what the bar
//! has always drawn; [`super::Notification`] is what a criteria matches on.
//! They are not the same thing on purpose: the alert is a file format with
//! years of producers behind it, and the notification is what mako's grammar
//! talks about. This module is the one place that turns one into the other,
//! so neither side has to know about the other.
//!
//! The urgency is the sender's own when it sent one (`eclipse-notifyd` writes
//! the `urgency` hint into the alert file); hunter's own alerts and every
//! older producer send none, and for them it comes from the severity, which
//! maps one to one by how long each stays up:
//!
//! | severity | urgency | on screen |
//! |---|---|---|
//! | `info` | `low` | 6 s |
//! | `warn` | `normal` | 12 s |
//! | `crit` | `critical` | until it is closed |

use crate::hunter_notify::{Alert, Severity};

use super::{Button, Notification, Urgency};

/// The urgency of an alert: the one it carries, or its severity's.
pub fn urgency(a: &Alert) -> Urgency {
    a.urgency.unwrap_or_else(|| urgency_of(a.severity))
}

/// The urgency of an alert's severity.
pub fn urgency_of(s: Severity) -> Urgency {
    match s {
        Severity::Info => Urgency::Low,
        Severity::Warn => Urgency::Normal,
        Severity::Crit => Urgency::Critical,
    }
}

/// The severity an urgency paints as, which is what the card's stripe, its
/// shield and its first button are coloured with.
pub fn severity_of(u: Urgency) -> Severity {
    match u {
        Urgency::Low => Severity::Info,
        Urgency::Normal => Severity::Warn,
        Urgency::Critical => Severity::Crit,
    }
}

/// The engine's view of one alert. `id` is the card's own number, `when_ms`
/// when it arrived.
pub fn notification(id: u32, a: &Alert, when_ms: u64) -> Notification {
    Notification {
        id,
        app_name: a.app.clone(),
        app_icon: a.icon.clone(),
        summary: a.title.clone(),
        body: a.body.clone(),
        category: a.category.clone(),
        desktop_entry: a.desktop_entry.clone(),
        urgency: urgency(a),
        actions: a
            .actions
            .iter()
            .map(|act| Button {
                key: act.id.clone(),
                label: act.label.clone(),
            })
            .collect(),
        progress: a.progress,
        // The alert speaks in seconds and the engine in milliseconds; the
        // alert's `0` ("until it is closed") stays a zero either way.
        timeout_ms: a.timeout.map(|s| s.saturating_mul(1_000)),
        when_ms,
    }
}

#[cfg(test)]
#[path = "alerta_tests.rs"]
mod tests;
