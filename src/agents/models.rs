//! Modelle der Agenten. Codex, Gemini, OpenCode, Kilo und Grok listen ihre Modelle selbst (lokal,
//! ohne kostenpflichtige Aufrufe) – so tauchen neue Modelle auf, sobald das CLI sie kennt, ohne
//! dass luCode ein Update braucht. Claude Code hat keinen solchen Befehl, dort gelten die
//! Vorschläge aus [`super::kinds`]; ebenso, wenn ein CLI fehlt oder nicht antwortet.
//!
//! Die Listen bleiben je Konto eine Weile gespeichert ([`KEEP`]), eine Installation leert sie.

use super::kinds::{spec, Spec};
use super::{accounts, runtime, tools};
use crate::AppState;
use lucode_shared::agents::{ModelList, ModelOption};
use lucode_shared::AgentKind;
use std::time::{Duration, Instant};

/// So lange gilt eine Liste, bevor das CLI wieder gefragt wird.
const KEEP: Duration = Duration::from_secs(30 * 60);

/// Befehl, mit dem ein CLI seine Modelle listet.
fn list_args(kind: AgentKind) -> Option<&'static [&'static str]> {
    match kind {
        AgentKind::Codex => Some(&["debug", "models"]),
        AgentKind::Gemini => Some(&["models", "--output-format", "json"]),
        AgentKind::Opencode | AgentKind::Kilo | AgentKind::Grok => Some(&["models"]),
        AgentKind::Claude => None,
    }
}

/// Modell für den Aufruf: Die Modelle des früheren Grok-CLIs kennt das offizielle nicht und bricht
/// damit ab. Sie können noch aus einer Auswahl im Browser oder einer KI-Kette kommen (Threads,
/// Konten und Bots stellt `1004_grok_models.sql` um) – dann gilt die Vorgabe des CLIs.
pub fn current(kind: AgentKind, model: &str) -> &str {
    const OLD_GROK: [&str; 3] = ["grok-code-fast-1", "grok-4-1-fast-reasoning", "grok-4-latest"];
    if kind == AgentKind::Grok && OLD_GROK.contains(&model) {
        return "";
    }
    model
}

/// Modelle einer Agent-Art für ein Konto; `refresh` fragt das CLI in jedem Fall neu.
pub async fn list(state: &AppState, kind: AgentKind, acc: Option<&accounts::AccountRow>, refresh: bool) -> ModelList {
    let s = spec(kind);
    let builtin = || ModelList { models: s.builtin_models(), source: "builtin".into() };
    let Some(args) = list_args(kind) else { return builtin() };
    let Some((bin, _)) = tools::find_agent(state, kind) else { return builtin() };
    let rt = runtime::get(state);
    let key = (kind.key(), acc.map(|a| a.id).unwrap_or(0));
    if !refresh {
        if let Some((at, l)) = rt.models.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
            if at.elapsed() < KEEP {
                return l.clone();
            }
        }
    }
    let mut cmd = crate::platform::command(&bin);
    cmd.args(args).stdin(std::process::Stdio::null()).kill_on_drop(true);
    super::env::apply_base(&mut cmd, state);
    if let Some(acc) = acc {
        // Eigener Ordner statt des Arbeitsordners von luCode: Projektdateien sollen nichts ändern
        if let Ok(home) = accounts::ensure_home(state, acc.id).await {
            cmd.current_dir(home);
        }
        for (k, v) in accounts::env_for(state, acc) {
            cmd.env(k, v);
        }
    }
    let text = match tokio::time::timeout(Duration::from_secs(40), cmd.output()).await {
        Ok(Ok(o)) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => return builtin(),
    };
    let models = parse(s, &text);
    if models.is_empty() {
        return builtin();
    }
    let l = ModelList { models, source: "cli".into() };
    rt.models.lock().unwrap_or_else(|e| e.into_inner()).insert(key, (Instant::now(), l.clone()));
    l
}

/// Ausgabe des CLIs in Modelle übersetzen (leer = nicht verstanden).
fn parse(s: &Spec, text: &str) -> Vec<ModelOption> {
    match s.kind {
        AgentKind::Codex => codex(s, text),
        AgentKind::Gemini => gemini(s, text),
        AgentKind::Grok => grok(text),
        AgentKind::Opencode | AgentKind::Kilo => providers(s, text),
        AgentKind::Claude => Vec::new(),
    }
}

fn option(id: &str, label: String) -> ModelOption {
    ModelOption { id: id.to_string(), label, efforts: Vec::new() }
}

/// `codex debug models` → sichtbare Modelle nach Priorität, mit ihren Denk-Stufen.
fn codex(s: &Spec, text: &str) -> Vec<ModelOption> {
    // Vor dem JSON können Warnungen stehen
    let Some(v) = text.find('{').and_then(|i| serde_json::from_str::<serde_json::Value>(&text[i..]).ok()) else { return Vec::new() };
    let mut list: Vec<(i64, ModelOption)> = v["models"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|m| m["visibility"].as_str() != Some("hide"))
                .filter_map(|m| {
                    let id = m["slug"].as_str()?;
                    let known: Vec<&str> =
                        m["supported_reasoning_levels"].as_array().map(|l| l.iter().filter_map(|x| x["effort"].as_str()).collect()).unwrap_or_default();
                    Some((
                        m["priority"].as_i64().unwrap_or(99),
                        ModelOption {
                            id: id.to_string(),
                            label: codex_label(m["display_name"].as_str().unwrap_or(id)),
                            // Nur Stufen, die luCode kennt („persistent“ passt nicht zu einzelnen Läufen)
                            efforts: s.efforts.iter().filter(|e| known.contains(e)).map(|e| e.to_string()).collect(),
                        },
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    list.sort_by_key(|(p, _)| *p);
    list.into_iter().map(|(_, m)| m).collect()
}

/// „GPT-6.2-Sol“ → „GPT-6.2 Sol“ (Codex schreibt die Namen mal so, mal so).
fn codex_label(name: &str) -> String {
    match name.strip_prefix("GPT-").and_then(|r| r.split_once('-')) {
        Some((version, rest)) => format!("GPT-{version} {}", rest.replace('-', " ")),
        None => name.to_string(),
    }
}

/// `gemini models --output-format json` → Kurznamen von luCode („Pro“, „Flash“ …), dann die
/// Modelle, die das Konto hat.
fn gemini(s: &Spec, text: &str) -> Vec<ModelOption> {
    let list = text.find('[').and_then(|i| serde_json::from_str::<Vec<serde_json::Value>>(&text[i..]).ok()).unwrap_or_default();
    let ids: Vec<&str> = list.iter().filter_map(|m| m["id"].as_str().or(m["modelId"].as_str())).filter(|id| !id.is_empty()).collect();
    if ids.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<ModelOption> = s.builtin_models().into_iter().filter(|m| !m.id.starts_with("gemini-")).collect();
    for id in ids {
        if !out.iter().any(|m| m.id == id) {
            out.push(option(id, pretty(id)));
        }
    }
    out
}

/// `grok models` → Zeilen „  * grok-4.6 (default)“ und „  - grok-4.5“.
fn grok(text: &str) -> Vec<ModelOption> {
    text.lines()
        .filter_map(|l| l.trim().strip_prefix("* ").or_else(|| l.trim().strip_prefix("- ")))
        .filter_map(|l| l.split_whitespace().next())
        .map(|id| option(id, pretty(id)))
        .collect()
}

/// `opencode models` / `kilo models` → eine ID „anbieter/modell“ je Zeile. Die Vorschläge von
/// luCode, die es für das Konto gibt, stehen oben.
fn providers(s: &Spec, text: &str) -> Vec<ModelOption> {
    let ids: Vec<&str> = text.lines().map(str::trim).filter(|l| l.contains('/') && !l.contains(char::is_whitespace)).take(3000).collect();
    let mut out: Vec<ModelOption> = s.builtin_models().into_iter().filter(|m| ids.contains(&m.id.as_str())).collect();
    let known: std::collections::HashSet<String> = out.iter().map(|m| m.id.clone()).collect();
    out.extend(ids.into_iter().filter(|id| !known.contains(*id)).map(|id| option(id, id.to_string())));
    out
}

/// „gemini-3.5-flash-lite“ → „Gemini 3.5 Flash Lite“, „grok-4.6“ → „Grok 4.6“.
fn pretty(id: &str) -> String {
    id.split('-')
        .filter(|w| !w.is_empty())
        .map(|w| match w {
            "preview" => "(Preview)".to_string(),
            _ => {
                let mut c = w.chars();
                c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Denk-Stufe für einen Lauf mit Codex: „max“ und „ultra“ kennen nicht alle Modelle – dann die
/// höchste, die das gewählte Modell hat. Ohne Liste vom CLI „xhigh“ (haben alle aktuellen).
pub async fn codex_effort(state: &AppState, acc: &accounts::AccountRow, model: &str, effort: &'static str) -> &'static str {
    if !matches!(effort, "max" | "ultra") {
        return effort;
    }
    let l = list(state, AgentKind::Codex, Some(acc), false).await;
    if l.source != "cli" {
        return "xhigh";
    }
    // Ohne Modell nimmt Codex das erste der Liste
    let m = if model.is_empty() { l.models.first() } else { l.models.iter().find(|m| m.id == model) };
    m.and_then(|m| highest(spec(AgentKind::Codex).efforts, &m.efforts, effort)).unwrap_or("xhigh")
}

/// Höchste Stufe aus `supported`, die nicht über `wanted` liegt (`order` = von niedrig nach hoch).
fn highest(order: &[&'static str], supported: &[String], wanted: &str) -> Option<&'static str> {
    let end = order.iter().position(|e| *e == wanted)?;
    order[..=end].iter().rev().find(|e| supported.iter().any(|s| s == **e)).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(m: &[ModelOption]) -> Vec<&str> {
        m.iter().map(|m| m.id.as_str()).collect()
    }

    #[test]
    fn codex_models_with_their_efforts() {
        let text = r#"WARNING: proceeding
{"models":[
 {"slug":"b","display_name":"GPT-6.2-Sol","visibility":"list","priority":2,"supported_reasoning_levels":[{"effort":"low"},{"effort":"max"},{"effort":"persistent"}]},
 {"slug":"a","display_name":"GPT-6.1 Terra","visibility":"list","priority":1},
 {"slug":"x","visibility":"hide","priority":0}]}"#;
        let m = codex(spec(AgentKind::Codex), text);
        assert_eq!(ids(&m), ["a", "b"]);
        assert_eq!((m[0].label.as_str(), m[1].label.as_str()), ("GPT-6.1 Terra", "GPT-6.2 Sol"));
        assert!(m[0].efforts.is_empty());
        assert_eq!(m[1].efforts, ["low", "max"]);
        assert!(codex(spec(AgentKind::Codex), "kein json").is_empty());
    }

    #[test]
    fn effort_never_above_what_the_model_knows() {
        let order = spec(AgentKind::Codex).efforts;
        let some = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(highest(order, &some(&["low", "medium", "high", "xhigh"]), "ultra"), Some("xhigh"));
        assert_eq!(highest(order, &some(&["low", "high", "xhigh", "max"]), "ultra"), Some("max"));
        assert_eq!(highest(order, &some(&["low", "high", "xhigh", "max", "ultra"]), "max"), Some("max"));
        assert_eq!(highest(order, &[], "max"), None);
    }

    #[test]
    fn gemini_grok_and_providers() {
        let g = gemini(spec(AgentKind::Gemini), r#"[{"modelId":"auto","id":"auto"},{"id":"gemini-3.5-flash"},{"id":"gemini-3.1-pro-preview"}]"#);
        assert_eq!(ids(&g), ["auto", "pro", "flash", "flash-lite", "gemini-3.5-flash", "gemini-3.1-pro-preview"]);
        assert_eq!((g[4].label.as_str(), g[5].label.as_str()), ("Gemini 3.5 Flash", "Gemini 3.1 Pro (Preview)"));
        assert!(gemini(spec(AgentKind::Gemini), "[]").is_empty());

        let x = grok("You are not authenticated.\n\nDefault model: grok-4.6\n\nAvailable models:\n  * grok-4.6 (default)\n  - grok-4.5\n");
        assert_eq!(ids(&x), ["grok-4.6", "grok-4.5"]);
        assert_eq!(x[0].label, "Grok 4.6");

        // Mehr als 400 Modelle (Kilo) kommen alle an, bekannte stehen oben
        let mut text: String = (0..609).map(|i| format!("kilo/a/m{i}\n")).collect();
        text.push_str("kilo/~anthropic/claude-opus-latest\nHinweis: mit Leerzeichen / kein Modell\n");
        let k = providers(spec(AgentKind::Kilo), &text);
        assert_eq!(k.len(), 610);
        assert_eq!(k[0].label, "Claude Opus (Kilo)");
    }
}
