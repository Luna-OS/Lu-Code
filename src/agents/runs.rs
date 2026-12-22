//! Läufe: ein Aufruf des Agent-CLIs je Benutzernachricht. Der Prozess läuft im Arbeitsordner
//! des Threads (`workspace::thread_workdir`) mit der Umgebung des Kontos, nicht-interaktiv,
//! mit JSON-Ausgabe und ohne Rückfragen. Die Ausgabe wird zeilenweise vereinheitlicht
//! (`parse`) und als Nachrichten gespeichert und live gesendet. Höchstens
//! `config.max_parallel_runs` Läufe gleichzeitig, die übrigen warten in der Schlange.
//!
//! Jeder Lauf bekommt die MCP-Server `lucode` (`http://127.0.0.1:<port>/mcp`, Token je Lauf)
//! und – falls verbunden – `nrzgit` (`<nrzgit>/mcp`) und `lugit` (`<lugit>/mcp`, ab luGit 1.1.0),
//! jeweils mit dem Bearer-Token des Benutzers.

use super::accounts::{self, AccountRow};
use super::attachments::{self, AttachmentRow};
use super::kinds::spec;
use super::messages::{self, clip};
use super::parse::{describe, Ev, Parser};
use super::threads::{self, ThreadRow};
use super::{env, runtime, tools};
use crate::auth::session::{hash_token, new_token};
use crate::db::now;
use crate::error::{AppError, AppResult};
use crate::extras::mcp::{ExtraKind, ExtraMcp};
use crate::AppState;
use lucode_shared::agents::{EditDiff, SystemData, ToolCall, UserMessageData};
use lucode_shared::{AgentKind, Message, ThreadStatus};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::watch;

/// Werkzeuge von Claude Code im Nur-Lesen-Modus (lesen, suchen, lesende git-Befehle).
const CLAUDE_READ_ONLY_TOOLS: &[&str] = &[
    "Read",
    "Grep",
    "Glob",
    "LS",
    "WebSearch",
    "WebFetch",
    "TodoWrite",
    "Task",
    "Bash(git log:*)",
    "Bash(git show:*)",
    "Bash(git diff:*)",
    "Bash(git blame:*)",
    "Bash(git status:*)",
    "Bash(git grep:*)",
    "Bash(ls:*)",
];

/// Längste Eingabe als Programmargument (Linux: 128 KiB je Argument).
const MAX_ARG_PROMPT: usize = 100_000;

/// Hinweis im Chat, wenn ein Lauf ohne die alte Sitzung neu beginnt.
pub const SESSION_LOST: &str = "Der Agent hatte die alte Sitzung nicht mehr – er macht mit dem Verlauf dieses Chats weiter";

/// Werkzeuge von Grok für „Nur lesen“.
const GROK_READ_ONLY_TOOLS: &str = "read_file,grep,list_dir,web_search,web_fetch";

/// Lauf starten: Benutzernachricht speichern, Lauf anlegen (Warteschlange), Prozess im
/// Hintergrund. Liefert die Lauf-ID.
pub async fn start(state: &AppState, thread_id: i64, text: &str, attachment_ids: &[String]) -> AppResult<i64> {
    start_with(state, thread_id, text, attachment_ids, false).await
}

/// Wie [`start`]; `auto_resume` = von luCode nach einem Rate-Limit gesendet (sonst setzt eine
/// Nachricht des Benutzers ein geplantes Weitermachen zurück).
pub async fn start_with(state: &AppState, thread_id: i64, text: &str, attachment_ids: &[String], auto_resume: bool) -> AppResult<i64> {
    start_inner(state, thread_id, text, text, attachment_ids, auto_resume, false).await
}

/// Zwischenruf senden: im Chat steht `shown`, das CLI bekommt `prompt` (mit Hinweis).
pub async fn start_interjection(state: &AppState, thread_id: i64, shown: &str, prompt: &str, attachment_ids: &[String]) -> AppResult<i64> {
    start_inner(state, thread_id, shown, prompt, attachment_ids, false, true).await
}

async fn start_inner(state: &AppState, thread_id: i64, text: &str, prompt: &str, attachment_ids: &[String], auto_resume: bool, interjection: bool) -> AppResult<i64> {
    // KI-Kette: Konto am Limit → gleich mit der nächsten Stufe beginnen
    if !runtime::get(state).is_active(thread_id) {
        if let Err(e) = super::chains::preflight(state, thread_id).await {
            tracing::warn!("KI-Kette vor dem Lauf von Thread {thread_id}: {e}");
        }
    }
    let t = threads::row(state, thread_id).await?;
    let rt = runtime::get(state);
    let atts = attachments::load(state, t.user_id, attachment_ids).await?;
    let account_id = t.account_id.ok_or_else(|| AppError::bad("Kein Konto für diesen Thread."))?;
    let (stop_tx, stop_rx) = watch::channel(false);
    let (soft_tx, soft_rx) = watch::channel(0u8);
    let slot = Arc::new(tokio::sync::Mutex::new(None));
    {
        let mut active = rt.active.lock().unwrap_or_else(|e| e.into_inner());
        if active.contains_key(&thread_id) {
            return Err(AppError::conflict("Der Agent arbeitet noch – bitte warten oder stoppen."));
        }
        active.insert(thread_id, runtime::ActiveRun { run_id: 0, stop: stop_tx, soft: soft_tx, permit: slot.clone() });
    }
    let started = async {
        let data = messages::jv(&UserMessageData { attachments: atts.iter().map(AttachmentRow::to_json).collect(), auto_resume, interjection });
        let user_msg = messages::insert(state, t.user_id, thread_id, None, "user", text, &data).await?;
        let ts = now();
        let run_id: i64 = sqlx::query_scalar(
            "INSERT INTO runs (thread_id, agent_kind, account_id, model, effort, status, started_at) VALUES (?, ?, ?, ?, ?, 'queued', ?) RETURNING id",
        )
        .bind(thread_id)
        .bind(&t.agent_kind)
        .bind(account_id)
        .bind(&t.model)
        .bind(&t.effort)
        .bind(ts)
        .fetch_one(&state.db)
        .await?;
        sqlx::query("UPDATE messages SET run_id = ? WHERE id = ?").bind(run_id).bind(user_msg.id).execute(&state.db).await?;
        if t.title.trim().is_empty() {
            sqlx::query("UPDATE threads SET title = ? WHERE id = ?").bind(threads::title_from(text)).bind(thread_id).execute(&state.db).await?;
        }
        if auto_resume {
            sqlx::query("UPDATE threads SET resume_at = NULL WHERE id = ?").bind(thread_id).execute(&state.db).await?;
        } else {
            sqlx::query("UPDATE threads SET resume_at = NULL, resume_attempts = 0 WHERE id = ?").bind(thread_id).execute(&state.db).await?;
        }
        sqlx::query("UPDATE threads SET status = 'working', unread = 0, updated_at = ?, last_activity_at = ? WHERE id = ?")
            .bind(ts)
            .bind(ts)
            .bind(thread_id)
            .execute(&state.db)
            .await?;
        Ok::<(i64, i64), AppError>((run_id, user_msg.id))
    }
    .await;
    let (run_id, user_msg_id) = match started {
        Ok(v) => v,
        Err(e) => {
            rt.active.lock().unwrap_or_else(|e| e.into_inner()).remove(&thread_id);
            return Err(e);
        }
    };
    if let Some(a) = rt.active.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&thread_id) {
        a.run_id = run_id;
    }
    threads::publish(state, thread_id).await?;
    let job = Job {
        state: state.clone(),
        thread_id,
        run_id,
        user_msg_id,
        prompt: prompt.to_string(),
        attachments: atts,
        stop: stop_rx,
        soft: soft_rx,
        slot,
        continue_session: false,
    };
    tokio::spawn(job.run());
    Ok(run_id)
}

/// Lauf eines Threads stoppen (falls einer läuft). Wartet nicht.
pub fn signal_stop(state: &AppState, thread_id: i64) -> bool {
    let rt = runtime::get(state);
    let active = rt.active.lock().unwrap_or_else(|e| e.into_inner());
    match active.get(&thread_id) {
        Some(a) => {
            let _ = a.stop.send(true);
            true
        }
        None => false,
    }
}

/// So lange wartet ein Zwischenruf höchstens auf einen passenden Moment (Ende eines Werkzeugs
/// oder einer Antwort), dann wird der Lauf trotzdem beendet.
pub const SOFT_STOP_GRACE: Duration = Duration::from_secs(20);

/// Lauf eines Threads im nächsten passenden Moment beenden (Zwischenruf). `false` = läuft keiner.
pub fn signal_soft_stop(state: &AppState, thread_id: i64) -> bool {
    signal_interrupt(state, thread_id, SOFT)
}

/// Lauf eines Threads sofort für einen Zwischenruf beenden („Jetzt“ – ohne auf einen passenden
/// Moment zu warten und ohne „Gestoppt“). `false` = läuft keiner.
pub fn signal_interrupt_now(state: &AppState, thread_id: i64) -> bool {
    signal_interrupt(state, thread_id, NOW)
}

/// Stufen des Zwischenruf-Signals: im nächsten passenden Moment bzw. sofort.
const SOFT: u8 = 1;
const NOW: u8 = 2;

fn signal_interrupt(state: &AppState, thread_id: i64, level: u8) -> bool {
    let rt = runtime::get(state);
    let active = rt.active.lock().unwrap_or_else(|e| e.into_inner());
    match active.get(&thread_id) {
        Some(a) => {
            // Nie zurückstufen: ein „Jetzt“ bleibt ein „Jetzt“
            a.soft.send_modify(|v| *v = (*v).max(level));
            true
        }
        None => false,
    }
}

/// Thread und alle Subagenten (rekursiv) stoppen und warten, bis die Prozesse beendet sind.
pub async fn stop_tree(state: &AppState, thread_id: i64) -> AppResult<()> {
    let mut ids = vec![thread_id];
    let mut i = 0;
    while i < ids.len() {
        let kids: Vec<(i64,)> = sqlx::query_as("SELECT id FROM threads WHERE parent_id = ?").bind(ids[i]).fetch_all(&state.db).await?;
        ids.extend(kids.into_iter().map(|(k,)| k));
        i += 1;
    }
    let rt = runtime::get(state);
    for id in &ids {
        signal_stop(state, *id);
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    while ids.iter().any(|id| rt.is_active(*id)) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Hängengebliebene Zustände ohne Prozess aufräumen
    for id in &ids {
        if !rt.is_active(*id) {
            let st: Option<(String,)> = sqlx::query_as("SELECT status FROM threads WHERE id = ?").bind(id).fetch_optional(&state.db).await?;
            if st.is_some_and(|(s,)| ThreadStatus::parse(&s).is_active()) {
                threads::set_status(state, *id, ThreadStatus::Idle, None).await?;
            }
        }
    }
    Ok(())
}

/// Nach einem Neustart: Läufe, die noch als laufend gelten, sind abgebrochen.
pub async fn recover(state: &AppState) -> AppResult<()> {
    let ts = now();
    sqlx::query("UPDATE runs SET status = 'error', error = 'Server neu gestartet', finished_at = ? WHERE status IN ('queued', 'running')")
        .bind(ts)
        .execute(&state.db)
        .await?;
    sqlx::query("UPDATE threads SET status = 'error', unread = 1, updated_at = ? WHERE status IN ('working', 'waiting')")
        .bind(ts)
        .execute(&state.db)
        .await?;
    sqlx::query("DELETE FROM run_tokens").execute(&state.db).await?;
    let _ = tokio::fs::remove_dir_all(state.config.tmp_dir().join("runs")).await;
    Ok(())
}

// ------------------------------------------------------------------ Ausführung

struct Job {
    state: AppState,
    thread_id: i64,
    run_id: i64,
    user_msg_id: i64,
    prompt: String,
    attachments: Vec<AttachmentRow>,
    stop: watch::Receiver<bool>,
    soft: watch::Receiver<u8>,
    slot: Arc<tokio::sync::Mutex<Option<tokio::sync::OwnedSemaphorePermit>>>,
    /// Neuer Versuch nach einem Verbindungsfehler, der die Sitzung des CLIs fortsetzt: statt
    /// `prompt` und der Anhänge geht [`super::retry::PROMPT`] raus
    continue_session: bool,
}

/// Ergebnis eines Laufs.
enum Outcome {
    Done,
    Stopped,
    /// Für einen Zwischenruf beendet: kein „Gestoppt“, die Warteschlange geht gleich raus
    Interrupted,
    Failed(String),
}

impl Job {
    /// Fester Rückgabetyp: über die Warteschlange startet ein Lauf am Ende den nächsten.
    fn run(self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(self.run_inner())
    }

    async fn run_inner(mut self) {
        let state = self.state.clone();
        let rt = runtime::get(&state);
        let thread_id = self.thread_id;
        let run_id = self.run_id;
        let rundir = state.config.tmp_dir().join("runs").join(run_id.to_string());
        let user_id = threads::row(&state, thread_id).await.map(|t| t.user_id).unwrap_or(0);
        let mut writer = Writer::new(state.clone(), user_id, thread_id, run_id);

        // Platz in der Warteschlange
        let permit = tokio::select! {
            p = rt.permits.clone().acquire_owned() => p.ok().map(Some),
            _ = stop_signal(&mut self.stop) => None,
            // Zwischenruf, bevor der Lauf überhaupt begann
            _ = interrupt_signal(&mut self.soft, SOFT) => Some(None),
        };
        let outcome = match permit {
            None => Outcome::Stopped,
            Some(None) => Outcome::Interrupted,
            Some(Some(p)) => {
                *self.slot.lock().await = Some(p);
                let _ = sqlx::query("UPDATE runs SET status = 'running', started_at = ? WHERE id = ?").bind(now()).bind(run_id).execute(&state.db).await;
                let _ = threads::publish(&state, thread_id).await;
                self.execute_with_retries(&rundir, &mut writer).await
            }
        };
        if let Err(e) = writer.finish().await {
            tracing::warn!("Lauf {run_id}: {e}");
        }
        let stopped = matches!(outcome, Outcome::Stopped);
        if matches!(outcome, Outcome::Interrupted) {
            tracing::info!("Lauf {run_id}: für einen Zwischenruf beendet");
        }
        if let Err(e) = self.finalize(outcome, &writer).await {
            tracing::error!("Lauf {run_id} abschliessen: {e}");
        }
        rt.active.lock().unwrap_or_else(|e| e.into_inner()).remove(&thread_id);
        drop(self.slot.lock().await.take());
        let _ = tokio::fs::remove_dir_all(&rundir).await;
        if let Err(e) = crate::workspace::after_run(&state, thread_id).await {
            tracing::warn!("after_run {thread_id}: {e}");
        }
        let _ = threads::publish(&state, thread_id).await;
        let _ = rt.finished.send(thread_id);
        // Während des Laufs gesendete Nachrichten jetzt abschicken
        if !stopped {
            // Eigene Aufgabe: flush startet wieder einen Lauf
            let st = state.clone();
            tokio::spawn(async move {
                if let Err(e) = super::queue::flush(&st, thread_id).await {
                    tracing::warn!("Warteschlange {thread_id}: {e}");
                }
            });
        }
    }

    async fn finalize(&self, outcome: Outcome, w: &Writer) -> AppResult<()> {
        let state = &self.state;
        let ts = now();
        let (status, error, thread_status, unread) = match &outcome {
            Outcome::Stopped | Outcome::Interrupted => ("stopped", String::new(), ThreadStatus::Idle, false),
            Outcome::Failed(e) => ("error", e.clone(), ThreadStatus::Error, true),
            Outcome::Done => ("done", String::new(), ThreadStatus::Done, true),
        };
        if let Outcome::Failed(e) = &outcome {
            if w.errors == 0 {
                messages::insert(state, w.user_id, self.thread_id, Some(self.run_id), "error", e, &json!({})).await?;
            }
        }
        if let Outcome::Stopped = outcome {
            let data = messages::jv(&SystemData::of("stopped"));
            messages::insert(state, w.user_id, self.thread_id, Some(self.run_id), "system", "Gestoppt", &data).await?;
        }
        sqlx::query(
            "UPDATE runs SET status = ?, exit_code = ?, error = ?, input_tokens = ?, output_tokens = ?, cost_usd = ?, cache_read_tokens = ?, cache_write_tokens = ?, reasoning_tokens = ?, session_id = ?, finished_at = ? WHERE id = ?",
        )
        .bind(status)
        .bind(w.exit_code)
        .bind(clip(&error, 2000))
        .bind(w.tally.usage.0)
        .bind(w.tally.usage.1)
        .bind(w.tally.usage.2)
        .bind(w.tally.detail.0)
        .bind(w.tally.detail.1)
        .bind(w.tally.detail.2)
        .bind(w.session.clone().unwrap_or_default())
        .bind(ts)
        .bind(self.run_id)
        .execute(&state.db)
        .await?;
        sqlx::query("DELETE FROM run_tokens WHERE run_id = ?").bind(self.run_id).execute(&state.db).await?;
        if let Some(sid) = &w.session {
            sqlx::query("UPDATE threads SET provider_session_id = ? WHERE id = ?").bind(sid).bind(self.thread_id).execute(&state.db).await?;
        }
        // Rate-Limit: erst das Weitermachen planen (fragt evtl. die Limits des Kontos ab), dann den
        // Status setzen – sonst steht der Thread solange als „Fehler“ statt als „Pause“ da
        let planned = match &outcome {
            Outcome::Failed(e) => super::resume::after_failure(state, self.thread_id, self.run_id, e).await,
            _ => Ok(()),
        };
        sqlx::query("UPDATE threads SET status = ?, unread = ?, updated_at = ?, last_activity_at = ? WHERE id = ?")
            .bind(thread_status.key())
            .bind(unread)
            .bind(ts)
            .bind(ts)
            .bind(self.thread_id)
            .execute(&state.db)
            .await?;
        planned?;
        match &outcome {
            Outcome::Done => {
                sqlx::query("UPDATE threads SET resume_attempts = 0 WHERE id = ?").bind(self.thread_id).execute(&state.db).await?;
                // Fertig und nichts mehr in der Warteschlange: Subagenten werden nicht mehr gebraucht
                if super::queue::load(state, self.thread_id).await?.is_empty() {
                    super::subagents::close_finished(state, self.thread_id).await?;
                }
                let t = threads::row(state, self.thread_id).await?;
                super::subagents::close_if_orphaned(state, &t).await?;
            }
            Outcome::Failed(_) | Outcome::Stopped | Outcome::Interrupted => {}
        }
        Ok(())
    }

    /// [`Self::execute`]; hat das CLI die Sitzung des Threads nicht mehr, einmal ohne sie mit dem
    /// Verlauf aus luCode. Bricht das CLI mit einem Verbindungsfehler ab („Request timed out“),
    /// nach einer kurzen Pause neu – höchstens [`super::retry::DELAYS`]-mal. Stopp und Zwischenruf
    /// beenden das Warten.
    async fn execute_with_retries(&mut self, rundir: &Path, w: &mut Writer) -> Outcome {
        let delays = super::retry::DELAYS;
        let mut attempt = 0;
        let mut restarted = false;
        loop {
            let outcome = match self.execute(rundir, w).await {
                Ok(o) => o,
                Err(e) => Outcome::Failed(e.to_string()),
            };
            let Outcome::Failed(error) = &outcome else { return outcome };
            if !restarted && super::retry::is_lost_session(error) {
                restarted = true;
                match self.forget_session(w).await {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(e) => tracing::warn!("Lauf {}: Neustart ohne Sitzung nicht möglich: {e}", self.run_id),
                }
            }
            let Some(&delay) = delays.get(attempt) else { return outcome };
            if !super::retry::is_transient(error) {
                return outcome;
            }
            attempt += 1;
            tracing::info!("Lauf {}: {} – neuer Versuch {attempt} in {delay} s", self.run_id, super::retry::short(error));
            if let Err(e) = self.prepare_retry(w, error, attempt, delays.len(), delay).await {
                tracing::warn!("Lauf {}: neuer Versuch nicht möglich: {e}", self.run_id);
                return outcome;
            }
            let mut now = self.soft.clone();
            tokio::select! {
                biased;
                _ = stop_signal(&mut self.stop) => return Outcome::Stopped,
                _ = interrupt_signal(&mut now, NOW) => return Outcome::Interrupted,
                _ = interrupt_signal(&mut self.soft, SOFT) => return Outcome::Interrupted,
                _ = tokio::time::sleep(Duration::from_secs(delay)) => {}
            }
            // Hat das CLI eine Sitzung angelegt, steht die Nachricht dort schon: nur fortsetzen
            if w.session.is_some() {
                let resumable = threads::row(&self.state, self.thread_id).await.is_ok_and(|t| spec(t.kind()).supports_resume);
                self.continue_session = self.continue_session || resumable;
            }
        }
    }

    /// Vor einem neuen Versuch: die Meldung des CLIs am Ende des Verlaufs (Fehler und die Antwort
    /// mit demselben Text) durch einen Hinweis „neuer Versuch“ ersetzen, Zähler zurücksetzen.
    async fn prepare_retry(&self, w: &mut Writer, error: &str, attempt: usize, attempts: usize, delay: u64) -> AppResult<()> {
        let state = &self.state;
        w.next_attempt().await?;
        self.remove_last(w, |role, content| match role {
            "error" => super::retry::is_transient(content),
            "assistant" => content.trim() == error.trim(),
            _ => false,
        })
        .await?;
        let data = messages::jv(&SystemData {
            kind: "retry".into(),
            resets_at: Some(now() + delay as i64),
            detail: clip(error.trim(), 500),
            attempt: Some(attempt as i64),
            attempts: Some(attempts as i64),
        });
        let text = format!("Verbindung zum Modell unterbrochen – neuer Versuch {attempt} von {attempts}");
        messages::insert(state, w.user_id, self.thread_id, Some(self.run_id), "system", &text, &data).await?;
        Ok(())
    }

    /// Das CLI kennt die Sitzung des Threads nicht mehr (alte Sitzungen räumen die CLIs selbst auf,
    /// Claude Code z. B. nach 30 Tagen): Sitzung vergessen, damit der nächste Aufruf neu beginnt
    /// und den Verlauf mitbekommt. `false` = der Thread hatte gar keine.
    async fn forget_session(&mut self, w: &mut Writer) -> AppResult<bool> {
        let state = &self.state;
        if !w.had_session {
            return Ok(false);
        }
        tracing::info!("Lauf {}: Sitzung nicht mehr vorhanden, neuer Anfang mit dem Verlauf", self.run_id);
        w.next_attempt().await?;
        w.session = None;
        self.continue_session = false;
        sqlx::query("UPDATE threads SET provider_session_id = '' WHERE id = ?").bind(self.thread_id).execute(&state.db).await?;
        self.remove_last(w, |role, content| matches!(role, "error" | "system") && super::retry::is_lost_session(content)).await?;
        messages::insert(state, w.user_id, self.thread_id, Some(self.run_id), "system", SESSION_LOST, &messages::jv(&SystemData::of("notice"))).await?;
        Ok(true)
    }

    /// Letzte Nachrichten dieses Laufs entfernen, solange `gone(Rolle, Inhalt)` zutrifft.
    async fn remove_last(&self, w: &Writer, gone: impl Fn(&str, &str) -> bool) -> AppResult<()> {
        let state = &self.state;
        let rows: Vec<(i64, Option<i64>, String, String)> =
            sqlx::query_as("SELECT id, run_id, role, content FROM messages WHERE thread_id = ? ORDER BY id DESC LIMIT 4")
                .bind(self.thread_id)
                .fetch_all(&state.db)
                .await?;
        let from = rows.iter().take_while(|(_, run_id, role, content)| *run_id == Some(self.run_id) && gone(role, content)).last().map(|(id, ..)| *id);
        if let Some(from) = from {
            sqlx::query("DELETE FROM messages WHERE thread_id = ? AND run_id = ? AND id >= ?").bind(self.thread_id).bind(self.run_id).bind(from).execute(&state.db).await?;
            crate::hub::publish(state, w.user_id, lucode_shared::HubEvent::MessagesRemoved { thread_id: self.thread_id, from_id: from });
        }
        Ok(())
    }

    async fn execute(&mut self, rundir: &Path, w: &mut Writer) -> AppResult<Outcome> {
        let state = self.state.clone();
        let t = threads::row(&state, self.thread_id).await?;
        let kind = t.kind();
        let account_id = t.account_id.ok_or_else(|| AppError::bad("Kein Konto für diesen Thread."))?;
        let acc = accounts::get_row(&state, t.user_id, account_id).await?;
        let Some((bin, _)) = tools::find_agent(&state, kind) else {
            return Ok(Outcome::Failed(format!("{} ist nicht installiert (Einstellungen → Werkzeuge).", kind.name())));
        };
        if tools::outdated_grok(kind, &bin) {
            return Ok(Outcome::Failed(tools::GROK_OUTDATED.into()));
        }
        let workdir = crate::workspace::thread_workdir(&state, self.thread_id).await?;
        w.workdirs = vec![workdir.to_string_lossy().into_owned()];
        if let Ok(c) = tokio::fs::canonicalize(&workdir).await {
            w.workdirs.push(c.to_string_lossy().into_owned());
        }
        tokio::fs::create_dir_all(rundir).await?;
        accounts::ensure_home(&state, acc.id).await?;
        accounts::touch(&state, acc.id).await?;
        let t = threads::row(&state, self.thread_id).await?; // Branch ggf. von thread_workdir gesetzt

        // MCP-Zugang dieses Laufs
        let token = new_token();
        sqlx::query("INSERT INTO run_tokens (token_hash, run_id, thread_id, created_at) VALUES (?, ?, ?, ?)")
            .bind(hash_token(&token))
            .bind(self.run_id)
            .bind(self.thread_id)
            .bind(now())
            .execute(&state.db)
            .await?;
        // luGit inzwischen mit MCP-Server? (nach einem Update von luGit; höchstens alle paar Minuten)
        let _ = crate::workspace::nrzgit::refresh_mcp(&state, t.user_id).await;
        let mcp = Mcp {
            url: format!("http://127.0.0.1:{}/mcp", runtime::get(&state).port()),
            token,
            // nrzGit und luGit – jeweils nur, wenn verbunden und mit MCP-Server (luGit ab 1.1.0)
            forges: crate::workspace::forge_accesses(&state, t.user_id)
                .await?
                .into_iter()
                .filter_map(|a| a.mcp().map(|(url, token)| Forge { name: a.server_name(), url, token }))
                .collect(),
            // Claude Code und Grok laden MCP-Werkzeuge bei Bedarf (Tool Search) – die anderen CLIs alle vorab
            gateway: !uses_tool_search(kind),
            // Eigene MCP-Server des Benutzers (Einstellungen → MCP-Server, z. B. Luma)
            extra: crate::extras::mcp::servers(&state, t.user_id).await,
        };

        let resume = if spec(kind).supports_resume && !t.provider_session_id.is_empty() { Some(t.provider_session_id.clone()) } else { None };
        w.had_session = resume.is_some();
        // Neuer Versuch nach einem Verbindungsfehler: Nachricht und Anhänge sind schon in der Sitzung
        let continuing = self.continue_session && resume.is_some();
        let prompt = if continuing { super::retry::PROMPT } else { self.prompt.as_str() };

        // Anhänge in den Laufordner kopieren
        let mut files: Vec<(PathBuf, bool, String)> = Vec::new();
        if !self.attachments.is_empty() && !continuing {
            let dir = rundir.join("attachments");
            tokio::fs::create_dir_all(&dir).await?;
            for (i, a) in self.attachments.iter().enumerate() {
                let target = dir.join(format!("{}-{}", i + 1, a.name));
                tokio::fs::copy(attachments::file_path(&state, &a.uuid)?, &target).await?;
                files.push((target, a.is_image(), a.content_type.clone()));
            }
        }

        let history = if resume.is_none() { history(&state, self.thread_id, self.user_msg_id).await? } else { String::new() };
        // Gespräch mit einem Bot: Persönlichkeit, Gedächtnis und Arbeitsordner statt Coding-Hinweis
        let hint = match super::bots::hint(&state, &t, &workdir, &forge_hint(&mcp)).await {
            Some(h) => h,
            None => format!("{}{}", system_hint(&t, &workdir, &mcp), crate::team::hint(&state, &t).await),
        };
        // Eigene Anweisungen des Benutzers und des Projekts (luCode)
        let hint = format!("{hint}{}", crate::extras::instructions_hint(&state, t.user_id, t.project_id).await);
        // Mit `@@name` einbezogene Repositories (andere Projekte) als Referenz
        let refs = crate::workspace::referenced_repos(&state, t.user_id, &self.prompt, t.project_id).await.unwrap_or_default();
        let ctx = Ctx { kind, t: &t, acc: &acc, workdir: &workdir, rundir, mcp: &mcp, hint, history, prompt, files: &files, refs: &refs, resume };
        let inv = invocation(&state, &ctx).await?;

        let envs = env::merge(vec![
            env::base(&state),
            accounts::env_for(&state, &acc),
            crate::workspace::agent_env(&state, t.user_id).await?,
            inv.env.clone(),
        ]);
        let mut cmd = crate::platform::command(&bin);
        cmd.args(&inv.args)
            .current_dir(&workdir)
            .env_clear()
            .envs(envs)
            .stdin(if inv.stdin.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        crate::platform::own_group(&mut cmd);
        // Ein offenes CLI des Threads schreibt in dieselbe Sitzung: schliessen
        super::terminals::close_cli(&state, self.thread_id);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return Ok(Outcome::Failed(format!("{} startet nicht: {e}", bin.display()))),
        };
        let pid = child.id();
        if let (Some(input), Some(mut stdin)) = (inv.stdin, child.stdin.take()) {
            tokio::spawn(async move {
                let _ = stdin.write_all(&input).await;
                let _ = stdin.shutdown().await;
            });
        }
        let stderr_tail = Arc::new(std::sync::Mutex::new(String::new()));
        if let Some(mut err) = child.stderr.take() {
            let tail = stderr_tail.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                while let Ok(n) = err.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let mut t = tail.lock().unwrap_or_else(|e| e.into_inner());
                    t.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if t.len() > 16_000 {
                        let cut = t.len() - 12_000;
                        let cut = (cut..t.len()).find(|i| t.is_char_boundary(*i)).unwrap_or(cut);
                        t.replace_range(..cut, "");
                    }
                }
            });
        }
        let stdout = child.stdout.take().ok_or_else(|| AppError::internal("stdout fehlt"))?;
        let mut reader = BufReader::with_capacity(1 << 16, stdout);
        let mut parser = Parser::new(kind);
        let mut line = Vec::new();
        let mut exit: Option<std::process::ExitStatus> = None;
        let mut stopped = false;
        let mut drain_until: Option<tokio::time::Instant> = None;
        // Zwischenruf: auf einen passenden Moment warten (kein Werkzeug offen und eines bzw. eine
        // Antwort ist gerade fertig), spätestens bis `soft_until`
        let mut soft_until: Option<tokio::time::Instant> = None;
        let mut interrupted = false;
        let mut open_tools: usize = 0;
        // „Jetzt“: eigener Empfänger, damit beide Stufen nebeneinander warten können
        let mut now = self.soft.clone();
        loop {
            tokio::select! {
                biased;
                _ = stop_signal(&mut self.stop) => {
                    stopped = true;
                    break;
                }
                _ = interrupt_signal(&mut now, NOW) => {
                    (stopped, interrupted) = (true, true);
                    break;
                }
                _ = interrupt_signal(&mut self.soft, SOFT), if soft_until.is_none() => {
                    soft_until = Some(tokio::time::Instant::now() + SOFT_STOP_GRACE);
                }
                _ = tokio::time::sleep_until(soft_until.unwrap_or_else(tokio::time::Instant::now)), if soft_until.is_some() && drain_until.is_none() => {
                    (stopped, interrupted) = (true, true);
                    break;
                }
                r = reader.read_until(b'\n', &mut line) => match r {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let text = String::from_utf8_lossy(&line);
                        let mut moment = false;
                        for ev in parser.line(&text) {
                            match &ev {
                                Ev::ToolStart { .. } => open_tools += 1,
                                Ev::ToolEnd { .. } => {
                                    open_tools = open_tools.saturating_sub(1);
                                    moment = true;
                                }
                                Ev::Text(_) | Ev::CloseText => moment = true,
                                _ => {}
                            }
                            w.apply(ev).await?;
                        }
                        // Erst nach einer ganzen Zeile leeren: wird das Lesen von einem anderen
                        // Zweig unterbrochen, bleibt der Anfang der Zeile erhalten
                        line.clear();
                        // Erst am Ende der Zeile prüfen: Text und Werkzeugbeginn kommen oft zusammen
                        if moment && open_tools == 0 && soft_until.is_some() && exit.is_none() {
                            (stopped, interrupted) = (true, true);
                            break;
                        }
                    }
                },
                s = child.wait(), if exit.is_none() => {
                    exit = s.ok();
                    // Programm beendet: Rest der Ausgabe noch kurz lesen
                    drain_until = Some(tokio::time::Instant::now() + Duration::from_secs(3));
                }
                _ = tokio::time::sleep_until(drain_until.unwrap_or_else(tokio::time::Instant::now)), if drain_until.is_some() => break,
            }
        }
        if stopped {
            // Ganze Prozessgruppe beenden (auch Befehle, die der Agent gestartet hat)
            if let Some(pid) = pid {
                crate::platform::kill_tree(pid, false);
            }
            if tokio::time::timeout(Duration::from_secs(3), child.wait()).await.is_err() {
                if let Some(pid) = pid {
                    crate::platform::kill_tree(pid, true);
                }
                let _ = child.start_kill();
                let _ = child.wait().await;
            }
            return Ok(if interrupted { Outcome::Interrupted } else { Outcome::Stopped });
        }
        if exit.is_none() {
            // Ausgabe zu, Programm läuft noch: kurz warten, dann beenden
            exit = match tokio::time::timeout(Duration::from_secs(10), child.wait()).await {
                Ok(Ok(s)) => Some(s),
                _ => {
                    if let Some(pid) = pid {
                        crate::platform::kill_tree(pid, true);
                    }
                    let _ = child.start_kill();
                    child.wait().await.ok()
                }
            };
        }
        w.exit_code = exit.and_then(|s| s.code()).map(i64::from);
        let code = w.exit_code.unwrap_or(-1);
        let tail = stderr_tail.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(err) = &w.result_error {
            return Ok(Outcome::Failed(if err.is_empty() { format!("{} meldet einen Fehler.", kind.name()) } else { err.clone() }));
        }
        if code != 0 {
            let lines: Vec<&str> = tail.lines().filter(|l| !l.trim().is_empty()).collect();
            let last = lines[lines.len().saturating_sub(15)..].join("\n");
            let msg = if last.is_empty() {
                format!("{} wurde mit Code {code} beendet.", kind.name())
            } else {
                format!("{} wurde mit Code {code} beendet:\n{}", kind.name(), super::parse::strip_ansi(&last))
            };
            return Ok(Outcome::Failed(msg));
        }
        Ok(Outcome::Done)
    }
}

/// Kurzer Nebenlauf ohne Werkzeuge mit Schreibrechten und ohne MCP (z. B. für `/btw`): gleiches
/// CLI und Konto wie der Thread, aber eigene Sitzung, günstiges Modell und niedrige Stufe. Der
/// Thread selbst (Sitzung, Verlauf, laufender Agent) bleibt unberührt. Liefert die Antwort.
/// Eigene Wahl für einen Nebenlauf (Agent, Konto, Modell, Stufe), z. B. für den Zwischenstand.
#[derive(Debug, Clone, Default)]
pub struct SidePick {
    pub agent: AgentKind,
    pub account_id: Option<i64>,
    pub model: String,
    pub effort: String,
}

pub async fn oneshot(state: &AppState, thread_id: i64, prompt: &str, pick: Option<SidePick>) -> AppResult<String> {
    let t = threads::row(state, thread_id).await?;
    let workdir = crate::workspace::thread_workdir(state, thread_id).await?;
    let hint = "You answer side questions about the progress of another coding agent from the transcript you are given. \
                Do not modify anything. Be brief. Reply in the user's language."
        .to_string();
    side_run(state, t, &workdir, prompt, pick, hint).await
}

/// Kurzer Nebenlauf ohne Thread (Sprachsteuerung „Dieter“): nur lesen, in einem leeren
/// Arbeitsordner, ohne Modell ein schnelles (Claude: Haiku) mit niedriger Stufe.
pub async fn oneshot_user(state: &AppState, user_id: i64, prompt: &str, mut pick: SidePick, hint: String) -> AppResult<String> {
    if pick.model.trim().is_empty() {
        pick.model = crate::voice::dieter::fast_model(pick.agent).to_string();
        if pick.effort.is_empty() {
            pick.effort = crate::voice::dieter::fast_effort(pick.agent);
        }
    }
    let ts = now();
    let t = ThreadRow {
        id: 0,
        user_id,
        project_id: None,
        parent_id: None,
        title: "Dieter".into(),
        status: "idle".into(),
        agent_kind: pick.agent.key().into(),
        account_id: None,
        model: String::new(),
        effort: String::new(),
        branch: String::new(),
        use_worktree: false,
        worktree_path: String::new(),
        provider_session_id: String::new(),
        unread: false,
        pinned: false,
        hidden: true,
        sort_key: None,
        created_at: ts,
        updated_at: ts,
        last_activity_at: ts,
        read_only: true,
        resume_at: None,
        freestyle: false,
        resume_auto: false,
        queued: String::new(),
        additions: 0,
        deletions: 0,
        bot_id: None,
    };
    let workdir = state.config.tmp_dir().join("dieter").join(uuid::Uuid::new_v4().simple().to_string());
    tokio::fs::create_dir_all(&workdir).await?;
    let result = side_run(state, t, &workdir, prompt, Some(pick), hint).await;
    let _ = tokio::fs::remove_dir_all(&workdir).await;
    result
}

/// Nebenlauf mit den Daten von `t` (Benutzer, Konto, Modell) in `workdir`.
async fn side_run(state: &AppState, t: ThreadRow, workdir: &Path, prompt: &str, pick: Option<SidePick>, hint: String) -> AppResult<String> {
    let (kind, acc) = match &pick {
        // Eigene Wahl: Konto muss dem Benutzer gehören und zum Agenten passen
        Some(p) => {
            let acc = match p.account_id {
                Some(id) => Some(accounts::get_row(state, t.user_id, id).await?).filter(|a| a.kind == p.agent.key()),
                None => None,
            };
            let acc = match acc {
                Some(a) => a,
                None => accounts::default_for(state, t.user_id, p.agent)
                    .await?
                    .ok_or_else(|| AppError::bad(format!("Kein Konto für {}.", p.agent.name())))?,
            };
            (p.agent, acc)
        }
        None => {
            let account_id = t.account_id.ok_or_else(|| AppError::bad("Kein Konto für diesen Thread."))?;
            (t.kind(), accounts::get_row(state, t.user_id, account_id).await?)
        }
    };
    let Some((bin, _)) = tools::find_agent(state, kind) else {
        return Err(AppError::bad(format!("{} ist nicht installiert.", kind.name())));
    };
    if tools::outdated_grok(kind, &bin) {
        return Err(AppError::bad(tools::GROK_OUTDATED));
    }
    let rundir = state.config.tmp_dir().join("oneshot").join(uuid::Uuid::new_v4().simple().to_string());
    tokio::fs::create_dir_all(&rundir).await?;
    accounts::ensure_home(state, acc.id).await?;

    let mut side = t.clone();
    side.read_only = true;
    side.provider_session_id = String::new();
    side.agent_kind = kind.key().to_string();
    side.account_id = Some(acc.id);
    match &pick {
        Some(p) => {
            side.model = p.model.clone();
            side.effort = if p.effort.is_empty() || spec(kind).effort(&p.effort).is_some() { p.effort.clone() } else { String::new() };
        }
        None => {
            if kind == AgentKind::Claude {
                side.model = "haiku".into();
            }
            side.effort = if spec(kind).effort("low").is_some() { "low".into() } else { String::new() };
        }
    }
    let mcp = Mcp { url: String::new(), token: String::new(), forges: Vec::new(), gateway: true, extra: Vec::new() };
    let ctx = Ctx { kind, t: &side, acc: &acc, workdir, rundir: &rundir, mcp: &mcp, hint, history: String::new(), prompt, files: &[], refs: &[], resume: None };
    let inv = invocation(state, &ctx).await;
    let result = async {
        let inv = inv?;
        let envs = env::merge(vec![env::base(state), accounts::env_for(state, &acc), crate::workspace::agent_env(state, t.user_id).await?, inv.env.clone()]);
        let mut cmd = crate::platform::command(&bin);
        cmd.args(&inv.args)
            .current_dir(&workdir)
            .env_clear()
            .envs(envs)
            .stdin(if inv.stdin.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| AppError::internal(format!("{} startet nicht: {e}", bin.display())))?;
        if let (Some(input), Some(mut stdin)) = (inv.stdin, child.stdin.take()) {
            tokio::spawn(async move {
                let _ = stdin.write_all(&input).await;
                let _ = stdin.shutdown().await;
            });
        }
        let stdout = child.stdout.take().ok_or_else(|| AppError::internal("stdout fehlt"))?;
        let mut stderr = child.stderr.take();
        let started = now();
        let read = async {
            let mut reader = BufReader::new(stdout);
            let mut parser = Parser::new(kind);
            let (mut text, mut last, mut error) = (String::new(), String::new(), None::<String>);
            let mut tally = Tally::default();
            let mut line = Vec::new();
            loop {
                line.clear();
                match reader.read_until(b'\n', &mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                for ev in parser.line(&String::from_utf8_lossy(&line)) {
                    tally.apply(&ev);
                    match ev {
                        Ev::TextDelta(d) => text.push_str(&d),
                        Ev::Text(t) => {
                            last = t;
                            text.clear();
                        }
                        Ev::Result { error: true, text: t } => error = Some(t),
                        Ev::Result { error: false, text: t } if last.trim().is_empty() && text.trim().is_empty() => last = t,
                        Ev::Error(e) => error = Some(e),
                        _ => {}
                    }
                }
            }
            (if text.trim().is_empty() { last } else { text }, error, tally)
        };
        let (answer, error, tally) = match tokio::time::timeout(Duration::from_secs(180), read).await {
            Ok(v) => v,
            Err(_) => {
                let _ = child.start_kill();
                return Err(AppError::internal("Keine Antwort innerhalb von 3 Minuten."));
            }
        };
        log_side_usage(state, &side, &tally, started, error.is_none() && !answer.trim().is_empty()).await;
        let status = tokio::time::timeout(Duration::from_secs(10), child.wait()).await.ok().and_then(|s| s.ok());
        if answer.trim().is_empty() {
            let mut tail = String::new();
            if let Some(err) = stderr.as_mut() {
                let _ = tokio::time::timeout(Duration::from_secs(1), err.read_to_string(&mut tail)).await;
            }
            let msg = error.filter(|e| !e.trim().is_empty()).unwrap_or_else(|| {
                let last: Vec<&str> = tail.lines().filter(|l| !l.trim().is_empty()).collect();
                last[last.len().saturating_sub(5)..].join("\n")
            });
            return Err(AppError::internal(if msg.is_empty() {
                format!("{} hat nicht geantwortet (Code {:?}).", kind.name(), status.and_then(|s| s.code()))
            } else {
                super::parse::strip_ansi(&msg)
            }));
        }
        Ok(answer.trim().to_string())
    }
    .await;
    let _ = tokio::fs::remove_dir_all(&rundir).await;
    result
}

// ------------------------------------------------------------------ Verbrauch

/// Verbrauch eines Nebenlaufs (Seiten-Chat, Dieter) in die Nutzung schreiben – er hat keinen
/// eigenen Lauf in `runs`, zählt aber beim Abo mit.
async fn log_side_usage(state: &AppState, t: &ThreadRow, tally: &Tally, started: i64, ok: bool) {
    if tally.usage.0 == 0 && tally.usage.1 == 0 && tally.usage.2 == 0.0 {
        return;
    }
    let r = sqlx::query(
        "INSERT INTO usage_log (run_id, user_id, thread_id, thread_key, agent_kind, account_id, model, status, input_tokens, output_tokens, \
         cache_read_tokens, cache_write_tokens, reasoning_tokens, cost_usd, started_at, finished_at) \
         VALUES (NULL, ?, ?, (SELECT u.thread_key FROM usage_log u WHERE u.thread_id = ? AND u.run_id IS NOT NULL LIMIT 1), \
         ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(t.user_id)
    .bind((t.id > 0).then_some(t.id))
    .bind(t.id)
    .bind(&t.agent_kind)
    .bind(t.account_id)
    .bind(&t.model)
    .bind(if ok { "done" } else { "error" })
    .bind(tally.usage.0)
    .bind(tally.usage.1)
    .bind(tally.detail.0)
    .bind(tally.detail.1)
    .bind(tally.detail.2)
    .bind(tally.usage.2)
    .bind(started)
    .bind(now())
    .execute(&state.db)
    .await;
    if let Err(e) = r {
        tracing::warn!("Nebenlauf: Verbrauch speichern: {e}");
    }
}

/// Verbrauch eines Laufs aus den Ereignissen des CLIs.
#[derive(Debug, Default)]
pub struct Tally {
    /// Eingabe (mit Cache), Ausgabe, Kosten
    pub usage: (i64, i64, f64),
    /// Cache gelesen, Cache geschrieben, Denk-Tokens
    pub detail: (i64, i64, i64),
    /// Stand je Antwort des Modells während des Laufs (Claude): Eingabe, Ausgabe, Cache gelesen,
    /// Cache geschrieben
    live: HashMap<String, [i64; 4]>,
    /// Gesamtverbrauch vom CLI gemeldet (ersetzt den laufenden Stand)
    total: bool,
    /// Verbrauch früherer Versuche desselben Laufs (neu gestartet nach einem Verbindungsfehler):
    /// `usage`, `detail`
    base: ((i64, i64, f64), (i64, i64, i64)),
}

impl Tally {
    /// Ereignis übernehmen; `true`, wenn sich der Verbrauch geändert hat.
    pub fn apply(&mut self, ev: &Ev) -> bool {
        match *ev {
            Ev::UsageAdd { input, output, cost, cache_read, cache_write, reasoning } => {
                self.usage.0 += input;
                self.usage.1 += output;
                self.usage.2 += cost;
                self.detail.0 += cache_read;
                self.detail.1 += cache_write;
                self.detail.2 += reasoning;
                true
            }
            Ev::UsageTotal { input, output, cost, cache_read, cache_write, reasoning } => {
                let ((bi, bo, bc), (br, bw, bt)) = self.base;
                self.usage = (bi + input, bo + output, bc + cost);
                self.detail = (br + cache_read, bw + cache_write, bt + reasoning);
                self.total = true;
                true
            }
            Ev::UsageLive { ref id, input, output, cache_read, cache_write } => {
                if self.total {
                    return false;
                }
                let e = self.live.entry(id.clone()).or_insert([0; 4]);
                let before = *e;
                for (slot, v) in e.iter_mut().zip([input, output, cache_read, cache_write]) {
                    *slot = (*slot).max(v);
                }
                if *e == before {
                    return false;
                }
                let sum = self.live.values().fold([0i64; 4], |mut a, x| {
                    for (s, v) in a.iter_mut().zip(x) {
                        *s += v;
                    }
                    a
                });
                let ((bi, bo, _), (br, bw, _)) = self.base;
                self.usage.0 = bi + sum[0];
                self.usage.1 = bo + sum[1];
                self.detail.0 = br + sum[2];
                self.detail.1 = bw + sum[3];
                true
            }
            _ => false,
        }
    }

    /// Vor einem neuen Versuch im selben Lauf: der bisherige Verbrauch bleibt als Grundstock, die
    /// Angaben des neuen CLI-Prozesses kommen dazu.
    pub fn checkpoint(&mut self) {
        self.base = (self.usage, self.detail);
        self.live.clear();
        self.total = false;
    }
}

// ------------------------------------------------------------------ Nachrichten schreiben

/// Übersetzt die einheitlichen Ereignisse in Nachrichten (gestreamter Text wird fortgeschrieben).
pub struct Writer {
    state: AppState,
    pub user_id: i64,
    thread_id: i64,
    run_id: i64,
    pub workdirs: Vec<String>,
    text: Option<(Message, bool)>,
    last_flush: Instant,
    raw: Option<Message>,
    tools: HashMap<String, (Message, ToolCall)>,
    /// Dateien vor einer Bearbeitung (je Werkzeug-ID): Pfad → Inhalt (None = gab es nicht)
    pre: HashMap<String, Vec<(PathBuf, Option<String>)>>,
    /// Zuletzt gesehener Inhalt bearbeiteter Dateien (Agenten, die erst nach dem Ändern melden)
    seen: HashMap<PathBuf, String>,
    pub session: Option<String>,
    /// Setzt der laufende Aufruf eine Sitzung fort?
    had_session: bool,
    /// Verbrauch (Tokens, Kosten) aus den Ereignissen des CLIs
    pub tally: Tally,
    /// Zuletzt gespeicherter Verbrauch (während des Laufs alle paar Sekunden)
    usage_saved: Instant,
    pub errors: usize,
    pub result_error: Option<String>,
    pub texts: usize,
    pub exit_code: Option<i64>,
}

impl Writer {
    fn new(state: AppState, user_id: i64, thread_id: i64, run_id: i64) -> Self {
        Writer {
            state,
            user_id,
            thread_id,
            run_id,
            workdirs: Vec::new(),
            text: None,
            last_flush: Instant::now(),
            raw: None,
            tools: HashMap::new(),
            pre: HashMap::new(),
            seen: HashMap::new(),
            session: None,
            had_session: false,
            tally: Tally::default(),
            usage_saved: Instant::now().checked_sub(Duration::from_secs(60)).unwrap_or_else(Instant::now),
            errors: 0,
            result_error: None,
            texts: 0,
            exit_code: None,
        }
    }

    async fn insert(&self, role: &str, content: &str, data: &Value) -> AppResult<Message> {
        messages::insert(&self.state, self.user_id, self.thread_id, Some(self.run_id), role, content, data).await
    }

    /// Stand der Dateien merken, die ein Werkzeug gleich bearbeitet (sobald ihr Pfad bekannt ist).
    /// Codex meldet Dateiänderungen erst danach – dort hilft das nicht.
    async fn remember_files(&mut self, id: &str, call: &ToolCall) {
        if !matches!(call.kind.as_str(), "edit" | "write") || call.name == "file_change" {
            return;
        }
        let Some(workdir) = self.workdirs.first().map(PathBuf::from) else { return };
        for path in super::edits::paths(call, &workdir) {
            if self.pre.get(id).is_some_and(|l| l.iter().any(|(p, _)| *p == path)) {
                continue;
            }
            if let Some(content) = super::edits::snapshot(&path).await {
                self.pre.entry(id.to_string()).or_default().push((path, content));
            }
        }
    }

    /// Abschnitte einer abgeschlossenen Bearbeitung (None: nichts Genaueres als bisher).
    async fn exact_diffs(&mut self, id: &str, call: &ToolCall) -> Option<Vec<EditDiff>> {
        use super::edits;
        let workdir = PathBuf::from(self.workdirs.first()?);
        let pre = self.pre.get(id).cloned().unwrap_or_default();
        let mut out = Vec::new();
        for path in edits::paths(call, &workdir) {
            let Some(now) = edits::snapshot(&path).await else { continue };
            let new = now.unwrap_or_default();
            let before = pre.iter().find(|(p, _)| *p == path).map(|(_, c)| c.clone().unwrap_or_default()).filter(|o| *o != new);
            let old = match before {
                Some(o) => Some(o),
                None => match edits::reconstruct(&new, &call.diffs).or_else(|| self.seen.get(&path).filter(|o| **o != new).cloned()) {
                    Some(o) => Some(o),
                    None => edits::git_head(&workdir, &path).await.filter(|o| *o != new),
                },
            };
            if let Some(old) = old {
                out.extend(edits::region_diffs(&edits::shown_path(&path, &self.workdirs), &old, &new));
            }
            self.seen.insert(path, new);
        }
        (!out.is_empty()).then_some(out)
    }

    /// Verbrauch schon während des Laufs speichern (höchstens alle 5 Sekunden): die Nutzung zählt
    /// laufende Sitzungen mit, gestoppte und abgebrochene behalten ihren Stand.
    async fn save_usage(&mut self) {
        if self.usage_saved.elapsed() < Duration::from_secs(5) {
            return;
        }
        self.usage_saved = Instant::now();
        let t = &self.tally;
        let r = sqlx::query(
            "UPDATE runs SET input_tokens = ?, output_tokens = ?, cost_usd = ?, cache_read_tokens = ?, cache_write_tokens = ?, reasoning_tokens = ? WHERE id = ?",
        )
        .bind(t.usage.0)
        .bind(t.usage.1)
        .bind(t.usage.2)
        .bind(t.detail.0)
        .bind(t.detail.1)
        .bind(t.detail.2)
        .bind(self.run_id)
        .execute(&self.state.db)
        .await;
        if let Err(e) = r {
            tracing::warn!("Lauf {}: Verbrauch speichern: {e}", self.run_id);
        }
    }

    async fn close_text(&mut self) -> AppResult<()> {
        if let Some((mut m, _)) = self.text.take() {
            let content = m.content.clone();
            messages::update(&self.state, self.user_id, &mut m, &content, &json!({})).await?;
        }
        Ok(())
    }

    async fn close_raw(&mut self) -> AppResult<()> {
        if let Some(mut m) = self.raw.take() {
            let content = m.content.clone();
            let data = m.data.clone();
            messages::update(&self.state, self.user_id, &mut m, &content, &data).await?;
        }
        Ok(())
    }

    pub async fn apply(&mut self, ev: Ev) -> AppResult<()> {
        if !matches!(ev, Ev::Raw(_)) {
            self.close_raw().await?;
        }
        match ev {
            Ev::Session(id) => {
                sqlx::query("UPDATE threads SET provider_session_id = ? WHERE id = ?").bind(&id).bind(self.thread_id).execute(&self.state.db).await?;
                self.session = Some(id);
            }
            Ev::TextDelta(t) => {
                if t.is_empty() {
                    return Ok(());
                }
                match &mut self.text {
                    Some((m, _)) => {
                        m.content.push_str(&t);
                        if self.last_flush.elapsed() > Duration::from_millis(250) {
                            let content = m.content.clone();
                            messages::update(&self.state, self.user_id, m, &content, &json!({})).await?;
                            self.last_flush = Instant::now();
                        }
                    }
                    None => {
                        let m = self.insert("assistant", &t, &json!({})).await?;
                        self.texts += 1;
                        self.text = Some((m, true));
                        self.last_flush = Instant::now();
                    }
                }
            }
            Ev::Text(t) => match self.text.take() {
                Some((mut m, true)) => {
                    messages::update(&self.state, self.user_id, &mut m, &t, &json!({})).await?;
                }
                other => {
                    self.text = other;
                    self.close_text().await?;
                    self.insert("assistant", &t, &json!({})).await?;
                    self.texts += 1;
                }
            },
            Ev::CloseText => self.close_text().await?,
            Ev::Thinking(t) => {
                self.close_text().await?;
                let first: String = t.lines().map(|l| l.trim().trim_matches('*')).find(|l| !l.is_empty()).unwrap_or("").chars().take(100).collect();
                let call = ToolCall {
                    tool_id: String::new(),
                    name: "thinking".into(),
                    kind: "think".into(),
                    target: first.clone(),
                    summary: first,
                    input: Value::Null,
                    output: clip(&t, 8000),
                    status: "ok".into(),
                    diffs: Vec::new(),
                    started_at: now(),
                    finished_at: Some(now()),
                };
                self.insert("tool", "", &messages::jv(&call)).await?;
            }
            Ev::ToolStart { id, name, input } => {
                self.close_text().await?;
                if self.tools.contains_key(&id) && !id.is_empty() {
                    return Ok(());
                }
                let (kind, target, summary, diffs) = describe(&name, &input, &self.workdirs);
                let call = ToolCall {
                    tool_id: id.clone(),
                    name,
                    kind,
                    target,
                    summary,
                    input: clip_json(input),
                    output: String::new(),
                    status: "running".into(),
                    diffs,
                    started_at: now(),
                    finished_at: None,
                };
                let m = self.insert("tool", "", &messages::jv(&call)).await?;
                self.remember_files(&id, &call).await;
                self.tools.insert(id, (m, call));
            }
            Ev::ToolUpdate { id, input } => {
                let mut snap = None;
                if let Some((m, call)) = self.tools.get_mut(&id) {
                    let (kind, target, summary, diffs) = describe(&call.name, &input, &self.workdirs);
                    call.kind = kind;
                    call.target = target;
                    call.summary = summary;
                    call.diffs = diffs;
                    call.input = clip_json(input);
                    let data = messages::jv(&*call);
                    messages::update(&self.state, self.user_id, m, "", &data).await?;
                    snap = Some(call.clone());
                }
                if let Some(call) = snap {
                    self.remember_files(&id, &call).await;
                }
            }
            Ev::ToolEnd { id, output, error } => {
                if !self.tools.contains_key(&id) {
                    let call = ToolCall {
                        tool_id: id.clone(),
                        name: "tool".into(),
                        kind: "other".into(),
                        summary: "tool".into(),
                        status: "running".into(),
                        started_at: now(),
                        ..Default::default()
                    };
                    let m = self.insert("tool", "", &messages::jv(&call)).await?;
                    self.tools.insert(id.clone(), (m, call));
                }
                // Bearbeitungen: genaue Abschnitte mit Zeilennummern (Datei vorher/nachher)
                let exact = match self.tools.get(&id) {
                    Some((_, call)) if !error && matches!(call.kind.as_str(), "edit" | "write") => {
                        let call = call.clone();
                        self.exact_diffs(&id, &call).await
                    }
                    _ => None,
                };
                self.pre.remove(&id);
                // Meldungen nennen Dateien mit vollem Pfad: wie überall im Chat relativ zeigen
                let output = if error { super::parse::short_paths(&output, &self.workdirs) } else { output };
                if let Some((m, call)) = self.tools.get_mut(&id) {
                    call.output = clip(&super::parse::strip_ansi(&output), 6000);
                    call.status = if error { "error".into() } else { "ok".into() };
                    call.finished_at = Some(now());
                    if let Some(d) = exact {
                        call.diffs = d;
                    }
                    let data = messages::jv(&*call);
                    messages::update(&self.state, self.user_id, m, "", &data).await?;
                }
            }
            ev @ (Ev::UsageAdd { .. } | Ev::UsageTotal { .. } | Ev::UsageLive { .. }) => {
                if self.tally.apply(&ev) {
                    self.save_usage().await;
                }
            }
            Ev::McpFailed(names) => {
                // Nur melden, wenn sich die Liste seit der letzten Meldung im Thread geändert hat
                let list = names.join(", ");
                let last: Option<String> = sqlx::query_scalar(
                    "SELECT content FROM messages WHERE thread_id = ? AND role = 'system' AND data LIKE '%\"kind\":\"mcp\"%' ORDER BY id DESC LIMIT 1",
                )
                .bind(self.thread_id)
                .fetch_optional(&self.state.db)
                .await?;
                if last.as_deref() != Some(list.as_str()) {
                    self.close_text().await?;
                    let data = messages::jv(&SystemData::of("mcp"));
                    self.insert("system", &list, &data).await?;
                }
            }
            Ev::System(t) => {
                self.close_text().await?;
                let data = messages::jv(&SystemData::of("notice"));
                self.insert("system", &t, &data).await?;
            }
            Ev::Error(t) => {
                if t.trim().is_empty() {
                    return Ok(());
                }
                self.close_text().await?;
                self.insert("error", &clip(&t, 4000), &json!({})).await?;
                self.errors += 1;
            }
            Ev::Raw(t) => {
                if t.trim().is_empty() {
                    return Ok(());
                }
                match &mut self.raw {
                    Some(m) => {
                        if m.content.len() < 20_000 {
                            m.content.push('\n');
                            m.content.push_str(&t);
                        }
                        if self.last_flush.elapsed() > Duration::from_millis(500) {
                            let content = m.content.clone();
                            let data = m.data.clone();
                            messages::update(&self.state, self.user_id, m, &content, &data).await?;
                            self.last_flush = Instant::now();
                        }
                    }
                    None => {
                        let data = messages::jv(&SystemData::of("raw"));
                        self.raw = Some(self.insert("system", &t, &data).await?);
                    }
                }
            }
            Ev::Result { error, text } => {
                self.close_text().await?;
                if error {
                    if !text.trim().is_empty() {
                        self.insert("error", &clip(&text, 4000), &json!({})).await?;
                        self.errors += 1;
                    }
                    self.result_error = Some(text);
                } else if self.texts == 0 && !text.trim().is_empty() {
                    self.insert("assistant", &text, &json!({})).await?;
                    self.texts += 1;
                }
            }
        }
        Ok(())
    }

    /// Vor einem neuen Versuch im selben Lauf (nach einem Verbindungsfehler): offene Nachrichten
    /// abschliessen, Fehler und Exit-Code des Versuchs vergessen, Verbrauch behalten.
    async fn next_attempt(&mut self) -> AppResult<()> {
        self.finish().await?;
        self.errors = 0;
        self.result_error = None;
        self.texts = 0;
        self.exit_code = None;
        self.tally.checkpoint();
        Ok(())
    }

    async fn finish(&mut self) -> AppResult<()> {
        self.close_text().await?;
        self.close_raw().await?;
        // Werkzeuge ohne Ergebnis (Lauf abgebrochen) als beendet markieren
        let ids: Vec<String> = self.tools.iter().filter(|(_, (_, c))| c.status == "running").map(|(k, _)| k.clone()).collect();
        for id in ids {
            if let Some((m, call)) = self.tools.get_mut(&id) {
                call.status = "error".into();
                call.finished_at = Some(now());
                let data = messages::jv(&*call);
                messages::update(&self.state, self.user_id, m, "", &data).await?;
            }
        }
        Ok(())
    }
}

/// Grosse Eingaben (z. B. ganze Dateien bei „Write“) kürzen.
fn clip_json(v: Value) -> Value {
    match v {
        Value::String(s) if s.chars().count() > 4000 => Value::String(clip(&s, 4000)),
        Value::Object(o) => Value::Object(o.into_iter().map(|(k, v)| (k, clip_json(v))).collect()),
        Value::Array(a) => Value::Array(a.into_iter().take(200).map(clip_json).collect()),
        other => other,
    }
}

// ------------------------------------------------------------------ Aufruf je CLI

pub struct Mcp {
    pub url: String,
    pub token: String,
    /// MCP-Server der verbundenen Git-Plattformen (nrzGit, luGit)
    pub forges: Vec<Forge>,
    /// Die Plattformen nicht direkt anbinden, sondern über `nrzgit_find`/`nrzgit_call` bzw.
    /// `lugit_find`/`lugit_call` von lucode (spart die ~150 Werkzeug-Schemas je Plattform im
    /// Kontext bei CLIs ohne eigene Werkzeugsuche)
    pub gateway: bool,
    /// Eigene MCP-Server des Benutzers (immer direkt angebunden)
    pub extra: Vec<ExtraMcp>,
}

/// MCP-Server einer Git-Plattform.
pub struct Forge {
    /// Name des Servers beim Agenten: `nrzgit` | `lugit`
    pub name: &'static str,
    /// `<plattform>/mcp`
    pub url: String,
    /// Zugriffstoken des Benutzers
    pub token: String,
}

impl Forge {
    /// Umgebungsvariable mit dem Token: `NRZGIT_TOKEN` | `LUGIT_TOKEN`
    fn token_var(&self) -> String {
        format!("{}_TOKEN", self.name.to_uppercase())
    }

    /// Umgebungsvariable mit der Adresse des MCP-Servers: `NRZGIT_MCP_URL` | `LUGIT_MCP_URL`
    fn url_var(&self) -> String {
        format!("{}_MCP_URL", self.name.to_uppercase())
    }
}

impl Mcp {
    /// Git-Plattformen als eigene MCP-Server (nur ohne Gateway).
    fn direct_git(&self) -> &[Forge] {
        if self.gateway {
            &[]
        } else {
            &self.forges
        }
    }
}

struct Ctx<'a> {
    kind: AgentKind,
    t: &'a ThreadRow,
    acc: &'a AccountRow,
    workdir: &'a Path,
    rundir: &'a Path,
    mcp: &'a Mcp,
    hint: String,
    history: String,
    prompt: &'a str,
    /// (Pfad, Bild?, Content-Type)
    files: &'a [(PathBuf, bool, String)],
    /// Mit `@@name` einbezogene Repositories (nur lesen, als Referenz)
    refs: &'a [crate::workspace::RepoRef],
    resume: Option<String>,
}

pub struct Invocation {
    pub args: Vec<String>,
    pub stdin: Option<Vec<u8>>,
    pub env: Vec<(String, String)>,
}

/// CLIs, die viele MCP-Werkzeuge erst bei Bedarf laden.
pub fn uses_tool_search(kind: AgentKind) -> bool {
    matches!(kind, AgentKind::Claude | AgentKind::Grok)
}

/// Hinweise zu den verbundenen Git-Plattformen (auch für Gespräche mit Bots).
pub fn forge_hint(mcp: &Mcp) -> String {
    let mut h = String::new();
    for f in &mcp.forges {
        // luGit und GitHub haben keine Port-Werkzeuge
        let (title, what) = match f.name {
            "lugit" => ("luGit", "repos, issues, PRs, releases, registry"),
            "github" => ("GitHub", "repos, issues, PRs, actions, code search"),
            _ => ("nrzGit", "repos, issues, PRs, releases, registry, ports"),
        };
        if mcp.gateway {
            h.push_str(&format!("The user's git platform {title} ({what}): lucode {0}_find, then {0}_call.\n", f.name));
        } else if mcp.forges.len() > 1 {
            h.push_str(&format!("{} = the user's git platform {title} ({what}).\n", f.name));
        } else {
            h.push_str(&format!("{} = the user's git platform ({what}).\n", f.name));
        }
    }
    if mcp.forges.len() > 1 {
        h.push_str("Use the platform the project's git remote points to.\n");
    }
    if !mcp.extra.is_empty() {
        let names: Vec<&str> = mcp.extra.iter().map(|e| e.name.as_str()).collect();
        h.push_str(&format!("MCP servers the user added: {} – use them when a request concerns them.\n", names.join(", ")));
    }
    h
}

/// Systemhinweis – bewusst knapp, er steht in jedem Lauf im Kontext.
fn system_hint(t: &ThreadRow, workdir: &Path, mcp: &Mcp) -> String {
    let mut h = format!("You run inside luCode (web UI for coding agents). cwd: {}", workdir.display());
    if !t.branch.is_empty() {
        h.push_str(&format!(", branch {}", t.branch));
    }
    h.push_str(".\n");
    if t.read_only {
        h.push_str(
            "READ-ONLY: answer questions about the code, cite path:line. Do not modify files, commit, install or run state-changing commands; \
             if asked for a change, describe it instead.\n",
        );
    } else {
        h.push_str(
            "Be token-efficient: read only what you need (targeted search over whole files), no redundant re-reads, \
             no long recaps. End with a short summary.\n\
             Delegate only large, independent parts via lucode spawn_subagents (give simple tasks effort \"low\"); small work do yourself.\n",
        );
        if t.parent_id.is_some() {
            h.push_str("You are a subagent for one task: do only that, commit on the current branch, end with what changed and what is open.\n");
        } else if t.freestyle {
            h.push_str("FREESTYLE: never ask the user anything – make every decision yourself, sensibly, and mention notable choices in the summary.\n");
        } else {
            h.push_str(
                "If a decision truly needs the user (ambiguous goal, risky or irreversible step), call lucode ask_user with short options; \
                 otherwise decide yourself.\n",
            );
        }
        h.push_str(&forge_hint(mcp));
    }
    h.push_str("Reply in the user's language.");
    h
}

/// Bisheriger Verlauf (Benutzer/Agent) für einen neuen Kontext – nach dem letzten Zurücksetzen.
async fn history(state: &AppState, thread_id: i64, before: i64) -> AppResult<String> {
    let rows: Vec<(String, String, String)> = sqlx::query_as("SELECT role, content, data FROM messages WHERE thread_id = ? AND id < ? ORDER BY id")
        .bind(thread_id)
        .bind(before)
        .fetch_all(&state.db)
        .await?;
    let start = rows.iter().rposition(|(role, _, data)| role == "system" && data.contains("\"context_reset\"")).map(|i| i + 1).unwrap_or(0);
    let mut parts: Vec<String> = rows[start..]
        .iter()
        .filter(|(role, content, _)| matches!(role.as_str(), "user" | "assistant") && !content.trim().is_empty())
        .map(|(role, content, _)| format!("{}: {}", if role == "user" { "User" } else { "Assistant" }, clip(content.trim(), 2000)))
        .collect();
    if parts.is_empty() {
        return Ok(String::new());
    }
    let mut total = 0;
    let mut keep = Vec::new();
    while let Some(p) = parts.pop() {
        total += p.len();
        if total > 16_000 || keep.len() >= 16 {
            break;
        }
        keep.push(p);
    }
    keep.reverse();
    Ok(format!("Earlier conversation in this thread (for context):\n\n{}\n\n---\n", keep.join("\n\n")))
}

/// Abschnitt im Prompt zu den mit `@@name` einbezogenen Repositories.
fn refs_note(refs: &[crate::workspace::RepoRef]) -> String {
    if refs.is_empty() {
        return String::new();
    }
    let mut p = String::from(
        "\n\nReferenced repositories (@@): other projects of the user, for reference – read their code (structure, APIs, types, config) \
         e.g. to integrate them with each other. Do not modify them unless the user explicitly asks.\n",
    );
    for r in refs {
        p.push_str(&format!("- @@{}: {}", r.name, r.path.display()));
        if !r.repo.is_empty() && !r.repo.eq_ignore_ascii_case(&r.name) {
            p.push_str(&format!(" ({})", r.repo));
        }
        if !r.branch.is_empty() {
            p.push_str(&format!(", branch {}", r.branch));
        }
        p.push('\n');
    }
    p
}

/// Prompt mit Hinweis (bei CLIs ohne Systemprompt-Option), Verlauf und Anhängen.
fn full_prompt(ctx: &Ctx, with_hint: bool, mention: &[&PathBuf]) -> String {
    let mut p = String::new();
    if with_hint {
        p.push_str(&ctx.hint);
        p.push_str("\n\n");
    }
    p.push_str(&ctx.history);
    p.push_str(ctx.prompt);
    if !mention.is_empty() {
        p.push_str("\n\nAttached files:\n");
        for f in mention {
            p.push_str(&format!("- {}\n", f.display()));
        }
    }
    p.push_str(&refs_note(ctx.refs));
    if p.len() > MAX_ARG_PROMPT {
        let cut = (0..=MAX_ARG_PROMPT).rev().find(|i| p.is_char_boundary(*i)).unwrap_or(0);
        p.truncate(cut);
    }
    p
}

fn mcp_env(mcp: &Mcp) -> Vec<(String, String)> {
    let mut env = vec![("LUCODE_MCP_URL".to_string(), mcp.url.clone()), ("LUCODE_MCP_TOKEN".to_string(), mcp.token.clone())];
    for f in &mcp.forges {
        env.push((f.url_var(), f.url.clone()));
        env.push((f.token_var(), f.token.clone()));
    }
    // Umgebung der eigenen Server auch für das CLI: Claude Code setzt `${VAR}` in `args` selbst ein
    for e in &mcp.extra {
        if let ExtraKind::Stdio { env: vars, .. } = &e.server {
            env.extend(vars.iter().cloned());
        }
    }
    env
}

/// Programmargumente, Eingabe und Umgebung für das CLI.
async fn invocation(state: &AppState, ctx: &Ctx<'_>) -> AppResult<Invocation> {
    let t = ctx.t;
    let s = spec(ctx.kind);
    let effort = s.effort(&t.effort);
    let ro = t.read_only;
    // Nur lesen: keine MCP-Server (lucode startet Subagenten, nrzgit und lugit können schreiben)
    let mut env = if ro { Vec::new() } else { mcp_env(ctx.mcp) };
    env.push(("LUCODE_THREAD_ID".into(), t.id.to_string()));
    env.push(("TERM".into(), "dumb".into()));
    env.push(("NO_COLOR".into(), "1".into()));
    let images: Vec<&(PathBuf, bool, String)> = ctx.files.iter().filter(|f| f.1).collect();
    let all_paths: Vec<&PathBuf> = ctx.files.iter().map(|f| &f.0).collect();
    let mut args: Vec<String> = Vec::new();
    let mut stdin = None;
    match ctx.kind {
        AgentKind::Claude => {
            let mut servers = serde_json::Map::new();
            servers.insert(
                "lucode".into(),
                json!({"type": "http", "url": ctx.mcp.url, "headers": {"Authorization": format!("Bearer {}", ctx.mcp.token)}}),
            );
            for f in ctx.mcp.direct_git() {
                servers.insert(f.name.into(), json!({"type": "http", "url": f.url, "headers": {"Authorization": format!("Bearer {}", f.token)}}));
            }
            for e in &ctx.mcp.extra {
                let v = match &e.server {
                    ExtraKind::Stdio { command, args, env } => json!({"type": "stdio", "command": command, "args": args, "env": obj(env)}),
                    ExtraKind::Http { url, headers } => json!({"type": "http", "url": url, "headers": obj(headers)}),
                };
                servers.insert(e.name.clone(), v);
            }
            let cfg = ctx.rundir.join("mcp.json");
            tokio::fs::write(&cfg, serde_json::to_vec_pretty(&json!({"mcpServers": if ro { serde_json::Map::new() } else { servers }})).unwrap_or_default()).await?;
            args.extend(["-p", "--output-format", "stream-json", "--verbose", "--include-partial-messages"].map(String::from));
            if ro {
                // Ohne Freigabe für alles: was nicht erlaubt ist, lehnt Claude Code im Druckmodus ab
                args.extend(["--permission-mode".into(), "default".into(), "--allowedTools".into()]);
                args.extend(CLAUDE_READ_ONLY_TOOLS.iter().map(|s| s.to_string()));
                args.extend(["--disallowedTools".into()]);
                args.extend(["Edit", "Write", "MultiEdit", "NotebookEdit"].map(String::from));
                args.push("--strict-mcp-config".into());
            } else {
                args.extend(["--permission-mode".into(), "bypassPermissions".into()]);
                // Rückfragen laufen über lucode ask_user (das eingebaute Werkzeug geht im Druckmodus nicht)
                args.extend(["--disallowedTools".into(), "AskUserQuestion".into()]);
            }
            if !t.model.is_empty() {
                args.extend(["--model".into(), t.model.clone()]);
            }
            if let Some(e) = effort {
                args.extend(["--effort".into(), e.into()]);
            }
            if let Some(sid) = &ctx.resume {
                args.extend(["--resume".into(), sid.clone()]);
            }
            args.extend(["--mcp-config".into(), cfg.to_string_lossy().into_owned()]);
            args.extend(["--append-system-prompt".into(), ctx.hint.clone()]);
            args.extend(["--add-dir".into(), ctx.rundir.to_string_lossy().into_owned()]);
            for r in ctx.refs {
                args.extend(["--add-dir".into(), r.path.to_string_lossy().into_owned()]);
            }
            let others: Vec<&PathBuf> = ctx.files.iter().filter(|f| !f.1).map(|f| &f.0).collect();
            let text = full_prompt(ctx, false, &others);
            if images.is_empty() {
                stdin = Some(text.into_bytes());
            } else {
                // Bilder als Bild-Eingabe (stream-json über stdin)
                args.extend(["--input-format".into(), "stream-json".into()]);
                let mut content = vec![json!({"type": "text", "text": text})];
                for (path, _, ct) in &images {
                    let bytes = tokio::fs::read(path).await?;
                    if bytes.len() > 5 * 1024 * 1024 {
                        continue;
                    }
                    use base64::Engine;
                    content.push(json!({"type": "image", "source": {"type": "base64", "media_type": ct, "data": base64::engine::general_purpose::STANDARD.encode(bytes)}}));
                }
                let msg = json!({"type": "user", "message": {"role": "user", "content": content}});
                stdin = Some(format!("{msg}\n").into_bytes());
            }
            env.push(("IS_SANDBOX".into(), "1".into()));
            // Connectoren von claude.ai (Drive, Docs …) kosten in jedem Lauf Kontext – hier nicht nötig
            env.push(("ENABLE_CLAUDEAI_MCP_SERVERS".into(), "false".into()));
            env.push(("MCP_TOOL_TIMEOUT".into(), "3600000".into()));
            env.push(("MCP_TIMEOUT".into(), "30000".into()));
            // Zeitlimit je Anfrage an die API (Vorgabe 10 Minuten): Reisst der Stream ab, holt
            // Claude Code die Antwort ohne Stream am Stück – lange Antworten und Proxys oder
            // Virenscanner, die Antworten zurückhalten, brauchen länger („Request timed out“).
            // Ein `env` in den settings.json des Kontos geht vor.
            env.push(("API_TIMEOUT_MS".into(), "1800000".into()));
        }
        AgentKind::Codex => {
            args.push("exec".into());
            if let Some(sid) = &ctx.resume {
                args.extend(["resume".into(), sid.clone()]);
            }
            args.extend(["--json", "--skip-git-repo-check"].map(String::from));
            if !ro {
                args.push("--dangerously-bypass-approvals-and-sandbox".into());
            }
            if !t.model.is_empty() {
                args.extend(["-m".into(), t.model.clone()]);
            }
            let mut cfg = Vec::new();
            if let Some(e) = effort {
                let e = super::models::codex_effort(state, ctx.acc, &t.model, e).await;
                cfg.push(format!("model_reasoning_effort=\"{e}\""));
            }
            if ro {
                // Sandbox nur lesend, ohne Rückfragen (Schreibversuche schlagen fehl)
                cfg.push("sandbox_mode=\"read-only\"".into());
                cfg.push("approval_policy=\"never\"".into());
            }
            for (name, url, var) in [("lucode", ctx.mcp.url.clone(), "LUCODE_MCP_TOKEN".to_string())]
                .into_iter()
                .chain(ctx.mcp.direct_git().iter().map(|f| (f.name, f.url.clone(), f.token_var())))
                .filter(|_| !ro)
            {
                cfg.push(format!("mcp_servers.{name}.url={}", toml_str(&url)));
                cfg.push(format!("mcp_servers.{name}.bearer_token_env_var={}", toml_str(&var)));
                cfg.push(format!("mcp_servers.{name}.tool_timeout_sec=3600"));
                cfg.push(format!("mcp_servers.{name}.startup_timeout_sec=30"));
            }
            for e in ctx.mcp.extra.iter().filter(|_| !ro) {
                let name = &e.name;
                match &e.server {
                    ExtraKind::Stdio { command, args, env } => {
                        cfg.push(format!("mcp_servers.{name}.command={}", toml_str(command)));
                        cfg.push(format!("mcp_servers.{name}.args={}", serde_json::to_string(args).unwrap_or_else(|_| "[]".into())));
                        if !env.is_empty() {
                            cfg.push(format!("mcp_servers.{name}.env={}", toml_table(env)));
                        }
                    }
                    ExtraKind::Http { url, headers } => {
                        cfg.push(format!("mcp_servers.{name}.url={}", toml_str(url)));
                        if !headers.is_empty() {
                            cfg.push(format!("mcp_servers.{name}.http_headers={}", toml_table(headers)));
                        }
                    }
                }
                cfg.push(format!("mcp_servers.{name}.tool_timeout_sec=600"));
                cfg.push(format!("mcp_servers.{name}.startup_timeout_sec=60"));
            }
            cfg.push(format!("developer_instructions={}", toml_str(&ctx.hint)));
            for c in cfg {
                args.extend(["-c".into(), c]);
            }
            for (p, _, _) in &images {
                args.extend(["-i".into(), p.to_string_lossy().into_owned()]);
            }
            let others: Vec<&PathBuf> = ctx.files.iter().filter(|f| !f.1).map(|f| &f.0).collect();
            stdin = Some(full_prompt(ctx, false, &others).into_bytes());
            args.push("-".into());
        }
        AgentKind::Gemini => {
            gemini_settings(ctx.acc, state, ctx.mcp.direct_git(), &ctx.mcp.extra).await?;
            let new_session = ctx.resume.is_none();
            let prompt = full_prompt(ctx, new_session, &all_paths);
            args.extend(["--output-format", "stream-json", "--skip-trust"].map(String::from));
            if ro {
                // Ohne Freigaben stehen im nicht-interaktiven Modus nur lesende Werkzeuge bereit;
                // die MCP-Server aus den Einstellungen des Kontos bleiben aus
                args.extend(["--approval-mode", "default", "--allowed-mcp-server-names", "none"].map(String::from));
            } else {
                args.push("--yolo".into());
            }
            if !t.model.is_empty() {
                args.extend(["-m".into(), t.model.clone()]);
            }
            if let Some(sid) = &ctx.resume {
                args.extend(["--resume".into(), sid.clone()]);
            }
            if !ctx.files.is_empty() {
                args.extend(["--include-directories".into(), ctx.rundir.to_string_lossy().into_owned()]);
            }
            for r in ctx.refs {
                args.extend(["--include-directories".into(), r.path.to_string_lossy().into_owned()]);
            }
            args.extend(["-p".into(), prompt]);
        }
        AgentKind::Opencode | AgentKind::Kilo => {
            let mut servers = serde_json::Map::new();
            servers.insert(
                "lucode".into(),
                json!({"type": "remote", "url": ctx.mcp.url, "enabled": true, "oauth": false, "timeout": 3_600_000,
                       "headers": {"Authorization": format!("Bearer {}", ctx.mcp.token)}}),
            );
            for f in ctx.mcp.direct_git() {
                servers.insert(
                    f.name.into(),
                    json!({"type": "remote", "url": f.url, "enabled": true, "oauth": false, "timeout": 600_000,
                           "headers": {"Authorization": format!("Bearer {}", f.token)}}),
                );
            }
            for e in &ctx.mcp.extra {
                let v = match &e.server {
                    ExtraKind::Stdio { command, args, env } => {
                        let mut cmd = vec![command.clone()];
                        cmd.extend(args.iter().cloned());
                        json!({"type": "local", "command": cmd, "environment": obj(env), "enabled": true, "timeout": 600_000})
                    }
                    ExtraKind::Http { url, headers } => {
                        json!({"type": "remote", "url": url, "enabled": true, "oauth": false, "timeout": 600_000, "headers": obj(headers)})
                    }
                };
                servers.insert(e.name.clone(), v);
            }
            let cfg = if ro {
                json!({"autoupdate": false,
                       "permission": {"edit": "deny", "bash": "deny", "webfetch": "allow"},
                       "tools": {"write": false, "edit": false, "patch": false, "bash": false}})
            } else {
                json!({"mcp": servers, "autoupdate": false})
            };
            let var = if ctx.kind == AgentKind::Kilo { "KILO_CONFIG_CONTENT" } else { "OPENCODE_CONFIG_CONTENT" };
            env.push((var.into(), cfg.to_string()));
            args.extend(["run", "--format", "json", "--auto"].map(String::from));
            if !t.model.is_empty() {
                args.extend(["-m".into(), t.model.clone()]);
            }
            if let Some(e) = effort {
                args.extend(["--variant".into(), e.into()]);
            }
            if let Some(sid) = &ctx.resume {
                args.extend(["-s".into(), sid.clone()]);
            }
            for p in &all_paths {
                args.extend(["-f".into(), p.to_string_lossy().into_owned()]);
            }
            let new_session = ctx.resume.is_none();
            args.push("--".into());
            args.push(full_prompt(ctx, new_session, &[]));
        }
        AgentKind::Grok => {
            grok_config(ctx.acc, state, ctx.mcp.direct_git(), &ctx.mcp.extra).await?;
            remove_old_grok_settings(ctx.workdir).await;
            let file = ctx.rundir.join("prompt.md");
            tokio::fs::write(&file, full_prompt(ctx, false, &all_paths)).await?;
            args.extend(["--prompt-file".into(), file.to_string_lossy().into_owned()]);
            args.extend(["--output-format", "streaming-messages-json", "--include-partial-messages"].map(String::from));
            if ro {
                // Nur lesende Werkzeuge; MCP-Server aus der Konfiguration des Kontos sind gesperrt
                args.extend(["--permission-mode", "default", "--tools", GROK_READ_ONLY_TOOLS, "--deny", "MCPTool"].map(String::from));
            } else {
                // `--trust`: sonst liest Grok die AGENTS.md des Projekts nicht. Rückfragen laufen
                // über lucode ask_user (das eingebaute Werkzeug hätte hier niemanden zum Fragen)
                args.extend(["--permission-mode", "bypassPermissions", "--trust", "--disallowed-tools", "ask_user_question"].map(String::from));
            }
            let model = super::models::current(AgentKind::Grok, &t.model);
            if !model.is_empty() {
                args.extend(["-m".into(), model.into()]);
            }
            if let Some(e) = effort {
                args.extend(["--effort".into(), e.into()]);
            }
            if let Some(sid) = &ctx.resume {
                args.extend(["--resume".into(), sid.clone()]);
            }
            args.push(format!("--rules={}", ctx.hint));
        }
    }
    Ok(Invocation { args, stdin, env })
}

/// TOML-Zeichenkette (JSON-Escapes sind gültiges TOML).
fn toml_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

/// TOML-Tabelle in einer Zeile: `{ "A" = "1", "B" = "2" }`.
fn toml_table(pairs: &[(String, String)]) -> String {
    let items: Vec<String> = pairs.iter().map(|(k, v)| format!("{} = {}", toml_str(k), toml_str(v))).collect();
    format!("{{ {} }}", items.join(", "))
}

/// Paare als JSON-Objekt (Umgebung, Kopfzeilen).
fn obj(pairs: &[(String, String)]) -> Value {
    Value::Object(pairs.iter().map(|(k, v)| (k.clone(), Value::String(v.clone()))).collect())
}

/// Gemini liest MCP-Server nur aus den Einstellungen: im Home des Kontos die Server mit
/// Umgebungsvariablen eintragen (Token und Adresse je Lauf über die Umgebung).
async fn gemini_settings(acc: &AccountRow, state: &AppState, forges: &[Forge], extra: &[ExtraMcp]) -> AppResult<()> {
    let path = accounts::home(state, acc.id).join(".gemini").join("settings.json");
    // Namen der eigenen Server vom letzten Lauf (um gelöschte wieder zu entfernen)
    let managed = path.with_file_name("lucode-mcp.json");
    let previous: Vec<String> = tokio::fs::read(&managed).await.ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let mut v: Value = match tokio::fs::read_to_string(&path).await {
        Ok(t) => match serde_json::from_str(&t) {
            Ok(v) => v,
            // Datei mit Kommentaren o. Ä. nicht überschreiben
            Err(_) => return Ok(()),
        },
        Err(_) => json!({}),
    };
    if !v.is_object() {
        v = json!({});
    }
    let servers = v.as_object_mut().and_then(|o| {
        o.entry("mcpServers").or_insert_with(|| json!({}));
        o.get_mut("mcpServers").and_then(|m| m.as_object_mut())
    });
    if let Some(servers) = servers {
        servers.insert(
            "lucode".into(),
            json!({"httpUrl": "$LUCODE_MCP_URL", "headers": {"Authorization": "Bearer $LUCODE_MCP_TOKEN"}, "timeout": 3_600_000, "trust": true}),
        );
        for name in ["nrzgit", "lugit", "github"] {
            match forges.iter().find(|f| f.name == name) {
                Some(f) => {
                    servers.insert(
                        name.into(),
                        json!({"httpUrl": format!("${}", f.url_var()), "headers": {"Authorization": format!("Bearer ${}", f.token_var())},
                               "timeout": 600_000, "trust": true}),
                    );
                }
                None => {
                    servers.remove(name);
                }
            }
        }
        for name in &previous {
            servers.remove(name);
        }
        for e in extra {
            let v = match &e.server {
                ExtraKind::Stdio { command, args, env } => json!({"command": command, "args": args, "env": obj(env), "timeout": 600_000, "trust": true}),
                ExtraKind::Http { url, headers } => json!({"httpUrl": url, "headers": obj(headers), "timeout": 600_000, "trust": true}),
            };
            servers.insert(e.name.clone(), v);
        }
    }
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(&path, serde_json::to_vec_pretty(&v).unwrap_or_default()).await?;
    let names: Vec<&str> = extra.iter().map(|e| e.name.as_str()).collect();
    let _ = tokio::fs::write(&managed, serde_json::to_vec(&names).unwrap_or_default()).await;
    Ok(())
}

/// Grok liest MCP-Server aus `config.toml` im Home des Kontos: dort die Server eintragen (Adresse
/// und Token von luCode je Lauf über die Umgebung). Alles andere in der Datei bleibt, wie es ist.
async fn grok_config(acc: &AccountRow, state: &AppState, forges: &[Forge], extra: &[ExtraMcp]) -> AppResult<()> {
    let dir = accounts::home(state, acc.id).join(".grok");
    let path = dir.join("config.toml");
    // Namen der eigenen Server vom letzten Lauf (um gelöschte wieder zu entfernen)
    let managed = dir.join("lucode-mcp.json");
    let previous: Vec<String> = tokio::fs::read(&managed).await.ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let old = tokio::fs::read_to_string(&path).await.unwrap_or_default();
    // Nicht lesbar (z. B. TOML 1.1): nicht überschreiben
    let Some(new) = with_grok_servers(&old, forges, extra, &previous) else { return Ok(()) };
    if new != old {
        tokio::fs::create_dir_all(&dir).await?;
        // Atomar ersetzen: mehrere Läufe desselben Kontos lesen die Datei gleichzeitig
        let tmp = dir.join(format!(".config-{}.toml", uuid::Uuid::new_v4().simple()));
        tokio::fs::write(&tmp, new).await?;
        tokio::fs::rename(&tmp, &path).await?;
    }
    let names: Vec<&str> = extra.iter().map(|e| e.name.as_str()).collect();
    if previous != names {
        let _ = tokio::fs::write(&managed, serde_json::to_vec(&names).unwrap_or_default()).await;
    }
    Ok(())
}

/// `config.toml` von Grok mit den MCP-Servern von luCode (`None` = Datei nicht lesbar).
fn with_grok_servers(old: &str, forges: &[Forge], extra: &[ExtraMcp], previous: &[String]) -> Option<String> {
    use toml_edit::{value, Array, DocumentMut, InlineTable, Item, Table};
    let table = |pairs: &[(String, String)]| -> InlineTable { pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect() };
    let http = |url: &str, headers: &[(String, String)], timeout: i64| {
        let mut s = Table::new();
        s["url"] = value(url);
        if !headers.is_empty() {
            s["headers"] = value(table(headers));
        }
        s["tool_timeout_sec"] = value(timeout);
        s
    };
    let bearer = |var: &str| [("Authorization".to_string(), format!("Bearer ${{{var}}}"))];
    let mut doc = old.parse::<DocumentMut>().ok()?;
    let servers = doc
        .entry("mcp_servers")
        .or_insert_with(|| {
            let mut t = Table::new();
            t.set_implicit(true);
            Item::Table(t)
        })
        .as_table_mut()?;
    for name in ["nrzgit", "lugit", "github"].into_iter().chain(previous.iter().map(String::as_str)) {
        servers.remove(name);
    }
    servers.insert("lucode", Item::Table(http("${LUCODE_MCP_URL}", &bearer("LUCODE_MCP_TOKEN"), 3600)));
    for f in forges {
        servers.insert(f.name, Item::Table(http(&format!("${{{}}}", f.url_var()), &bearer(&f.token_var()), 600)));
    }
    for e in extra {
        let mut s = match &e.server {
            ExtraKind::Stdio { command, args, env } => {
                let mut s = Table::new();
                s["command"] = value(command);
                s["args"] = value(args.iter().map(String::as_str).collect::<Array>());
                if !env.is_empty() {
                    s["env"] = value(table(env));
                }
                s["tool_timeout_sec"] = value(600);
                s
            }
            ExtraKind::Http { url, headers } => http(url, headers, 600),
        };
        s["startup_timeout_sec"] = value(60);
        servers.insert(&e.name, Item::Table(s));
    }
    Some(doc.to_string())
}

/// Bis 1.1.5 lagen die MCP-Server samt Token in `.grok/settings.json` im Arbeitsordner (für das
/// frühere Grok-CLI). Die Datei von luCode dort wieder entfernen.
async fn remove_old_grok_settings(workdir: &Path) {
    let dir = workdir.join(".grok");
    let path = dir.join("settings.json");
    if tokio::fs::read_to_string(&path).await.is_ok_and(|t| t.contains("\"lucode\"") && t.contains("\"transport\"")) {
        let _ = tokio::fs::remove_file(&path).await;
        // Nur wenn sonst nichts darin liegt
        let _ = tokio::fs::remove_dir(&dir).await;
    }
}

/// Wartet, bis der Lauf gestoppt werden soll (ohne den Wächter über ein `await` zu halten).
async fn stop_signal(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|s| *s).await;
}

/// Wartet auf einen Zwischenruf ab der Stufe `level` ([`SOFT`] oder [`NOW`]).
async fn interrupt_signal(rx: &mut watch::Receiver<u8>, level: u8) {
    if rx.wait_for(|s| *s >= level).await.is_err() {
        // Sender weg: nie auslösen
        std::future::pending::<()>().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_strings() {
        assert_eq!(super::toml_str("a \"b\"\nc"), "\"a \\\"b\\\"\\nc\"");
    }

    #[test]
    fn grok_servers_in_the_config() {
        let extra = |name: &str, server| ExtraMcp { name: name.into(), server };
        let luma = extra("luma", ExtraKind::Http { url: "https://luma.test/mcp".into(), headers: vec![("X-Key".into(), "a\"b".into())] });
        let files = extra("files", ExtraKind::Stdio { command: "npx".into(), args: vec!["-y".into(), "srv".into()], env: vec![("A".into(), "1".into())] });
        let forge = Forge { name: "lugit", url: "https://git.test/mcp".into(), token: "geheim".into() };
        let own = "# meins\n[models]\ndefault = \"grok-4.6\"\n\n[mcp_servers.eigen]\ncommand = \"x\"\n";
        let a = with_grok_servers(own, std::slice::from_ref(&forge), &[luma, files], &[]).unwrap();
        let v: toml_edit::DocumentMut = a.parse().unwrap();
        let s = &v["mcp_servers"];
        assert!(a.starts_with("# meins\n[models]\ndefault = \"grok-4.6\"\n"), "{a}");
        assert_eq!(s["eigen"]["command"].as_str(), Some("x"));
        assert_eq!(s["lucode"]["url"].as_str(), Some("${LUCODE_MCP_URL}"));
        assert_eq!(s["lucode"]["headers"]["Authorization"].as_str(), Some("Bearer ${LUCODE_MCP_TOKEN}"));
        assert_eq!(s["luma"]["headers"]["X-Key"].as_str(), Some("a\"b"));
        assert_eq!(s["files"]["args"].as_array().map(|a| a.len()), Some(2));
        // Tokens der Git-Plattformen stehen nicht in der Datei
        assert!(s["lugit"]["url"].as_str().is_some_and(|u| u.starts_with("${")) && !a.contains("geheim"), "{a}");
        // Noch einmal dasselbe: unverändert; ohne Server: nur die eigenen verschwinden
        let b = with_grok_servers(&a, &[], &[], &["luma".into(), "files".into()]).unwrap();
        let v: toml_edit::DocumentMut = b.parse().unwrap();
        let names: Vec<&str> = v["mcp_servers"].as_table().unwrap().iter().map(|(k, _)| k).collect();
        assert_eq!(names, ["eigen", "lucode"]);
        assert_eq!(with_grok_servers(&b, &[], &[], &[]).unwrap(), b);
        assert!(with_grok_servers("kaputt = [", &[], &[], &[]).is_none());
    }
}
