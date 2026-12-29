//! Looks on GitHub for a newer release.
use eframe::egui;
use std::sync::{Arc, Mutex};
use whatsapp_rust::serde_json::{self, Value};
use whatsapp_rust::wacore::net::{HttpClient, HttpRequest};

type Error = Box<dyn std::error::Error + Send + Sync>;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const LATEST: &str = "https://api.github.com/repos/Varmite/MessageRS/releases/latest";
const DOWNLOADS: &str = "https://github.com/Varmite/MessageRS/releases/download";

#[derive(Clone, PartialEq, Debug)]
pub enum State {
    Checking,
    Current,
    /// The version to update to.
    Newer(String),
    Failed(String),
}

/// Checks once when made, and again on request.
#[derive(Clone)]
pub struct Updates {
    state: Arc<Mutex<State>>,
    rt: tokio::runtime::Handle,
    ctx: egui::Context,
}

impl Updates {
    pub fn new(rt: tokio::runtime::Handle, ctx: egui::Context) -> Self {
        let this = Self { state: Arc::new(Mutex::new(State::Current)), rt, ctx };
        this.check();
        this
    }

    pub fn state(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    pub fn check(&self) {
        if std::mem::replace(&mut *self.state.lock().unwrap(), State::Checking) == State::Checking {
            return;
        }
        let this = self.clone();
        self.rt.spawn(async move {
            let state = latest().await.map(|tag| compare(&tag, VERSION)).unwrap_or_else(|e| {
                eprintln!("could not check for updates: {e}");
                State::Failed("Could not reach GitHub. Try again later.".into())
            });
            *this.state.lock().unwrap() = state;
            this.ctx.request_repaint();
        });
    }

    /// Lets the browser download the setup file.
    pub fn download(&self, version: &str) {
        self.ctx.open_url(egui::OpenUrl::new_tab(format!("{DOWNLOADS}/v{version}/MessageRS-Setup.exe")));
    }
}

async fn latest() -> Result<String, Error> {
    // GitHub refuses requests that do not name their program.
    let request = HttpRequest::get(LATEST).with_header("User-Agent", "MessageRS").with_header("Accept", "application/vnd.github+json");
    let response = whatsapp_rust::http::UreqHttpClient::new().execute(request).await?;
    if response.status_code != 200 {
        return Err(format!("GitHub answered {}", response.status_code).into());
    }
    let release: Value = serde_json::from_slice(&response.body)?;
    Ok(release["tag_name"].as_str().ok_or("The release has no tag")?.to_owned())
}

/// Numbers only, since the version becomes part of an address.
fn parse(version: &str) -> Option<[u32; 3]> {
    let parts: Vec<u32> = version.trim_start_matches('v').split('.').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    parts.try_into().ok()
}

fn compare(tag: &str, own: &str) -> State {
    match (parse(tag), parse(own)) {
        (Some(new), Some(own)) if new > own => State::Newer(new.map(|n| n.to_string()).join(".")),
        (Some(_), _) => State::Current,
        (None, _) => State::Failed("The newest release has an unknown version.".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_newer_versions_are_offered() {
        assert_eq!(compare("v1.0.1", "1.0.0"), State::Newer("1.0.1".into()));
        assert_eq!(compare("1.10.0", "1.9.9"), State::Newer("1.10.0".into()));
        for tag in ["v1.0.0", "v0.9.9"] {
            assert_eq!(compare(tag, "1.0.0"), State::Current, "{tag}");
        }
        for tag in ["", "v2", "v2.0.0/../../x", "nightly"] {
            assert!(matches!(compare(tag, "1.0.0"), State::Failed(_)), "{tag}");
        }
        assert!(parse(VERSION).is_some());
    }
}
