//! Puts the icon on the executable, for Explorer and the taskbar.
fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        winresource::WindowsResource::new().set_icon("assets/icon.ico").compile().expect("could not embed the icon");
    }
}
