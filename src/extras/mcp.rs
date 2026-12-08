//! Eigene MCP-Server des Benutzers (Einstellungen → MCP-Server): Man fügt die
//! `mcpServers`-Konfiguration ein, wie man sie für Claude Desktop oder Cursor schreibt, und jeder
//! Lauf – Agenten, Subagenten und Bots – bekommt diese Server zusätzlich zu lucode und den
//! Git-Plattformen (`agents::runs` übersetzt sie in das Format des jeweiligen CLIs).
//!
//! * `GET/PUT /mcp-servers` – `McpServers { json }` (gespeichert in `users.mcp_servers`)
//! * `GET /mcp-servers/luma` – `LumaStatus`: ist Luma eingetragen, läuft es auf diesem Rechner?

use crate::auth::CurrentUser;
use crate::db::now;
use crate::error::{AppError, AppResult};
use crate::AppState;
use lucode_shared::extras::{LumaStatus, McpServers, LUMA_PORT, LUMA_REPO, MAX_MCP_CONFIG};
use rocket::serde::json::Json;
use rocket::{get, put, State};
use serde_json::{Map, Value};
use std::time::Duration;

/// Namen, die luCode selbst vergibt.
const RESERVED: &[&str] = &["lucode", "nrzgit", "lugit", "github"];

/// Ein eigener MCP-Server.
#[derive(Debug, Clone, PartialEq)]
pub struct ExtraMcp {
    pub name: String,
    pub server: ExtraKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ExtraKind {
    /// Programm, das über stdin/stdout spricht (`command`, `args`, `env`)
    Stdio { command: String, args: Vec<String>, env: Vec<(String, String)> },
    /// Server über HTTP (`url`, `headers`)
    Http { url: String, headers: Vec<(String, String)> },
}

fn strings(v: Option<&Value>, what: &str, name: &str) -> Result<Vec<String>, String> {
    match v {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(a)) => a
            .iter()
            .map(|x| match x {
                Value::String(s) => Ok(s.clone()),
                Value::Number(n) => Ok(n.to_string()),
                Value::Bool(b) => Ok(b.to_string()),
                _ => Err(format!("„{name}“: Jeder Eintrag in „{what}“ muss Text sein.")),
            })
            .collect(),
        _ => Err(format!("„{name}“: „{what}“ muss eine Liste sein.")),
    }
}

fn pairs(v: Option<&Value>, what: &str, name: &str) -> Result<Vec<(String, String)>, String> {
    match v {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Object(o)) => o
            .iter()
            .map(|(k, x)| match x {
                Value::String(s) => Ok((k.clone(), s.clone())),
                Value::Number(n) => Ok((k.clone(), n.to_string())),
                Value::Bool(b) => Ok((k.clone(), b.to_string())),
                _ => Err(format!("„{name}“: „{what}.{k}“ muss Text sein.")),
            })
            .collect(),
        _ => Err(format!("„{name}“: „{what}“ muss ein Objekt sein.")),
    }
}

/// Konfiguration lesen: `{"mcpServers": {…}}` oder gleich `{"<name>": {…}}`. Gibt die Server und
/// die aufgeräumte Konfiguration (eingerückt, immer mit `mcpServers`) zurück. Leer = keine.
pub fn parse(text: &str) -> Result<(Vec<ExtraMcp>, String), String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok((Vec::new(), String::new()));
    }
    if text.chars().count() > MAX_MCP_CONFIG {
        return Err(format!("Die Konfiguration ist zu lang (höchstens {MAX_MCP_CONFIG} Zeichen)."));
    }
    let v: Value = serde_json::from_str(text).map_err(|e| format!("Kein gültiges JSON: {e}"))?;
    let Value::Object(mut root) = v else { return Err("Erwartet wird ein JSON-Objekt mit „mcpServers“.".into()) };
    let servers: Map<String, Value> = match root.remove("mcpServers") {
        Some(Value::Object(m)) => m,
        Some(_) => return Err("„mcpServers“ muss ein Objekt sein.".into()),
        // Nur die Server ohne Hülle eingefügt
        None => root,
    };
    let mut out = Vec::new();
    for (name, entry) in &servers {
        let ok_name = !name.is_empty() && name.len() <= 40 && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if !ok_name {
            return Err(format!("„{name}“: Namen nur aus Buchstaben, Ziffern, - und _ (höchstens 40 Zeichen)."));
        }
        if RESERVED.contains(&name.to_ascii_lowercase().as_str()) {
            return Err(format!("„{name}“ vergibt luCode selbst – bitte einen anderen Namen wählen."));
        }
        let Value::Object(e) = entry else { return Err(format!("„{name}“ muss ein Objekt sein.")) };
        if e.get("disabled").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let url = ["url", "httpUrl", "serverUrl"].iter().find_map(|k| e.get(*k).and_then(Value::as_str)).map(str::trim);
        let server = match (e.get("command").and_then(Value::as_str).map(str::trim), url) {
            (Some(command), _) if !command.is_empty() => ExtraKind::Stdio {
                command: command.to_string(),
                args: strings(e.get("args"), "args", name)?,
                env: pairs(e.get("env"), "env", name)?,
            },
            (_, Some(url)) if url.starts_with("http://") || url.starts_with("https://") => {
                ExtraKind::Http { url: url.to_string(), headers: pairs(e.get("headers"), "headers", name)? }
            }
            (_, Some(_)) => return Err(format!("„{name}“: Die Adresse muss mit http:// oder https:// beginnen.")),
            _ => return Err(format!("„{name}“ braucht „command“ (Programm) oder „url“ (HTTP).")),
        };
        out.push(ExtraMcp { name: name.clone(), server });
    }
    let pretty = serde_json::to_string_pretty(&serde_json::json!({ "mcpServers": servers })).unwrap_or_default();
    Ok((out, pretty))
}

/// Eigene MCP-Server des Benutzers für einen Lauf (eine kaputte Konfiguration zählt als keine).
pub async fn servers(state: &AppState, user_id: i64) -> Vec<ExtraMcp> {
    let text: String =
        sqlx::query_scalar("SELECT mcp_servers FROM users WHERE id = ?").bind(user_id).fetch_optional(&state.db).await.ok().flatten().unwrap_or_default();
    match parse(&text) {
        Ok((s, _)) => s,
        Err(e) => {
            tracing::warn!("Eigene MCP-Server übergangen: {e}");
            Vec::new()
        }
    }
}

fn reply(json: String, servers: &[ExtraMcp]) -> McpServers {
    McpServers { json, names: servers.iter().map(|s| s.name.clone()).collect() }
}

/// `GET /mcp-servers`
#[get("/mcp-servers")]
pub async fn get_mcp_servers(state: &State<AppState>, user: CurrentUser) -> AppResult<Json<McpServers>> {
    let text: String = sqlx::query_scalar("SELECT mcp_servers FROM users WHERE id = ?").bind(user.id()).fetch_one(&state.db).await?;
    let servers = parse(&text).map(|(s, _)| s).unwrap_or_default();
    Ok(Json(reply(text, &servers)))
}

/// `PUT /mcp-servers` – prüft die Konfiguration und speichert sie aufgeräumt.
#[put("/mcp-servers", data = "<body>")]
pub async fn put_mcp_servers(state: &State<AppState>, user: CurrentUser, body: Json<McpServers>) -> AppResult<Json<McpServers>> {
    let (servers, json) = parse(&body.json).map_err(AppError::BadRequest)?;
    sqlx::query("UPDATE users SET mcp_servers = ?, updated_at = ? WHERE id = ?").bind(&json).bind(now()).bind(user.id()).execute(&state.db).await?;
    Ok(Json(reply(json, &servers)))
}

/// `GET /mcp-servers/luma` – Luma eingetragen? Läuft es auf dem Rechner von luCode?
#[get("/mcp-servers/luma")]
pub async fn luma_status(state: &State<AppState>, user: CurrentUser) -> AppResult<Json<LumaStatus>> {
    let text: String = sqlx::query_scalar("SELECT mcp_servers FROM users WHERE id = ?").bind(user.id()).fetch_one(&state.db).await?;
    let configured = parse(&text).map(|(s, _)| s.iter().any(|s| s.name.eq_ignore_ascii_case("luma"))).unwrap_or(false);
    let running = matches!(
        tokio::time::timeout(Duration::from_millis(800), tokio::net::TcpStream::connect(("127.0.0.1", LUMA_PORT))).await,
        Ok(Ok(_))
    );
    Ok(Json(LumaStatus { configured, running, repo: LUMA_REPO.to_string() }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_luma_config() {
        let (s, pretty) = parse(
            r#"{"mcpServers":{"luma":{"command":"npx","args":["-y","mcp-remote","http://127.0.0.1:47821/mcp","--allow-http","--header","Authorization:${LUMA_AUTH}"],"env":{"LUMA_AUTH":"Bearer x"}}}}"#,
        )
        .unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].name, "luma");
        match &s[0].server {
            ExtraKind::Stdio { command, args, env } => {
                assert_eq!(command, "npx");
                assert_eq!(args.len(), 6);
                assert_eq!(env, &vec![("LUMA_AUTH".to_string(), "Bearer x".to_string())]);
            }
            other => panic!("{other:?}"),
        }
        assert!(pretty.contains("\"mcpServers\""));
    }

    #[test]
    fn accepts_bare_servers_and_http() {
        let (s, pretty) = parse(r#"{"docs":{"type":"http","url":"https://example.com/mcp","headers":{"X-Key":"k"}},"off":{"command":"x","disabled":true}}"#).unwrap();
        assert_eq!(s, vec![ExtraMcp { name: "docs".into(), server: ExtraKind::Http { url: "https://example.com/mcp".into(), headers: vec![("X-Key".into(), "k".into())] } }]);
        // Ausgeschaltete bleiben in der Konfiguration stehen
        assert!(pretty.contains("\"off\""));
    }

    #[test]
    fn rejects_bad_configs() {
        assert!(parse("").unwrap().0.is_empty());
        assert!(parse("[1]").is_err());
        assert!(parse("{nope").is_err());
        assert!(parse(r#"{"mcpServers":{"lucode":{"command":"x"}}}"#).is_err());
        assert!(parse(r#"{"mcpServers":{"a b":{"command":"x"}}}"#).is_err());
        assert!(parse(r#"{"mcpServers":{"a":{}}}"#).is_err());
        assert!(parse(r#"{"mcpServers":{"a":{"url":"file:///etc"}}}"#).is_err());
        assert!(parse(r#"{"mcpServers":{"a":{"command":"x","args":"y"}}}"#).is_err());
    }
}
