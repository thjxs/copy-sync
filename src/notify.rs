use notify_rust::Notification;

pub fn notify(title: &str, message: &str) {
    if let Err(error) = Notification::new().summary(title).body(message).show() {
        eprintln!("Could not show copy-sync notification: {error}");
    }
}
