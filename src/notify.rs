use notify_rust::Notification;

pub fn notify(message: &str) {
    if let Err(error) = Notification::new()
        .summary("Received image from copy-sync")
        .body(message)
        .show()
    {
        eprintln!("Could not show clipboard notification: {error}");
    }
}
