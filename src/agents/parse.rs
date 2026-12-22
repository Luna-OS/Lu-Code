//! Ausgabe der CLIs (eine JSON-Zeile je Ereignis) in einheitliche Ereignisse übersetzen:
//! Text (gestreamt oder ganz), Werkzeugaufrufe mit Ergebnis, Denkschritte, Sitzungs-ID,
//! Verbrauch, Fehler. Zeilen, die kein JSON sind, kommen als Rohtext.
//!
//! * Claude Code: `-p --output-format stream-json --verbose --include-partial-messages`
//! * Codex: `exec --json` (thread.started, item.*, turn.completed …)
//! * Gemini CLI: `--output-format stream-json` (init, message, tool_use, tool_result, result)
//! * OpenCode / Kilo: `run --format json` (step_start, text, tool_use, step_finish, error)
//! * Grok CLI: `--output-format streaming-messages-json` (Aufbau wie bei Claude Code)

use lucode_shared::agents::EditDiff;
use lucode_shared::AgentKind;
use serde_json::Value;

/// Einheitliches Ereignis eines Laufs.
#[derive(Debug, Clone, PartialEq)]
pub enum Ev {
    /// Sitzungs-ID des CLIs (zum Fortsetzen)
    Session(String),
    /// Stück Text, an die offene Antwort anhängen
    TextDelta(String),
    /// Ganzer Textblock (ersetzt eine gestreamte Antwort bzw. legt eine neue an)
    Text(String),
    /// Offene Antwort abschliessen (z. B. weil ein Werkzeug beginnt)
    CloseText,
    /// Denkschritt
    Thinking(String),
    ToolStart { id: String, name: String, input: Value },
    ToolUpdate { id: String, input: Value },
    ToolEnd { id: String, output: String, error: bool },
    /// Verbrauch dieses Abschnitts (wird addiert)
    UsageAdd { input: i64, output: i64, cost: f64, cache_read: i64, cache_write: i64, reasoning: i64 },
    /// Gesamtverbrauch des Laufs (ersetzt)
    UsageTotal { input: i64, output: i64, cost: f64, cache_read: i64, cache_write: i64, reasoning: i64 },
    /// Stand einer Antwort des Modells während des Laufs (Claude: je Nachrichten-ID, kommt
    /// mehrfach – der höchste Stand zählt), bis der Gesamtverbrauch ihn ersetzt
    UsageLive { id: String, input: i64, output: i64, cache_read: i64, cache_write: i64 },
    System(String),
    /// MCP-Server, die nicht verbunden sind (Namen)
    McpFailed(Vec<String>),
    Error(String),
    Raw(String),
    /// Ende: Fehler? Schlusstext (nur genutzt, wenn es sonst keine Antwort gab)
    Result { error: bool, text: String },
}

/// Zustand je Lauf.
#[derive(Debug, Default)]
pub struct Parser {
    pub kind: AgentKind,
    session_sent: bool,
    grok: GrokLive,
}

impl Parser {
    pub fn new(kind: AgentKind) -> Self {
        Parser { kind, ..Parser::default() }
    }

    /// Eine Zeile der Standardausgabe.
    pub fn line(&mut self, line: &str) -> Vec<Ev> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            return vec![Ev::Raw(strip_ansi(line.trim_end()))];
        };
        if !v.is_object() {
            return vec![Ev::Raw(trimmed.to_string())];
        }
        let mut out = match self.kind {
            AgentKind::Claude => claude(&v),
            AgentKind::Codex => codex(&v),
            AgentKind::Gemini => gemini(&v),
            AgentKind::Opencode | AgentKind::Kilo => opencode(&v),
            AgentKind::Grok => grok(&v, &mut self.grok),
        };
        // Sitzungs-ID nur einmal melden
        out.retain(|e| match e {
            Ev::Session(_) if self.session_sent => false,
            Ev::Session(_) => {
                self.session_sent = true;
                true
            }
            _ => true,
        });
        out
    }
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

/// Ergebnis eines Werkzeugs als Text (String, Liste von Textblöcken, JSON).
pub fn content_text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(t) => t.clone(),
        Value::Array(items) => items
            .iter()
            .map(|i| match i["type"].as_str() {
                Some("text") => s(&i["text"]),
                Some("image") => "[Bild]".into(),
                _ => content_text(i),
            })
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Object(o) => {
            if let Some(t) = o.get("text").and_then(|t| t.as_str()) {
                return t.to_string();
            }
            if let Some(c) = o.get("content") {
                return content_text(c);
            }
            serde_json::to_string_pretty(v).unwrap_or_default()
        }
        other => other.to_string(),
    }
}

// ------------------------------------------------------------------ Claude Code

fn claude(v: &Value) -> Vec<Ev> {
    let mut out = Vec::new();
    // Ereignisse eigener Subagenten von Claude (Task-Werkzeug) nicht in den Thread mischen
    let nested = !v["parent_tool_use_id"].is_null() && v.get("parent_tool_use_id").is_some();
    // Verbrauch jeder Antwort (auch der eigenen Subagenten) schon während des Laufs
    if v["type"] == "assistant" {
        let m = &v["message"];
        if let (Some(id), Some(u)) = (m["id"].as_str().filter(|i| !i.is_empty()), m.get("usage").filter(|u| u.is_object())) {
            let cache_read = u["cache_read_input_tokens"].as_i64().unwrap_or(0);
            let cache_write = u["cache_creation_input_tokens"].as_i64().unwrap_or(0);
            out.push(Ev::UsageLive {
                id: id.to_string(),
                input: u["input_tokens"].as_i64().unwrap_or(0) + cache_read + cache_write,
                output: u["output_tokens"].as_i64().unwrap_or(0),
                cache_read,
                cache_write,
            });
        }
    }
    match v["type"].as_str().unwrap_or("") {
        "system" => {
            if v["subtype"] == "init" {
                if let Some(id) = v["session_id"].as_str() {
                    out.push(Ev::Session(id.to_string()));
                }
                if let Some(servers) = v["mcp_servers"].as_array() {
                    let failed: Vec<String> = servers
                        .iter()
                        .filter(|s| matches!(s["status"].as_str(), Some("failed") | Some("needs-auth")))
                        .map(|s| s["name"].as_str().unwrap_or("?").to_string())
                        .collect();
                    if !failed.is_empty() {
                        out.push(Ev::McpFailed(failed));
                    }
                }
            }
        }
        "stream_event" if !nested => {
            let ev = &v["event"];
            match ev["type"].as_str().unwrap_or("") {
                "content_block_start" => {
                    if ev["content_block"]["type"] != "text" {
                        out.push(Ev::CloseText);
                    }
                }
                "content_block_delta" => {
                    if ev["delta"]["type"] == "text_delta" {
                        if let Some(t) = ev["delta"]["text"].as_str() {
                            out.push(Ev::TextDelta(t.to_string()));
                        }
                    }
                }
                _ => {}
            }
        }
        "assistant" if !nested => {
            if let Some(blocks) = v["message"]["content"].as_array() {
                for b in blocks {
                    match b["type"].as_str().unwrap_or("") {
                        "text" => {
                            let t = s(&b["text"]);
                            if !t.trim().is_empty() {
                                out.push(Ev::Text(t));
                            }
                        }
                        "thinking" => {
                            let t = s(&b["thinking"]);
                            if !t.trim().is_empty() {
                                out.push(Ev::Thinking(t));
                            }
                        }
                        "tool_use" | "server_tool_use" | "mcp_tool_use" => {
                            out.push(Ev::CloseText);
                            out.push(Ev::ToolStart { id: s(&b["id"]), name: s(&b["name"]), input: b["input"].clone() });
                        }
                        _ => {}
                    }
                }
            }
        }
        "user" if !nested => {
            if let Some(blocks) = v["message"]["content"].as_array() {
                for b in blocks {
                    if b["type"] == "tool_result" {
                        out.push(Ev::ToolEnd {
                            id: s(&b["tool_use_id"]),
                            output: content_text(&b["content"]),
                            error: b["is_error"].as_bool().unwrap_or(false),
                        });
                    }
                }
            }
        }
        "result" => {
            out.push(Ev::CloseText);
            if let Some(id) = v["session_id"].as_str() {
                out.push(Ev::Session(id.to_string()));
            }
            let u = &v["usage"];
            let input = u["input_tokens"].as_i64().unwrap_or(0)
                + u["cache_creation_input_tokens"].as_i64().unwrap_or(0)
                + u["cache_read_input_tokens"].as_i64().unwrap_or(0);
            out.push(Ev::UsageTotal {
                input,
                output: u["output_tokens"].as_i64().unwrap_or(0),
                cost: v["total_cost_usd"].as_f64().unwrap_or(0.0),
                cache_read: u["cache_read_input_tokens"].as_i64().unwrap_or(0),
                cache_write: u["cache_creation_input_tokens"].as_i64().unwrap_or(0),
                reasoning: 0,
            });
            let error = v["is_error"].as_bool().unwrap_or(false) || v["subtype"].as_str().is_some_and(|s| s.starts_with("error"));
            let mut text = s(&v["result"]);
            if error && text.is_empty() {
                text = v["errors"]
                    .as_array()
                    .map(|a| a.iter().map(content_text).collect::<Vec<_>>().join("\n"))
                    .unwrap_or_else(|| s(&v["subtype"]));
            }
            out.push(Ev::Result { error, text });
        }
        _ => {}
    }
    out
}

// ------------------------------------------------------------------ Codex

fn codex(v: &Value) -> Vec<Ev> {
    let mut out = Vec::new();
    match v["type"].as_str().unwrap_or("") {
        "thread.started" => {
            if let Some(id) = v["thread_id"].as_str() {
                out.push(Ev::Session(id.to_string()));
            }
        }
        "item.started" | "item.updated" | "item.completed" => {
            let phase = v["type"].as_str().unwrap_or("");
            let item = &v["item"];
            let id = s(&item["id"]);
            let done = phase == "item.completed";
            let failed = item["status"] == "failed" || item["status"] == "declined";
            match item["type"].as_str().unwrap_or("") {
                "agent_message" => {
                    if done {
                        let t = s(&item["text"]);
                        if !t.trim().is_empty() {
                            out.push(Ev::Text(t));
                        }
                    }
                }
                "reasoning" => {
                    if done {
                        let t = s(&item["text"]);
                        if !t.trim().is_empty() {
                            out.push(Ev::Thinking(t));
                        }
                    }
                }
                "error" => {
                    if done {
                        out.push(Ev::Error(s(&item["message"])));
                    }
                }
                kind @ ("command_execution" | "file_change" | "mcp_tool_call" | "web_search" | "todo_list" | "collab_tool_call") => {
                    let mut input = item.clone();
                    if let Some(o) = input.as_object_mut() {
                        for k in ["aggregated_output", "result", "error", "status", "id", "type"] {
                            o.remove(k);
                        }
                    }
                    let name = if kind == "mcp_tool_call" {
                        format!("mcp__{}__{}", s(&item["server"]), s(&item["tool"]))
                    } else {
                        kind.to_string()
                    };
                    if phase == "item.started" {
                        out.push(Ev::ToolStart { id: id.clone(), name, input });
                    } else if !done {
                        out.push(Ev::ToolUpdate { id: id.clone(), input });
                    } else {
                        // Abgeschlossene Elemente ohne „started“ (z. B. web_search) anlegen
                        out.push(Ev::ToolStart { id: id.clone(), name, input });
                        let output = match kind {
                            "command_execution" => {
                                let mut o = s(&item["aggregated_output"]);
                                if let Some(code) = item["exit_code"].as_i64() {
                                    if code != 0 {
                                        o.push_str(&format!("\n(exit {code})"));
                                    }
                                }
                                o
                            }
                            "mcp_tool_call" => {
                                if !item["error"].is_null() {
                                    content_text(&item["error"]["message"])
                                } else {
                                    content_text(&item["result"]["content"])
                                }
                            }
                            "file_change" => item["changes"]
                                .as_array()
                                .map(|c| {
                                    c.iter().map(|x| format!("{} {}", s(&x["kind"]), s(&x["path"]))).collect::<Vec<_>>().join("\n")
                                })
                                .unwrap_or_default(),
                            _ => String::new(),
                        };
                        let error = failed
                            || item["exit_code"].as_i64().is_some_and(|c| c != 0)
                            || (kind == "mcp_tool_call" && !item["error"].is_null());
                        out.push(Ev::ToolEnd { id, output, error });
                    }
                }
                _ => {}
            }
        }
        "turn.completed" => {
            let u = &v["usage"];
            out.push(Ev::UsageAdd {
                input: u["input_tokens"].as_i64().unwrap_or(0),
                output: u["output_tokens"].as_i64().unwrap_or(0) + u["reasoning_output_tokens"].as_i64().unwrap_or(0),
                cost: 0.0,
                cache_read: u["cached_input_tokens"].as_i64().unwrap_or(0),
                cache_write: 0,
                reasoning: u["reasoning_output_tokens"].as_i64().unwrap_or(0),
            });
        }
        "turn.failed" => {
            out.push(Ev::Result { error: true, text: s(&v["error"]["message"]) });
        }
        "error" => out.push(Ev::Error(s(&v["message"]))),
        _ => {}
    }
    out
}

// ------------------------------------------------------------------ Gemini CLI

fn gemini(v: &Value) -> Vec<Ev> {
    let mut out = Vec::new();
    match v["type"].as_str().unwrap_or("") {
        "init" => {
            if let Some(id) = v["session_id"].as_str() {
                out.push(Ev::Session(id.to_string()));
            }
        }
        "message" => {
            if v["role"] == "assistant" {
                let t = s(&v["content"]);
                if v["delta"].as_bool() == Some(true) {
                    out.push(Ev::TextDelta(t));
                } else if !t.trim().is_empty() {
                    out.push(Ev::Text(t));
                }
            }
        }
        "tool_use" => {
            out.push(Ev::CloseText);
            out.push(Ev::ToolStart { id: s(&v["tool_id"]), name: s(&v["tool_name"]), input: v["parameters"].clone() });
        }
        "tool_result" => {
            let error = v["status"] == "error";
            let output = if error && !v["error"].is_null() { s(&v["error"]["message"]) } else { content_text(&v["output"]) };
            out.push(Ev::ToolEnd { id: s(&v["tool_id"]), output, error });
        }
        "error" => {
            let msg = s(&v["message"]);
            if v["severity"] == "warning" {
                out.push(Ev::System(msg));
            } else {
                out.push(Ev::Error(msg));
            }
        }
        "result" => {
            out.push(Ev::CloseText);
            let st = &v["stats"];
            if st.is_object() {
                out.push(Ev::UsageTotal {
                    input: st["input_tokens"].as_i64().unwrap_or(0),
                    output: st["output_tokens"].as_i64().unwrap_or(0),
                    cost: 0.0,
                    cache_read: st["cached"].as_i64().or(st["cached_tokens"].as_i64()).unwrap_or(0),
                    cache_write: 0,
                    reasoning: st["thoughts"].as_i64().or(st["thoughts_tokens"].as_i64()).unwrap_or(0),
                });
            }
            let error = v["status"] == "error";
            out.push(Ev::Result { error, text: if error { s(&v["error"]["message"]) } else { String::new() } });
        }
        _ => {}
    }
    out
}

// ------------------------------------------------------------------ OpenCode / Kilo

fn opencode(v: &Value) -> Vec<Ev> {
    let mut out = Vec::new();
    if let Some(id) = v["sessionID"].as_str() {
        out.push(Ev::Session(id.to_string()));
    }
    let part = &v["part"];
    match v["type"].as_str().unwrap_or("") {
        "text" => {
            let t = s(&part["text"]);
            if !t.trim().is_empty() {
                out.push(Ev::Text(t));
            }
        }
        "reasoning" => {
            let t = s(&part["text"]);
            if !t.trim().is_empty() {
                out.push(Ev::Thinking(t));
            }
        }
        "tool_use" => {
            let st = &part["state"];
            let id = if part["callID"].is_string() { s(&part["callID"]) } else { s(&part["id"]) };
            out.push(Ev::CloseText);
            out.push(Ev::ToolStart { id: id.clone(), name: s(&part["tool"]), input: st["input"].clone() });
            match st["status"].as_str().unwrap_or("") {
                "completed" => out.push(Ev::ToolEnd { id, output: content_text(&st["output"]), error: false }),
                "error" => out.push(Ev::ToolEnd { id, output: content_text(&st["error"]), error: true }),
                _ => {}
            }
        }
        "step_finish" => {
            let t = &part["tokens"];
            out.push(Ev::UsageAdd {
                input: t["input"].as_i64().unwrap_or(0) + t["cache"]["read"].as_i64().unwrap_or(0) + t["cache"]["write"].as_i64().unwrap_or(0),
                output: t["output"].as_i64().unwrap_or(0) + t["reasoning"].as_i64().unwrap_or(0),
                cost: part["cost"].as_f64().unwrap_or(0.0),
                cache_read: t["cache"]["read"].as_i64().unwrap_or(0),
                cache_write: t["cache"]["write"].as_i64().unwrap_or(0),
                reasoning: t["reasoning"].as_i64().unwrap_or(0),
            });
        }
        "error" => {
            let e = &v["error"];
            let msg = e["data"]["message"].as_str().map(|m| m.to_string()).unwrap_or_else(|| {
                let n = s(&e["name"]);
                if n.is_empty() { content_text(e) } else { n }
            });
            out.push(Ev::Error(msg));
        }
        _ => {}
    }
    out
}

// ------------------------------------------------------------------ Grok CLI

/// Grok schreibt dieselben Ereignisse wie Claude Code; eigen sind nur die Ergebnisse der Werkzeuge
/// (JSON als Text) und MCP-Aufrufe (`use_tool` mit dem Namen des Werkzeugs in der Eingabe).
fn grok(v: &Value, live: &mut GrokLive) -> Vec<Ev> {
    let nested = v["parent_tool_use_id"].is_string();
    let mut shown = false;
    if !nested && v["type"] == "stream_event" {
        let ev = &v["event"];
        match ev["type"].as_str().unwrap_or("") {
            "message_start" => *live = GrokLive { message: s(&ev["message"]["id"]), ..GrokLive::default() },
            "content_block_delta" if ev["delta"]["type"] == "thinking_delta" => live.thinking.push_str(ev["delta"]["thinking"].as_str().unwrap_or("")),
            "content_block_delta" if ev["delta"]["type"] == "text_delta" => live.shown = true,
            "content_block_stop" if !live.thinking.trim().is_empty() => {
                live.shown = true;
                return vec![Ev::Thinking(std::mem::take(&mut live.thinking))];
            }
            _ => {}
        }
    } else if !nested && v["type"] == "assistant" {
        shown = live.shown && !live.message.is_empty() && v["message"]["id"].as_str() == Some(live.message.as_str());
    }
    claude(v)
        .into_iter()
        .filter_map(|ev| match ev {
            // Fehler vor dem Start (nicht angemeldet, unbekannte Sitzung) kommen ohne ID
            Ev::Session(id) if id.is_empty() => None,
            Ev::Text(_) | Ev::Thinking(_) if shown => None,
            Ev::ToolStart { id, name, input } if name == "use_tool" => {
                let tool = input["tool_name"].as_str().filter(|t| !t.is_empty()).map(|t| format!("mcp__{t}")).unwrap_or(name);
                Some(Ev::ToolStart { id, name: tool, input: input["tool_input"].clone() })
            }
            Ev::ToolEnd { id, output, error } => {
                let (output, failed) = grok_output(&output);
                Some(Ev::ToolEnd { id, output, error: error || failed })
            }
            Ev::Result { error: true, text } if text.starts_with("Not signed in") => {
                Some(Ev::Result { error: true, text: "Das Grok-Konto ist nicht angemeldet (Einstellungen → Agenten → Anmelden).".into() })
            }
            ev => Some(ev),
        })
        .collect()
}

/// Was von der laufenden Antwort schon Stück für Stück angezeigt ist. Claude Code meldet jeden
/// Block gleich nach seinem Ende noch einmal vollständig, Grok erst die ganze Nachricht am Schluss –
/// ohne das stünde jeder Text doppelt im Chat.
#[derive(Debug, Default)]
struct GrokLive {
    /// ID der Nachricht
    message: String,
    /// Text oder Gedanken daraus sind schon im Chat
    shown: bool,
    thinking: String,
}

/// Ergebnis eines Grok-Werkzeugs, z. B. `{"type":"Bash","output":[104,…],"exit_code":0}`, als Text
/// und ob der Befehl fehlschlug. Unbekanntes bleibt, wie es kommt.
fn grok_output(text: &str) -> (String, bool) {
    let Ok(v) = serde_json::from_str::<Value>(text) else { return (text.to_string(), false) };
    // Ausgaben von Programmen stehen als Liste von Bytes da
    let bytes = |v: &Value| -> Option<String> {
        let b: Option<Vec<u8>> = v.as_array()?.iter().map(|b| b.as_u64().and_then(|b| u8::try_from(b).ok())).collect();
        Some(strip_ansi(&String::from_utf8_lossy(&b?)))
    };
    let known = match v["type"].as_str().unwrap_or("") {
        "Bash" => bytes(&v["output"]).map(|mut out| {
            let code = v["exit_code"].as_i64().unwrap_or(0);
            if code != 0 {
                out.push_str(&format!("\n(exit {code})"));
            }
            (out, code != 0)
        }),
        "GrepSearch" => bytes(&v["stdout"]).map(|out| {
            let lines: Vec<&str> = out.lines().filter(|l| !l.starts_with("<workspace_result") && !l.starts_with("</workspace_result")).collect();
            (lines.join("\n"), false)
        }),
        "MCP" => v["output"].as_object().and_then(|o| o.iter().next()).map(|(k, out)| (content_text(out), k.to_lowercase().contains("error"))),
        _ => None,
    };
    if let Some(k) = known {
        return k;
    }
    // Alle anderen: `{"type":"ReadFile","FileContent":{…}}` – der Text steht in einem festen Feld
    let inner = v.as_object().and_then(|o| o.iter().find(|(k, _)| *k != "type").map(|(_, x)| x)).unwrap_or(&Value::Null);
    let field = ["raw_output", "tool_output_for_prompt_concise", "summary_for_prompt", "content", "message"].iter().find_map(|k| inner[*k].as_str());
    match (field, inner) {
        (Some(t), _) => (t.to_string(), false),
        (None, Value::String(t)) => (t.clone(), false),
        _ => match v["content"].as_str() {
            Some(t) => (t.to_string(), false),
            None => (content_text(&v), false),
        },
    }
}

// ------------------------------------------------------------------ Werkzeuge beschreiben

/// Pfade unterhalb der Arbeitsordner in einem Text kürzen: `/data/…/repo/src/a.rs` → `src/a.rs`.
pub fn short_paths(text: &str, dirs: &[String]) -> String {
    dirs.iter().map(|d| d.trim_end_matches(['/', '\\'])).filter(|d| !d.is_empty()).fold(text.to_string(), |t, d| {
        let sep = if d.contains('\\') { '\\' } else { '/' };
        t.replace(&format!("{d}{sep}"), "")
    })
}

/// `path` relativ zum Ordner `dir`, wenn es darin liegt (`.` für den Ordner selbst). Windows-Pfade
/// (`C:\…`) gelten ohne Gross-/Kleinschreibung und mit `\` wie `/` als gleich – die CLIs nennen
/// denselben Arbeitsordner mal so, mal so (sonst stünden im Chat überall volle Pfade).
fn strip_dir(path: &str, dir: &str) -> Option<String> {
    let dir = dir.trim_end_matches(['/', '\\']);
    if dir.is_empty() {
        return None;
    }
    let windows = dir.contains('\\') || dir.as_bytes().get(1) == Some(&b':');
    let sep = |c: char| c == '/' || (windows && c == '\\');
    let mut rest = path.chars();
    for d in dir.chars() {
        let p = rest.next()?;
        if !(p == d || (sep(p) && sep(d)) || (windows && p.eq_ignore_ascii_case(&d))) {
            return None;
        }
    }
    let rest = rest.as_str();
    match rest.chars().next() {
        None => Some(".".into()),
        Some(c) if sep(c) => {
            let r = rest.trim_start_matches(sep);
            Some(if r.is_empty() { ".".into() } else { r.to_string() })
        }
        // Nur der Anfang des Namens stimmt (`/w` und `/work/a.rs`)
        Some(_) => None,
    }
}

/// Art, Ziel, Kurzbeschreibung und Diffs eines Werkzeugaufrufs (über alle CLIs).
pub fn describe(name: &str, input: &Value, workdirs: &[String]) -> (String, String, String, Vec<EditDiff>) {
    let lower = name.to_lowercase();
    let field = |keys: &[&str]| -> String {
        for k in keys {
            match &input[*k] {
                Value::String(t) if !t.is_empty() => return t.clone(),
                Value::Array(a) if !a.is_empty() => {
                    return a.iter().map(|x| x.as_str().map(|s| s.to_string()).unwrap_or_else(|| x.to_string())).collect::<Vec<_>>().join(" ")
                }
                _ => {}
            }
        }
        String::new()
    };
    let rel = |p: String| -> String { workdirs.iter().find_map(|w| strip_dir(&p, w)).unwrap_or(p) };
    let path = rel(field(&["file_path", "filePath", "absolute_path", "path", "notebook_path", "dir_path", "file", "target_file", "target_directory"]));

    // MCP: Claude „mcp__server__tool“, Codex (umbenannt) ebenso, OpenCode „server_tool“
    if let Some(rest) = name.strip_prefix("mcp__") {
        let (server, tool) = rest.split_once("__").unwrap_or(("", rest));
        let target = if server.is_empty() { tool.to_string() } else { format!("{server} · {tool}") };
        return ("mcp".into(), target.clone(), format!("MCP {target}"), Vec::new());
    }
    for server in ["lucode", "nrzgit", "lugit", "github"] {
        if let Some(tool) = name.strip_prefix(&format!("{server}_")).or_else(|| name.strip_prefix(&format!("{server}__"))) {
            let target = format!("{server} · {tool}");
            return ("mcp".into(), target.clone(), format!("MCP {target}"), Vec::new());
        }
    }

    let trunc = |t: &str, n: usize| -> String {
        if t.chars().count() > n {
            format!("{}…", t.chars().take(n).collect::<String>())
        } else {
            t.to_string()
        }
    };
    let diffs = |edits: Vec<(String, String)>| -> Vec<EditDiff> {
        edits
            .into_iter()
            .map(|(b, a)| {
                let (adds, dels) = lucode_shared::agents::line_changes(&b, &a);
                EditDiff { path: path.clone(), before: trunc(&b, 4000), after: trunc(&a, 4000), adds, dels, ..Default::default() }
            })
            .collect()
    };

    let (kind, target, verb, d): (&str, String, &str, Vec<EditDiff>) = match lower.as_str() {
        "read" | "read_file" | "view_file" | "read_many_files" | "notebookread" | "view" => ("read", path.clone(), "Read", Vec::new()),
        "write" | "write_file" | "create_file" => {
            let content = field(&["content", "contents", "file_text"]);
            ("write", path.clone(), "Write", diffs(vec![(String::new(), content)]))
        }
        "edit" | "replace" | "str_replace_editor" | "str_replace" | "search_replace" | "notebookedit" | "edit_file" => {
            let before = field(&["old_string", "oldString", "old_str", "old_text"]);
            let after = field(&["new_string", "newString", "new_str", "new_text", "new_source"]);
            ("edit", path.clone(), "Edit", diffs(vec![(before, after)]))
        }
        "multiedit" | "multi_edit" => {
            let edits = input["edits"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|e| {
                            (
                                e["old_string"].as_str().or(e["oldString"].as_str()).unwrap_or("").to_string(),
                                e["new_string"].as_str().or(e["newString"].as_str()).unwrap_or("").to_string(),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            ("edit", path.clone(), "Edit", diffs(edits))
        }
        "file_change" | "patch" | "apply_patch" => {
            let files: Vec<String> = input["changes"]
                .as_array()
                .map(|c| c.iter().map(|x| rel(s(&x["path"]))).collect())
                .unwrap_or_default();
            let t = if files.is_empty() { path.clone() } else { files.join(", ") };
            ("edit", t, "Edit", Vec::new())
        }
        "bash" | "run_shell_command" | "shell" | "command_execution" | "exec_command" | "bashoutput" | "killshell" | "run_terminal_command"
        | "run_terminal_cmd" => {
            let cmd = field(&["command", "cmd"]);
            // Codex: "bash -lc '…'" → nur der eigentliche Befehl
            let cmd = cmd
                .strip_prefix("bash -lc ")
                .or_else(|| cmd.strip_prefix("/bin/bash -lc "))
                .or_else(|| cmd.strip_prefix("zsh -lc "))
                .map(|c| c.trim_matches(['\'', '"']).to_string())
                .unwrap_or(cmd);
            let first = cmd.lines().next().unwrap_or("").to_string();
            ("command", trunc(&first, 120), "Run", Vec::new())
        }
        "grep" | "search_file_content" | "glob" | "search" | "find" | "list" | "ls" | "list_directory" | "list_dir" | "codebase_search"
        | "search_tool" => {
            let pat = field(&["pattern", "query", "regex", "glob"]);
            let t = if pat.is_empty() { path.clone() } else { pat };
            ("search", trunc(&t, 120), "Search", Vec::new())
        }
        "webfetch" | "web_fetch" | "fetch" => ("web", trunc(&field(&["url", "prompt"]), 120), "Fetch", Vec::new()),
        "websearch" | "web_search" | "google_web_search" => ("web", trunc(&field(&["query", "q"]), 120), "Search web", Vec::new()),
        "task" | "agent" | "collab_tool_call" | "spawn_subagent" => ("task", trunc(&field(&["description", "title", "prompt"]), 120), "Task", Vec::new()),
        "todowrite" | "todo_write" | "todo_list" | "write_todos" | "todoread" | "create_todo_list" | "update_todo_list" => {
            let n = input["todos"].as_array().or(input["items"].as_array()).map(|a| a.len()).unwrap_or(0);
            ("todo", if n > 0 { format!("{n}") } else { String::new() }, "Todos", Vec::new())
        }
        _ => {
            let t = if !path.is_empty() { path.clone() } else { trunc(&field(&["command", "query", "pattern", "url"]), 120) };
            ("other", t, "", Vec::new())
        }
    };
    let summary = match (verb, target.is_empty()) {
        ("", true) => name.to_string(),
        ("", false) => format!("{name} {target}"),
        (v, true) => v.to_string(),
        (v, false) => format!("{v} {target}"),
    };
    (kind.into(), target, summary, d)
}

/// ANSI-Farbcodes aus Rohtext entfernen.
pub fn strip_ansi(text: &str) -> String {
    static RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07]*(\x07|\x1b\\)").unwrap());
    RE.replace_all(text, "").into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn claude_stream() {
        let mut p = Parser::new(AgentKind::Claude);
        assert_eq!(p.line(r#"{"type":"system","subtype":"init","session_id":"s1","mcp_servers":[{"name":"lucode","status":"connected"}]}"#), vec![Ev::Session("s1".into())]);
        assert_eq!(
            p.line(r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hal"}},"parent_tool_use_id":null}"#),
            vec![Ev::TextDelta("Hal".into())]
        );
        let ev = p.line(r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Edit","input":{"file_path":"/w/src/a.rs","old_string":"a","new_string":"b"}}]},"parent_tool_use_id":null}"#);
        assert_eq!(ev[0], Ev::CloseText);
        assert!(matches!(&ev[1], Ev::ToolStart { id, name, .. } if id == "t1" && name == "Edit"));
        let ev = p.line(r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":[{"type":"text","text":"ok"}],"is_error":false}]}}"#);
        assert_eq!(ev, vec![Ev::ToolEnd { id: "t1".into(), output: "ok".into(), error: false }]);
        // Subagent von Claude selbst: nicht im Thread
        assert!(p.line(r#"{"type":"assistant","message":{"content":[{"type":"text","text":"inner"}]},"parent_tool_use_id":"t9"}"#).is_empty());
        // Verbrauch schon während des Laufs (auch von Subagenten)
        let ev = p.line(r#"{"type":"assistant","message":{"id":"msg_1","content":[],"usage":{"input_tokens":3,"cache_creation_input_tokens":10,"cache_read_input_tokens":100,"output_tokens":8}},"parent_tool_use_id":"t9"}"#);
        assert_eq!(ev, vec![Ev::UsageLive { id: "msg_1".into(), input: 113, output: 8, cache_read: 100, cache_write: 10 }]);
        let ev = p.line(r#"{"type":"result","subtype":"success","is_error":false,"result":"fertig","session_id":"s1","total_cost_usd":0.5,"usage":{"input_tokens":10,"cache_read_input_tokens":5,"output_tokens":7}}"#);
        assert!(ev.contains(&Ev::UsageTotal { input: 15, output: 7, cost: 0.5, cache_read: 5, cache_write: 0, reasoning: 0 }));
        assert!(ev.contains(&Ev::Result { error: false, text: "fertig".into() }));
        assert_eq!(p.line("kein json"), vec![Ev::Raw("kein json".into())]);
    }

    #[test]
    fn codex_items() {
        let mut p = Parser::new(AgentKind::Codex);
        assert_eq!(p.line(r#"{"type":"thread.started","thread_id":"th"}"#), vec![Ev::Session("th".into())]);
        let ev = p.line(r#"{"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"bash -lc ls","aggregated_output":"","status":"in_progress"}}"#);
        assert!(matches!(&ev[0], Ev::ToolStart { id, name, .. } if id == "item_1" && name == "command_execution"));
        let ev = p.line(r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"bash -lc ls","aggregated_output":"a\n","exit_code":0,"status":"completed"}}"#);
        assert!(ev.contains(&Ev::ToolEnd { id: "item_1".into(), output: "a\n".into(), error: false }));
        assert_eq!(p.line(r#"{"type":"item.completed","item":{"id":"item_2","type":"agent_message","text":"Fertig."}}"#), vec![Ev::Text("Fertig.".into())]);
        assert_eq!(
            p.line(r#"{"type":"turn.completed","usage":{"input_tokens":100,"cached_input_tokens":50,"output_tokens":20}}"#),
            vec![Ev::UsageAdd { input: 100, output: 20, cost: 0.0, cache_read: 50, cache_write: 0, reasoning: 0 }]
        );
    }

    #[test]
    fn gemini_and_opencode() {
        let mut g = Parser::new(AgentKind::Gemini);
        assert_eq!(g.line(r#"{"type":"init","session_id":"g1","model":"x"}"#), vec![Ev::Session("g1".into())]);
        assert_eq!(g.line(r#"{"type":"message","role":"assistant","content":"Hi","delta":true}"#), vec![Ev::TextDelta("Hi".into())]);
        let mut o = Parser::new(AgentKind::Opencode);
        let ev = o.line(r#"{"type":"tool_use","sessionID":"ses_1","part":{"type":"tool","tool":"bash","callID":"c1","state":{"status":"completed","input":{"command":"ls"},"output":"x"}}}"#);
        assert_eq!(ev[0], Ev::Session("ses_1".into()));
        assert!(ev.contains(&Ev::ToolEnd { id: "c1".into(), output: "x".into(), error: false }));
        let ev = o.line(r#"{"type":"step_finish","sessionID":"ses_1","part":{"type":"step-finish","tokens":{"input":3,"output":4,"reasoning":1,"cache":{"read":2,"write":0}},"cost":0.01}}"#);
        assert_eq!(ev, vec![Ev::UsageAdd { input: 5, output: 5, cost: 0.01, cache_read: 2, cache_write: 0, reasoning: 1 }]);
    }

    /// Zeilen des echten Grok-CLI 1.0.116 (gegen eine nachgeahmte API aufgezeichnet, gekürzt).
    #[test]
    fn grok_stream() {
        let mut p = Parser::new(AgentKind::Grok);
        assert_eq!(
            p.line(r#"{"type":"system","subtype":"init","session_id":"01a2","mcp_servers":[{"name":"lucode","status":"pending"}]}"#),
            vec![Ev::Session("01a2".into())]
        );
        assert_eq!(
            p.line(r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi"}},"parent_tool_use_id":null}"#),
            vec![Ev::TextDelta("Hi".into())]
        );
        // Die ganze Nachricht kommt erst am Ende: Text und Gedanken sind dann schon da
        let mut l = |v: Value| p.line(&v.to_string());
        let ev = |e: Value| json!({"type": "stream_event", "parent_tool_use_id": null, "event": e});
        l(ev(json!({"type": "message_start", "message": {"id": "msg_0"}})));
        assert_eq!(l(ev(json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "Hm"}}))), vec![]);
        assert_eq!(l(ev(json!({"type": "content_block_stop", "index": 0}))), vec![Ev::Thinking("Hm".into())]);
        assert_eq!(l(ev(json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "Los"}}))), vec![Ev::TextDelta("Los".into())]);
        assert_eq!(l(ev(json!({"type": "content_block_stop", "index": 1}))), vec![]);
        let whole = |id: &str| {
            json!({"type": "assistant", "parent_tool_use_id": null, "message": {"id": id, "content": [
                {"type": "thinking", "thinking": "Hm"}, {"type": "text", "text": "Los"}, {"type": "tool_use", "id": "c0", "name": "grep", "input": {}}]}})
        };
        let start = Ev::ToolStart { id: "c0".into(), name: "grep".into(), input: json!({}) };
        assert_eq!(l(whole("msg_0")), vec![Ev::CloseText, start.clone()]);
        // Nicht live gezeigt: vollständig
        assert_eq!(l(whole("msg_1")), vec![Ev::Thinking("Hm".into()), Ev::Text("Los".into()), Ev::CloseText, start]);
        // MCP-Werkzeuge ruft Grok über `use_tool` auf
        let ev = p.line(r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"c1","name":"use_tool","input":{"tool_name":"lucode__ask_user","tool_input":{"question":"ok?"}}}]},"parent_tool_use_id":null}"#);
        assert!(ev.contains(&Ev::ToolStart { id: "c1".into(), name: "mcp__lucode__ask_user".into(), input: json!({"question": "ok?"}) }));
        let mut end = |content: &str| {
            let line = json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "c", "content": content, "is_error": false}]}, "parent_tool_use_id": null});
            match p.line(&line.to_string()).pop() {
                Some(Ev::ToolEnd { output, error, .. }) => (output, error),
                other => panic!("{other:?}"),
            }
        };
        let s = |t: &str| t.to_string();
        assert_eq!(end(r#"{"type":"MCP","tool_name":"ask_user","server_name":"lucode","output":{"OkayOutput":"Antwort: ja"}}"#), (s("Antwort: ja"), false));
        assert_eq!(end(r#"{"type":"Bash","output":[104,105,10],"output_for_prompt":"exit: 3\nhi\n","exit_code":3,"command":"x"}"#), (s("hi\n\n(exit 3)"), true));
        assert_eq!(end(r#"{"type":"Bash","output":[195,164,10],"exit_code":0}"#), (s("ä\n"), false));
        assert_eq!(end(r#"{"type":"ReadFile","FileContent":{"content":"1→eins\n","raw_output":"eins\n","total_lines":1}}"#), (s("eins\n"), false));
        assert_eq!(end(r#"{"type":"ReadFile","FileNotFound":"Error: x does not exist."}"#).0, "Error: x does not exist.");
        assert_eq!(end(r#"{"type":"ListDir","Content":{"content":"- /w/\n  - a.txt","absolute_root_path":"/w/."}}"#).0, "- /w/\n  - a.txt");
        assert_eq!(end(r#"{"type":"SearchReplace","EditsApplied":{"old_string":"a","new_string":"b","tool_output_for_prompt_concise":"The file a.txt has been updated."}}"#).0, "The file a.txt has been updated.");
        assert_eq!(end(r#"{"type":"SearchReplace","NoMatchesFound":{"message":"not found","file_path":"/w/a.txt"}}"#).0, "not found");
        assert_eq!(end(r#"{"type":"Todo","TodosUpdated":{"summary_for_prompt":"- [in_progress] 1: Lesen\n"}}"#).0, "- [in_progress] 1: Lesen\n");
        assert_eq!(end(r#"{"type":"SearchTool","result_count":1,"content":"{}"}"#).0, "{}");
        assert_eq!(end("kein json").0, "kein json");
        // Fehler vor dem Start: keine leere Sitzung melden, verständlicher Text
        let ev = p.line(r#"{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["Not signed in. To authenticate …"],"session_id":""}"#);
        assert!(!ev.iter().any(|e| matches!(e, Ev::Session(_))));
        assert!(ev.iter().any(|e| matches!(e, Ev::Result { error: true, text } if text.contains("nicht angemeldet"))));
    }

    #[test]
    fn paths_in_messages() {
        let dirs = vec!["/data/repo".to_string(), "C:\\w".to_string()];
        assert_eq!(short_paths("Error: /data/repo/src/a.rs does not exist.", &dirs), "Error: src/a.rs does not exist.");
        assert_eq!(short_paths("C:\\w\\a.txt fehlt, /data/repo2/b bleibt", &dirs), "a.txt fehlt, /data/repo2/b bleibt");
    }

    #[test]
    fn describe_tools() {
        let w = vec!["/w".to_string()];
        let (k, t, s, d) = describe("Edit", &json!({"file_path": "/w/src/main.rs", "old_string": "a", "new_string": "b"}), &w);
        assert_eq!((k.as_str(), t.as_str(), s.as_str()), ("edit", "src/main.rs", "Edit src/main.rs"));
        assert_eq!(d[0].after, "b");
        assert_eq!((d[0].adds, d[0].dels), (1, 1));
        let (_, _, _, d) = describe("Write", &json!({"file_path": "/w/a.txt", "content": "1\n2\n3\n"}), &w);
        assert_eq!((d[0].adds, d[0].dels), (3, 0));
        let (k, t, _, _) = describe("command_execution", &json!({"command": "bash -lc 'cargo test'"}), &w);
        assert_eq!((k.as_str(), t.as_str()), ("command", "cargo test"));
        let (k, t, _, _) = describe("mcp__nrzgit__create_repo", &json!({}), &w);
        assert_eq!((k.as_str(), t.as_str()), ("mcp", "nrzgit · create_repo"));
        let (k, t, _, _) = describe("mcp__lugit__create_pull_request", &json!({}), &w);
        assert_eq!((k.as_str(), t.as_str()), ("mcp", "lugit · create_pull_request"));
        let (k, t, _, _) = describe("lugit_whoami", &json!({}), &w);
        assert_eq!((k.as_str(), t.as_str()), ("mcp", "lugit · whoami"));
        // Grok
        let kind = |name: &str, input: Value| {
            let (k, t, _, _) = describe(name, &input, &w);
            (k, t)
        };
        assert_eq!(kind("read_file", json!({"target_file": "/w/a.rs"})), ("read".into(), "a.rs".into()));
        assert_eq!(kind("run_terminal_command", json!({"command": "ls -la"})), ("command".into(), "ls -la".into()));
        assert_eq!(kind("search_replace", json!({"file_path": "a.rs", "old_string": "a", "new_string": "b"})), ("edit".into(), "a.rs".into()));
        assert_eq!(kind("list_dir", json!({"target_directory": "/w"})), ("search".into(), ".".into()));
        assert_eq!(kind("todo_write", json!({"todos": [{"content": "x"}]})), ("todo".into(), "1".into()));
        assert_eq!(strip_ansi("\x1b[31mrot\x1b[0m"), "rot");
    }

    #[test]
    fn paths_relative_to_the_workdir() {
        assert_eq!(strip_dir("/w/src/a.rs", "/w").as_deref(), Some("src/a.rs"));
        assert_eq!(strip_dir("/w/src/a.rs", "/w/").as_deref(), Some("src/a.rs"));
        assert_eq!(strip_dir("/w", "/w").as_deref(), Some("."));
        assert_eq!(strip_dir("/work/a.rs", "/w"), None);
        assert_eq!(strip_dir("/x/a.rs", "/w"), None);
        assert_eq!(strip_dir("a.rs", ""), None);
        // Windows: `\` wie `/`, Laufwerk gross oder klein
        let w = r"C:\Users\lu\repo";
        assert_eq!(strip_dir(r"C:\Users\lu\repo\src\a.rs", w).as_deref(), Some(r"src\a.rs"));
        assert_eq!(strip_dir("c:/users/lu/repo/src/a.rs", w).as_deref(), Some("src/a.rs"));
        assert_eq!(strip_dir(r"C:\Users\lu\repo", w).as_deref(), Some("."));
        assert_eq!(strip_dir(r"C:\Users\lu\repository\a.rs", w), None);
        let (_, t, _, _) = describe("Read", &json!({"file_path": "C:/Users/lu/repo/src/main.rs"}), &[w.to_string()]);
        assert_eq!(t, "src/main.rs");
        // Unter Unix bleibt `\` ein gewöhnliches Zeichen
        assert_eq!(strip_dir(r"/w\a.rs", "/w"), None);
    }
}
