#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos::show;

pub fn notify(title: &str, message: &str) {
    if let Err(error) = show(title, message) {
        eprintln!("Could not show copy-sync notification: {error}");
    }
}

#[cfg(not(target_os = "macos"))]
fn show(title: &str, message: &str) -> notify_rust::error::Result<()> {
    notify_rust::Notification::new()
        .summary(title)
        .body(message)
        .show()?;
    Ok(())
}
