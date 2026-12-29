//! Finds FFmpeg, and installs it with winget, the installer that comes with Windows.
use crate::media;
use eframe::egui;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const PACKAGE: &str = "Gyan.FFmpeg.Essentials";

#[derive(Clone, PartialEq, Debug)]
pub enum State {
    Missing,
    Installing,
    Installed,
    Failed(String),
}

#[derive(Clone)]
pub struct Ffmpeg {
    state: Arc<Mutex<State>>,
    ctx: egui::Context,
}

impl Ffmpeg {
    pub fn new(ctx: egui::Context) -> Self {
        let state = if installed() { State::Installed } else { State::Missing };
        Self { state: Arc::new(Mutex::new(state)), ctx }
    }

    pub fn state(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    pub fn install(&self) {
        if std::mem::replace(&mut *self.state.lock().unwrap(), State::Installing) == State::Installing {
            return;
        }
        let this = self.clone();
        // A thread of its own, so that closing the app does not wait for the download.
        std::thread::spawn(move || {
            let state = install();
            *this.state.lock().unwrap() = state;
            this.ctx.request_repaint();
        });
    }
}

fn install() -> State {
    let mut winget = media::tool("winget");
    winget.args(["install", "--id", PACKAGE, "--exact", "--source", "winget", "--silent", "--disable-interactivity"]);
    winget.args(["--accept-package-agreements", "--accept-source-agreements"]);
    match winget.output() {
        // Also when winget complains that it was there already.
        Ok(_) if installed() => State::Installed,
        Ok(out) => {
            eprintln!("winget: {}", String::from_utf8_lossy(&out.stdout));
            let code = out.status.code().unwrap_or_default();
            State::Failed(format!("Could not install FFmpeg. Check your internet connection and try again. (winget error {code:#x})"))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            State::Failed("This PC has no winget. Get \"App Installer\" from the Microsoft Store and try again.".into())
        }
        Err(e) => State::Failed(format!("Could not start winget: {e}")),
    }
}

fn installed() -> bool {
    ["ffmpeg", "ffprobe"].iter().all(|name| find(name).is_some())
}

/// Looks in winget's own folders too: a running app does not notice when an installer extends PATH.
pub fn find(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let winget = std::env::var_os("LOCALAPPDATA").map(|dir| PathBuf::from(dir).join("Microsoft/WinGet"));
    find_in(name, std::env::split_paths(&path).collect(), winget)
}

fn find_in(name: &str, mut folders: Vec<PathBuf>, winget: Option<PathBuf>) -> Option<PathBuf> {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    // An empty entry in PATH would mean the current folder.
    folders.retain(|dir| dir.is_absolute());
    let here = |dir: PathBuf| Some(dir.join(&file)).filter(|path| path.is_file());
    if let Some(found) = folders.into_iter().find_map(here) {
        return Some(found);
    }
    let winget = winget?;
    let inside = |dir: PathBuf| std::fs::read_dir(dir).into_iter().flatten().flatten().map(|entry| entry.path());
    here(winget.join("Links")).or_else(|| {
        // Without the right to make links, winget leaves the programs only in here.
        let packages = inside(winget.join("Packages")).filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("Gyan.FFmpeg")));
        packages.flat_map(inside).find_map(|version| here(version.join("bin")))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_what_winget_installed() {
        let root = std::env::temp_dir().join(format!("messagers-ffmpeg-{}", std::process::id()));
        let file = format!("ffmpeg{}", std::env::consts::EXE_SUFFIX);
        let put = |dir: &str| {
            let dir = root.join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(&file), "").unwrap();
            dir.join(&file)
        };
        let find = |path: Vec<PathBuf>| find_in("ffmpeg", path, Some(root.clone()));
        assert_eq!(find(vec![]), None);
        put("Packages/Other.Tool/1/bin");
        assert_eq!(find(vec![]), None);
        let package = put("Packages/Gyan.FFmpeg.Essentials_x/ffmpeg-9.1/bin");
        assert_eq!(find(vec![]), Some(package));
        let link = put("Links");
        assert_eq!(find(vec!["".into()]), Some(link));
        let own = put("own");
        assert_eq!(find(vec![root.join("own")]), Some(own));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
