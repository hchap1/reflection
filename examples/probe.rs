//! Connect to the display application and print the state it reports: users,
//! albums, per-album progress, sync status, disk usage, the albums shown,
//! timing and appearance.
//!
//! A diagnostic for checking the display without the control application's
//! window: `cargo run --release --example probe`.

use std::time::Duration;

use bytes::Bytes;
use lan_tcp::networking::node::{Destination, SendPacket};
use reflection::backend::networking::network_message::{
    ArchivedDisplayToControl, ControlToDisplay, DisplayToControl,
};
use reflection::control::discovery::connect_to_display;

#[tokio::main]
async fn main() {
    let mut node = match connect_to_display().await {
        Ok(node) => node,
        Err(error) => {
            eprintln!("Could not connect to the display: {error}");
            std::process::exit(1);
        }
    };

    let sender = node.clone_sender();
    let mut receiver = node.take_receiver().expect("receiver already taken");

    // `probe sleep` / `probe wake` switch the display's screen first
    let mut requests = Vec::new();
    match std::env::args().nth(1).as_deref() {
        Some("sleep") => requests.push(ControlToDisplay::SetScreen(false)),
        Some("wake") => requests.push(ControlToDisplay::SetScreen(true)),
        _ => {}
    }

    for request in requests.into_iter().chain([
        ControlToDisplay::RequestUsers,
        ControlToDisplay::RequestAlbums,
        ControlToDisplay::RequestSyncStatus,
        ControlToDisplay::RequestSettings,
        ControlToDisplay::RequestActive,
    ]) {
        let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&request).expect("serialise");
        sender
            .send(SendPacket { data: Bytes::from_owner(bytes), destination: Destination::All })
            .await
            .expect("send");
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while let Ok(Some(packet)) = tokio::time::timeout_at(deadline, receiver.recv()).await {
        let Ok(message) = rkyv::access::<rkyv::Archived<DisplayToControl>, rkyv::rancor::Error>(&packet.data) else {
            println!("(unreadable packet of {} bytes)", packet.data.len());
            continue;
        };

        match message {
            ArchivedDisplayToControl::UserInformation(user) => println!(
                "user {:?} needs_sign_in={}", user.name, user.needs_sign_in
            ),
            ArchivedDisplayToControl::AlbumInformation(album) => println!(
                "album {:?} num_items={:?}", album.name.as_str(), album.num_items
            ),
            ArchivedDisplayToControl::AlbumProgress(_, album_id, downloaded, listed) => println!(
                "progress {} {downloaded}/{listed}", album_id.as_str()
            ),
            ArchivedDisplayToControl::SyncStatus(status) => println!("sync {status:?}"),
            ArchivedDisplayToControl::StorageUsage(usage) => println!("storage {usage:?}"),
            ArchivedDisplayToControl::SelectedAlbums(albums) => println!(
                "showing {:?}", albums.iter().map(|album| album.name.as_str()).collect::<Vec<_>>()
            ),
            ArchivedDisplayToControl::AppearanceInformation(appearance) => println!("appearance {appearance:?}"),
            ArchivedDisplayToControl::SettingsInformation(period, blur) => println!("timing period={period} blur={blur}"),
            ArchivedDisplayToControl::ScreenStatus(on, manual) => println!("screen on={on} manual={manual}"),
            ArchivedDisplayToControl::SyncLog(entry) if entry.text.as_str().starts_with("Screen") || entry.text.as_str().contains("the screen") => {
                println!("log {}", entry.text.as_str())
            },
            ArchivedDisplayToControl::SyncLog(_) => {},
            _ => {},
        }
    }
}
