//! Links aus dem Chat in einem Fenster in luCode (siehe `ui/src/components/linkpanel.rs`):
//! `GET /link-check?url=` sagt, ob sich die Seite einbetten lässt. Viele Seiten verbieten das
//! (`X-Frame-Options`, `Content-Security-Policy: frame-ancestors`) – dann bietet das Fenster
//! den Browser an statt einer leeren Fläche.

use crate::auth::CurrentUser;
use lucode_shared::extras::LinkCheck;
use rocket::get;
use rocket::serde::json::Json;
use std::time::Duration;

/// Lassen die Kopfzeilen einer Antwort das Einbetten in eine fremde Seite zu?
pub fn embeddable(x_frame_options: Option<&str>, csp: Option<&str>) -> bool {
    if x_frame_options.is_some_and(|v| !v.trim().is_empty()) {
        return false;
    }
    if let Some(csp) = csp {
        for directive in csp.split(';') {
            let mut parts = directive.split_whitespace();
            if parts.next().is_some_and(|n| n.eq_ignore_ascii_case("frame-ancestors")) {
                // Nur „*“ lässt jede Seite zu; 'self', 'none' und Adressen meinen nicht luCode
                return parts.any(|s| s == "*");
            }
        }
    }
    true
}

/// `GET /link-check?url=` – lässt sich die Seite einbetten? Ist sie nicht erreichbar, versucht
/// es das Fenster trotzdem (`embeddable: true`).
#[get("/link-check?<url>")]
pub async fn link_check(_user: CurrentUser, url: &str) -> Json<LinkCheck> {
    let url = url.trim();
    let web = url.starts_with("https://") || url.starts_with("http://");
    if !web || url.chars().any(char::is_control) {
        return Json(LinkCheck { embeddable: false });
    }
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(6))
        .connect_timeout(Duration::from_secs(4))
        .redirect(reqwest::redirect::Policy::limited(5))
        .user_agent(concat!("Mozilla/5.0 (compatible; luCode/", env!("CARGO_PKG_VERSION"), ")"))
        .build()
        .unwrap_or_default();
    // Nur die Kopfzeilen zählen – den Inhalt nicht lesen
    let embeddable = match http.get(url).send().await {
        Ok(res) => {
            let h = res.headers();
            let get = |n: &str| h.get_all(n).iter().filter_map(|v| v.to_str().ok()).collect::<Vec<_>>().join(";");
            let xfo = get("x-frame-options");
            let csp = get("content-security-policy");
            embeddable(Some(xfo.as_str()), (!csp.is_empty()).then_some(csp.as_str()))
        }
        Err(_) => true,
    };
    Json(LinkCheck { embeddable })
}

#[cfg(test)]
mod tests {
    use super::embeddable;

    #[test]
    fn reads_framing_headers() {
        assert!(embeddable(None, None));
        assert!(embeddable(Some(""), Some("default-src 'self'")));
        assert!(!embeddable(Some("DENY"), None));
        assert!(!embeddable(Some("SAMEORIGIN"), None));
        assert!(!embeddable(None, Some("default-src 'self'; frame-ancestors 'self' https://discord.com")));
        assert!(!embeddable(None, Some("frame-ancestors 'none'")));
        assert!(embeddable(None, Some("script-src 'self'; frame-ancestors *")));
    }
}
