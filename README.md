# MessageRS

A native WhatsApp client for Windows, written in Rust. No browser inside.

MessageRS is unofficial and not affiliated with WhatsApp or Meta. WhatsApp may restrict accounts that use unofficial clients, so use it at your own risk.

## Features

- Link with a QR code, one-to-one and group chats
- Replies, reactions, editing, forwarding, deleting, typing indicators and every emoji
- Photos, videos and voice notes, with trimming and HD or SD sending
- Voice and video calls, one-to-one and in groups
- Pinned chats, and pinned messages for a day, a week or a month
- Message info: who got, read and played what you sent, and when
- Statuses: watch, like, answer and post them
- Profiles of people and groups, with editing
- Windows notifications, with the app's own sounds, those of Windows or your own files
- Dark and light mode, five colors and five sizes
- Updates from inside the app

This is an early version. Some features have only been tested with sample data.

## Install

Download `MessageRS-Setup.exe` from the [latest release](https://github.com/Varmite/MessageRS/releases/latest). It is not signed, so Windows may show a warning.

Sending and playing videos, voice notes and the camera need [FFmpeg](https://ffmpeg.org). MessageRS offers to install it on first launch, and later in Settings.

The app also needs the [Visual C++ Redistributable](https://aka.ms/vs/17/release/vc_redist.x64.exe), which most PCs already have.

MessageRS asks GitHub for the newest version when it starts. Nothing about you or your chats is sent.

## Build

You need Rust, and Visual Studio 2022 Build Tools with C++ and CMake. If CMake is somewhere else, change its path in `.cargo/config.toml`. The setup file also needs Inno Setup 6.

```powershell
cargo run        # quick build, then start the app. Quit an installed MessageRS first
.\build.ps1      # make MessageRS.exe and MessageRS-Setup.exe
```

## License

[MIT](LICENSE). The bundled fonts, Inter and Noto Sans, are under the SIL Open Font License; see `assets`.
