//! Synchronisation of the display's albums with OneDrive.
//!
//! A sync renews every user's login, lists each album's photos into the
//! database, then downloads the files of any photo that does not have them. It
//! runs as one background task that reports each step as it happens, so the
//! display can put new photos into rotation the moment they are available and
//! the control applications can show exactly what is going on.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use futures_util::{Stream, StreamExt};
use onedrive_albums::api::photos::{SkippedItem, get_photos_reporting_skipped};
use tokio::sync::Semaphore;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::task::JoinSet;
use tokio_stream::wrappers::UnboundedReceiverStream;

use crate::backend::database::authentication_storage::Authentication;
use crate::backend::database::sql::{Album, Photo, SQL, User};
use crate::backend::directories::image::ReflectionImage;
use crate::backend::directories::storage::Storage;
use crate::backend::networking::network_message::SyncPhase;
use crate::error::{Error, Res};

/// Everything a sync reports while it runs
#[derive(Clone, Debug)]
pub enum SyncEvent {
    Phase(SyncPhase),
    Log { error: bool, text: String },

    // Users whose need to sign in again changed while renewing logins
    UsersChanged(Vec<User>),

    // New photo records for this album are now in the database
    AlbumUpdated(Album),

    // A photo's files finished downloading
    Downloaded(Photo),

    // An album's stored details changed (its item count after listing)
    AlbumInfo(Album),

    // For every album: (user_id, album_id, photos downloaded, photos listed)
    AlbumCounts(Vec<(String, String, u32, u32)>),

    // Always the last event: photos new to the display, problems logged
    Finished { new_photos: u32, errors: u32 },
}

/// Start a sync, returning the stream of what it does.
///
/// The work runs on its own task, so the stream only carries reports and the
/// sync itself is unaffected by how quickly they are handled.
pub fn run_sync(download_permit: Arc<Semaphore>) -> impl Stream<Item = SyncEvent> {
    futures_util::stream::once(async move {
        let (sender, receiver) = unbounded_channel();
        tokio::spawn(sync(download_permit, Reporter { sender, errors: 0 }));
        UnboundedReceiverStream::new(receiver)
    })
    .flatten()
}

/// Sends events, counting the problems reported along the way
struct Reporter {
    sender: UnboundedSender<SyncEvent>,
    errors: u32,
}

impl Reporter {
    fn send(&self, event: SyncEvent) {
        // The display dropping the stream is no reason to abandon the sync:
        // the database and files it produces are still wanted.
        let _ = self.sender.send(event);
    }

    fn phase(&self, phase: SyncPhase) {
        self.send(SyncEvent::Phase(phase));
    }

    fn log(&self, text: impl Into<String>) {
        let text = text.into();
        println!("Sync: {text}");
        self.send(SyncEvent::Log { error: false, text });
    }

    fn error(&mut self, text: impl Into<String>) {
        let text = text.into();
        eprintln!("Sync error: {text}");
        self.errors += 1;
        self.send(SyncEvent::Log { error: true, text });
    }
}

fn user_label(user: &User) -> String {
    user.name.clone()
        .or_else(|| user.email.clone())
        .unwrap_or_else(|| user.id.clone())
}

async fn sync(download_permit: Arc<Semaphore>, mut reporter: Reporter) {
    reporter.log("Sync started");

    // 1. Renew logins. A user whose login is refused is skipped for the rest
    //    of this sync rather than failing again at every album and photo.
    reporter.phase(SyncPhase::RefreshingLogins);

    let mut refused: HashSet<String> = HashSet::new();
    match Authentication::refresh_all().await {
        Ok(summary) => {
            for (user, error) in &summary.failures {
                refused.insert(user.id.clone());
                reporter.error(format!(
                    "Could not renew the login for {}: {error}. Sign in again if this persists.",
                    user_label(user)
                ));
            }
            reporter.send(SyncEvent::UsersChanged(summary.changed));
        },
        Err(error) => reporter.error(format!("Could not read users: {error}")),
    }

    // 2. List every album's photos into the database
    let mut new_photos = 0;

    let albums = match SQL::select_all_albums().await {
        Ok(albums) => albums,
        Err(error) => {
            reporter.error(format!("Could not read albums: {error}"));
            Vec::new()
        }
    };

    if albums.is_empty() {
        reporter.log("No albums have been added yet");
    }

    let album_count = albums.len() as u32;
    for (index, album) in albums.iter().enumerate() {
        reporter.phase(SyncPhase::ListingAlbums(index as u32, album_count));

        if refused.contains(&album.user_id) {
            reporter.error(format!(
                "Skipped album \"{}\": its owner needs to sign in again",
                album.name
            ));
            continue;
        }

        match list_album(album).await {
            Ok((total, new, skipped)) => {
                new_photos += new;

                // Keep the album's item count current; it was only ever the
                // count at the moment the album was added.
                let updated = Album { num_items: Some(total as i64), ..album.clone() };
                if updated.num_items != album.num_items
                    && SQL::insert_or_update_album(updated.clone()).await.is_ok()
                {
                    reporter.send(SyncEvent::AlbumInfo(updated));
                }

                reporter.log(format!("Album \"{}\": {total} photos, {new} new", album.name));
                if !skipped.is_empty() {
                    reporter.log(format!(
                        "Album \"{}\": left out {} item(s) that are not usable photos ({})",
                        album.name,
                        skipped.len(),
                        summarise_skipped(&skipped)
                    ));
                }
                if new > 0 {
                    reporter.send(SyncEvent::AlbumUpdated(album.clone()));
                }
            },
            Err(error) => reporter.error(format!(
                "Could not list album \"{}\": {error}",
                album.name
            )),
        }
    }

    // 3. Download every photo whose files are missing
    let missing = match photos_missing_files().await {
        Ok((missing, counts)) => {
            reporter.send(SyncEvent::AlbumCounts(counts));
            missing
        },
        Err(error) => {
            reporter.error(format!("Could not check downloaded files: {error}"));
            Vec::new()
        }
    };

    let (missing, skipped): (Vec<Photo>, Vec<Photo>) = missing
        .into_iter()
        .partition(|photo| !refused.contains(&photo.user_id));

    if !skipped.is_empty() {
        reporter.error(format!(
            "Skipped downloading {} photo(s) whose owner needs to sign in again",
            skipped.len()
        ));
    }

    if missing.is_empty() {
        reporter.log("Every photo is downloaded");
    } else {
        download_all(missing, download_permit, &mut reporter).await;
    }

    let errors = reporter.errors;
    reporter.log(format!(
        "Sync finished: {new_photos} new photo(s), {errors} problem(s)"
    ));
    reporter.phase(SyncPhase::Idle);
    reporter.send(SyncEvent::Finished { new_photos, errors });
}

/// Group skipped items by reason, with an example name for each:
/// `3 × MissingImageMetadata (e.g. clip.mov)`.
fn summarise_skipped(skipped: &[SkippedItem]) -> String {
    let mut reasons: Vec<(String, usize, String)> = Vec::new();
    for item in skipped {
        match reasons.iter_mut().find(|(reason, ..)| *reason == item.reason) {
            Some((_, count, _)) => *count += 1,
            None => reasons.push((item.reason.clone(), 1, item.name.clone())),
        }
    }
    reasons
        .into_iter()
        .map(|(reason, count, example)| format!("{count} × {reason} (e.g. {example})"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// List one album's photos from OneDrive into the database, returning how
/// many it holds, how many of those are new, and the items left out.
async fn list_album(album: &Album) -> Res<(u32, u32, Vec<SkippedItem>)> {
    let mut user = SQL::select_user_by_id(album.user_id.clone())
        .await?
        .ok_or(Error::NoSuchUserInDatabase)?;
    let access_token = Authentication::get_access_token(&mut user).await?;

    let known: HashSet<String> = SQL::select_photos_by_album(album.id.clone(), album.user_id.clone())
        .await?
        .into_iter()
        .map(|photo| photo.id)
        .collect();

    let (photos, skipped) = get_photos_reporting_skipped(album.id.clone(), access_token).await?;
    let total = photos.len() as u32;
    let mut new = 0;

    // TODO remove photos that have been deleted from the album
    for photo in photos {
        if !known.contains(&photo.id) {
            new += 1;
        }

        SQL::insert_or_update_photo(&Photo {
            id: photo.id,
            album_id: album.id.clone(),
            user_id: album.user_id.clone(),
            name: photo.name,
            created_date_time: photo.created_date_time.timestamp(),
            width: photo.width as i64,
            height: photo.height as i64,
            latitude: photo.location.as_ref().map(|loc| loc.latitude),
            longitude: photo.location.as_ref().map(|loc| loc.longitude),
            altitude: photo.location.as_ref().and_then(|loc| loc.altitude),
            size: Some(photo.size as i64)
        }).await?;
    }

    Ok((total, new, skipped))
}

/// Every photo in the database missing its image or its thumbnail, and for
/// each album (user_id, album_id, photos downloaded, photos listed)
async fn photos_missing_files() -> Res<(Vec<Photo>, Vec<(String, String, u32, u32)>)> {
    let storage = Storage::get_storage()?;
    let mut missing = Vec::new();
    let mut counts: HashMap<(String, String), (u32, u32)> = HashMap::new();

    for photo in SQL::select_all_photos().await? {
        let (photo_path, thumbnail_path) = storage
            .get_photo_path(&photo.user_id, &photo.album_id, &photo.name)
            .await?;

        let exists = tokio::fs::try_exists(photo_path).await?
            && tokio::fs::try_exists(thumbnail_path).await?;

        let count = counts
            .entry((photo.user_id.clone(), photo.album_id.clone()))
            .or_insert((0, 0));
        count.1 += 1;

        if exists {
            count.0 += 1;
        } else {
            missing.push(photo);
        }
    }

    let counts = counts
        .into_iter()
        .map(|((user_id, album_id), (downloaded, listed))| (user_id, album_id, downloaded, listed))
        .collect();

    Ok((missing, counts))
}

/// How many times a download refused for sending too many requests is tried
/// again, waiting twice as long each time from the first delay.
const THROTTLE_RETRIES: u32 = 4;
const THROTTLE_FIRST_DELAY: std::time::Duration = std::time::Duration::from_secs(10);

/// Whether OneDrive refused a request for arriving too fast (429) or for
/// being briefly unavailable (503): both clear up if the request is repeated
/// a little later.
fn is_throttled(error: &Error) -> bool {
    use onedrive_albums::api::OnedriveError;
    match error {
        Error::OneDriveError(onedrive_albums::error::Error::OnedriveError(error)) => {
            matches!(**error, OnedriveError::Refused(429 | 503, _))
        },
        _ => false,
    }
}

/// Download `photos`, at most as many at once as `download_permit` allows,
/// reporting each as it completes.
async fn download_all(photos: Vec<Photo>, download_permit: Arc<Semaphore>, reporter: &mut Reporter) {
    let total = photos.len() as u32;
    reporter.log(format!("Downloading {total} photo(s)"));
    reporter.phase(SyncPhase::Downloading(0, 0, total));

    // Each photo's owner, looked up once
    let mut users: HashMap<String, Res<User>> = HashMap::new();
    for photo in &photos {
        if !users.contains_key(&photo.user_id) {
            let user = SQL::select_user_by_id(photo.user_id.clone())
                .await
                .and_then(|user| user.ok_or(Error::NoSuchUserInDatabase));
            users.insert(photo.user_id.clone(), user);
        }
    }

    let mut downloads = JoinSet::new();
    let (mut done, mut failed) = (0, 0);

    for photo in photos {
        match users.get(&photo.user_id) {
            Some(Ok(user)) => {
                let user = user.clone();
                let permit = download_permit.clone();
                downloads.spawn(async move {
                    let mut retries = 0;
                    loop {
                        let result = async {
                            let permit = permit.clone().acquire_owned().await?;

                            // Fetched per download rather than once up front: a
                            // large album takes longer to download than an
                            // access token lasts, and this renews it as needed.
                            let mut user = user.clone();
                            let token = Authentication::get_access_token(&mut user).await?;

                            ReflectionImage::download(permit, token, photo.clone()).await
                        }.await;

                        match result {
                            Err(error) if is_throttled(&error) && retries < THROTTLE_RETRIES => {
                                tokio::time::sleep(THROTTLE_FIRST_DELAY * 2_u32.pow(retries)).await;
                                retries += 1;
                            },
                            result => return (photo, result, retries),
                        }
                    }
                });
            },
            Some(Err(error)) => {
                failed += 1;
                reporter.error(format!("Could not download {}: {error}", photo.name));
            },
            None => failed += 1,
        }
    }

    reporter.phase(SyncPhase::Downloading(done, failed, total));

    while let Some(joined) = downloads.join_next().await {
        match joined {
            Ok((photo, Ok(()), retries)) => {
                done += 1;
                if retries == 0 {
                    reporter.log(format!("Downloaded {}", photo.name));
                } else {
                    reporter.log(format!(
                        "Downloaded {} (after {retries} retry/retries: OneDrive asked to slow down)",
                        photo.name
                    ));
                }
                reporter.send(SyncEvent::Downloaded(photo));
            },
            Ok((photo, Err(error), _)) => {
                failed += 1;
                reporter.error(format!("Could not download {}: {error}", photo.name));
            },
            Err(error) => {
                failed += 1;
                reporter.error(format!("A download task failed: {error}"));
            },
        }
        reporter.phase(SyncPhase::Downloading(done, failed, total));
    }
}
