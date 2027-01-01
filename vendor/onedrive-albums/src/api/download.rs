use hyper::body::Bytes;
use reqwest::Client;
use crate::{api::refused, error::Res};

const ITEMS_ENDPOINT: &str = "https://graph.microsoft.com/v1.0/me/drive/items/";

/// Request the content of a drive item
/// Yields a download URL for the file, if it exists
/// Then, reqwest will follow that URL to download
/// Returns the bytes_stream of the download
pub async fn get_download_handle(
    access_token: String,
    photo_id: String
) -> Res<impl futures_core::Stream<Item = reqwest::Result<Bytes>>> {
    let client = Client::new();

    // Redirect to temporary download URL
    let res = client.get(format!("{ITEMS_ENDPOINT}{photo_id}/content"))
        .bearer_auth(access_token.as_str())
        .send()
        .await?;

    // If the status indicates failure, don't bother with serde.
    if !res.status().is_success() {
        return Err(refused(res).await.into());
    }

    Ok(res.bytes_stream())
}

/// Request a JPEG rendition of a drive item, scaled by OneDrive to fit within
/// `width` x `height` with its aspect ratio kept.
///
/// For formats a client cannot decode itself — HEIC from iPhones, chiefly —
/// this yields an ordinary JPEG of the photo instead of the original file.
/// Returns the bytes_stream of the download.
pub async fn get_jpeg_rendition_handle(
    access_token: String,
    photo_id: String,
    width: u32,
    height: u32
) -> Res<impl futures_core::Stream<Item = reqwest::Result<Bytes>>> {
    let client = Client::new();

    // "c{w}x{h}" scales to fit within the box, keeping the aspect ratio
    // ("c{w}x{h}_crop" would crop to fill it instead)
    let res = client.get(format!("{ITEMS_ENDPOINT}{photo_id}/thumbnails/0/c{width}x{height}/content"))
        .bearer_auth(access_token.as_str())
        .send()
        .await?;

    if !res.status().is_success() {
        return Err(refused(res).await.into());
    }

    Ok(res.bytes_stream())
}
