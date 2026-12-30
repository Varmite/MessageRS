//! Staying in the tray, next to the clock, after the window was closed.
use eframe::egui::{Context, ViewportCommand};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

static HIDDEN: AtomicBool = AtomicBool::new(false);
static QUITTING: AtomicBool = AtomicBool::new(false);

pub fn hidden() -> bool {
    HIDDEN.load(Relaxed)
}

/// Whether Quit was chosen.
pub fn quit_chosen() -> bool {
    QUITTING.load(Relaxed)
}

/// Whether closing the window now ends the app. Only another program can close a hidden window, such as a setup file that needs it gone.
pub fn quitting() -> bool {
    quit_chosen() || hidden()
}

pub fn hide(ctx: &Context) {
    HIDDEN.store(true, Relaxed);
    ctx.send_viewport_cmd(ViewportCommand::CancelClose);
    ctx.send_viewport_cmd(ViewportCommand::Visible(false));
}

/// Brings the window to the front, wherever it is.
pub fn show(ctx: &Context) {
    HIDDEN.store(false, Relaxed);
    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
    ctx.send_viewport_cmd(ViewportCommand::Focus);
    ctx.request_repaint();
}

pub fn quit(ctx: &Context) {
    QUITTING.store(true, Relaxed);
    ctx.send_viewport_cmd(ViewportCommand::Close);
    ctx.request_repaint();
}

#[cfg(windows)]
mod system {
    use super::{quit, show};
    use eframe::egui::Context;
    use std::path::Path;
    use tray_icon::menu::{Menu, MenuEvent, MenuItem};
    use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject};
    use windows::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};
    use windows::core::HSTRING;

    pub type Tray = tray_icon::TrayIcon;

    pub fn icon(ctx: &Context) -> Option<Tray> {
        let add = || -> Result<Tray, crate::Error> {
            let menu = Menu::with_items(&[&MenuItem::with_id("open", "Open MessageRS", true, None), &MenuItem::with_id("quit", "Quit", true, None)])?;
            // The icon that build.rs puts into the program.
            let icon = Icon::from_resource(1, None)?;
            Ok(TrayIconBuilder::new().with_tooltip("MessageRS").with_icon(icon).with_menu(Box::new(menu)).with_menu_on_left_click(false).build()?)
        };
        let tray = add().inspect_err(|e| eprintln!("could not add the tray icon: {e}")).ok()?;
        let app = ctx.clone();
        MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event: MenuEvent| if event.id == "quit" { quit(&app) } else { show(&app) })));
        let app = ctx.clone();
        TrayIconEvent::set_event_handler(Some(move |event| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                show(&app);
            }
        }));
        Some(tray)
    }

    /// What a second start signals to the copy that already uses this folder.
    fn signal(dir: &Path) -> windows::core::Result<HANDLE> {
        let name = format!("MessageRS {}", dir.display()).replace('\\', "/");
        // SAFETY: the name lives until the call returns. The handle stays open until the process ends.
        unsafe { CreateEventW(None, false, false, &HSTRING::from(name)) }
    }

    /// Shows the window when the app is started again.
    pub fn listen(dir: &Path, ctx: &Context) {
        let (dir, ctx) = (dir.to_owned(), ctx.clone());
        std::thread::spawn(move || {
            let Ok(signal) = signal(&dir) else { return };
            // SAFETY: the handle is never closed.
            while unsafe { WaitForSingleObject(signal, INFINITE) }.0 == 0 {
                show(&ctx);
            }
        });
    }

    pub fn show_running(dir: &Path) {
        // SAFETY: plain calls. This program was just started, so it may hand on the right to come to the front.
        let _ = signal(dir).and_then(|signal| unsafe {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            SetEvent(signal)
        });
    }
}

#[cfg(not(windows))]
mod system {
    use eframe::egui::Context;
    use std::path::Path;

    pub type Tray = ();

    pub fn icon(_: &Context) -> Option<Tray> {
        None
    }
    pub fn listen(_: &Path, _: &Context) {}
    pub fn show_running(_: &Path) {}
}

pub use system::{Tray, icon, listen, show_running};
