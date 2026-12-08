#![cfg_attr(windows, windows_subsystem = "windows")]
//! luCode als native App für macOS und Windows – komplett in Rust.
//! (Windows: WebView2 statt WKWebView, Menü im Fenster, Rechte-Abschnitt und Ampel nur unter macOS.)
//!
//! * Der luCode-Server läuft im selben Prozess auf `127.0.0.1` (Daten in
//!   `~/Library/Application Support/luCode`, Protokoll in `~/Library/Logs/luCode`).
//! * Kein Login: Die App meldet sich mit einem Token an, das nur sie kennt (`/__desktop/login`).
//! * Optionale Code-Sperre (6 Ziffern) nach Inaktivität und beim Start (siehe `lock`),
//!   einstellbar unter luCode → Einstellungen … (⌘,).
//! * Dort lassen sich auch die Rechte von macOS (Ordner, Mikrofon, Automation, Bedienungshilfen …)
//!   vorab erteilen, damit kein Dialog mitten in einem Agenten-Lauf aufgeht (siehe `permissions`).
//!   Beim Start fragt die App fehlende Ordnerrechte selbst an; verweigert macOS später einen Zugriff
//!   (Server meldet „Kein Zugriff: macOS …“), öffnen sich die Rechte (`perm:hint`).
//! * Die Oberfläche läuft in einem nativen Fenster (WKWebView über `wry`, Fenster über `tao`),
//!   mit macOS-Menüleiste (`muda`): Bearbeiten (Kopieren/Einfügen), Ansicht, Fenster, Hilfe.
//! * Updates: Die App fragt die Releases ab, lädt eine neue Version still, prüft sie und setzt sie
//!   in einem ruhigen Moment ein – kein Agent arbeitet, niemand tippt –, sonst beim Beenden oder
//!   beim nächsten Start. Ist das abgeschaltet (Einstellungen → App) oder hier nicht möglich,
//!   zeigt sie einen Hinweis mit Knopf (siehe `updater`).

mod lock;
#[cfg(windows)]
mod glass;
mod overlay;
#[cfg(target_os = "macos")]
mod permissions;
mod server;
#[cfg(target_os = "macos")]
mod tray;
mod updater;
#[cfg(windows)]
mod webview2_loader;

use muda::{AboutMetadata, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use std::collections::HashMap;
use std::path::PathBuf;
#[cfg_attr(not(target_os = "macos"), allow(unused_imports))]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget};
use tao::window::{Window, WindowBuilder, WindowId};
use updater::{Installed, Update};
use wry::{NewWindowResponse, PageLoadEvent, WebView, WebViewBuilder};

const REPO_PAGE: &str = "https://github.com/Luna-OS/Lu-Code";

#[derive(Debug)]
enum UserEvent {
    Menu(MenuEvent),
    ServerReady(Result<u16, String>),
    /// Ergebnis einer Update-Prüfung; `manual` = über das Menü bzw. die Oberfläche angestossen,
    /// `quiet` = ohne Dialog (Knopf in der Seitenleiste – das Ergebnis zeigt die Oberfläche).
    UpdateChecked { result: Result<Option<Update>, String>, manual: bool, quiet: bool },
    Progress(f64),
    Downloaded(Result<PathBuf, String>),
    /// Die Oberfläche weiss Bescheid (sie merkt sich die offene Seite): das vorgemerkte Update
    /// jetzt einsetzen und neu starten.
    InstallReady,
    /// Nachricht aus einer Seite; `trusted` = von der eigenen Oberfläche im Hauptfenster.
    Ipc { msg: String, trusted: bool },
    PageLoaded(WindowId),
    OpenWindow(String),
    /// Regelmässiger Takt für die Sperre nach Inaktivität.
    Tick,
    /// Klick auf das Symbol in der Menüleiste.
    #[cfg(target_os = "macos")]
    Tray(tray_icon::TrayIconEvent),
    /// Nachricht aus dem Fenster der Menüleiste (`tray:open:<id>`, `tray:new`, `tray:main`).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    TrayIpc(String),
    /// Zustand der Rechte von macOS hat sich (vielleicht) geändert – an die Einstellungen schicken.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Permissions,
    /// Rechte fehlen (beim Start verweigerte Ordner oder ein verweigerter Zugriff): Einstellungen
    /// mit den Rechten zeigen.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    PermissionHint,
}

/// Zustand des Updaters.
#[derive(Default)]
struct UpdateState {
    available: Option<Update>,
    /// Hinweis vom Benutzer weggeklickt (bis zur nächsten neueren Version).
    dismissed: Option<semver::Version>,
    busy: bool,
    /// Der laufende Download ist ein stiller (automatische Updates): kein Hinweisfenster, danach
    /// wird vorgemerkt statt sofort installiert.
    silent: bool,
    /// Geladen, geprüft und vorgemerkt – wartet auf einen ruhigen Moment.
    ready: Option<(Update, PathBuf)>,
    /// Die Installation ist angekündigt (`UserEvent::InstallReady` folgt gleich).
    installing: bool,
    /// Der Benutzer will das vorgemerkte Update jetzt – auch wenn noch Agenten arbeiten.
    force: bool,
}

/// So lange keine Eingabe, dann gilt „niemand ist gerade bei der Sache“ (für die Installation von
/// Updates) – solange luCode nicht das vordere Fenster ist.
const QUIET_AFTER: Duration = Duration::from_secs(120);
/// Dasselbe, wenn luCode vorn liegt (jemand liest vielleicht, ohne etwas einzugeben).
const QUIET_IN_FRONT: Duration = Duration::from_secs(600);

struct MenuIds {
    settings: MenuItem,
    lock: MenuItem,
    check: MenuItem,
    install: MenuItem,
    quit: MenuItem,
    reload: MenuItem,
    data: MenuItem,
    logs: MenuItem,
    repo: MenuItem,
    close: MenuItem,
}

#[derive(serde::Deserialize)]
struct NotifyMsg {
    title: String,
    #[serde(default)]
    body: String,
}

#[derive(serde::Deserialize)]
struct SettingsSave {
    current: String,
    pin: Option<String>,
    minutes: u32,
}

/// Mitte der Ampel (Abstand vom oberen Fensterrand in Punkten), so wie macOS sie tatsächlich
/// zeichnet – hängt von der macOS-Version ab, darum gemessen statt geschätzt.
#[cfg(target_os = "macos")]
fn traffic_light_center(window: &Window) -> Option<f64> {
    use objc2_app_kit::{NSWindow, NSWindowButton};
    use tao::platform::macos::WindowExtMacOS;
    // SAFETY: Zeiger auf das NSWindow des lebenden tao-Fensters, Aufruf im Haupt-Thread.
    let ns = unsafe { (window.ns_window() as *const NSWindow).as_ref()? };
    let close = ns.standardWindowButton(NSWindowButton::CloseButton)?;
    if close.isHidden() {
        return None;
    }
    let r = close.convertRect_toView(close.bounds(), None);
    let y = ns.frame().size.height - (r.origin.y + r.size.height / 2.0);
    (y > 0.0 && y < 80.0).then_some(y)
}

/// Gemessene Ampel-Mitte als CSS-Variable `--lu-tl-y` an die Oberfläche geben.
#[cfg(target_os = "macos")]
fn send_traffic_light(window: &Window, wv: &WebView) {
    if let Some(y) = traffic_light_center(window) {
        let _ = wv.evaluate_script(&format!("document.documentElement.style.setProperty('--lu-tl-y','{y:.1}px')"));
    }
}

fn main() {
    let log_guard = init_logging();

    // Nur eine Instanz: zwei Server auf derselben Datenbank vertragen sich nicht.
    let _lock_file = match single_instance_lock() {
        Ok(l) => l,
        Err(e) => {
            message("luCode", &e, rfd::MessageLevel::Info);
            return;
        }
    };

    updater::cleanup();
    // Vom letzten Mal vorgemerktes Update: jetzt einsetzen – die neue Version startet gleich
    if updater::install_pending() {
        return;
    }

    // WebView2Loader.dll steckt im Programm: vor dem ersten WebView auspacken und laden
    #[cfg(windows)]
    if let Err(e) = webview2_loader::load() {
        tracing::error!("WebView2-Lader: {e}");
        message("luCode", &format!("WebView2 kann nicht gestartet werden:\n{e}"), rfd::MessageLevel::Error);
        return;
    }

    // Umgebung (PATH, Ports, Datenordner, Desktop-Token) vor allen weiteren Threads setzen
    let ports = server::prepare_env();
    let mut lock = lock::Lock::load();

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    {
        let p = proxy.clone();
        MenuEvent::set_event_handler(Some(move |e| {
            let _ = p.send_event(UserEvent::Menu(e));
        }));
    }

    let (menu, ids) = build_menu();

    // Titelleiste in die Oberfläche integriert: transparent, Inhalt bis oben, Ampel oben wie in
    // nativen Apps. Die Oberfläche richtet „luCode“ und das Einklapp-Symbol an der gemessenen
    // Ampel-Mitte aus (`--lu-tl-y`), lässt links Platz und meldet „drag“ zum Ziehen.
    let builder = WindowBuilder::new()
        .with_title("luCode")
        .with_inner_size(tao::dpi::LogicalSize::new(1440.0, 920.0))
        .with_min_inner_size(tao::dpi::LogicalSize::new(760.0, 480.0))
        // Durchsichtig: dahinter liegt das Milchglas des Systems (`apply_glass`)
        .with_transparent(true);
    #[cfg(target_os = "macos")]
    let builder = {
        use tao::platform::macos::WindowBuilderExtMacOS;
        builder
            .with_titlebar_transparent(true)
            .with_title_hidden(true)
            .with_fullsize_content_view(true)
            .with_traffic_light_inset(tao::dpi::LogicalPosition::new(16.0, 18.0))
    };
    // Windows: wie am Mac ohne Titelleiste und Menü – die Oberfläche reicht bis oben, rechts oben
    // zeichnet sie Minimieren/Maximieren/Schliessen (`overlay::WIN_SCRIPT`). Der Schatten des
    // Systems bleibt (und mit ihm die Ränder zum Ziehen links, rechts und unten).
    #[cfg(windows)]
    let builder = {
        use tao::platform::windows::WindowBuilderExtWindows;
        builder.with_decorations(false).with_undecorated_shadow(true)
    };
    let window = builder.build(&event_loop).expect("Fenster");
    let main_id = window.id();
    // Milchglas hinter der Oberfläche (davon hängen Durchsichtigkeit und `GLASS_SCRIPT` des WebViews
    // ab); ohne zeichnet die Oberfläche deckend. Windows: am Fenster, schon vor dem WebView.
    #[cfg(windows)]
    let glass = apply_glass(&window);
    #[cfg(not(windows))]
    let glass = cfg!(target_os = "macos");
    GLASS.store(glass, Ordering::Relaxed);

    let server_port: Arc<Mutex<Option<u16>>> = Arc::new(Mutex::new(None));
    let webview = build_webview(&window, &proxy, server_port.clone(), true, false, None).expect("WebView");
    // macOS: erst jetzt – wry setzt eine eigene Inhaltsansicht ein, das Milchglas gehört unter den
    // WebView darin (sonst wäre das Fenster nur durchsichtig, nicht weichgezeichnet)
    #[cfg(target_os = "macos")]
    if glass && !apply_glass(&window) {
        // Dann deckend: die Oberfläche meldet beim Laden ihr Thema (`theme:`), die Antwort schaltet
        // das Milchglas dort ab
        GLASS.store(false, Ordering::Relaxed);
    }

    // Server starten (blockiert nicht das Fenster)
    let server: Arc<Mutex<Option<server::Server>>> = Arc::new(Mutex::new(None));
    match ports {
        Ok((port, preview)) => {
            tracing::info!("Server auf 127.0.0.1:{port}, Vorschau auf {preview}");
            let p = proxy.clone();
            let slot = server.clone();
            std::thread::spawn(move || {
                let r = server::start(port).map(|s| {
                    let port = s.port;
                    *slot.lock().unwrap() = Some(s);
                    port
                });
                let _ = p.send_event(UserEvent::ServerReady(r));
            });
        }
        Err(e) => {
            let _ = proxy.send_event(UserEvent::ServerReady(Err(e)));
        }
    }

    // Updater und Takt für die Sperre: eigene kleine Laufzeit
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("Tokio");
    {
        let p = proxy.clone();
        rt.spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            loop {
                let result = updater::check(&updater::current_version()).await;
                if let Err(e) = &result {
                    tracing::warn!("Update-Prüfung: {e}");
                }
                let _ = p.send_event(UserEvent::UpdateChecked { result, manual: false, quiet: false });
                tokio::time::sleep(updater::CHECK_INTERVAL).await;
            }
        });
        let p = proxy.clone();
        rt.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(15)).await;
                if p.send_event(UserEvent::Tick).is_err() {
                    break;
                }
            }
        });
    }

    let mut updates = UpdateState::default();
    // Läuft gerade eine Abfrage der Rechte? (Dialoge nacheinander, nicht übereinander)
    let perm_busy = Arc::new(AtomicBool::new(false));
    // Letzter automatisch gezeigter Hinweis auf fehlende Rechte (nicht öfter als einmal je Minute)
    #[cfg_attr(not(target_os = "macos"), allow(unused_mut, unused_variables))]
    let mut perm_hint_at: Option<std::time::Instant> = None;
    let mut extra: HashMap<WindowId, (Window, WebView)> = HashMap::new();
    let mut main_window = Some((window, webview));
    // Oberfläche von luCode geladen? Beim Start mit Sperre erst nach dem Entsperren.
    let mut ui_loaded = false;
    // Liegt die Oberfläche vorn (Fokus in der Seite, gemeldet als `front:1|0`)?
    let mut ui_front = false;
    // Menüleiste (macOS): Symbol, Fenster und wann es zuletzt verschwand (ein Klick auf das
    // Symbol bei offenem Fenster soll es schliessen, nicht gleich wieder öffnen)
    #[cfg(target_os = "macos")]
    let mut tray_icon: Option<tray_icon::TrayIcon> = None;
    #[cfg(target_os = "macos")]
    let mut tray_win: Option<(Window, WebView)> = None;
    #[cfg(target_os = "macos")]
    let mut tray_hidden_at = std::time::Instant::now() - Duration::from_secs(10);
    let _log_guard = log_guard;

    event_loop.run(move |event, target, control_flow| {
        *control_flow = ControlFlow::Wait;
        let quit = |control_flow: &mut ControlFlow| {
            if let Some(s) = server.lock().unwrap().as_mut() {
                s.stop(Duration::from_secs(4));
            }
            *control_flow = ControlFlow::Exit;
        };
        let port = *server_port.lock().unwrap();
        match event {
            Event::NewEvents(StartCause::Init) => {
                #[cfg(target_os = "macos")]
                menu.init_for_nsapp();
                #[cfg(target_os = "macos")]
                {
                    let p = proxy.clone();
                    tray_icon = tray::create(move |ev| {
                        let _ = p.send_event(UserEvent::Tray(ev));
                    });
                }
                // Windows: kein Menü (Updates, Sperre und Ordner stehen in Einstellungen → App)
                #[cfg(windows)]
                let _ = &menu;
            }
            Event::Reopen { .. } => {
                if let Some((w, _)) = &main_window {
                    w.set_visible(true);
                    w.set_focus();
                }
            }
            #[cfg(target_os = "macos")]
            Event::WindowEvent { window_id, event: WindowEvent::Resized(_) | WindowEvent::Focused(true), .. } if window_id == main_id => {
                if let Some((w, wv)) = &main_window {
                    send_traffic_light(w, wv);
                }
            }
            #[cfg(windows)]
            Event::WindowEvent { window_id, event: WindowEvent::Resized(_), .. } if window_id == main_id => {
                if let Some((w, wv)) = &main_window {
                    send_window_state(w, wv);
                }
            }
            #[cfg(target_os = "macos")]
            Event::WindowEvent { window_id, event: WindowEvent::Focused(false) | WindowEvent::CloseRequested, .. }
                if tray_win.as_ref().is_some_and(|(w, _)| w.id() == window_id) =>
            {
                if let Some((w, _)) = &tray_win {
                    if w.is_visible() {
                        w.set_visible(false);
                        tray_hidden_at = std::time::Instant::now();
                    }
                }
            }
            Event::WindowEvent { window_id, event: WindowEvent::CloseRequested, .. } => {
                if window_id == main_id {
                    if cfg!(target_os = "macos") {
                        // Wie bei macOS üblich: Fenster schliessen, App (und Agenten) laufen weiter
                        if let Some((w, _)) = &main_window {
                            w.set_visible(false);
                        }
                    } else {
                        // Windows: ohne Dock – Fenster schliessen beendet die App
                        install_on_exit(&mut updates);
                        quit(control_flow);
                    }
                } else {
                    extra.remove(&window_id);
                }
            }
            Event::UserEvent(ev) => match ev {
                #[cfg(target_os = "macos")]
                UserEvent::Tray(tray_icon::TrayIconEvent::Click {
                    rect,
                    button: tray_icon::MouseButton::Left,
                    button_state: tray_icon::MouseButtonState::Up,
                    ..
                }) => {
                    let _ = &tray_icon;
                    let open = tray_win.as_ref().is_some_and(|(w, _)| w.is_visible());
                    if open {
                        if let Some((w, _)) = &tray_win {
                            w.set_visible(false);
                        }
                    } else if tray_hidden_at.elapsed() < Duration::from_millis(350) {
                        // Gerade durch den Klick auf das Symbol verschwunden – zu lassen
                    } else if lock.locked || port.is_none() || !ui_loaded {
                        // Gesperrt oder noch nicht bereit: Hauptfenster (mit Sperre) zeigen
                        if let Some((w, _)) = &main_window {
                            w.set_visible(true);
                            w.set_focus();
                        }
                    } else {
                        if tray_win.is_none() {
                            if let (Some(w), Some(p)) = (tray::window(target), port) {
                                let url = format!("http://127.0.0.1:{p}/tray");
                                match build_webview(&w, &proxy, server_port.clone(), false, true, Some(&url)) {
                                    Ok(wv) => tray_win = Some((w, wv)),
                                    Err(e) => tracing::warn!("Menüleisten-Fenster: {e}"),
                                }
                            }
                        }
                        if let Some((w, wv)) = &tray_win {
                            tray::place(w, rect);
                            w.set_visible(true);
                            w.set_focus();
                            let _ = wv.evaluate_script("window.__luTrayShown && window.__luTrayShown()");
                        }
                    }
                }
                #[cfg(target_os = "macos")]
                UserEvent::Tray(_) => {}
                UserEvent::TrayIpc(msg) => {
                    #[cfg(target_os = "macos")]
                    if let Some((w, _)) = &tray_win {
                        w.set_visible(false);
                        tray_hidden_at = std::time::Instant::now();
                    }
                    // Thread (oder neuen Thread) im Hauptfenster öffnen
                    let target_id = match msg.as_str() {
                        "tray:new" => Some(-1),
                        "tray:main" => None,
                        m => m.strip_prefix("tray:open:").and_then(|id| id.parse::<i64>().ok()),
                    };
                    if let Some((w, wv)) = &main_window {
                        w.set_visible(true);
                        w.set_minimized(false);
                        w.set_focus();
                        if let Some(id) = target_id {
                            let _ = wv.evaluate_script(&format!("window.__luOpenThread && window.__luOpenThread({id})"));
                        }
                    }
                }
                UserEvent::ServerReady(Ok(p)) => {
                    *server_port.lock().unwrap() = Some(p);
                    // Fehlende Ordnerrechte jetzt anfragen (Dialoge von macOS), nicht erst mitten in
                    // einem Agenten-Lauf; verweigerte zeigt die App einmal je Version
                    #[cfg(target_os = "macos")]
                    {
                        let p = proxy.clone();
                        std::thread::spawn(move || {
                            let denied = permissions::ask_missing_folders();
                            let _ = p.send_event(UserEvent::Permissions);
                            if !denied.is_empty() && permissions::hint_due() {
                                let _ = p.send_event(UserEvent::PermissionHint);
                            }
                        });
                    }
                    if let Some((w, wv)) = &main_window {
                        if lock.locked {
                            // Oberfläche erst nach dem Entsperren laden
                            show_lock(wv);
                        } else {
                            let _ = wv.load_url(&server::login_url(p));
                            ui_loaded = true;
                        }
                        w.set_focus();
                    }
                }
                UserEvent::ServerReady(Err(e)) => {
                    tracing::error!("Server: {e}");
                    if let Some((_, wv)) = &main_window {
                        let _ = wv.load_html(&overlay::loading_page(Some(&e)));
                    }
                }
                UserEvent::PageLoaded(id) => {
                    if id == main_id {
                        if let Some((_w, wv)) = &main_window {
                            #[cfg(target_os = "macos")]
                            send_traffic_light(_w, wv);
                            #[cfg(windows)]
                            send_window_state(_w, wv);
                            if lock.locked {
                                show_lock(wv);
                            } else if let Some(u) = banner_due(&updates, &lock) {
                                show_update(wv, u);
                            }
                        }
                    }
                }
                UserEvent::PermissionHint => {
                    #[cfg(target_os = "macos")]
                    if let Some((w, wv)) = &main_window {
                        if !lock.locked && perm_hint_at.map(|t: std::time::Instant| t.elapsed() > Duration::from_secs(60)).unwrap_or(true) {
                            perm_hint_at = Some(std::time::Instant::now());
                            w.set_visible(true);
                            show_settings(wv, lock.settings.enabled(), lock.settings.lock_minutes);
                        }
                    }
                }
                UserEvent::Permissions => {
                    if let Some((_, wv)) = &main_window {
                        #[cfg(target_os = "macos")]
                        send_permissions(wv, perm_busy.load(Ordering::SeqCst));
                        #[cfg(not(target_os = "macos"))]
                        let _ = (wv, &perm_busy);
                    }
                }
                UserEvent::Tick => {
                    if lock.due() && lock.lock_now() {
                        tracing::info!("Code-Sperre nach Inaktivität");
                        apply_lock(&main_window, &mut extra);
                    }
                    // Vorgemerktes Update: jetzt, wenn gerade nichts läuft und niemand tippt
                    if updates.ready.is_some() && !updates.installing && quiet_moment(&lock, &main_window, ui_front) {
                        announce_install(&rt, &proxy, &mut updates, &main_window);
                    }
                }
                UserEvent::UpdateChecked { result, manual, quiet } => {
                    // Knopf „Nach Updates suchen“ in der Seitenleiste: Ergebnis melden (ein gefundenes
                    // Update meldet unten `send_update_state`, auch nach einer automatischen Prüfung)
                    if let Some((_, wv)) = &main_window {
                        match &result {
                            Ok(None) if manual => update_ui(wv, "current", &updater::current_version().to_string()),
                            Err(e) if manual => update_ui(wv, "error", e),
                            _ => {}
                        }
                    }
                    match result {
                        Ok(Some(u)) => {
                            ids.install.set_text(format!("Update auf {} installieren …", u.version));
                            ids.install.set_enabled(true);
                            let auto = automatic(&lock, &u);
                            let staged = updates.ready.as_ref().is_some_and(|(r, _)| r.version == u.version);
                            let fresh = updates.available.as_ref().map(|a| a.version != u.version).unwrap_or(true);
                            // Hinweis mit Knöpfen: Läuft das Update automatisch, nur nach „Nach Updates
                            // suchen“ im Menü bzw. in den Einstellungen – sonst bei jeder neuen Version
                            let show = if auto { manual && !quiet } else { manual || (fresh && updates.dismissed.as_ref() != Some(&u.version)) };
                            // (auch während es schon still lädt – „Aktualisieren“ zeigt dann den Fortschritt)
                            if show && (!updates.busy || updates.silent) && !updates.installing && !lock.locked {
                                if let Some((w, wv)) = &main_window {
                                    if manual {
                                        w.set_visible(true);
                                        w.set_focus();
                                    }
                                    show_update(wv, &u);
                                }
                            }
                            // Eine neuere Version löst eine schon vorgemerkte ab
                            if !staged && !updates.installing {
                                if let Some((_, old)) = updates.ready.take() {
                                    updater::clear_pending();
                                    let _ = std::fs::remove_file(old);
                                }
                            }
                            updates.available = Some(u);
                            // Automatisch: still laden, prüfen und vormerken – installiert wird in
                            // einem ruhigen Moment (`UserEvent::Tick`), beim Beenden oder beim Start
                            if auto && !staged {
                                start_download(&rt, &proxy, &mut updates, &main_window, true);
                            }
                            send_update_state(&main_window, &updates);
                        }
                        Ok(None) => {
                            if manual && !quiet {
                                message(
                                    "Keine Updates",
                                    &format!("luCode {} ist die neueste Version.", updater::current_version()),
                                    rfd::MessageLevel::Info,
                                );
                            }
                        }
                        Err(e) => {
                            if manual && !quiet {
                                message("Update-Prüfung fehlgeschlagen", &e, rfd::MessageLevel::Warning);
                            }
                        }
                    }
                }
                UserEvent::Ipc { msg, trusted } => {
                    if msg == "activity" {
                        lock.activity();
                    } else if let Some(on) = msg.strip_prefix("front:") {
                        // Nur das Hauptfenster zählt (Vorschau- und Menüleisten-Fenster melden es auch)
                        if trusted {
                            ui_front = on == "1";
                        }
                    } else if !trusted {
                        tracing::warn!("Nachricht aus fremder Seite ignoriert");
                    } else if let Some(on) = msg.strip_prefix("linkpanel:") {
                        LINK_PANEL.store(on == "1", Ordering::Relaxed);
                    } else if let Some(code) = msg.strip_prefix("lock:unlock:") {
                        if let Some((_, wv)) = &main_window {
                            match lock.unlock(code) {
                                Ok(()) => {
                                    if !ui_loaded {
                                        if let Some(p) = port {
                                            let _ = wv.load_url(&server::login_url(p));
                                            ui_loaded = true;
                                        }
                                    } else {
                                        let _ = wv.evaluate_script("window.__luLock && window.__luLock.hide()");
                                        if let Some(u) = banner_due(&updates, &lock) {
                                            show_update(wv, u);
                                        }
                                    }
                                }
                                Err(e) => {
                                    let _ = wv.evaluate_script(&format!(
                                        "window.__luLock && window.__luLock.error({})",
                                        overlay::js_str(&e)
                                    ));
                                }
                            }
                        }
                    } else if let Some(json) = msg.strip_prefix("settings:save:") {
                        let result = serde_json::from_str::<SettingsSave>(json)
                            .map_err(|e| e.to_string())
                            .and_then(|s| lock.update(&s.current, s.pin.as_deref(), s.minutes));
                        if let Some((_, wv)) = &main_window {
                            let (ok, text) = match &result {
                                Ok(()) => (true, String::new()),
                                Err(e) => (false, e.clone()),
                            };
                            let _ = wv.evaluate_script(&format!(
                                "window.__luSettings && window.__luSettings.result({ok}, {})",
                                overlay::js_str(&text)
                            ));
                        }
                        if result.is_ok() {
                            tracing::info!(
                                "Code-Sperre: {}, {} Minuten",
                                if lock.settings.enabled() { "ein" } else { "aus" },
                                lock.settings.lock_minutes
                            );
                        }
                    } else if msg == "window:drag" {
                        if let Some((w, _)) = &main_window {
                            let _ = w.drag_window();
                        }
                    } else if msg == "window:zoom" {
                        if let Some((w, _)) = &main_window {
                            w.set_maximized(!w.is_maximized());
                        }
                    } else if msg == "window:fullscreen" {
                        // Canvas-Modus: Vollbild-Knopf (nur noch die Canvas)
                        if let Some((w, _wv)) = &main_window {
                            let full = w.fullscreen().is_some();
                            w.set_fullscreen(if full { None } else { Some(tao::window::Fullscreen::Borderless(None)) });
                            #[cfg(windows)]
                            send_window_state(w, _wv);
                        }
                    } else if msg == "window:minimize" {
                        if let Some((w, _)) = &main_window {
                            w.set_minimized(true);
                        }
                    } else if msg == "window:close" {
                        // Wie der Schliessen-Knopf des Systems
                        if cfg!(target_os = "macos") {
                            if let Some((w, _)) = &main_window {
                                w.set_visible(false);
                            }
                        } else {
                            install_on_exit(&mut updates);
                            quit(control_flow);
                        }
                    } else if let Some(dir) = msg.strip_prefix("window:resize:") {
                        // Rahmenloses Fenster (Windows): am oberen Rand ziehen ändert die Grösse
                        if let (Some((w, _)), Some(d)) = (&main_window, resize_direction(dir)) {
                            let _ = w.drag_resize_window(d);
                        }
                    } else if msg == "update:check" {
                        let p = proxy.clone();
                        rt.spawn(async move {
                            let result = updater::check(&updater::current_version()).await;
                            let _ = p.send_event(UserEvent::UpdateChecked { result, manual: true, quiet: false });
                        });
                    } else if msg == "lock:now" {
                        if lock.lock_now() {
                            apply_lock(&main_window, &mut extra);
                        } else if let Some((_, wv)) = &main_window {
                            // Noch kein Code: Einstellungen öffnen
                            let _ = wv.evaluate_script(&format!(
                                "window.__luSettings && window.__luSettings.show(false, {}, {})",
                                lock.settings.lock_minutes,
                                cfg!(target_os = "macos")
                            ));
                        }
                    } else if msg == "app:data" {
                        open_external(&server::data_dir().to_string_lossy());
                    } else if msg == "app:logs" {
                        open_external(&server::log_dir().join("lucode.log").to_string_lossy());
                    } else if let Some(json) = msg.strip_prefix("notify:") {
                        if let Ok(n) = serde_json::from_str::<NotifyMsg>(json) {
                            native_notify(&n.title, &n.body);
                        }
                    } else if msg == "perm:hint" {
                        let _ = proxy.send_event(UserEvent::PermissionHint);
                    } else if let Some(theme) = msg.strip_prefix("theme:") {
                        set_window_theme(&main_window, theme);
                        if !GLASS.load(Ordering::Relaxed) {
                            if let Some((_, wv)) = &main_window {
                                let _ = wv.evaluate_script(overlay::NO_GLASS_SCRIPT);
                            }
                        }
                    } else if msg == "settings:open" {
                        if let Some((w, wv)) = &main_window {
                            if !lock.locked {
                                w.set_visible(true);
                                w.set_focus();
                                show_settings(wv, lock.settings.enabled(), lock.settings.lock_minutes);
                            }
                        }
                    } else if let Some(cmd) = msg.strip_prefix("perm:") {
                        #[cfg(target_os = "macos")]
                        if !lock.locked {
                            permission_command(cmd, &proxy, &perm_busy);
                        }
                        #[cfg(not(target_os = "macos"))]
                        let _ = cmd;
                    } else {
                        match msg.as_str() {
                            "update:install" => install_or_download(&rt, &proxy, &mut updates, &main_window),
                            "update:check:quiet" => {
                                let p = proxy.clone();
                                rt.spawn(async move {
                                    let result = updater::check(&updater::current_version()).await;
                                    let _ = p.send_event(UserEvent::UpdateChecked { result, manual: true, quiet: true });
                                });
                            }
                            // Oberfläche (neu) geladen: Stand des Updaters und die Einstellung zeigen
                            "update:state" => {
                                send_update_state(&main_window, &updates);
                                send_auto(&main_window, &lock);
                            }
                            // Schalter „Updates automatisch installieren“ (Einstellungen → App)
                            "update:auto:1" | "update:auto:0" => {
                                let on = msg.ends_with('1');
                                match lock.set_auto_update(on) {
                                    Ok(()) => tracing::info!("Automatische Updates: {}", if on { "ein" } else { "aus" }),
                                    Err(e) => tracing::warn!("Einstellung nicht gespeichert: {e}"),
                                }
                                send_auto(&main_window, &lock);
                                if on {
                                    // Gleich nachsehen – ein schon gefundenes Update wird nun still geladen
                                    let p = proxy.clone();
                                    rt.spawn(async move {
                                        let result = updater::check(&updater::current_version()).await;
                                        let _ = p.send_event(UserEvent::UpdateChecked { result, manual: false, quiet: true });
                                    });
                                }
                            }
                            "update:later" => {
                                updates.dismissed = updates.available.as_ref().map(|u| u.version.clone());
                                if let Some((_, wv)) = &main_window {
                                    let _ = wv.evaluate_script("window.__luUpdate && window.__luUpdate.hide()");
                                }
                            }
                            "update:notes" => {
                                if let Some(u) = &updates.available {
                                    open_url(&u.page_url);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                UserEvent::Progress(p) => {
                    if let Some((_, wv)) = &main_window {
                        if updates.silent {
                            // Still: nur die Zeile unten in der Seitenleiste
                            let percent = if p < 0.0 { -1 } else { (p * 100.0) as i64 };
                            update_ui(wv, "progress", &percent.to_string());
                        } else {
                            let _ = wv.evaluate_script(&format!("window.__luUpdate && window.__luUpdate.progress({p})"));
                        }
                    }
                }
                UserEvent::Downloaded(Err(e)) => {
                    updates.busy = false;
                    tracing::error!("Update: {e}");
                    if std::mem::take(&mut updates.silent) {
                        // Still gescheitert: kein Fenster – die nächste Prüfung versucht es wieder,
                        // die Seitenleiste bietet das Update zum Installieren an
                        send_update_state(&main_window, &updates);
                    } else {
                        status(&main_window, "Update fehlgeschlagen", &e, true);
                    }
                }
                UserEvent::Downloaded(Ok(file)) if updates.silent => {
                    updates.busy = false;
                    updates.silent = false;
                    if let Some(u) = updates.available.clone() {
                        match updater::stage(&u, &file) {
                            Ok(()) => {
                                tracing::info!("Update {} geladen – wird installiert, sobald nichts läuft", u.version);
                                updates.ready = Some((u, file));
                            }
                            Err(e) => {
                                tracing::warn!("Update {}: {e}", u.version);
                                let _ = std::fs::remove_file(&file);
                            }
                        }
                    }
                    send_update_state(&main_window, &updates);
                    // Passt es gerade? Sonst beim nächsten Takt
                    if updates.ready.is_some() && quiet_moment(&lock, &main_window, ui_front) {
                        announce_install(&rt, &proxy, &mut updates, &main_window);
                    }
                }
                UserEvent::InstallReady => {
                    updates.installing = false;
                    let force = std::mem::take(&mut updates.force);
                    if !force && lucode::busy() {
                        // In der Zwischenzeit hat doch ein Agent begonnen: weiter warten
                        send_update_state(&main_window, &updates);
                    } else if let Some((u, file)) = updates.ready.take() {
                        updater::clear_pending();
                        match updater::install(&file) {
                            Ok(Installed::Replaced(target)) => match updater::relaunch_or_rollback(&target) {
                                Ok(()) => {
                                    tracing::info!("Update {} installiert, Neustart", u.version);
                                    quit(control_flow);
                                }
                                Err(e) => {
                                    tracing::error!("Update {}: {e}", u.version);
                                    send_update_state(&main_window, &updates);
                                    status(&main_window, "Update fehlgeschlagen", &e, true);
                                }
                            },
                            Ok(Installed::OpenedDmg(text)) => {
                                send_update_state(&main_window, &updates);
                                status(&main_window, "Update bereit", &text, false);
                            }
                            Err(e) => {
                                tracing::error!("Update {}: {e}", u.version);
                                send_update_state(&main_window, &updates);
                                status(&main_window, "Update fehlgeschlagen", &e, true);
                            }
                        }
                    }
                }
                UserEvent::Downloaded(Ok(dmg)) => {
                    status(&main_window, "Update wird installiert …", "luCode startet gleich neu.", false);
                    match updater::install(&dmg) {
                        Ok(Installed::Replaced(bundle)) => match updater::relaunch_or_rollback(&bundle) {
                            Ok(()) => {
                                tracing::info!("Update installiert, Neustart");
                                quit(control_flow);
                            }
                            Err(e) => {
                                tracing::error!("Update: {e}");
                                updates.busy = false;
                                status(&main_window, "Update fehlgeschlagen", &e, true);
                            }
                        },
                        Ok(Installed::OpenedDmg(text)) => {
                            updates.busy = false;
                            status(&main_window, "Update bereit", &text, false);
                        }
                        Err(e) => {
                            updates.busy = false;
                            status(&main_window, "Update fehlgeschlagen", &e, true);
                        }
                    }
                }
                UserEvent::OpenWindow(url) => {
                    if !lock.locked {
                        open_window(target, &proxy, &server_port, &mut extra, &url);
                    }
                }
                UserEvent::Menu(e) => {
                    let id = e.id();
                    if id == ids.quit.id() {
                        install_on_exit(&mut updates);
                        quit(control_flow);
                    } else if id == ids.settings.id() {
                        if let Some((w, wv)) = &main_window {
                            w.set_visible(true);
                            w.set_focus();
                            if !lock.locked {
                                // Einstellungen der Oberfläche; ohne sie (Start, Fehlerseite) die der App
                                let _ = wv.evaluate_script(&format!(
                                    "if (window.__luOpenSettings) window.__luOpenSettings(); else if (window.__luSettings) window.__luSettings.show({}, {}, {})",
                                    lock.settings.enabled(),
                                    lock.settings.lock_minutes,
                                    cfg!(target_os = "macos")
                                ));
                            }
                        }
                    } else if id == ids.lock.id() {
                        if lock.lock_now() {
                            apply_lock(&main_window, &mut extra);
                        } else if let Some((_, wv)) = &main_window {
                            // Noch kein Code: Einstellungen öffnen
                            let _ = wv.evaluate_script(&format!(
                                "window.__luSettings && window.__luSettings.show(false, {}, {})",
                                lock.settings.lock_minutes,
                                cfg!(target_os = "macos")
                            ));
                        }
                    } else if id == ids.check.id() {
                        let p = proxy.clone();
                        rt.spawn(async move {
                            let result = updater::check(&updater::current_version()).await;
                            let _ = p.send_event(UserEvent::UpdateChecked { result, manual: true, quiet: false });
                        });
                    } else if id == ids.install.id() {
                        install_or_download(&rt, &proxy, &mut updates, &main_window);
                    } else if id == ids.reload.id() {
                        // Gesperrt: nicht neu laden (die Oberfläche bliebe sonst kurz sichtbar)
                        if let (Some(p), false) = (port, lock.locked) {
                            if let Some((_, wv)) = &main_window {
                                let _ = wv.load_url(&server::login_url(p));
                                ui_loaded = true;
                            }
                        }
                    } else if id == ids.data.id() {
                        open_external(&server::data_dir().to_string_lossy());
                    } else if id == ids.logs.id() {
                        open_external(&server::log_dir().join("lucode.log").to_string_lossy());
                    } else if id == ids.repo.id() {
                        open_external(REPO_PAGE);
                    } else if id == ids.close.id() {
                        // Fenster mit Fokus schliessen
                        if let Some(k) = extra.iter().find(|(_, (w, _))| w.is_focused()).map(|(k, _)| *k) {
                            extra.remove(&k);
                        } else if let Some((w, _)) = &main_window {
                            w.set_visible(false);
                        }
                    }
                }
            },
            Event::LoopDestroyed => {
                main_window.take();
                if let Some(s) = server.lock().unwrap().as_mut() {
                    s.stop(Duration::from_secs(4));
                }
            }
            _ => {}
        }
    });
}

fn build_webview(
    window: &Window,
    proxy: &EventLoopProxy<UserEvent>,
    server_port: Arc<Mutex<Option<u16>>>,
    is_main: bool,
    tray: bool,
    url: Option<&str>,
) -> wry::Result<WebView> {
    let id = window.id();
    let p_ipc = proxy.clone();
    let p_load = proxy.clone();
    let p_new = proxy.clone();
    let port_ipc = server_port.clone();
    let port_nav = server_port.clone();
    // Entwicklerwerkzeuge nur im Debug-Build oder mit LUCODE_DEVTOOLS=1 – sonst liesse sich die
    // Code-Sperre über „Element untersuchen" entfernen.
    let devtools = cfg!(debug_assertions) || std::env::var("LUCODE_DEVTOOLS").is_ok_and(|v| v == "1");
    let glass = GLASS.load(Ordering::Relaxed);
    let builder = WebViewBuilder::new()
        .with_initialization_script_for_main_only(overlay::INIT_SCRIPT, true)
        .with_initialization_script_for_main_only(overlay::LOCK_SCRIPT, true)
        .with_initialization_script_for_main_only(if is_main && cfg!(target_os = "macos") { overlay::WINDOW_SCRIPT } else { "" }, true)
        .with_initialization_script_for_main_only(if is_main && cfg!(windows) { overlay::WIN_SCRIPT } else { "" }, true)
        .with_initialization_script_for_main_only(if is_main || tray { overlay::NATIVE_SCRIPT } else { "" }, true)
        .with_initialization_script_for_main_only(if is_main && glass { overlay::GLASS_SCRIPT } else { "" }, true)
        // Fenster der Menüleiste: durchsichtig, die Seite zeichnet runde Ecken; Hauptfenster mit
        // Milchglas: durchsichtig, die Oberfläche tönt es nur
        .with_transparent(tray || (is_main && glass))
        .with_ipc_handler(move |req| {
            // Nur das Hauptfenster mit der eigenen Oberfläche (oder der Startseite der App) darf
            // Sperre, Einstellungen und Updates steuern – nicht Vorschauen oder fremde Seiten.
            let uri = req.uri();
            let own = match (uri.host(), uri.port_u16(), *port_ipc.lock().unwrap()) {
                (Some("127.0.0.1"), Some(p), Some(sp)) => p == sp,
                (None, None, _) => true,
                _ => uri.scheme_str() == Some("about") || uri.to_string().starts_with("about:"),
            };
            // Fenster der Menüleiste: nur seine eigenen Nachrichten (Thread öffnen usw.)
            if tray && own && req.body().starts_with("tray:") {
                let _ = p_ipc.send_event(UserEvent::TrayIpc(req.body().clone()));
                return;
            }
            let trusted = is_main && own;
            let _ = p_ipc.send_event(UserEvent::Ipc { msg: req.body().clone(), trusted });
        })
        .with_on_page_load_handler(move |ev, _url| {
            if matches!(ev, PageLoadEvent::Finished) {
                let _ = p_load.send_event(UserEvent::PageLoaded(id));
            }
        })
        // Das Hauptfenster bleibt bei luCode: Ein Link, der es auf eine fremde Seite führen würde
        // (etwa ein Link in einer Antwort, oder eine Seite, die sich selbst weiterleitet), geht an
        // den Browser – sonst liegt die fremde Seite über der ganzen App, ohne Weg zurück.
        .with_navigation_handler(move |url| {
            if !is_main {
                return true;
            }
            let port = *port_nav.lock().unwrap();
            if main_nav_allowed(&url, port, LINK_PANEL.load(Ordering::Relaxed)) {
                return true;
            }
            open_url(&url);
            false
        })
        .with_new_window_req_handler(move |url, _features| {
            // Eigene Seiten (Anhänge, Vorschau) in einem App-Fenster, alles andere im Browser
            if is_local(&url) && server_port.lock().unwrap().is_some() {
                let _ = p_new.send_event(UserEvent::OpenWindow(url));
            } else {
                open_url(&url);
            }
            NewWindowResponse::Deny
        })
        .with_download_started_handler(|url, path| {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .filter(|n| !n.is_empty())
                .or_else(|| url.rsplit('/').next().map(|s| s.split('?').next().unwrap_or(s).to_string()))
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| "download".into());
            let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
            *path = unique_path(home.join("Downloads").join(name));
            true
        })
        .with_download_completed_handler(|_url, path, ok| {
            if let (Some(p), true) = (path, ok) {
                reveal(&p);
            }
        })
        // Mikrofon für Dieter: die eigene Oberfläche darf (macOS fragt beim ersten Mal selbst),
        // fremde Seiten in Zusatzfenstern fragen wie im Browser
        .with_permission_handler(move |kind| match kind {
            wry::PermissionKind::Microphone if is_main => wry::PermissionResponse::Allow,
            _ => wry::PermissionResponse::Default,
        })
        .with_clipboard(true)
        // Merkmal der App: nur so antwortet der eingebaute Server (nicht im Browser)
        .with_user_agent(server::user_agent())
        .with_devtools(devtools)
        .with_back_forward_navigation_gestures(false);
    // Windows: Browser-Kürzel von WebView2 (F5, Strg+R, Alt+←, Strg+P …) aus; Kopieren/Einfügen bleibt
    #[cfg(windows)]
    let builder = {
        use wry::WebViewBuilderExtWindows;
        builder.with_browser_accelerator_keys(!is_main)
    };
    let builder = match url {
        Some(u) => builder.with_url(u),
        None => builder.with_html(overlay::loading_page(None)),
    };
    builder.build(window)
}

fn open_window(
    target: &EventLoopWindowTarget<UserEvent>,
    proxy: &EventLoopProxy<UserEvent>,
    server_port: &Arc<Mutex<Option<u16>>>,
    extra: &mut HashMap<WindowId, (Window, WebView)>,
    url: &str,
) {
    let Ok(window) = WindowBuilder::new()
        .with_title("luCode")
        .with_inner_size(tao::dpi::LogicalSize::new(1100.0, 780.0))
        .build(target)
    else {
        return;
    };
    // Nachrichten aus Zusatzfenstern gelten nie als vertrauenswürdig
    match build_webview(&window, proxy, server_port.clone(), false, false, Some(url)) {
        Ok(wv) => {
            extra.insert(window.id(), (window, wv));
        }
        Err(e) => tracing::error!("Fenster: {e}"),
    }
}

/// Rand für `window:resize:<n|ne|nw|…>` (rahmenloses Fenster unter Windows).
fn resize_direction(d: &str) -> Option<tao::window::ResizeDirection> {
    use tao::window::ResizeDirection as R;
    Some(match d {
        "n" => R::North,
        "s" => R::South,
        "e" => R::East,
        "w" => R::West,
        "ne" => R::NorthEast,
        "nw" => R::NorthWest,
        "se" => R::SouthEast,
        "sw" => R::SouthWest,
        _ => return None,
    })
}

/// Windows: maximiert/Vollbild an die Oberfläche (Symbol des Maximieren-Knopfs, Ränder).
#[cfg(windows)]
fn send_window_state(window: &Window, wv: &WebView) {
    let _ = wv.evaluate_script(&format!(
        "window.__luWinState && window.__luWinState({}, {})",
        window.is_maximized(),
        window.fullscreen().is_some()
    ));
}

/// Sperre zeigen und Zusatzfenster (Anhänge, Vorschau) schliessen.
fn apply_lock(main: &Option<(Window, WebView)>, extra: &mut HashMap<WindowId, (Window, WebView)>) {
    extra.clear();
    if let Some((_, wv)) = main {
        let _ = wv.evaluate_script("window.__luSettings && document.getElementById('lu-settings') && document.getElementById('lu-settings').remove()");
        show_lock(wv);
    }
}

/// `perm:list`, `perm:request:<id>`, `perm:all`, `perm:open:<id>` aus den Einstellungen.
#[cfg(target_os = "macos")]
fn permission_command(cmd: &str, proxy: &EventLoopProxy<UserEvent>, busy: &Arc<AtomicBool>) {
    if cmd == "list" {
        let _ = proxy.send_event(UserEvent::Permissions);
        return;
    }
    if let Some(kind) = cmd.strip_prefix("open:").and_then(permissions::Kind::from_id) {
        permissions::open_settings(kind);
        return;
    }
    let job: Box<dyn FnOnce() + Send> = if cmd == "all" {
        Box::new(permissions::request_all)
    } else if let Some(kind) = cmd.strip_prefix("request:").and_then(permissions::Kind::from_id) {
        Box::new(move || {
            let state = permissions::request(kind);
            tracing::info!("Recht {}: {state:?}", kind.id());
        })
    } else {
        return;
    };
    if busy.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = proxy.send_event(UserEvent::Permissions);
    let p = proxy.clone();
    let busy = busy.clone();
    // Die Abfragen blockieren, bis der Dialog von macOS beantwortet ist
    std::thread::spawn(move || {
        job();
        busy.store(false, Ordering::SeqCst);
        let _ = p.send_event(UserEvent::Permissions);
    });
}

/// Einstellungen der App (Code-Sperre, unter macOS mit den Rechten) zeigen.
fn show_settings(wv: &WebView, enabled: bool, minutes: u32) {
    let _ = wv.evaluate_script(&format!("window.__luSettings && window.__luSettings.show({enabled}, {minutes}, {})", cfg!(target_os = "macos")));
}

#[cfg(target_os = "macos")]
fn send_permissions(wv: &WebView, busy: bool) {
    let list = serde_json::to_string(&permissions::list()).unwrap_or_else(|_| "[]".into());
    let _ = wv.evaluate_script(&format!("window.__luSettings && window.__luSettings.perms({list}, {busy})"));
}

fn show_lock(wv: &WebView) {
    let _ = wv.evaluate_script("window.__luLock && window.__luLock.show()");
}

fn is_local(url: &str) -> bool {
    url.starts_with("http://127.0.0.1:") || url.starts_with("http://localhost:")
}

/// Ist in der Oberfläche ein Link-Fenster (eingebettete Seite) offen? Gemeldet mit `linkpanel:1`/`:0`.
static LINK_PANEL: AtomicBool = AtomicBool::new(false);

/// Darf das Hauptfenster diese Adresse laden? Eigene Seiten (Server von luCode, Lade- und
/// Sperrseite) ja, fremde Web-Seiten nein. Unter macOS meldet WebKit auch die Seiten in einem
/// `iframe` hier – solange das Link-Fenster offen ist, gehen fremde Seiten darum durch (die
/// Oberfläche bettet sie mit `sandbox` ein, sie können das Hauptfenster nicht ersetzen).
fn main_nav_allowed(url: &str, server_port: Option<u16>, panel_open: bool) -> bool {
    let u = url.trim_start().to_ascii_lowercase();
    if !(u.starts_with("http://") || u.starts_with("https://")) {
        // about:, data:, blob: und eigene Schemata der Lade- und Sperrseite
        return true;
    }
    let own = match server_port {
        Some(p) => [format!("http://127.0.0.1:{p}"), format!("http://localhost:{p}")]
            .iter()
            .any(|base| u.strip_prefix(base.as_str()).is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?', '#']))),
        // Server noch nicht gestartet: nur lokale Seiten
        None => is_local(&u),
    };
    own || (cfg!(target_os = "macos") && panel_open)
}

/// Liegt Milchglas hinter dem Hauptfenster? (Gesetzt vor dem ersten WebView.)
static GLASS: AtomicBool = AtomicBool::new(false);

/// Milchglas hinter dem Hauptfenster – der Schreibtisch und Fenster dahinter scheinen
/// weichgezeichnet durch, nicht nur durchsichtig:
/// - macOS: Vibrancy (`NSVisualEffectView`, wie die Seitenleisten nativer Apps) unter dem WebView,
///   nach dessen Bau (siehe [`content_view`]).
/// - Windows 11 (ab 22H2): eigenes Acryl, getönt nach dem Thema der Oberfläche – bleibt auch,
///   wenn das Fenster nicht vorn ist. Windows 10 und 11 21H2: Weichzeichnen hinter dem Fenster –
///   deren Acryl ruckelt beim Ziehen und Vergrössern. Siehe [`glass`].
///
/// `false`, wenn das System es nicht kann – dann zeichnet die Oberfläche deckend.
fn apply_glass(window: &Window) -> bool {
    #[cfg(target_os = "macos")]
    let result = match content_view(window) {
        Some(view) => window_vibrancy::apply_vibrancy(
            view,
            window_vibrancy::NSVisualEffectMaterial::UnderWindowBackground,
            Some(window_vibrancy::NSVisualEffectState::Active),
            None,
        )
        .map_err(|e| format!("{e:?}")),
        None => Err("keine Inhaltsansicht".to_string()),
    };
    #[cfg(windows)]
    let result = {
        use tao::platform::windows::WindowExtWindows;
        // Tönung vorerst dunkel – die Oberfläche meldet ihr Thema beim Laden (`theme:`)
        glass::apply(window.hwnd(), glass::Tint::Dark)
    };
    #[cfg(not(any(target_os = "macos", windows)))]
    let result: Result<(), String> = {
        let _ = window;
        Err("nicht unterstützt".into())
    };
    match result {
        Ok(()) => true,
        Err(e) => {
            tracing::info!("Kein Milchglas: {e}");
            false
        }
    }
}

/// Aktuelle Inhaltsansicht des Fensters als Handle für window-vibrancy. wry ersetzt die Ansicht
/// von tao durch eine eigene mit dem WebView darin; `Window` meldet aber weiter die alte, die
/// nicht mehr im Fenster hängt – Vibrancy dort bliebe unsichtbar.
#[cfg(target_os = "macos")]
struct ContentView(std::ptr::NonNull<std::ffi::c_void>);

#[cfg(target_os = "macos")]
impl tao::rwh_06::HasWindowHandle for ContentView {
    fn window_handle(&self) -> Result<tao::rwh_06::WindowHandle<'_>, tao::rwh_06::HandleError> {
        let raw = tao::rwh_06::RawWindowHandle::AppKit(tao::rwh_06::AppKitWindowHandle::new(self.0));
        // SAFETY: Das Fenster hält seine Inhaltsansicht, solange es offen ist; das Handle wird nur
        // sofort (im Hauptthread) benutzt.
        Ok(unsafe { tao::rwh_06::WindowHandle::borrow_raw(raw) })
    }
}

#[cfg(target_os = "macos")]
fn content_view(window: &Window) -> Option<ContentView> {
    use objc2_app_kit::NSWindow;
    use tao::platform::macos::WindowExtMacOS;
    let ns = unsafe { (window.ns_window() as *const NSWindow).as_ref()? };
    let view = ns.contentView()?;
    std::ptr::NonNull::new(objc2::rc::Retained::as_ptr(&view) as *mut std::ffi::c_void).map(ContentView)
}

/// Erscheinungsbild des Fensters wie das Thema der Oberfläche (`dark` = Nacht, `light` = Tag,
/// sonst wie das System) – das Milchglas dahinter (Vibrancy bzw. Acryl) wird damit dunkel bzw.
/// hell, unter Windows zusätzlich in der Farbe des Themas getönt.
fn set_window_theme(main: &Option<(Window, WebView)>, theme: &str) {
    let Some((w, _)) = main else { return };
    let native = match theme {
        "dark" => Some(tao::window::Theme::Dark),
        "light" => Some(tao::window::Theme::Light),
        _ => None,
    };
    w.set_theme(native);
    #[cfg(windows)]
    if GLASS.load(Ordering::Relaxed) {
        use tao::platform::windows::WindowExtWindows;
        let tint = match theme {
            "light" => glass::Tint::Light,
            "dark" => glass::Tint::Dark,
            // wie das System
            _ if w.theme() == tao::window::Theme::Light => glass::Tint::Light,
            _ => glass::Tint::Dark,
        };
        glass::retint(w.hwnd(), tint);
    }
}

/// Stand des Updaters an die Oberfläche: `available`, `downloading`, `ready`, `installing` (je mit
/// der Version), `progress` (Prozent, -1 = unbekannt), `current` (eigene Version) oder `error`
/// (mit Text).
fn update_ui(wv: &WebView, status: &str, text: &str) {
    let _ = wv.evaluate_script(&format!(
        "window.__luUpdateState && window.__luUpdateState({}, {})",
        overlay::js_str(status),
        overlay::js_str(text)
    ));
}

fn show_update(wv: &WebView, u: &Update) {
    let js = format!(
        "window.__luUpdate && window.__luUpdate.show({}, {})",
        overlay::js_str(&u.version.to_string()),
        overlay::js_str(&u.title)
    );
    let _ = wv.evaluate_script(&js);
}

fn status(main: &Option<(Window, WebView)>, title: &str, text: &str, error: bool) {
    if let Some((w, wv)) = main {
        w.set_visible(true);
        let js = format!(
            "window.__luUpdate && window.__luUpdate.status({}, {}, {error})",
            overlay::js_str(title),
            overlay::js_str(text)
        );
        let _ = wv.evaluate_script(&js);
    }
}

/// Läuft dieses Update automatisch? Eingeschaltet (Einstellungen → App bzw.
/// `LUCODE_AUTO_UPDATE=1`), das Release nennt eine Prüfsumme und das Programm kann sich selbst
/// ersetzen.
fn automatic(lock: &lock::Lock, u: &Update) -> bool {
    let on = lock.settings.auto_update || std::env::var("LUCODE_AUTO_UPDATE").is_ok_and(|v| v == "1");
    on && u.sha256.is_some() && updater::can_self_replace()
}

/// Update, für das der Hinweis mit Knöpfen (wieder) erscheinen soll: gefunden, nicht weggeklickt,
/// nichts in Arbeit – und nicht ohnehin automatisch unterwegs.
fn banner_due<'a>(updates: &'a UpdateState, lock: &lock::Lock) -> Option<&'a Update> {
    let u = updates.available.as_ref()?;
    let quiet = updates.busy || updates.installing || updates.ready.is_some() || updates.dismissed.as_ref() == Some(&u.version) || automatic(lock, u);
    (!quiet).then_some(u)
}

/// Ruhiger Moment für die Installation: Es läuft nichts, das ein Neustart abbräche (Agenten,
/// Installationen von Werkzeugen, ein Umzug), und niemand ist gerade bei der Sache – das Fenster
/// ist nicht zu sehen, oder seit [`QUIET_AFTER`] gab es keine Eingabe. Liegt das Fenster vorn,
/// liest vielleicht gerade jemand, ohne die Maus zu rühren: dort erst nach [`QUIET_IN_FRONT`].
fn quiet_moment(lock: &lock::Lock, main: &Option<(Window, WebView)>, ui_front: bool) -> bool {
    if lucode::busy() {
        return false;
    }
    let Some((w, _)) = main else { return true };
    if !w.is_visible() {
        return true;
    }
    // Vorn: Die Seite hat den Fokus (`front:1`) – das Fenster allein meldet ihn nicht, solange er
    // im WebView liegt
    let in_front = ui_front || w.is_focused();
    lock.idle() >= if in_front { QUIET_IN_FRONT } else { QUIET_AFTER }
}

/// Stand des Updaters an die Oberfläche (Zeile unten in der Seitenleiste): vorgemerkt, wird still
/// geladen oder verfügbar.
fn send_update_state(main: &Option<(Window, WebView)>, updates: &UpdateState) {
    let Some((_, wv)) = main else { return };
    if let Some((u, _)) = &updates.ready {
        update_ui(wv, "ready", &u.version.to_string());
    } else if let Some(u) = &updates.available {
        update_ui(wv, if updates.busy && updates.silent { "downloading" } else { "available" }, &u.version.to_string());
    }
}

/// Einstellung „Updates automatisch installieren“ an die Oberfläche (Schalter in Einstellungen →
/// App): an/aus und ob sich das Programm hier überhaupt selbst ersetzen kann.
fn send_auto(main: &Option<(Window, WebView)>, lock: &lock::Lock) {
    if let Some((_, wv)) = main {
        let _ = wv.evaluate_script(&format!(
            "window.__luUpdateAuto && window.__luUpdateAuto({}, {})",
            lock.settings.auto_update,
            updater::can_self_replace()
        ));
    }
}

/// Installation des vorgemerkten Updates ankündigen: Die Oberfläche merkt sich die offene Seite
/// (nach dem Neustart steht sie wieder da), kurz darauf folgt `UserEvent::InstallReady`.
fn announce_install(
    rt: &tokio::runtime::Runtime,
    proxy: &EventLoopProxy<UserEvent>,
    updates: &mut UpdateState,
    main: &Option<(Window, WebView)>,
) {
    let Some(version) = updates.ready.as_ref().map(|(u, _)| u.version.to_string()) else {
        return;
    };
    updates.installing = true;
    if let Some((_, wv)) = main {
        update_ui(wv, "installing", &version);
    }
    let p = proxy.clone();
    rt.spawn(async move {
        tokio::time::sleep(Duration::from_millis(700)).await;
        let _ = p.send_event(UserEvent::InstallReady);
    });
}

/// „Jetzt aktualisieren“ (Knopf im Hinweis, Zeile in der Seitenleiste, Menü): ein vorgemerktes
/// Update gleich einsetzen, sonst laden und danach installieren.
fn install_or_download(
    rt: &tokio::runtime::Runtime,
    proxy: &EventLoopProxy<UserEvent>,
    updates: &mut UpdateState,
    main: &Option<(Window, WebView)>,
) {
    if updates.ready.is_some() {
        if !updates.installing {
            updates.force = true;
            announce_install(rt, proxy, updates, main);
        }
    } else {
        start_download(rt, proxy, updates, main, false);
    }
}

/// Beim Beenden: ein vorgemerktes Update gleich einsetzen – der nächste Start ist dann schon die
/// neue Version (sonst holte ihn `updater::install_pending` nach).
fn install_on_exit(updates: &mut UpdateState) {
    if let Some((u, file)) = updates.ready.take() {
        updater::clear_pending();
        match updater::install(&file) {
            Ok(Installed::Replaced(_)) => tracing::info!("Update {} beim Beenden installiert", u.version),
            Ok(Installed::OpenedDmg(text)) => tracing::warn!("Update {}: {text}", u.version),
            Err(e) => tracing::warn!("Update {}: {e}", u.version),
        }
    }
}

/// Update laden. `silent` (automatische Updates): ohne Hinweisfenster, der Fortschritt steht nur
/// in der Seitenleiste, danach wird vorgemerkt; sonst mit Fortschritt im Hinweis und gleich
/// installiert.
fn start_download(
    rt: &tokio::runtime::Runtime,
    proxy: &EventLoopProxy<UserEvent>,
    updates: &mut UpdateState,
    main: &Option<(Window, WebView)>,
    silent: bool,
) {
    let Some(u) = updates.available.clone() else {
        return;
    };
    // Ohne Prüfsumme setzt luCode nichts ein (`updater::download`): Die Release-Seite öffnen, dort
    // wird von Hand installiert
    if u.sha256.is_none() {
        if !silent {
            open_url(&u.page_url);
            status(main, "Bitte von Hand installieren", "Dieses Release nennt keine Prüfsumme – die Release-Seite ist im Browser geöffnet.", false);
        }
        return;
    }
    if updates.busy {
        // Lädt schon still, und der Benutzer will es jetzt: Fortschritt zeigen, danach gleich
        // installieren
        if updates.silent && !silent {
            updates.silent = false;
            if let Some((w, wv)) = main {
                w.set_visible(true);
                let _ = wv.evaluate_script("window.__luUpdate && window.__luUpdate.progress(-1)");
            }
        }
        return;
    }
    updates.busy = true;
    updates.silent = silent;
    if let Some((w, wv)) = main {
        if silent {
            update_ui(wv, "downloading", &u.version.to_string());
        } else {
            w.set_visible(true);
            let _ = wv.evaluate_script("window.__luUpdate && window.__luUpdate.progress(0)");
        }
    }
    let p = proxy.clone();
    rt.spawn(async move {
        let pp = p.clone();
        let last = Mutex::new(-1i64);
        let r = updater::download(&u, move |f| {
            // Nur bei ganzen Prozenten melden
            let step = if f < 0.0 { -1 } else { (f * 100.0) as i64 };
            let mut l = last.lock().unwrap();
            if *l != step {
                *l = step;
                let _ = pp.send_event(UserEvent::Progress(f));
            }
        })
        .await;
        let _ = p.send_event(UserEvent::Downloaded(r));
    });
}

fn build_menu() -> (Menu, MenuIds) {
    let version = updater::current_version().to_string();
    let ids = MenuIds {
        settings: MenuItem::new("Einstellungen …", true, Some("CmdOrCtrl+Comma".parse().unwrap())),
        lock: MenuItem::new("Jetzt sperren", true, Some("CmdOrCtrl+L".parse().unwrap())),
        check: MenuItem::new("Nach Updates suchen …", true, None),
        install: MenuItem::new("Update installieren …", false, None),
        quit: MenuItem::new("luCode beenden", true, Some("CmdOrCtrl+Q".parse().unwrap())),
        // Ohne Tastenkürzel: ⌘R soll die App nicht wie eine Webseite neu laden
        reload: MenuItem::new("Oberfläche neu laden", true, None),
        data: MenuItem::new("Datenordner im Finder zeigen", true, None),
        logs: MenuItem::new("Protokoll öffnen", true, None),
        repo: MenuItem::new("luCode in nrzGit", true, None),
        close: MenuItem::new("Fenster schliessen", true, Some("CmdOrCtrl+W".parse().unwrap())),
    };
    let about = AboutMetadata {
        name: Some("luCode".into()),
        version: Some(version),
        comments: Some("Coding-Agenten, verbunden mit nrzGit – komplett in Rust.".into()),
        license: Some("AGPL-3.0-or-later".into()),
        ..Default::default()
    };
    let app = Submenu::with_items(
        "luCode",
        true,
        &[
            &PredefinedMenuItem::about(Some("Über luCode"), Some(about)),
            &PredefinedMenuItem::separator(),
            &ids.settings,
            &ids.lock,
            &PredefinedMenuItem::separator(),
            &ids.check,
            &ids.install,
            &PredefinedMenuItem::separator(),
            &PredefinedMenuItem::services(None),
            &PredefinedMenuItem::separator(),
            &PredefinedMenuItem::hide(None),
            &PredefinedMenuItem::hide_others(None),
            &PredefinedMenuItem::show_all(None),
            &PredefinedMenuItem::separator(),
            &ids.quit,
        ],
    )
    .unwrap();
    let edit = Submenu::with_items(
        "Bearbeiten",
        true,
        &[
            &PredefinedMenuItem::undo(None),
            &PredefinedMenuItem::redo(None),
            &PredefinedMenuItem::separator(),
            &PredefinedMenuItem::cut(None),
            &PredefinedMenuItem::copy(None),
            &PredefinedMenuItem::paste(None),
            &PredefinedMenuItem::select_all(None),
        ],
    )
    .unwrap();
    let view = Submenu::with_items(
        "Ansicht",
        true,
        &[&ids.reload, &PredefinedMenuItem::separator(), &PredefinedMenuItem::fullscreen(None)],
    )
    .unwrap();
    let window = Submenu::with_items(
        "Fenster",
        true,
        &[
            &PredefinedMenuItem::minimize(None),
            &PredefinedMenuItem::maximize(None),
            &PredefinedMenuItem::separator(),
            &ids.close,
        ],
    )
    .unwrap();
    let help = Submenu::with_items(
        "Hilfe",
        true,
        &[&ids.data, &ids.logs, &PredefinedMenuItem::separator(), &ids.repo],
    )
    .unwrap();
    let menu = Menu::with_items(&[&app, &edit, &view, &window, &help]).unwrap();
    #[cfg(target_os = "macos")]
    {
        window.set_as_windows_menu_for_nsapp();
        help.set_as_help_menu_for_nsapp();
    }
    (menu, ids)
}

/// Mitteilung von macOS (im Mitteilungszentrum, mit Ton).
fn native_notify(title: &str, body: &str) {
    #[cfg(target_os = "macos")]
    #[allow(deprecated)]
    {
        use objc2_foundation::{NSString, NSUserNotification, NSUserNotificationCenter, NSUserNotificationDefaultSoundName};
        let title: String = title.chars().take(120).collect();
        let body: String = body.chars().take(400).collect();
        // SAFETY: Aufruf im Hauptthread (Event-Loop); deprecated, aber ohne Signatur nutzbar.
        #[allow(deprecated)]
        unsafe {
            let n = NSUserNotification::new();
            n.setTitle(Some(&NSString::from_str(&title)));
            n.setInformativeText(Some(&NSString::from_str(&body)));
            n.setSoundName(Some(NSUserNotificationDefaultSoundName));
            NSUserNotificationCenter::defaultUserNotificationCenter().deliverNotification(&n);
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (title, body);
}

#[cfg(windows)]
#[link(name = "shell32")]
extern "system" {
    fn ShellExecuteW(hwnd: isize, operation: *const u16, file: *const u16, parameters: *const u16, directory: *const u16, show: i32) -> isize;
}

/// Adresse im Browser bzw. Datei oder Ordner im Explorer/Finder öffnen.
///
/// Unter Windows über die Shell selbst (`ShellExecuteW`) – nicht über `cmd /C start`: cmd liest
/// `&` als Trennzeichen zwischen Befehlen und schnitt jede Adresse am ersten `&` ab. Bei
/// Anmelde-Links kam so nur der erste Parameter beim Anbieter an (Google: „Required parameter is
/// missing: response_type“), die Anmeldung für Gemini war damit nicht möglich.
fn open_external(target: &str) {
    #[cfg(windows)]
    {
        let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
        let (verb, file) = (wide("open"), wide(target));
        // Rückgabe über 32 heisst: geöffnet
        let code = unsafe { ShellExecuteW(0, verb.as_ptr(), file.as_ptr(), std::ptr::null(), std::ptr::null(), 1) };
        if code <= 32 {
            // Das Ziel selbst nicht ins Protokoll (Anmelde-Links tragen Geheimnisse)
            tracing::warn!("Öffnen im Browser bzw. Explorer fehlgeschlagen (Code {code})");
        }
    }
    #[cfg(not(windows))]
    let _ = std::process::Command::new("/usr/bin/open").arg(target).spawn();
}

/// Ist das eine Adresse fürs Web (bzw. für das Mail-Programm)?
fn is_web_url(url: &str) -> bool {
    let u = url.trim_start().to_ascii_lowercase();
    (u.starts_with("https://") || u.starts_with("http://") || u.starts_with("mailto:")) && !url.chars().any(char::is_control)
}

/// Link aus der Oberfläche (oder aus einer Antwort aus dem Netz) im Browser öffnen. Nur
/// Web-Adressen: Die Shell *startet*, was man ihr gibt – ein Link auf ein Programm oder eine
/// Datei (`file:`, ein Pfad) in der Ausgabe eines Agenten darf darum nie dort ankommen.
fn open_url(url: &str) {
    if is_web_url(url) {
        open_external(url.trim());
    } else {
        tracing::warn!("Link nicht geöffnet: keine Web-Adresse");
    }
}

/// Datei im Finder bzw. Explorer zeigen.
fn reveal(path: &std::path::Path) {
    #[cfg(windows)]
    let _ = std::process::Command::new("explorer").arg(format!("/select,{}", path.display())).spawn();
    #[cfg(not(windows))]
    let _ = std::process::Command::new("/usr/bin/open").arg("-R").arg(path).spawn();
}

fn message(title: &str, text: &str, level: rfd::MessageLevel) {
    rfd::MessageDialog::new().set_title(title).set_description(text).set_level(level).set_buttons(rfd::MessageButtons::Ok).show();
}

fn unique_path(p: PathBuf) -> PathBuf {
    if !p.exists() {
        return p;
    }
    let stem = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let dir = p.parent().map(PathBuf::from).unwrap_or_default();
    (2..1000).map(|i| dir.join(format!("{stem} {i}{ext}"))).find(|c| !c.exists()).unwrap_or(p)
}

fn single_instance_lock() -> Result<std::fs::File, String> {
    // Nach einem Update startet die neue Version, während die alte noch beendet: kurz warten
    let relaunched = std::env::args().any(|a| a == "--relaunched");
    let deadline = std::time::Instant::now() + Duration::from_secs(if relaunched { 20 } else { 0 });
    loop {
        match try_instance_lock() {
            Ok(f) => return Ok(f),
            Err(e) if std::time::Instant::now() >= deadline => return Err(e),
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}

fn try_instance_lock() -> Result<std::fs::File, String> {
    let dir = server::data_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("app.lock"))
        .map_err(|e| e.to_string())?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(_) => Err("luCode läuft bereits.".into()),
    }
}

/// Protokoll nach `~/Library/Logs/luCode/lucode.log`.
fn init_logging() -> Option<()> {
    use tracing_subscriber::EnvFilter;
    let dir = server::log_dir();
    let _ = std::fs::create_dir_all(&dir);
    let filter = || {
        EnvFilter::try_from_env("LUCODE_LOG")
            .unwrap_or_else(|_| EnvFilter::new("info,rocket::server=warn,rocket::launch::_=warn,rocket::shield=warn"))
    };
    let path = dir.join("lucode.log");
    // Altes Protokoll ab 10 MB beiseitelegen
    if std::fs::metadata(&path).map(|m| m.len() > 10 * 1024 * 1024).unwrap_or(false) {
        let _ = std::fs::rename(&path, dir.join("lucode.old.log"));
    }
    match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        Ok(file) => {
            tracing_subscriber::fmt().with_ansi(false).with_env_filter(filter()).with_writer(Mutex::new(file)).init();
        }
        Err(_) => {
            tracing_subscriber::fmt().with_env_filter(filter()).init();
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::{is_web_url, main_nav_allowed};

    #[test]
    fn main_window_stays_with_lucode() {
        let p = Some(48120);
        assert!(main_nav_allowed("http://127.0.0.1:48120/", p, false));
        assert!(main_nav_allowed("http://127.0.0.1:48120/t/5?x=1", p, false));
        assert!(main_nav_allowed("about:blank", p, false));
        assert!(main_nav_allowed("data:text/html,x", p, false));
        // Fremde Seiten (auch ein anderer Port auf diesem Rechner) nicht
        assert!(!main_nav_allowed("https://discord.com/invite/x", p, false));
        assert!(!main_nav_allowed("http://127.0.0.1:481200/", p, false));
        assert!(!main_nav_allowed("http://127.0.0.1:47821/", p, false));
        assert!(main_nav_allowed("http://127.0.0.1:5173/", None, false));
        // Mit offenem Link-Fenster: unter macOS kommen die Seiten im iframe hier vorbei
        assert_eq!(main_nav_allowed("https://example.com/", p, true), cfg!(target_os = "macos"));
    }

    #[test]
    fn only_web_addresses_reach_the_shell() {
        // Der Anmelde-Link von Google trägt viele `&` – eine ganz normale Web-Adresse
        assert!(is_web_url(
            "https://accounts.google.com/o/oauth2/v2/auth?redirect_uri=https%3A%2F%2Fcodeassist.google.com%2Fauthcode&access_type=offline&scope=a%20b&state=x&response_type=code&client_id=1.apps.googleusercontent.com"
        ));
        assert!(is_web_url("http://example.com"));
        assert!(is_web_url("HTTPS://EXAMPLE.COM/x"));
        assert!(is_web_url("mailto:a@example.com"));
        // Alles, was die Shell als Programm oder Datei starten würde, bleibt draussen
        for bad in ["file:///C:/Windows/System32/calc.exe", r"C:\Windows\System32\calc.exe", "calc.exe", "javascript:alert(1)", "ms-settings:", "https://a.example/\nb", ""] {
            assert!(!is_web_url(bad), "{bad}");
        }
    }
}
