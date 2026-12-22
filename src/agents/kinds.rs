//! Agent-Arten: Programm, npm-Paket, Modelle, Denk-Stufen, Anmeldearten und Anmeldebefehl je
//! CLI. `GET /agents` liefert das mit Installations- und Kontostatus, `GET /agents/<kind>/models`
//! die Modelle (wenn möglich vom CLI selbst gelistet, siehe [`super::models`]).

use super::{accounts, models, tools};
use crate::auth::CurrentUser;
use crate::error::{AppError, AppResult};
use crate::AppState;
use lucode_shared::agents::{AgentInfo, AuthKindInfo, ModelList, ModelOption};
use lucode_shared::AgentKind;
use rocket::serde::json::Json;
use rocket::{get, routes, Route, State};

pub fn routes() -> Vec<Route> {
    routes![list, list_models]
}

/// Anmeldeart einer Agent-Art.
pub struct AuthSpec {
    pub key: &'static str,
    pub label: &'static str,
    pub env_vars: &'static [&'static str],
    pub hint: &'static str,
}

/// Beschreibung eines CLIs.
pub struct Spec {
    pub kind: AgentKind,
    /// Programmname(n) – der erste ist der übliche
    pub programs: &'static [&'static str],
    pub package: &'static str,
    pub models: &'static [(&'static str, &'static str)],
    pub efforts: &'static [&'static str],
    pub auth: &'static [AuthSpec],
    pub login_command: &'static str,
    pub login_help: &'static str,
    pub supports_resume: bool,
}

const PROVIDER_KEYS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "OPENROUTER_API_KEY",
    "GOOGLE_GENERATIVE_AI_API_KEY",
    "XAI_API_KEY",
    "DEEPSEEK_API_KEY",
    "GROQ_API_KEY",
    "MISTRAL_API_KEY",
];

pub static SPECS: [Spec; 6] = [
    Spec {
        kind: AgentKind::Claude,
        programs: &["claude"],
        package: "@anthropic-ai/claude-code",
        models: &[
            ("claude-opus-5-6", "Opus 5.6"),
            ("claude-fable-5-2", "Fable 5.2"),
            ("claude-sonnet-5-6", "Sonnet 5.6"),
            ("claude-haiku-5-5", "Haiku 5.5"),
            ("claude-opus-5-5", "Opus 5.5"),
            ("claude-sonnet-5-5", "Sonnet 5.5"),
            // Kurznamen des CLIs: immer das jeweils neueste Modell der Reihe
            ("opus", "Opus (neuestes)"),
            ("fable", "Fable (neuestes)"),
            ("sonnet", "Sonnet (neuestes)"),
            ("haiku", "Haiku (neuestes)"),
        ],
        // Claude Code kennt zwischen „high“ und „max“ noch „xhigh“ (Extra hoch)
        efforts: &["low", "medium", "high", "xhigh", "max"],
        auth: &[
            AuthSpec {
                key: "login",
                label: "Claude-Abo (Anmeldung im CLI)",
                env_vars: &[],
                hint: "Pro/Max/Team-Abo: Anmeldung im Terminal mit „claude auth login“.",
            },
            AuthSpec {
                key: "oauth_token",
                label: "OAuth-Token (claude setup-token)",
                env_vars: &["CLAUDE_CODE_OAUTH_TOKEN"],
                hint: "Langlebiges Token eines Claude-Abos, erzeugt mit „claude setup-token“.",
            },
            AuthSpec {
                key: "api_key",
                label: "API-Schlüssel (Anthropic Console)",
                env_vars: &["ANTHROPIC_API_KEY"],
                hint: "Abrechnung nach Verbrauch über die Anthropic Console.",
            },
        ],
        login_command: "claude auth login",
        login_help: "Öffne den angezeigten Link, melde dich mit deinem Claude-Konto an und füge den Code danach unten ins Feld „Code aus dem Browser“ ein. Claude Code zeigt den Code im Terminal nicht an.",
        supports_resume: true,
    },
    Spec {
        kind: AgentKind::Codex,
        programs: &["codex"],
        package: "@openai/codex",
        models: &[
            ("gpt-6.3-astra", "GPT-6.3 Astra"),
            ("gpt-6.2-sol", "GPT-6.2 Sol"),
            ("gpt-6.2-astra", "GPT-6.2 Astra"),
            ("gpt-6.1-terra", "GPT-6.1 Terra"),
            ("gpt-6.1-sol", "GPT-6.1 Sol"),
            ("gpt-6-luna", "GPT-6 Luna"),
            ("gpt-5.6-sol", "GPT-5.6 Sol"),
            ("gpt-5.5", "GPT-5.5"),
        ],
        // „max“ und „ultra“ hat nicht jedes Modell: Auswahl und Lauf richten sich nach der Liste
        // des CLIs (`models::codex_effort`)
        efforts: &["low", "medium", "high", "xhigh", "max", "ultra"],
        auth: &[
            AuthSpec {
                key: "login",
                label: "ChatGPT-Abo (Anmeldung im CLI)",
                env_vars: &[],
                hint: "Plus/Pro/Team: Anmeldung mit Geräte-Code („codex login --device-auth“).",
            },
            AuthSpec {
                key: "api_key",
                label: "API-Schlüssel (OpenAI)",
                env_vars: &["OPENAI_API_KEY"],
                hint: "Abrechnung nach Verbrauch über die OpenAI-Plattform.",
            },
        ],
        login_command: "codex login --device-auth",
        login_help: "Öffne den angezeigten Link, melde dich bei ChatGPT an und gib den angezeigten Geräte-Code ein. Das Terminal meldet danach die erfolgreiche Anmeldung.",
        supports_resume: true,
    },
    Spec {
        kind: AgentKind::Gemini,
        programs: &["gemini"],
        package: "@google/gemini-cli",
        models: &[
            ("auto", "Auto"),
            ("pro", "Pro"),
            ("flash", "Flash"),
            ("flash-lite", "Flash Lite"),
            // Namen, wie sie die Gemini-CLI 0.74 kennt; „Pro“, „Flash“ und „Flash Lite“ oben wählt
            // die CLI selbst passend zum Konto (auch neuere Stufen, sobald das Konto sie hat)
            ("gemini-3.1-pro-preview", "Gemini 3.1 Pro (Preview)"),
            ("gemini-3.5-flash", "Gemini 3.5 Flash"),
            ("gemini-3.1-flash-lite", "Gemini 3.1 Flash Lite"),
            ("gemini-2.5-pro", "Gemini 2.5 Pro"),
        ],
        efforts: &[],
        auth: &[
            AuthSpec {
                key: "login",
                label: "Google-Konto (Anmeldung im CLI)",
                env_vars: &[],
                hint: "Gemini Code Assist / Google AI Pro: Anmeldung mit Google im Terminal.",
            },
            AuthSpec {
                key: "api_key",
                label: "API-Schlüssel (Google AI Studio)",
                env_vars: &["GEMINI_API_KEY"],
                hint: "Schlüssel aus Google AI Studio.",
            },
        ],
        login_command: "gemini",
        login_help: "Wähle „Login with Google“ (Eingabetaste), öffne den angezeigten Link, melde dich mit deinem Google-Konto an und füge den Code, den Google danach zeigt, hier im Terminal ein. Danach mit „/quit“ beenden.",
        supports_resume: true,
    },
    Spec {
        kind: AgentKind::Opencode,
        programs: &["opencode"],
        package: "opencode-ai",
        models: &[
            ("opencode/big-pickle", "Big Pickle (OpenCode Zen)"),
            ("anthropic/claude-opus-5-6", "Claude Opus 5.6"),
            ("anthropic/claude-sonnet-5-6", "Claude Sonnet 5.6"),
            ("openai/gpt-6.3-astra", "GPT-6.3 Astra"),
            ("openai/gpt-6.2-sol", "GPT-6.2 Sol"),
            ("google/gemini-3.8-flash", "Gemini 3.8 Flash"),
            ("xai/grok-4.7", "Grok 4.7"),
        ],
        efforts: &["low", "medium", "high", "xhigh", "max"],
        auth: &[
            AuthSpec {
                key: "login",
                label: "Anbieter im CLI anmelden",
                env_vars: &[],
                hint: "„opencode auth login“: Anbieter wählen (z. B. Claude-Abo, ChatGPT, OpenCode Zen) und anmelden.",
            },
            AuthSpec {
                key: "api_key",
                label: "API-Schlüssel eines Anbieters",
                env_vars: PROVIDER_KEYS,
                hint: "Schlüssel eines Anbieters als Umgebungsvariable; das Modell dann als „anbieter/modell“ wählen.",
            },
        ],
        login_command: "opencode auth login",
        login_help: "Wähle mit den Pfeiltasten einen Anbieter und folge den Anweisungen (Link öffnen bzw. Schlüssel einfügen).",
        supports_resume: true,
    },
    Spec {
        kind: AgentKind::Kilo,
        programs: &["kilo", "kilocode"],
        package: "@kilocode/cli",
        models: &[
            ("kilo/~anthropic/claude-opus-latest", "Claude Opus (Kilo)"),
            ("kilo/~anthropic/claude-fable-latest", "Claude Fable (Kilo)"),
            ("kilo/~anthropic/claude-sonnet-latest", "Claude Sonnet (Kilo)"),
            ("kilo/~anthropic/claude-haiku-latest", "Claude Haiku (Kilo)"),
            ("kilo/~openai/gpt-astra-latest", "GPT Astra (Kilo)"),
            ("kilo/~openai/gpt-sol-latest", "GPT Sol (Kilo)"),
            ("kilo/~google/gemini-pro-latest", "Gemini Pro (Kilo)"),
            ("kilo/~google/gemini-flash-latest", "Gemini Flash (Kilo)"),
            ("kilo/~x-ai/grok-latest", "Grok (Kilo)"),
            ("kilo/~moonshotai/kimi-latest", "Kimi (Kilo)"),
            ("kilo/~z-ai/glm-latest", "GLM (Kilo)"),
            ("kilo/~deepseek/deepseek-pro-latest", "DeepSeek Pro (Kilo)"),
        ],
        efforts: &["low", "medium", "high", "xhigh", "max"],
        auth: &[
            AuthSpec {
                key: "login",
                label: "Kilo-Konto oder Anbieter im CLI anmelden",
                env_vars: &[],
                hint: "„kilo auth login“: Kilo Gateway oder einen anderen Anbieter anmelden.",
            },
            AuthSpec {
                key: "api_key",
                label: "API-Schlüssel eines Anbieters",
                env_vars: PROVIDER_KEYS,
                hint: "Schlüssel eines Anbieters als Umgebungsvariable; das Modell dann als „anbieter/modell“ wählen.",
            },
        ],
        login_command: "kilo auth login",
        login_help: "Wähle mit den Pfeiltasten einen Anbieter (z. B. Kilo Gateway) und folge den Anweisungen.",
        supports_resume: true,
    },
    Spec {
        kind: AgentKind::Grok,
        programs: &["grok"],
        // Das offizielle CLI von xAI (bis luCode 1.1.5: `@vibe-kit/grok-cli`, siehe `tools::GROK_OLD`)
        package: "@xai-official/grok",
        models: &[("grok-4.6", "Grok 4.6"), ("grok-4.5", "Grok 4.5")],
        // Je Modell verschieden; das CLI übergeht eine Stufe, die ein Modell nicht hat
        efforts: &["low", "medium", "high", "xhigh"],
        auth: &[
            AuthSpec {
                key: "login",
                label: "Grok-Konto (Anmeldung im CLI)",
                env_vars: &[],
                hint: "SuperGrok oder X Premium: Anmeldung mit Geräte-Code („grok login --device-auth“).",
            },
            AuthSpec {
                key: "api_key",
                label: "API-Schlüssel (xAI)",
                env_vars: &["XAI_API_KEY"],
                hint: "Schlüssel aus der xAI-Konsole (console.x.ai), Abrechnung nach Verbrauch.",
            },
        ],
        login_command: "grok login --device-auth",
        login_help: "Öffne den angezeigten Link, melde dich mit deinem Grok-Konto an und bestätige den angezeigten Geräte-Code. Das Terminal meldet danach die erfolgreiche Anmeldung.",
        supports_resume: true,
    },
];

pub fn spec(kind: AgentKind) -> &'static Spec {
    SPECS.iter().find(|s| s.kind == kind).unwrap_or(&SPECS[0])
}

impl Spec {
    pub fn auth(&self, key: &str) -> Option<&AuthSpec> {
        self.auth.iter().find(|a| a.key == key)
    }

    pub fn model_label(&self, id: &str) -> String {
        self.models.iter().find(|(m, _)| *m == id).map(|(_, l)| l.to_string()).unwrap_or_else(|| id.to_string())
    }

    /// Stufe passend für das CLI (leer = Vorgabe des CLIs).
    pub fn effort(&self, effort: &str) -> Option<&'static str> {
        self.efforts.iter().find(|e| **e == effort).copied()
    }

    pub fn auth_infos(&self) -> Vec<AuthKindInfo> {
        self.auth
            .iter()
            .map(|a| AuthKindInfo {
                key: a.key.into(),
                label: a.label.into(),
                env_vars: a.env_vars.iter().map(|s| s.to_string()).collect(),
                hint: a.hint.into(),
            })
            .collect()
    }

    pub fn builtin_models(&self) -> Vec<ModelOption> {
        self.models.iter().map(|(id, label)| ModelOption { id: id.to_string(), label: label.to_string(), efforts: Vec::new() }).collect()
    }
}

/// `GET /agents` – alle Agent-Arten mit Programm, Version und den Konten des Benutzers.
#[get("/agents")]
async fn list(state: &State<AppState>, user: CurrentUser) -> AppResult<Json<Vec<AgentInfo>>> {
    let all = accounts::list_for(state, user.id()).await?;
    // Alle Programme gleichzeitig nach ihrer Version fragen (nacheinander dauert der erste Aufruf
    // nach dem Start mehrere Sekunden)
    let found = futures::future::join_all(SPECS.iter().map(|s| async move {
        let bin = tools::find_agent(state, s.kind);
        let version = match &bin {
            Some((p, _)) => tools::version_of(state, p).await,
            None => String::new(),
        };
        (s, bin, version)
    }))
    .await;
    let mut out = Vec::new();
    for (s, bin, version) in found {
        out.push(AgentInfo {
            kind: s.kind,
            name: s.kind.name().into(),
            program: s.programs[0].into(),
            npm_package: s.package.into(),
            installed: bin.is_some(),
            version,
            bin_path: bin.map(|(p, _)| p.to_string_lossy().into_owned()).unwrap_or_default(),
            models: s.builtin_models(),
            efforts: s.efforts.iter().map(|e| e.to_string()).collect(),
            auth_kinds: s.auth_infos(),
            login_command: s.login_command.into(),
            login_help: s.login_help.into(),
            supports_resume: s.supports_resume,
            accounts: all.iter().filter(|a| a.kind == s.kind).cloned().collect(),
        });
    }
    Ok(Json(out))
}

/// `GET /agents/<kind>/models?account=&refresh=` – Modelle, wenn möglich vom CLI selbst gelistet,
/// sonst die Vorschläge von luCode. `refresh=true` fragt das CLI neu.
#[get("/agents/<kind>/models?<account>&<refresh>")]
async fn list_models(state: &State<AppState>, user: CurrentUser, kind: &str, account: Option<i64>, refresh: Option<bool>) -> AppResult<Json<ModelList>> {
    let kind = AgentKind::parse(kind).ok_or(AppError::NotFound)?;
    let acc = match account {
        Some(id) => Some(accounts::get_row(state, user.id(), id).await?),
        None => accounts::default_for(state, user.id(), kind).await?,
    };
    Ok(Json(models::list(state, kind, acc.as_ref(), refresh == Some(true)).await))
}
