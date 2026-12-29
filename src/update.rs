//! Looks on GitHub for a newer release and installs it.
use eframe::egui;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use whatsapp_rust::http::UreqHttpClient;
use whatsapp_rust::serde_json::{self, Value};
use whatsapp_rust::wacore::net::{HttpClient, HttpRequest};

type Error = Box<dyn std::error::Error + Send + Sync>;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const LATEST: &str = "https://api.github.com/repos/Varmite/MessageRS/releases/latest";
const DOWNLOADS: &str = "https://github.com/Varmite/MessageRS/releases/download";
const SETUP: &str = "MessageRS-Setup.exe";

#[derive(Clone, PartialEq, Debug)]
pub struct Release {
    pub version: String,
    sha256: String,
    size: u64,
}

#[derive(Clone, PartialEq, Debug)]
pub enum State {
    Checking,
    Current,
    Newer(Release),
    /// How much is here, in percent.
    Downloading(u64),
    /// The setup file is here and waits for a restart.
    Ready,
    Failed(String),
}

/// Checks once when made, and again on request.
#[derive(Clone)]
pub struct Updates {
    state: Arc<Mutex<State>>,
    rt: tokio::runtime::Handle,
    ctx: egui::Context,
    setup: PathBuf,
}

/// The setup file to run once the window is gone.
static PENDING: Mutex<Option<PathBuf>> = Mutex::new(None);

impl Updates {
    pub fn new(rt: tokio::runtime::Handle, ctx: egui::Context, dir: &Path) -> Self {
        let this = Self { state: Arc::new(Mutex::new(State::Current)), rt, ctx, setup: dir.join(SETUP) };
        // Left over from the last update.
        let _ = std::fs::remove_file(&this.setup);
        this.check();
        this
    }

    pub fn state(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    fn set(&self, state: State) {
        *self.state.lock().unwrap() = state;
        self.ctx.request_repaint();
    }

    pub fn check(&self) {
        if std::mem::replace(&mut *self.state.lock().unwrap(), State::Checking) == State::Checking {
            return;
        }
        let this = self.clone();
        self.rt.spawn(async move {
            this.set(match latest().await {
                Ok(Some(release)) => State::Newer(release),
                Ok(None) => State::Current,
                Err(e) => {
                    eprintln!("could not check for updates: {e}");
                    State::Failed("Could not reach GitHub. Try again later.".into())
                }
            });
        });
    }

    pub fn download(&self, release: Release) {
        let url = format!("{DOWNLOADS}/v{}/{SETUP}", release.version);
        if !installed() {
            // A copy that was never installed cannot be updated in place.
            return self.ctx.open_url(egui::OpenUrl::new_tab(url));
        }
        self.set(State::Downloading(0));
        let this = self.clone();
        // A thread of its own, so that closing the app does not wait for the download.
        std::thread::spawn(move || {
            this.set(match fetch(&url, &release, &this.setup, |percent| this.set(State::Downloading(percent))) {
                Ok(()) => State::Ready,
                Err(e) => {
                    eprintln!("could not download the update: {e}");
                    let _ = std::fs::remove_file(&this.setup);
                    State::Failed("Could not download the update. Try again later.".into())
                }
            });
        });
    }

    /// Closes the window. [`finish`] does the rest.
    pub fn restart(&self) {
        *PENDING.lock().unwrap() = Some(self.setup.clone());
        self.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }
}

/// Whether the setup file put this copy here.
fn installed() -> bool {
    std::env::current_exe().is_ok_and(|exe| exe.with_file_name("unins000.exe").is_file())
}

/// Starts the setup file if the app closed for an update. It cannot replace a running program, and opens the app again afterwards.
pub fn finish() {
    let Some(setup) = PENDING.lock().unwrap().take() else { return };
    let Ok(exe) = std::env::current_exe() else { return };
    let argument = |name: &str, path: &Path| {
        let mut argument = std::ffi::OsString::from(name);
        argument.push(path);
        argument
    };
    let mut command = std::process::Command::new(setup);
    command.args(["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART"]);
    command.arg(argument("/DIR=", exe.parent().unwrap_or(&exe))).arg(argument("/RELAUNCH=", &exe));
    if let Err(e) = command.spawn() {
        eprintln!("could not start the setup file: {e}");
        let _ = std::process::Command::new(exe).spawn();
    }
}

/// The newest release, if it is newer than this program.
async fn latest() -> Result<Option<Release>, Error> {
    // GitHub refuses requests that do not name their program.
    let request = HttpRequest::get(LATEST).with_header("User-Agent", "MessageRS").with_header("Accept", "application/vnd.github+json");
    let response = UreqHttpClient::new().execute(request).await?;
    if response.status_code != 200 {
        return Err(format!("GitHub answered {}", response.status_code).into());
    }
    read(&serde_json::from_slice(&response.body)?, VERSION)
}

fn read(release: &Value, own: &str) -> Result<Option<Release>, Error> {
    let new = release["tag_name"].as_str().and_then(parse).ok_or("The newest release has an unknown version")?;
    if Some(new) <= parse(own) {
        return Ok(None);
    }
    let asset = release["assets"].as_array().and_then(|all| all.iter().find(|a| a["name"] == SETUP)).ok_or("The release has no setup file")?;
    Ok(Some(Release {
        version: new.map(|n| n.to_string()).join("."),
        sha256: asset["digest"].as_str().and_then(|d| d.strip_prefix("sha256:")).ok_or("The setup file has no checksum")?.to_owned(),
        size: asset["size"].as_u64().ok_or("The setup file has no size")?,
    }))
}

fn fetch(url: &str, release: &Release, to: &Path, progress: impl Fn(u64)) -> Result<(), Error> {
    // GitHub forwards downloads to another address, which the library's own client refuses to follow.
    let agent = ureq::Agent::config_builder().tls_config(UreqHttpClient::tls_config_builder().build()).build().new_agent();
    let response = agent.get(url).header("User-Agent", "MessageRS").call()?;
    save(response.into_body().into_reader(), release, to, progress)
}

/// Fails unless exactly the published file arrived.
fn save(body: impl Read, release: &Release, to: &Path, progress: impl Fn(u64)) -> Result<(), Error> {
    let (mut body, mut file, mut hash) = (body.take(release.size), std::fs::File::create(to)?, Sha256::new());
    let (mut buffer, mut done, mut shown) = (vec![0; 64 * 1024], 0, 0);
    loop {
        let n = body.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        file.write_all(&buffer[..n])?;
        hash.update(&buffer[..n]);
        done += n as u64;
        let percent = done * 100 / release.size;
        if percent != shown {
            shown = percent;
            progress(percent);
        }
    }
    let sum: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if sum != release.sha256 { Err("The download is damaged".into()) } else { Ok(()) }
}

/// Numbers only, since the version becomes part of an address.
fn parse(version: &str) -> Option<[u32; 3]> {
    let parts: Vec<u32> = version.trim_start_matches('v').split('.').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    parts.try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use whatsapp_rust::serde_json::json;

    #[test]
    fn only_newer_versions_are_offered() {
        let check = |tag: &str, own: &str| {
            let asset = json!({ "name": SETUP, "digest": "sha256:ab", "size": 3 });
            read(&json!({ "tag_name": tag, "assets": [asset] }), own).map(|r| r.map(|r| r.version)).map_err(drop)
        };
        assert_eq!(check("v1.0.1", "1.0.0"), Ok(Some("1.0.1".into())));
        assert_eq!(check("1.10.0", "1.9.9"), Ok(Some("1.10.0".into())));
        for tag in ["v1.0.0", "v0.9.9"] {
            assert_eq!(check(tag, "1.0.0"), Ok(None), "{tag}");
        }
        for tag in ["", "v2", "v2.0.0/../../x", "nightly"] {
            assert_eq!(check(tag, "1.0.0"), Err(()), "{tag}");
        }
        assert!(parse(VERSION).is_some());
        assert!(read(&json!({ "tag_name": "v9.0.0", "assets": [] }), "1.0.0").is_err());
    }

    #[test]
    fn only_the_published_file_is_accepted() {
        let to = std::env::temp_dir().join(format!("messagers-update-{}", std::process::id()));
        // The checksum of "abc".
        let sha256 = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".to_owned();
        let release = Release { version: "9.0.0".into(), sha256, size: 3 };
        assert!(save(&b"abc"[..], &release, &to, |_| ()).is_ok());
        assert_eq!(std::fs::read(&to).unwrap(), b"abc");
        for bad in [&b"abd"[..], b"ab", b""] {
            assert!(save(bad, &release, &to, |_| ()).is_err());
        }
        std::fs::remove_file(&to).unwrap();
    }
}
