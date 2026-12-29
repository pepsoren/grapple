//! One desktop notification, sent the system's own way.

/// Show it. Never waits, and a desktop without notifications just shows none.
pub fn send(title: String, body: String) {
    std::thread::spawn(move || {
        if let Err(e) = show(&title, &body) {
            tracing::warn!("notification: {e}");
        }
    });
}

/// The desktop's notification service over D-Bus, so no `notify-send` is needed.
#[cfg(target_os = "linux")]
fn show(title: &str, body: &str) -> Result<(), gtk::glib::Error> {
    use gtk::gio::{self, prelude::*};
    use gtk::glib::Variant;
    let hints = std::collections::HashMap::from([("desktop-entry", "grapple".to_variant())]);
    let args: Variant = ("grapple", 0u32, "grapple", title, body, Vec::<&str>::new(), hints, -1i32).to_variant();
    let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)?;
    let name = "org.freedesktop.Notifications";
    bus.call_sync(Some(name), "/org/freedesktop/Notifications", name, "Notify", Some(&args), None, gio::DBusCallFlags::NONE, 5000, gio::Cancellable::NONE)?;
    Ok(())
}

/// A Windows toast. Windows shows one only for an app id it knows: the installer's Start menu shortcut carries it,
/// and for a grapple that was not installed the name under the current user's classes does the same.
#[cfg(windows)]
fn show(title: &str, body: &str) -> Result<(), String> {
    const APP_ID: &str = "dev.grapple.app";
    let key = format!("Software\\Classes\\AppUserModelId\\{APP_ID}");
    if let Err(e) = grapple_core::winreg::write_string(&key, "DisplayName", "grapple") {
        tracing::warn!("notification: could not register the app id: {e}");
    }
    tauri_winrt_notification::Toast::new(APP_ID).title(title).text1(body).show().map_err(|e| e.to_string())
}

#[cfg(not(any(target_os = "linux", windows)))]
fn show(title: &str, body: &str) -> std::io::Result<()> {
    let script = "on run argv\ndisplay notification (item 2 of argv) with title (item 1 of argv)\nend run";
    std::process::Command::new("osascript").args(["-e", script, title, body]).status().map(|_| ())
}

/// A message in its own small window, for when grapple's window can't say it. Returns when it is closed. Main thread
/// only, once Tauri has started.
pub fn dialog(title: &str, text: &str) {
    tracing::error!("{title}: {text}");
    #[cfg(target_os = "linux")]
    {
        use gtk::prelude::*;
        let none = None::<&gtk::Window>;
        let d = gtk::MessageDialog::new(none, gtk::DialogFlags::empty(), gtk::MessageType::Warning, gtk::ButtonsType::Ok, title);
        d.set_title("grapple");
        d.set_secondary_text(Some(text));
        d.run();
        // SAFETY: made here, and not used again.
        unsafe { d.destroy() };
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONWARNING, MB_OK, MessageBoxW};
        let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain([0]).collect() };
        let (text, caption) = (wide(&format!("{title}\n\n{text}")), wide("grapple"));
        // SAFETY: NUL-terminated strings, no owner window.
        unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), MB_OK | MB_ICONWARNING) };
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    let _ = show(title, text);
}
