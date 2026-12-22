//! Agenten: Unterhaltung eines Threads (`ChatView`), Composer, Subagenten (`Lineage`),
//! Agent-Konten (`AccountsSettings`), Werkzeuge (`ToolsSettings`), Terminal (`TerminalView`),
//! Agent-Icons (`AgentIcon`). Diese Komponenten bindet der Bereich `workspace` ein – Namen und
//! Props sind festgelegt.
//!
//! * `chat` – Nachrichten, Werkzeug-Gruppen, Subagenten-Karte, Statuszeile
//! * `composer` – Eingabe mit `@`/`$`/`/`, Anhänge, Auswahl Agent · Konto · Modell · Stufe
//! * `lineage` – Subagenten für die rechte Spalte
//! * `live` – Live-Ansicht: allen arbeitenden Agenten zusehen (Text und CLI), Knopf der Kopfzeile
//! * `accounts`, `tools`, `chains` – Einstellungen (Konten, Werkzeuge, KI-Ketten)
//! * `terminal`, `vt` – Terminal in reinem Rust (VT100-Interpreter)
//! * `inbox` – offene Rückfragen aller Agenten (Startseite, Kopfzeile)
//! * `icons`, `data` – Agent-Icons, gemeinsame Daten und Helfer

mod accounts;
mod btw;
mod chains;
mod chat;
mod composer;
pub(crate) mod data;
mod icons;
mod inbox;
mod lineage;
mod live;
mod notes;
mod status;
mod terminal;
mod tools;
mod usage;
mod vt;

// Vertrag mit dem Bereich workspace (noch nicht alle dort eingebunden)
#[allow(unused_imports)]
pub use self::{
    accounts::AccountsSettings, btw::{BtwPanel, BTW_OPEN}, chains::ChainsSettings, chat::{prefetch_messages, ChatView, PendingChat}, composer::{grid_ids, start_thread, Composer}, icons::AgentIcon, inbox::{asks_since, use_inbox, InboxButton, InboxSection}, lineage::Lineage, live::{ActivityLine, Live, LiveButton}, terminal::{TerminalPane, TerminalView},
    tools::ToolsSettings, usage::{refresh_usage, reload_usage, tz_offset, UsageBoard, UsageRing, USAGE}, notes::NotesPanel, data::{duration, model_label, use_agents, AGENTS},
};
