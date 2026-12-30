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
    use crate::badge;
    use eframe::egui::Context;
    use std::path::Path;
    use tray_icon::menu::{Menu, MenuEvent, MenuItem};
    use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
    use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, WPARAM};
    use windows::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject};
    use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
    use windows::Win32::UI::WindowsAndMessaging::{
        ASFW_ANY, AllowSetForegroundWindow, CreateIconFromResourceEx, DestroyIcon, HICON, ICON_BIG, ICON_SMALL, LR_DEFAULTCOLOR, SM_CXICON, SM_CXSMICON,
        SendMessageW, WM_SETICON,
    };
    use windows::core::HSTRING;

    pub type Tray = tray_icon::TrayIcon;

    /// Shows the number of unread messages on the icons in the taskbar and the tray.
    pub fn badge(window: HWND, tray: Option<&Tray>, unread: i64) -> Result<(), crate::Error> {
        // SAFETY: plain calls.
        let [big, small] = unsafe {
            let dpi = GetDpiForWindow(window).max(96);
            // The taskbar shows icons a little larger than it asks for.
            [GetSystemMetricsForDpi(SM_CXICON, dpi) * 3 / 2, GetSystemMetricsForDpi(SM_CXSMICON, dpi)]
        };
        for (kind, size) in [(ICON_BIG, big), (ICON_SMALL, small)] {
            let mut png = std::io::Cursor::new(vec![]);
            badge::icon(size as u32, unread).write_to(&mut png, image::ImageFormat::Png)?;
            // SAFETY: the picture outlives the call. The icon the window had is no longer used by anyone, as only this function gives it icons.
            unsafe {
                let icon = CreateIconFromResourceEx(png.get_ref(), true, 0x0003_0000, size, size, LR_DEFAULTCOLOR)?;
                let old = SendMessageW(window, WM_SETICON, Some(WPARAM(kind as usize)), Some(LPARAM(icon.0 as isize)));
                if old.0 != 0 {
                    let _ = DestroyIcon(HICON(old.0 as *mut _));
                }
            }
        }
        if let Some(tray) = tray {
            let picture = badge::icon(small as u32, unread);
            tray.set_icon(Some(Icon::from_rgba(picture.into_raw(), small as u32, small as u32)?))?;
            tray.set_tooltip(Some(if unread > 0 { format!("MessageRS, {unread} unread") } else { "MessageRS".into() }))?;
        }
        Ok(())
    }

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

/// Shows the number of unread messages on every icon of the app.
#[cfg_attr(not(windows), expect(unused_variables))]
pub fn badge(frame: &eframe::Frame, tray: Option<&Tray>, unread: i64) {
    #[cfg(windows)]
    {
        use eframe::egui_wgpu::wgpu::rwh::{HasWindowHandle, RawWindowHandle};
        let Ok(RawWindowHandle::Win32(window)) = frame.window_handle().map(|h| h.as_raw()) else { return };
        if let Err(e) = system::badge(windows::Win32::Foundation::HWND(window.hwnd.get() as *mut _), tray, unread) {
            eprintln!("could not show the number of unread messages: {e}");
        }
    }
}
