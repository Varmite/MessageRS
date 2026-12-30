//! Tells the user about messages and calls while they look elsewhere, with Windows' own notifications.
use crate::sound::{self, Slot};
use crate::wa::{Error, Wa};
use crate::{settings, store};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A message that just arrived.
pub struct New {
    pub chat: String,
    pub sender: String,
    pub text: String,
}

/// A burst of messages makes one sound.
const PAUSE: Duration = Duration::from_millis(1500);
const CALL: &str = "call";

/// What the user is looking at.
#[derive(Default, Clone, PartialEq)]
pub struct Viewing {
    pub focused: bool,
    pub chat: Option<String>,
}

impl Wa {
    /// Notifies about messages. Windows can be slow to answer, and the server waits until messages are saved, so this does not wait.
    pub(crate) fn tell_now(self: &Arc<Self>, news: Vec<New>) {
        if news.is_empty() {
            return;
        }
        {
            let mut late = self.late.lock().unwrap();
            for new in &news {
                late.remove(&new.chat);
            }
        }
        let this = self.clone();
        std::thread::spawn(move || this.announce(news).unwrap_or_else(|e| eprintln!("could not notify about a message: {e}")));
    }

    /// Notifies about a message from a while ago, such as after the PC slept, unless word comes that the phone showed it already.
    pub(crate) fn tell_late(self: &Arc<Self>, new: New) {
        /// The server sends everything that was missed within moments.
        const SETTLE: Duration = Duration::from_secs(3);
        let mut late = self.late.lock().unwrap();
        let waiting = !late.is_empty();
        late.insert(new.chat.clone(), new);
        if waiting {
            return;
        }
        let this = self.clone();
        std::thread::spawn(move || {
            std::thread::sleep(SETTLE);
            let mut news: Vec<New> = std::mem::take(&mut *this.late.lock().unwrap()).into_values().collect();
            news.retain(|new| this.store.unread(&new.chat).unwrap_or(1) > 0);
            this.announce(news).unwrap_or_else(|e| eprintln!("could not notify about a message: {e}"));
        });
    }

    fn announce(self: &Arc<Self>, mut news: Vec<New>) -> Result<(), Error> {
        /// More chats than this share one notification.
        const MANY: usize = 4;
        let settings = settings::get();
        if !settings.notify {
            return Ok(());
        }
        let viewing = self.viewing.lock().unwrap().clone();
        let focused = viewing.focused && in_front();
        for new in &mut news {
            new.chat = self.store.canonical(&new.chat)?;
        }
        news.retain(|new| !self.store.muted(&new.chat).unwrap_or(false) && !(focused && viewing.chat.as_ref() == Some(&new.chat)));
        let heard = !news.is_empty();
        if focused {
            news.clear(); // the chat list shows them
        }
        let chats: std::collections::HashSet<&str> = news.iter().map(|new| new.chat.as_str()).collect();
        if chats.len() > MANY {
            let names = chats.iter().take(3).map(|chat| self.store.title(chat)).collect::<Result<Vec<_>, _>>()?;
            let (title, ctx) = (format!("New messages in {} chats", chats.len()), self.ctx.clone());
            show("many", &title, &format!("{} and others", names.join(", ")), None, false, move |_: &str| crate::tray::show(&ctx))?;
            news.clear();
        }
        for new in news {
            let chat = new.chat;
            let title = self.store.title(&chat)?;
            let text = match (settings.preview, store::is_group(&chat)) {
                (false, _) => "New message".into(),
                (true, true) => format!("{}: {}", self.store.name(&new.sender)?, new.text),
                (true, false) => new.text,
            };
            let this = self.clone();
            let open = chat.clone();
            let clicked = move |_: &str| this.show_chat(&open);
            if let Err(e) = show(&chat, &title, &text, self.avatar(&chat).as_deref(), false, clicked) {
                eprintln!("could not show a notification: {e}");
            }
        }
        static LAST: Mutex<Option<Instant>> = Mutex::new(None);
        let mut last = LAST.lock().unwrap();
        if heard && last.is_none_or(|at| at.elapsed() > PAUSE) && !busy() {
            *last = Some(Instant::now());
            sound::play(Slot::Message);
        }
        Ok(())
    }

    pub(crate) fn announce_call(self: &Arc<Self>, chat: &str, name: &str, kind: &str) {
        if !settings::get().notify || (self.viewing.lock().unwrap().focused && in_front()) {
            return;
        }
        let (this, open) = (self.clone(), chat.to_owned());
        let clicked = move |button: &str| match button {
            "decline" => this.hang_up(),
            _ => {
                this.show_chat(&open);
                if button == "answer" {
                    this.answer();
                }
            }
        };
        if let Err(e) = show(CALL, name, kind, self.avatar(chat).as_deref(), true, clicked) {
            eprintln!("could not show a notification: {e}");
        }
    }

    pub(crate) fn forget_call() {
        hide(CALL);
    }

    /// Brings the window forward with this chat open.
    fn show_chat(&self, chat: &str) {
        *self.wanted.lock().unwrap() = Some(chat.to_owned());
        crate::tray::show(&self.ctx);
    }
}

/// Makes text safe inside XML, without the control characters it cannot hold.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\n' | '\t' => out.push(c),
            c if c.is_control() || matches!(c, '\u{FFFE}' | '\u{FFFF}') => {}
            c => out.push(c),
        }
    }
    out
}

fn xml(title: &str, text: &str, photo: Option<&Path>, call: bool) -> String {
    let short: String = text.chars().take(300).collect();
    let photo = photo.map(|p| format!(r#"<image placement="appLogoOverride" hint-crop="circle" src="{}"/>"#, escape(&p.to_string_lossy()))).unwrap_or_default();
    let (kind, buttons) = if call {
        let button = |text: &str, id: &str| format!(r#"<action content="{text}" arguments="{id}" activationType="foreground"/>"#);
        (r#" scenario="incomingCall""#, format!("<actions>{}{}</actions>", button("Answer", "answer"), button("Decline", "decline")))
    } else {
        ("", String::new())
    };
    // Silent, because the app plays the chosen sound itself.
    format!(
        r#"<toast launch="open"{kind}><visual><binding template="ToastGeneric"><text>{}</text><text>{}</text>{photo}</binding></visual>{buttons}<audio silent="true"/></toast>"#,
        escape(title),
        escape(&short)
    )
}

#[cfg(windows)]
mod toast {
    use super::{Error, Path};
    use std::collections::HashMap;
    use std::hash::{DefaultHasher, Hash, Hasher};
    use std::sync::Mutex;
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::Foundation::TypedEventHandler;
    use windows::UI::Notifications::{ToastActivatedEventArgs, ToastNotification, ToastNotificationManager};
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegSetKeyValueW};
    use windows::Win32::UI::Shell::{QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_QUIET_TIME, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState};
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    use windows::core::{HSTRING, Interface};

    const ID: &str = "Varmite.MessageRS";

    /// Clicks only arrive while the notification is kept.
    static SHOWN: Mutex<Option<HashMap<String, ToastNotification>>> = Mutex::new(None);

    /// Windows only shows notifications of programs it knows by name.
    pub fn register(icon: &Path) {
        let key = HSTRING::from(format!("Software\\Classes\\AppUserModelId\\{ID}"));
        for (name, value) in [("DisplayName", "MessageRS"), ("IconUri", &*icon.to_string_lossy())] {
            let value: Vec<u16> = value.encode_utf16().chain([0]).collect();
            // SAFETY: the pointer and the size describe `value`, which outlives the call.
            let result =
                unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, &key, &HSTRING::from(name), REG_SZ.0, Some(value.as_ptr().cast()), 2 * value.len() as u32) };
            if let Err(e) = result.ok() {
                eprintln!("could not register for notifications: {e}");
            }
        }
    }

    /// One notification per `tag`: a newer one takes its place.
    pub fn show(tag: &str, xml: &str, clicked: impl Fn(&str) + Send + 'static) -> Result<(), Error> {
        let document = XmlDocument::new()?;
        document.LoadXml(&HSTRING::from(xml))?;
        let toast = ToastNotification::CreateToastNotification(&document)?;
        let mut hash = DefaultHasher::new();
        tag.hash(&mut hash);
        toast.SetTag(&HSTRING::from(format!("{:x}", hash.finish())))?;
        toast.Activated(&TypedEventHandler::new(move |_, args: windows::core::Ref<windows::core::IInspectable>| {
            let args = args.ok()?.cast::<ToastActivatedEventArgs>()?.Arguments()?;
            clicked(&args.to_string());
            Ok(())
        }))?;
        ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(ID))?.Show(&toast)?;
        SHOWN.lock().unwrap().get_or_insert_default().insert(tag.to_owned(), toast);
        Ok(())
    }

    pub fn hide(tag: &str) {
        let Some(toast) = SHOWN.lock().unwrap().as_mut().and_then(|shown| shown.remove(tag)) else { return };
        // Fails when the user closed it already.
        let _ = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(ID)).and_then(|n| n.Hide(&toast));
    }

    /// Whether a window of this app is the one in use. Windows knows best: a minimized window hears of nothing for a while.
    pub fn in_front() -> bool {
        let mut process = 0;
        // SAFETY: Windows accepts any window here, even one that is gone, and `process` outlives the call.
        unsafe { GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut process)) };
        process == std::process::id()
    }

    /// Whether a game, a film or a presentation fills the screen.
    pub fn busy() -> bool {
        // SAFETY: takes no input.
        let state = unsafe { SHQueryUserNotificationState() };
        state.is_ok_and(|s| [QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_QUIET_TIME, QUNS_RUNNING_D3D_FULL_SCREEN].contains(&s))
    }
}

#[cfg(not(windows))]
mod toast {
    use super::{Error, Path};
    pub fn register(_: &Path) {}
    pub fn show(_: &str, _: &str, _: impl Fn(&str) + Send + 'static) -> Result<(), Error> {
        Ok(())
    }
    pub fn hide(_: &str) {}
    pub fn in_front() -> bool {
        true
    }
    pub fn busy() -> bool {
        false
    }
}

pub use toast::hide;
use toast::{busy, in_front};

/// Call once at the start. Keeps the icon in `dir`.
pub fn register(dir: &Path) {
    let icon = dir.join("icon.png");
    if !icon.exists()
        && let Err(e) = std::fs::write(&icon, include_bytes!("../assets/icon.png"))
    {
        eprintln!("could not save the icon: {e}");
    }
    toast::register(&icon);
}

fn show(tag: &str, title: &str, text: &str, photo: Option<&Path>, call: bool, clicked: impl Fn(&str) + Send + 'static) -> Result<(), Error> {
    toast::show(tag, &xml(title, text, photo, call), clicked)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn any_message_makes_a_valid_notification() {
        use windows::Data::Xml::Dom::XmlDocument;
        for call in [false, true] {
            let xml = xml("<Ana> & \"Bo\"", "1 < 2 && ]]> 👋\n\u{0}\u{1b}\u{FFFF}'", Some(Path::new("C:\\a & b\\c.jpg")), call);
            let document = XmlDocument::new().unwrap();
            document.LoadXml(&xml.as_str().into()).unwrap();
            assert!(document.InnerText().unwrap().to_string().contains("<Ana> & \"Bo\"1 < 2 && ]]> 👋"));
        }
    }
}
