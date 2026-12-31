use iced::{
    Element,
    widget::{column, progress_bar, text},
};

use crate::services::version::InstallStatus;

pub fn view<'a, Message: 'a>(status: &InstallStatus) -> Element<'a, Message> {
    let content = match status {
        InstallStatus::Downloading { downloaded, total } => column![
            text("Downloading game files…"),
            progress_bar(0.0..=(*total).max(1) as f32, *downloaded as f32),
        ],
        InstallStatus::Verifying => column![text("Verifying the download…")],
        InstallStatus::Installing => column![text("Installing the game…")],
        _ => column![text("Preparing the game…")],
    };
    content.spacing(10).padding(20).into()
}
