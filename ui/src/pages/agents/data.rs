//! Gemeinsame Daten und Helfer des Bereichs: Agent-Arten mit Konten (einmal geladen, nach
//! Änderungen neu), Skills, Auswahl Agent/Konto/Modell/Stufe, Beschriftungen und Zeitangaben.

use crate::api;
use crate::i18n::{tr, trf};
use dioxus::prelude::*;
use lucode_shared::agents::{AgentInfo, ModelList, ModelOption, Skill};
use lucode_shared::{AgentKind, ThreadSummary};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// Agent-Arten mit Konten (`GET /agents`), `None` = noch nicht geladen.
pub static AGENTS: GlobalSignal<Option<Vec<AgentInfo>>> = Signal::global(|| None);
/// Skills des Benutzers (`GET /agents/skills`).
pub static SKILLS: GlobalSignal<Option<Vec<Skill>>> = Signal::global(|| None);
/// Text und Anhänge, die ein Composer übernehmen soll (zurückgezogene Nachricht, Notiz):
/// `thread_id` = Composer dieses Threads, `None` = Composer für einen neuen Thread.
#[derive(Clone, PartialEq, Debug)]
pub struct ComposerDraft {
    pub thread_id: Option<i64>,
    pub text: String,
    pub attachments: Vec<lucode_shared::Attachment>,
}
pub static COMPOSER_DRAFT: GlobalSignal<Option<ComposerDraft>> = Signal::global(|| None);
/// Notizblock (`GET /notes`), `None` = noch nicht geladen.
pub static NOTES: GlobalSignal<Option<Vec<lucode_shared::agents::PromptNote>>> = Signal::global(|| None);
/// Notizblock neu laden.
pub async fn reload_notes() {
    if let Ok(list) = api::get::<Vec<lucode_shared::agents::PromptNote>>("/notes").await {
        *NOTES.write() = Some(list);
    }
}

/// Sekundentakt für laufende Zeitangaben („Working 25s“).
pub static NOW: GlobalSignal<i64> = Signal::global(crate::util::now);

/// Agent-Arten neu laden.
pub async fn reload_agents() {
    if let Ok(list) = api::get::<Vec<AgentInfo>>("/agents").await {
        *AGENTS.write() = Some(list);
    }
}

/// Skills neu laden.
pub async fn reload_skills() {
    if let Ok(list) = api::get::<Vec<Skill>>("/agents/skills").await {
        *SKILLS.write() = Some(list);
    }
}

/// Agent-Arten laden, falls noch nicht geschehen; liefert den aktuellen Stand.
pub fn use_agents() -> Option<Vec<AgentInfo>> {
    use_hook(|| {
        if AGENTS.peek().is_none() {
            spawn(reload_agents());
        }
    });
    AGENTS.read().clone()
}

/// Sekundentakt starten (einmal je Komponente, die ihn braucht).
pub fn use_clock() -> i64 {
    use_future(|| async {
        loop {
            gloo_timers::future::TimeoutFuture::new(1000).await;
            let now = crate::util::now();
            if *NOW.peek() != now {
                *NOW.write() = now;
            }
        }
    });
    NOW()
}

pub fn info(kind: AgentKind) -> Option<AgentInfo> {
    AGENTS.read().as_ref().and_then(|l| l.iter().find(|a| a.kind == kind).cloned())
}

/// Modell-Listen, wie die CLIs sie melden, je Agent und Konto (`GET /agents/<art>/models`).
static MODELS: GlobalSignal<HashMap<(AgentKind, Option<i64>), ModelList>> = Signal::global(HashMap::new);
/// Listen, die gerade geladen werden.
static LOADING_MODELS: GlobalSignal<HashSet<(AgentKind, Option<i64>)>> = Signal::global(HashSet::new);

/// Agenten, deren CLI seine Modelle selbst auflistet (Claude Code kann das nicht).
pub fn lists_models(kind: AgentKind) -> bool {
    kind != AgentKind::Claude
}

pub fn loading_models(kind: AgentKind, account: Option<i64>) -> bool {
    LOADING_MODELS.read().contains(&(kind, account))
}

/// Modelle vom CLI holen – einmal je Agent und Konto, mit `refresh` neu. Im Wurzel-Scope: die
/// Auswahl kann zugehen, bevor das CLI geantwortet hat.
pub fn load_models(kind: AgentKind, account: Option<i64>, refresh: bool) {
    let key = (kind, account);
    if !lists_models(kind) || LOADING_MODELS.peek().contains(&key) || (!refresh && MODELS.peek().contains_key(&key)) {
        return;
    }
    LOADING_MODELS.write().insert(key);
    dioxus::core::spawn_forever(async move {
        let mut url = format!("/agents/{}/models?refresh={refresh}", kind.key());
        if let Some(a) = account {
            url.push_str(&format!("&account={a}"));
        }
        match api::get::<ModelList>(&url).await {
            Ok(l) => {
                MODELS.write().insert(key, l);
            }
            // Von selbst geladen: die Vorschläge von luCode reichen
            Err(e) if refresh => crate::components::overlay::toast_error(e),
            Err(_) => {}
        }
        LOADING_MODELS.write().remove(&key);
    });
}

/// Modelle zur Auswahl: vom CLI, solange es noch nicht geantwortet hat die Vorschläge.
pub fn models_of(kind: AgentKind, account: Option<i64>) -> Vec<ModelOption> {
    if let Some(l) = MODELS.read().get(&(kind, account)).filter(|l| !l.models.is_empty()) {
        return l.models.clone();
    }
    info(kind).map(|i| i.models).unwrap_or_default()
}

/// Denk-Stufen für ein Modell. Ohne Modell („Standard“) nur, was jedes Modell des Agenten kann.
pub fn efforts_of(kind: AgentKind, account: Option<i64>, model: &str) -> Vec<String> {
    let all = info(kind).map(|i| i.efforts).unwrap_or_default();
    let models = models_of(kind, account);
    if model.is_empty() {
        return all.into_iter().filter(|e| models.iter().all(|m| m.efforts.is_empty() || m.efforts.contains(e))).collect();
    }
    match models.into_iter().find(|m| m.id == model) {
        Some(m) if !m.efforts.is_empty() => m.efforts,
        _ => all,
    }
}

/// Stufe für ein anderes Modell: dieselbe, sonst die höchste darunter, die es kennt.
pub fn fit_effort(effort: &str, allowed: &[String]) -> String {
    const ORDER: [&str; 6] = ["low", "medium", "high", "xhigh", "max", "ultra"];
    let rank = |e: &str| ORDER.iter().position(|o| *o == e);
    if effort.is_empty() || allowed.iter().any(|e| e == effort) {
        return effort.to_string();
    }
    let Some(want) = rank(effort) else { return String::new() };
    allowed.iter().filter(|e| rank(e).is_some_and(|r| r < want)).max_by_key(|e| rank(e)).cloned().unwrap_or_default()
}

/// Modell zum Anzeigen: Name aus den Listen, sonst die ID; leer = „Standard“.
pub fn model_label(kind: AgentKind, id: &str) -> String {
    if id.is_empty() {
        return tr("Standard");
    }
    let named = |l: &[ModelOption]| l.iter().find(|m| m.id == id).map(|m| tr(&m.label));
    info(kind)
        .and_then(|i| named(&i.models))
        .or_else(|| MODELS.read().iter().filter(|((k, _), _)| *k == kind).find_map(|(_, l)| named(&l.models)))
        .unwrap_or_else(|| id.to_string())
}

/// Denk-Stufe zum Anzeigen.
pub fn effort_label(e: &str) -> String {
    match e {
        "low" => tr("Niedrig"),
        "medium" => tr("Mittel"),
        "high" => tr("Hoch"),
        "xhigh" => tr("Extra hoch"),
        "max" => tr("Max"),
        "ultra" => tr("Ultra"),
        _ => String::new(),
    }
}

/// 25s, 1m 20s, 2h 5m
pub fn duration(secs: i64) -> String {
    let s = secs.max(0);
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        let r = s % 60;
        if r == 0 { format!("{}m", s / 60) } else { format!("{}m {}s", s / 60, r) }
    } else {
        format!("{}h {}m", s / 3600, (s % 3600) / 60)
    }
}

/// Laufzeit eines Threads (aktueller Lauf) in Sekunden.
pub fn running_for(t: &ThreadSummary, now: i64) -> i64 {
    t.run_started_at.map(|s| now - s).unwrap_or(0).max(0)
}

/// Gewählter Agent mit Konto, Modell und Stufe.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Selection {
    pub agent: AgentKind,
    pub account_id: Option<i64>,
    pub model: String,
    pub effort: String,
}

const SELECTION_KEY: &str = "lu-agent-selection";

impl Selection {
    pub fn of_thread(t: &ThreadSummary) -> Self {
        Selection { agent: t.agent, account_id: t.account_id, model: t.model.clone(), effort: t.effort.clone() }
    }

    /// Zuletzt gewählte Auswahl (Browser), sonst der erste Agent mit Konto.
    pub fn remembered() -> Self {
        if let Some(s) = crate::util::storage_get(SELECTION_KEY).and_then(|t| serde_json::from_str::<Selection>(&t).ok()) {
            return s;
        }
        Selection::default()
    }

    pub fn remember(&self) {
        if let Ok(t) = serde_json::to_string(self) {
            crate::util::storage_set(SELECTION_KEY, &t);
        }
    }

    /// Konto gültig machen: gegebenes Konto der Art, sonst das Standardkonto.
    pub fn normalized(mut self, agents: &[AgentInfo]) -> Self {
        let Some(info) = agents.iter().find(|a| a.kind == self.agent) else { return self };
        if !info.accounts.iter().any(|a| Some(a.id) == self.account_id) {
            self.account_id = info.accounts.iter().find(|a| a.is_default).or(info.accounts.first()).map(|a| a.id);
        }
        if !self.effort.is_empty() && !info.efforts.contains(&self.effort) {
            self.effort.clear();
        }
        self
    }

    /// Anderer Agent: Standardkonto, dessen Modell-Vorgabe, Stufe nur falls unterstützt.
    pub fn with_agent(&self, kind: AgentKind, agents: &[AgentInfo]) -> Self {
        let mut s = Selection { agent: kind, account_id: None, model: String::new(), effort: self.effort.clone() };
        s = s.normalized(agents);
        if let Some(acc) = agents.iter().find(|a| a.kind == kind).and_then(|i| i.accounts.iter().find(|a| Some(a.id) == s.account_id)) {
            s.model = acc.default_model.clone();
            if !acc.default_effort.is_empty() {
                s.effort = acc.default_effort.clone();
            }
        }
        s
    }

    /// „Opus 5.5 Hoch“
    pub fn label(&self) -> String {
        let m = model_label(self.agent, &self.model);
        let e = effort_label(&self.effort);
        if e.is_empty() { m } else { format!("{m} {e}") }
    }
}

/// Text „1 Subagent“ / „4 Subagenten“.
pub fn subagents_text(n: usize) -> String {
    if n == 1 { tr("1 Subagent") } else { trf("{0} Subagenten", &[&n]) }
}

#[cfg(test)]
mod tests {
    use super::fit_effort;

    #[test]
    fn effort_for_another_model() {
        let l = |e: &[&str]| e.iter().map(|e| e.to_string()).collect::<Vec<_>>();
        assert_eq!(fit_effort("high", &l(&["low", "high"])), "high");
        // Codex: „Ultra“ und „Max“ kennen nur manche Modelle
        assert_eq!(fit_effort("ultra", &l(&["low", "medium", "high", "xhigh"])), "xhigh");
        assert_eq!(fit_effort("ultra", &l(&["low", "xhigh", "max"])), "max");
        assert_eq!(fit_effort("low", &l(&["medium", "high"])), "");
        assert_eq!(fit_effort("", &l(&["medium"])), "");
        assert_eq!(fit_effort("max", &[]), "");
    }
}
