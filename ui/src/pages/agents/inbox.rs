//! Eingang „Braucht dich“: offene Rückfragen aller Agenten an einer Stelle – oben auf der
//! Startseite und hinter dem Knopf in der Kopfzeile (auch in der Canvas). Beantwortet wird direkt
//! dort, ohne in den Thread zu wechseln. Die Zahl steht auch im Titel des Fensters.

use super::chat::{prefetch_messages, QuestionCard};
use crate::i18n::{tr, trf};
use crate::pages::workspace::parts::{thread_title, Elapsed, ProjectBadge};
use crate::state::{LOADED, MESSAGES, THREADS};
use crate::Route;
use dioxus::prelude::*;
use lucode_shared::agents::QuestionData;
use lucode_shared::{Message, ThreadStatus, ThreadSummary};

/// Offene Rückfragen aller Threads, die älteste zuerst.
pub static QUESTIONS: GlobalMemo<Vec<Message>> = Signal::global_memo(|| {
    let (threads, messages) = (THREADS.read(), MESSAGES.read());
    let mut list: Vec<Message> = threads
        .values()
        .filter(|t| t.status == ThreadStatus::Waiting)
        .filter_map(|t| last_open(messages.get(&t.id)?))
        .cloned()
        .collect();
    list.sort_by_key(|m| (m.created_at, m.id));
    list
});

/// Jüngste Rückfrage eines Verlaufs, die noch auf eine Antwort wartet.
pub fn last_open(msgs: &[Message]) -> Option<&Message> {
    msgs.iter()
        .rev()
        .take(30)
        .find(|m| m.role == "question" && serde_json::from_value::<QuestionData>(m.data.clone()).is_ok_and(|d| d.answer.is_none() && !d.expired))
}

/// Seit wann ein Thread auf eine Antwort des Benutzers wartet (`None` = er fragt gerade nichts).
pub fn asks_since(thread_id: i64) -> Option<i64> {
    QUESTIONS.read().iter().find(|m| m.thread_id == thread_id).map(|m| m.created_at)
}

/// Einmal im Rahmen der App: Verläufe wartender Threads laden (die Frage steht darin) und die Zahl
/// der offenen Rückfragen in den Titel des Fensters schreiben.
pub fn use_inbox() {
    let waiting = use_memo(|| {
        let loaded = LOADED.read();
        let mut ids: Vec<i64> = THREADS.read().values().filter(|t| t.status == ThreadStatus::Waiting && !loaded.contains(&t.id)).map(|t| t.id).collect();
        ids.sort_unstable();
        ids
    });
    use_effect(move || {
        let ids = waiting();
        if !ids.is_empty() {
            prefetch_messages(ids);
        }
    });
    let count = use_memo(|| QUESTIONS.read().len());
    use_effect(move || {
        let title = match count() {
            0 => "luCode".to_string(),
            n => format!("({n}) luCode"),
        };
        if let Some(d) = web_sys::window().and_then(|w| w.document()) {
            d.set_title(&title);
        }
    });
}

/// Ziel eines Threads: Chats der Bots öffnen auf der Seite des Bots.
fn thread_route(t: &ThreadSummary) -> Route {
    match t.bot_id {
        Some(id) => Route::BotPage { id },
        None => Route::ThreadPage { id: t.id },
    }
}

/// Eine Rückfrage mit Herkunft (Projekt, Thread, wie lange sie schon wartet) und Antwortfeld.
#[component]
fn InboxCard(m: Message, #[props(default)] onopen: Option<EventHandler<()>>) -> Element {
    let Some(t) = THREADS.read().get(&m.thread_id).cloned() else { return rsx! {} };
    rsx! {
        div { class: "overflow-hidden rounded-xl border border-info/40 bg-card shadow-sm",
            Link {
                to: thread_route(&t),
                class: "group flex min-w-0 items-center gap-2 border-b border-info/20 bg-info/8 px-4 py-2 text-xs hover:bg-info/15",
                title: tr("Thread öffnen"),
                onclick: move |_| {
                    if let Some(f) = onopen {
                        f.call(());
                    }
                },
                ProjectBadge { name: t.project_name.clone(), size: 16 }
                span { class: "min-w-0 flex-1 truncate font-medium text-foreground/90", {thread_title(&t)} }
                super::AgentIcon { kind: t.agent, size: 13 }
                span { class: "shrink-0 tabular-nums text-muted-foreground", Elapsed { since: m.created_at } }
                icons::ArrowUpRight { class: "size-3.5 shrink-0 text-muted-foreground group-hover:text-foreground" }
            }
            div { class: "px-4 py-3", QuestionCard { key: "{m.id}", m: m.clone(), plain: true } }
        }
    }
}

/// Startseite: „Braucht dich“ über allem anderen – nur wenn jemand fragt.
#[component]
pub fn InboxSection() -> Element {
    let list = QUESTIONS.read().clone();
    if list.is_empty() {
        return rsx! {};
    }
    rsx! {
        section { class: "animate-in",
            div { class: "mb-2 flex items-center gap-2",
                icons::MessageCircleQuestion { class: "size-4 text-info" }
                h2 { class: "text-sm font-medium", {tr("Braucht dich")} }
                span { class: "rounded-full bg-info/15 px-2 py-px text-[11px] font-semibold tabular-nums text-info", "{list.len()}" }
            }
            div { class: "grid gap-2.5",
                for m in list {
                    InboxCard { key: "{m.id}", m }
                }
            }
        }
    }
}

/// Knopf der Kopfzeile: nur sichtbar, wenn Rückfragen offen sind; klappt den Eingang auf.
#[component]
pub fn InboxButton(#[props(into)] class: String) -> Element {
    let mut open = use_signal(|| false);
    let list = QUESTIONS.read().clone();
    let n = list.len();
    // Alles beantwortet: das Popup ist mit dem Knopf weg und soll bei der nächsten Frage nicht
    // von selbst aufgehen
    use_effect(move || {
        if QUESTIONS.read().is_empty() && *open.peek() {
            open.set(false);
        }
    });
    if n == 0 {
        return rsx! {};
    }
    let title = if n == 1 { tr("1 Agent wartet auf deine Antwort") } else { trf("{0} Agenten warten auf deine Antwort", &[&n]) };
    rsx! {
        div { class: "relative",
            button {
                class: if open() { "{class} relative bg-accent text-foreground" } else { "{class} relative" },
                title: "{title}",
                onclick: move |_| open.toggle(),
                icons::MessageCircleQuestion { class: "text-info" }
                span { class: "pointer-events-none absolute -right-1 -top-1 grid h-4 min-w-4 place-items-center rounded-full bg-info px-1 text-[10px] font-semibold leading-none tabular-nums text-primary-foreground", "{n}" }
            }
            if open() {
                div { class: "fixed inset-0 z-40", onclick: move |_| open.set(false) }
                div {
                    class: "absolute right-0 top-full z-50 mt-2 flex max-h-[min(38rem,calc(100dvh_-_5rem))] w-[min(27rem,calc(100vw-1rem))] flex-col overflow-hidden rounded-xl border bg-popover text-popover-foreground shadow-2xl",
                    "data-popup": "1",
                    onkeydown: move |e: KeyboardEvent| {
                        if e.key() == Key::Escape {
                            open.set(false);
                        }
                    },
                    div { class: "flex shrink-0 items-center gap-2 border-b px-4 py-2.5 text-sm",
                        span { class: "flex-1 font-semibold", {tr("Braucht dich")} }
                        span { class: "text-xs text-muted-foreground", "{title}" }
                    }
                    div { class: "grid min-h-0 gap-2.5 overflow-y-auto p-2.5",
                        for m in list {
                            InboxCard { key: "{m.id}", m, onopen: move |_| open.set(false) }
                        }
                    }
                }
            }
        }
    }
}
