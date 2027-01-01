mod app;
mod clipboard;
mod control;
mod history;
mod shortcut;
mod thumbnail;

pub const APP_ID: &str = "io.github.dev_learner_supreme.ClipVault";

fn main() -> cosmic::iced::Result {
    if std::env::args().skip(1).any(|arg| arg == control::TOGGLE) {
        control::toggle();
        return Ok(());
    }

    let (clip, _capture) = clipboard::spawn();
    cosmic::applet::run::<app::AppModel>(clip)
}
