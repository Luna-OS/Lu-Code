//! Links aus dem Chat in einem kleinen Fenster in luCode statt über der ganzen Oberfläche: Ein
//! Klick auf einen fremden Link in einer Antwort (`.markdown`) oder auf einen Link ohne eigenes
//! Ziel öffnet [`LinkPanelHost`] – verschiebbar an der Kopfleiste, grösser und kleiner an der
//! Ecke unten rechts, Vollbild und zurück, Schliessen mit X oder Esc.
//!
//! Die Seite liegt in einem `iframe` mit `sandbox` ohne `allow-top-navigation`: Sie kann luCode
//! nicht verlassen oder ersetzen. Seiten, die das Einbetten verbieten (`GET /link-check`), zeigen
//! stattdessen „Im Browser öffnen“. Mit ⌘/Strg/Umschalt geklickt geht der Link wie bisher an den
//! Browser. In der App meldet das Fenster sich bei der Shell (`linkpanel:1`/`linkpanel:0`), damit
//! deren Schutz vor fremden Seiten im Hauptfenster das eingebettete Fenster durchlässt.

use crate::api;
use crate::i18n::tr;
use crate::util;
use dioxus::prelude::*;
use lucode_shared::extras::LinkCheck;

/// Offener Link (Adresse) – `None`: kein Fenster.
pub static LINK: GlobalSignal<Option<String>> = Signal::global(|| None);

/// Link im Fenster öffnen.
pub fn open_link(url: &str) {
    *LINK.write() = Some(url.to_string());
}

/// Klicks auf fremde Links abfangen (einmal beim Start).
pub fn install_link_clicks() {
    use wasm_bindgen::prelude::*;
    use wasm_bindgen::JsCast;
    let open = Closure::<dyn FnMut(JsValue)>::new(|url: JsValue| {
        if let Some(url) = url.as_string() {
            open_link(&url);
        }
    });
    if let Some(w) = web_sys::window() {
        let _ = js_sys::Reflect::set(&w, &JsValue::from_str("__luOpenLink"), open.as_ref().unchecked_ref());
    }
    open.forget();
    let _ = js_sys::eval(
        r#"document.addEventListener('click', function (e) {
  if (e.defaultPrevented || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
  var t = e.target;
  var a = t && t.closest && t.closest('a[href]');
  if (!a || !window.__luOpenLink || a.hasAttribute('download') || a.closest('[data-lu-browser]')) return;
  if (t.closest('.markdown img')) return;
  var u; try { u = new URL(a.getAttribute('href'), location.href); } catch (_) { return; }
  if ((u.protocol !== 'http:' && u.protocol !== 'https:') || u.origin === location.origin) return;
  var target = a.getAttribute('target');
  // Ausdrücklich „neuer Tab“ ausserhalb einer Antwort (z. B. GitHub-Knöpfe): weiter im Browser
  if (target && target !== '_self' && !a.closest('.markdown')) return;
  e.preventDefault(); e.stopPropagation();
  window.__luOpenLink(u.href);
}, true);"#,
    );
}

#[derive(Clone, Copy, PartialEq)]
enum Grab {
    Move,
    Resize,
}

fn viewport() -> (f64, f64) {
    let w = web_sys::window();
    let get = |v: Option<wasm_bindgen::JsValue>| v.and_then(|v| v.as_f64()).unwrap_or(1024.0);
    (get(w.as_ref().and_then(|w| w.inner_width().ok())), get(w.as_ref().and_then(|w| w.inner_height().ok())))
}

/// Anfangsgrösse: unten rechts, höchstens 560 × 460.
fn initial_rect() -> (f64, f64, f64, f64) {
    let (vw, vh) = viewport();
    let w = 560f64.min(vw - 32.0).max(280.0);
    let h = 460f64.min(vh - 96.0).max(220.0);
    ((vw - w - 24.0).max(8.0), (vh - h - 24.0).max(8.0), w, h)
}

fn host_of(url: &str) -> String {
    url.split("://").nth(1).unwrap_or(url).split(['/', '?', '#']).next().unwrap_or("").to_string()
}

/// Das Fenster – einmal im Rahmen eingebunden.
#[component]
pub fn LinkPanelHost() -> Element {
    let mut rect = use_signal(initial_rect);
    let mut maximized = use_signal(|| false);
    // (Art, Maus beim Greifen, Rechteck beim Greifen)
    let mut grab = use_signal(|| None::<(Grab, (f64, f64), (f64, f64, f64, f64))>);
    let mut check = use_signal(|| None::<bool>);
    let mut reload = use_signal(|| 0u32);
    let url = LINK();

    // Neue Adresse: prüfen, ob sie sich einbetten lässt; der Shell melden, ob ein Fenster offen ist
    use_effect(move || {
        let current = LINK();
        util::native(if current.is_some() { "linkpanel:1" } else { "linkpanel:0" });
        check.set(None);
        if let Some(u) = current {
            spawn(async move {
                let ok = match api::get::<LinkCheck>(&format!("/link-check?url={}", urlencoding_encode(&u))).await {
                    Ok(c) => c.embeddable,
                    Err(_) => true,
                };
                // Inzwischen ein anderer Link? Dann zählt dessen Prüfung
                if LINK.peek().as_deref() == Some(u.as_str()) {
                    check.set(Some(ok));
                }
            });
        }
    });

    let Some(url) = url else { return rsx! {} };
    let close = move || *LINK.write() = None;
    let host = host_of(&url);
    let (x, y, w, h) = rect();
    let style = if maximized() {
        "left: 12px; top: 12px; right: 12px; bottom: 12px;".to_string()
    } else {
        format!("left: {x}px; top: {y}px; width: {w}px; height: {h}px;")
    };
    let (u1, u2) = (url.clone(), url.clone());
    let open_browser = move |_| crate::pages::workspace::parts::open_tab(&u1);
    let open_browser2 = move |_| crate::pages::workspace::parts::open_tab(&u2);
    let btn = "grid size-7 shrink-0 place-items-center rounded-md text-muted-foreground hover:bg-accent hover:text-foreground [&_svg]:size-4";
    rsx! {
        // Beim Ziehen: Fläche über allem, damit das iframe die Maus nicht verschluckt
        if grab().is_some() {
            div {
                class: "fixed inset-0 z-[96] select-none",
                style: if grab().map(|g| g.0) == Some(Grab::Resize) { "cursor: nwse-resize" } else { "cursor: grabbing" },
                onmousemove: move |e: MouseEvent| {
                    let Some((kind, (mx, my), (sx, sy, sw, sh))) = grab() else { return };
                    let p = e.client_coordinates();
                    let (dx, dy) = (p.x - mx, p.y - my);
                    let (vw, vh) = viewport();
                    match kind {
                        Grab::Move => rect.set(((sx + dx).clamp(-sw + 80.0, vw - 80.0), (sy + dy).clamp(0.0, vh - 40.0), sw, sh)),
                        Grab::Resize => rect.set((sx, sy, (sw + dx).clamp(280.0, vw - sx - 4.0), (sh + dy).clamp(180.0, vh - sy - 4.0))),
                    }
                },
                onmouseup: move |_| grab.set(None),
                onmouseleave: move |_| grab.set(None),
            }
        }
        div {
            class: "fixed z-[95] flex flex-col overflow-hidden rounded-xl border bg-card text-card-foreground shadow-2xl animate-in",
            style: "{style}",
            role: "dialog",
            "aria-label": "{host}",
            tabindex: "-1",
            onkeydown: move |e: KeyboardEvent| {
                if e.key() == Key::Escape {
                    e.stop_propagation();
                    close();
                }
            },
            // Kopfleiste: ziehen zum Verschieben, Doppelklick für Vollbild
            div {
                class: "flex h-10 shrink-0 cursor-grab items-center gap-1 border-b bg-muted/40 pl-3 pr-1.5 select-none",
                onmousedown: move |e: MouseEvent| {
                    if maximized() {
                        return;
                    }
                    let p = e.client_coordinates();
                    grab.set(Some((Grab::Move, (p.x, p.y), rect())));
                },
                ondoubleclick: move |_| maximized.toggle(),
                icons::Globe { class: "size-4 shrink-0 text-muted-foreground" }
                span { class: "ml-1.5 min-w-0 flex-1 truncate text-[13px] font-medium", title: "{url}", "{host}" }
                button {
                    class: btn,
                    title: tr("Neu laden"),
                    onmousedown: move |e| e.stop_propagation(),
                    onclick: move |_| *reload.write() += 1,
                    icons::RotateCw {}
                }
                button {
                    class: btn,
                    title: tr("Im Browser öffnen"),
                    onmousedown: move |e| e.stop_propagation(),
                    onclick: open_browser,
                    icons::ExternalLink {}
                }
                button {
                    class: btn,
                    title: if maximized() { tr("Verkleinern") } else { tr("Vergrössern") },
                    onmousedown: move |e| e.stop_propagation(),
                    onclick: move |_| maximized.toggle(),
                    if maximized() {
                        icons::Minimize2 {}
                    } else {
                        icons::Maximize2 {}
                    }
                }
                button {
                    class: btn,
                    title: tr("Schliessen"),
                    onmousedown: move |e| e.stop_propagation(),
                    onclick: move |_| close(),
                    icons::X {}
                }
            }
            div { class: "relative min-h-0 flex-1 bg-white",
                match check() {
                    None => rsx! {
                        div { class: "absolute inset-0 grid place-items-center bg-card",
                            icons::LoaderCircle { class: "size-5 animate-spin text-muted-foreground" }
                        }
                    },
                    Some(false) => rsx! {
                        div { class: "absolute inset-0 flex flex-col items-center justify-center gap-3 bg-card p-6 text-center",
                            p { class: "text-sm font-medium", {tr("Diese Seite lässt sich nicht in luCode anzeigen")} }
                            p { class: "max-w-sm text-xs text-muted-foreground", {tr("Die Seite verbietet, in anderen Anwendungen eingebettet zu werden. Öffne sie im Browser.")} }
                            button {
                                class: "inline-flex h-9 items-center gap-1.5 rounded-md bg-primary px-4 text-sm font-medium text-primary-foreground [&_svg]:size-4",
                                onclick: open_browser2,
                                icons::ExternalLink {}
                                {tr("Im Browser öffnen")}
                            }
                        }
                    },
                    Some(true) => rsx! {
                        iframe {
                            key: "{url}-{reload}",
                            class: "absolute inset-0 size-full border-0",
                            src: "{url}",
                            title: "{host}",
                            referrerpolicy: "no-referrer",
                            // Ohne allow-top-navigation: Die Seite kann luCode nicht ersetzen
                            "sandbox": "allow-scripts allow-same-origin allow-forms allow-popups allow-popups-to-escape-sandbox allow-downloads allow-modals",
                            allow: "clipboard-write; fullscreen",
                        }
                    },
                }
            }
            // Ecke zum Grösser- und Kleinerziehen
            if !maximized() {
                div {
                    class: "absolute right-0 bottom-0 z-10 size-4 cursor-nwse-resize",
                    title: tr("Grösse ändern"),
                    onmousedown: move |e: MouseEvent| {
                        e.stop_propagation();
                        let p = e.client_coordinates();
                        grab.set(Some((Grab::Resize, (p.x, p.y), rect())));
                    },
                    svg { class: "size-4 text-muted-foreground/70", view_box: "0 0 16 16", fill: "none", stroke: "currentColor", stroke_width: "1.5",
                        path { d: "M14 6 L6 14 M14 10 L10 14" }
                    }
                }
            }
        }
    }
}

/// Adresse für einen Abfrage-Parameter kodieren.
fn urlencoding_encode(s: &str) -> String {
    js_sys::encode_uri_component(s).as_string().unwrap_or_default()
}
