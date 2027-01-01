use chrono::{DateTime, FixedOffset};
use serde::Deserialize;

use crate::error::{Error, Res};
use crate::api::{OnedriveError, make_request};

// Constant endpoints
const PHOTOS_ENDPOINT: &str = "https://graph.microsoft.com/v1.0/me/drive/items/";

/// Paginated collections in a common endpoint
#[derive(Debug, Deserialize)]
struct GraphCollection<T> {
    value: Vec<T>,

    #[serde(rename = "@odata.nextLink")]
    next_link: Option<String>
}

/// DriveItem, parent class of Photo
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveItem {

    // Stable and persistent ID
    id: String,
    name: String,
    created_date_time: String,
    location: Option<Location>,
    image: Option<Image>,
    photo: Option<Photo>,
    size: usize
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Photo {
    /// Absent for images that carry no capture time of their own — screenshots,
    /// saved or downloaded images, scans and the like.
    ///
    /// This must stay optional. A missing `takenDateTime` fails the whole page's
    /// deserialisation, not just the one item, so a single such file in an album
    /// costs every photo in it.
    taken_date_time: Option<String>
}

#[derive(Debug, Deserialize)]
pub struct Image {
    width: usize,
    height: usize
}


#[derive(Debug, Clone, Deserialize)]
pub struct Location {
    pub latitude: f64,
    pub longitude: f64,

    /// Absent for many photos: phones often record a position without a
    /// height. Required, it failed the whole page the item was on.
    pub altitude: Option<f64>
}

#[derive(Debug, Clone)]
pub struct PhotoMetaData {
    pub id: String,
    pub name: String,
    pub created_date_time: DateTime<FixedOffset>,
    pub width: usize,
    pub height: usize,
    pub location: Option<Location>,
    pub size: usize
}

impl TryFrom<DriveItem> for PhotoMetaData {
    type Error = Error;
    fn try_from(drive_item: DriveItem) -> Res<PhotoMetaData> {
        // Prefer the capture time, falling back to when the item was created —
        // both when there is no photo metadata at all and when it carries no
        // capture time.
        let datetime_string = drive_item.photo
            .and_then(|photo| photo.taken_date_time)
            .unwrap_or(drive_item.created_date_time);

        let datetime = DateTime::parse_from_rfc3339(&datetime_string)?;
        let image = drive_item.image.ok_or(Error::from(OnedriveError::MissingImageMetadata))?;

        Ok(
            PhotoMetaData {
                id: drive_item.id,
                name: drive_item.name,
                created_date_time: datetime,
                width: image.width,
                height: image.height,
                location: drive_item.location,
                size: drive_item.size
            }
        )
    }
}

/// Retrieve a singular photo by ID
pub async fn get_photo(photo_id: String, access_token: String) -> Res<PhotoMetaData> {
    Ok(
        make_request::<DriveItem>(
            &format!("{PHOTOS_ENDPOINT}{photo_id}"),
            access_token,
            vec![]
        ).await?
        .try_into()?
    )
}

/// An album item that is not a usable photo, and why
#[derive(Debug, Clone)]
pub struct SkippedItem {
    pub name: String,
    pub reason: String
}

/// Retrieve photos from an album
pub async fn get_photos(album_id: String, access_token: String) -> Res<Vec<PhotoMetaData>> {
    Ok(get_photos_reporting_skipped(album_id, access_token).await?.0)
}

/// Retrieve photos from an album, along with every item that was left out
/// (videos, files without image metadata, items that could not be read).
///
/// Each item is read on its own, so one the API describes unexpectedly is
/// skipped and reported instead of failing its whole page — which, since the
/// listing stops at the first failed page, used to lose every photo after it.
pub async fn get_photos_reporting_skipped(
    album_id: String,
    access_token: String
) -> Res<(Vec<PhotoMetaData>, Vec<SkippedItem>)> {
    let mut photos = Vec::new();
    let mut skipped = Vec::new();
    let mut next_url: Option<String> = Some(format!("{PHOTOS_ENDPOINT}{album_id}/children"));

    while let Some(url) = &next_url {
        let graph_collection = make_request::<GraphCollection<serde_json::Value>>(
            url,
            access_token.clone(),
            vec![]
        ).await?;

        // Parse pagination
        next_url = graph_collection.next_link;

        for value in graph_collection.value {
            let name = value.get("name")
                .and_then(|name| name.as_str())
                .unwrap_or("(unnamed item)")
                .to_string();

            let photo = serde_json::from_value::<DriveItem>(value)
                .map_err(Error::from)
                .and_then(PhotoMetaData::try_from);

            match photo {
                Ok(photo) => photos.push(photo),
                Err(error) => skipped.push(SkippedItem {
                    name,
                    reason: format!("{error:?}")
                })
            }
        }
    }

    Ok((photos, skipped))
}
