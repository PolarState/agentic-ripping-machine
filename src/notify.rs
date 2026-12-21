//! Notifications: one event per thing that happened to a disc, sent to every configured target.
//!
//! Targets ([[notify.targets]] in the settings): `webhook` (the event as JSON, for anything that takes a
//! webhook: Home Assistant, n8n, a script), `discord`, `slack`, `ntfy` and `gotify` (a text message made from the
//! same event). The old `notify.webhook_url` still works as a Discord target.

use crate::config::{self, NotifyTarget};
use serde::Serialize;
use serde_json::{Value, json};
use std::time::Duration;

/// What happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A disc went in and capture started.
    Capturing,
    /// The capture could not be made (no space, unreadable disc, ...).
    CaptureFailed,
    /// Filed into the library.
    Filed,
    /// Held for a person: `holds` says why (typed holds, see file::hold).
    Held,
    /// Identification, ripping or filing stopped with an error.
    Failed,
    /// `watch` started and queued again the discs a restart interrupted (one message naming them).
    Resumed,
    /// Retention moved a filed disc's image to `retention.archive_to`, every file's size and sha256 checked.
    Archived,
    /// A command hook ([[hooks]], src/hooks.rs) exited non-zero or ran out of time; the capture's image is kept.
    HookFailed,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Capturing => "capturing",
            Kind::CaptureFailed => "capture_failed",
            Kind::Filed => "filed",
            Kind::Held => "held",
            Kind::Failed => "failed",
            Kind::Resumed => "resumed",
            Kind::Archived => "archived",
            Kind::HookFailed => "hook_failed",
        }
    }

    /// Every event name, for checking `events` lists in the settings.
    pub const NAMES: [&'static str; 8] = ["capturing", "capture_failed", "filed", "held", "failed", "resumed", "archived", "hook_failed"];
}

/// One notification. `text` is the one-line summary the chat targets show; the rest is for webhooks.
#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub event: Kind,
    pub time: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub identity: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub holds: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_dir: Option<String>,
    /// For `filed`: every file written into the library (full paths).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub filed_paths: Vec<String>,
}

impl Event {
    pub fn new(event: Kind, text: impl Into<String>) -> Event {
        Event {
            event,
            time: crate::util::now(),
            text: text.into(),
            capture: None,
            device: None,
            identity: Value::Null,
            folder: None,
            holds: vec![],
            run_dir: None,
            filed_paths: vec![],
        }
    }

    /// The chat message: the summary, then one line per hold.
    pub fn message(&self) -> String {
        let mut m = self.text.clone();
        for h in &self.holds {
            let kind = h.get("kind").and_then(Value::as_str).unwrap_or("hold");
            let msg = h.get("message").and_then(Value::as_str).unwrap_or("");
            m.push_str(&format!("\n- [{kind}] {msg}"));
        }
        m
    }

    fn title(&self) -> String {
        match self.event {
            Kind::Capturing => "Capturing a disc",
            Kind::CaptureFailed => "Capture failed",
            Kind::Filed => "Disc filed",
            Kind::Held => "Disc held for review",
            Kind::Failed => "Disc processing failed",
            Kind::Resumed => "Queue resumed",
            Kind::Archived => "Disc image archived",
            Kind::HookFailed => "Hook failed",
        }
        .to_string()
    }

    /// Held and failed discs need someone; the rest is information.
    fn urgent(&self) -> bool {
        matches!(self.event, Kind::Held | Kind::Failed | Kind::CaptureFailed | Kind::HookFailed)
    }
}

/// The configured targets: [[notify.targets]] plus the legacy webhook_url (as Discord).
pub fn targets() -> Vec<NotifyTarget> {
    let n = &config::get().notify;
    let mut t = n.targets.clone();
    if !n.webhook_url.is_empty() && !t.iter().any(|x| x.url == n.webhook_url) {
        t.push(NotifyTarget { kind: "discord".into(), url: n.webhook_url.clone(), ..Default::default() });
    }
    t
}

/// One line per event for the local log: time, event, capture or device, and the message (holds on lines of their own).
pub fn log_line(ev: &Event) -> String {
    let at = ev.capture.as_deref().or(ev.device.as_deref()).map(|c| format!(" [{c}]")).unwrap_or_default();
    format!("{} {}{at}: {}", ev.time, ev.event.as_str(), ev.message())
}

/// Keep every event locally whatever the targets are: stderr (docker logs) and <runs>/notify.log.
fn log(ev: &Event) {
    log_text(&log_line(ev));
}

/// A line for stderr and <runs>/notify.log.
pub fn log_text(line: &str) {
    eprintln!("{line}");
    let runs = &config::get().paths.runs;
    let res = std::fs::create_dir_all(runs).and_then(|_| {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(runs.join("notify.log"))?;
        writeln!(f, "{line}")
    });
    if let Err(e) = res {
        eprintln!("notify.log in {}: {e}", runs.display());
    }
}

/// Send `ev` to every target that wants it, after logging it (see log), then hand it to the command hooks that
/// want it (src/hooks.rs: queued, run in order on a thread of their own). Failures are logged, never raised: a
/// notification must not stop a disc.
pub fn send(ev: &Event) {
    log(ev);
    crate::hooks::dispatch(ev);
    for t in targets() {
        if !t.events.is_empty() && !t.events.iter().any(|e| e == ev.event.as_str()) {
            continue;
        }
        if let Err(e) = send_to(&t, ev) {
            eprintln!("notify ({} {}): {e:#}", t.kind, redact(&t.url));
        }
    }
}

/// An HTTP request to send: (url, headers, body).
pub type Request = (String, Vec<(String, String)>, Body);

/// A request for one target: (url, headers, body). Separate from sending so it can be tested.
pub fn request(t: &NotifyTarget, ev: &Event) -> anyhow::Result<Request> {
    let text = ev.message();
    let mut headers = vec![("User-Agent".to_string(), "disc-ripper".to_string())];
    let body = match t.kind.as_str() {
        "webhook" => Body::Json(serde_json::to_value(ev)?),
        "discord" => Body::Json(json!({
            "content": crate::tmdb::head(&text, 1900), "username": "disc-ripper", "allowed_mentions": {"parse": []}
        })),
        "slack" => Body::Json(json!({"text": text})),
        "ntfy" => {
            headers.push(("Title".into(), ev.title()));
            headers.push(("Priority".into(), if ev.urgent() { "high" } else { "default" }.into()));
            headers.push(("Tags".into(), format!("dvd,{}", ev.event.as_str())));
            if !t.token.is_empty() {
                headers.push(("Authorization".into(), format!("Bearer {}", t.token)));
            }
            Body::Text(text)
        }
        "gotify" => {
            if t.token.is_empty() {
                anyhow::bail!("a gotify target needs `token` (an application token)");
            }
            headers.push(("X-Gotify-Key".into(), t.token.clone()));
            let url = format!("{}/message", t.url.trim_end_matches('/'));
            let prio = if ev.urgent() { 8 } else { 4 };
            return Ok((url, headers, Body::Json(json!({"title": ev.title(), "message": text, "priority": prio}))));
        }
        other => anyhow::bail!("unknown notify target kind {other:?} (webhook, discord, slack, ntfy, gotify)"),
    };
    Ok((t.url.clone(), headers, body))
}

pub enum Body {
    Json(Value),
    Text(String),
}

fn send_to(t: &NotifyTarget, ev: &Event) -> anyhow::Result<()> {
    let (url, headers, body) = request(t, ev)?;
    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(20))).build().into();
    let mut req = agent.post(&url);
    for (k, v) in &headers {
        req = req.header(k, v);
    }
    match body {
        Body::Json(v) => req.send_json(&v)?,
        Body::Text(s) => req.header("Content-Type", "text/plain; charset=utf-8").send(s.as_bytes())?,
    };
    Ok(())
}

/// A URL for logs, without its path (webhook URLs carry their secret in the path).
fn redact(url: &str) -> String {
    match url.find("://").and_then(|i| url[i + 3..].find('/').map(|j| i + 3 + j)) {
        Some(end) => format!("{}/…", &url[..end]),
        None => url.to_string(),
    }
}

/// `disc-ripper notify test`: send a test event to every target, whatever its `events` filter.
pub fn cli(args: &[String]) -> anyhow::Result<()> {
    if args.first().map(String::as_str) != Some("test") {
        anyhow::bail!("usage: disc-ripper notify test");
    }
    let t = targets();
    if t.is_empty() {
        anyhow::bail!("no notification targets are configured ([[notify.targets]] in the settings)");
    }
    let mut ev = Event::new(Kind::Held, "Test from disc-ripper: this is what a held disc looks like.");
    ev.capture = Some("TEST_DISC-20261218-0000".into());
    ev.holds = vec![crate::file::hold("low_confidence", "title 4: episode confidence 0.6 below 0.8", Some(&json!(4)), json!({}))];
    for target in &t {
        match send_to(target, &ev) {
            Ok(()) => println!("sent: {} {}", target.kind, redact(&target.url)),
            Err(e) => println!("FAILED: {} {}: {e:#}", target.kind, redact(&target.url)),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn held() -> Event {
        let mut ev = Event::new(Kind::Held, "Held X (Show (2000)):");
        ev.holds = vec![json!({"kind": "database_disagrees", "message": "title 6: the disc shows 'Disaster'", "title": 6, "details": {}})];
        ev
    }

    fn target(kind: &str) -> NotifyTarget {
        NotifyTarget { kind: kind.into(), url: "https://example.org/hook/SECRET".into(), token: "tok".into(), ..Default::default() }
    }

    #[test]
    fn formats() {
        let ev = held();
        assert!(ev.message().ends_with("- [database_disagrees] title 6: the disc shows 'Disaster'"));
        let (_, _, Body::Json(d)) = request(&target("discord"), &ev).unwrap() else { panic!() };
        assert!(d["content"].as_str().unwrap().contains("database_disagrees"));
        let (_, _, Body::Json(w)) = request(&target("webhook"), &ev).unwrap() else { panic!() };
        assert_eq!(w["event"], "held");
        assert_eq!(w["holds"][0]["kind"], "database_disagrees");
        assert!(w.get("folder").is_none());
        let (_, h, Body::Text(_)) = request(&target("ntfy"), &ev).unwrap() else { panic!() };
        assert!(h.contains(&("Priority".into(), "high".into())));
        assert!(h.contains(&("Authorization".into(), "Bearer tok".into())));
        let (u, h, Body::Json(g)) = request(&target("gotify"), &ev).unwrap() else { panic!() };
        assert_eq!(u, "https://example.org/hook/SECRET/message");
        assert!(h.contains(&("X-Gotify-Key".into(), "tok".into())));
        assert_eq!(g["priority"], 8);
        let (_, _, Body::Json(sl)) = request(&target("slack"), &ev).unwrap() else { panic!() };
        assert!(sl["text"].is_string());
        assert!(request(&target("carrier-pigeon"), &ev).is_err());
    }

    #[test]
    fn redacts_paths() {
        assert_eq!(redact("https://discord.com/api/webhooks/1/SECRET"), "https://discord.com/…");
        assert_eq!(redact("ntfy.sh"), "ntfy.sh");
    }

    #[test]
    fn log_line_names_the_device() {
        let mut ev = Event::new(Kind::CaptureFailed, "INCEPTION not captured from /dev/sr0: /dev/sr0: not_ready. Trying again in 1 minute.");
        ev.device = Some("/dev/sr0".into());
        let l = log_line(&ev);
        assert!(l.contains(" capture_failed [/dev/sr0]: INCEPTION not captured"), "{l}");
        let l = log_line(&held());
        assert!(l.contains(" held: Held X") && l.contains("\n- [database_disagrees]"), "{l}");
    }
}
