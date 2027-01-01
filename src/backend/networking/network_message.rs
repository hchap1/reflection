use rkyv::Archive;
use rkyv::Deserialize;
use rkyv::Serialize;

use crate::backend::database::authentication_storage::Authentication;
use crate::backend::database::settings::Appearance;
use crate::backend::database::sql::Album;
use crate::backend::database::sql::User;
use crate::backend::database::sql::Photo;
use crate::backend::directories::image::ReflectionImage;

/// User, without a token
#[derive(Clone, Debug, Archive, Serialize, Deserialize)]
#[rkyv(derive(Debug))]
pub struct ObfuscatedUser {
    pub id: String,
    pub name: Option<String>,
    pub email: Option<String>,
    pub expiry_date_time: i64,

    // Microsoft refused this user's stored login the last time the display
    // tried to renew it, so nothing of theirs can sync until someone signs in
    // again (see `ControlToDisplay::Reauthenticate`). `expiry_date_time` cannot
    // show this: it is the expiry of a one-hour access token, long past for a
    // healthy login between refreshes.
    pub needs_sign_in: bool
}

impl From<User> for ObfuscatedUser {
    fn from(user: User) -> Self {
        Self {
            needs_sign_in: Authentication::needs_sign_in(&user.id),
            id: user.id,
            name: user.name,
            email: user.email,
            expiry_date_time: user.expiry_date_time
        }
    }
}

/// What the display's synchronisation with OneDrive is doing right now
#[derive(Clone, Debug, PartialEq, Archive, Serialize, Deserialize)]
#[rkyv(derive(Debug))]
pub enum SyncPhase {
    Idle,
    // Renewing each user's access token
    RefreshingLogins,
    // Listing the photos of each album: (albums done, albums in all)
    ListingAlbums(u32, u32),
    // Downloading photos whose files are missing: (done, failed, in all)
    Downloading(u32, u32, u32),
}

/// A snapshot of the synchronisation, sent whenever it changes
#[derive(Clone, Debug, PartialEq, Archive, Serialize, Deserialize)]
#[rkyv(derive(Debug))]
pub struct SyncStatus {
    pub phase: SyncPhase,

    // Seconds until the next scheduled sync, counted from when this status was
    // sent (relative, so the two machines' clocks need not agree). None while
    // polling has not started — no login has worked yet since start-up.
    pub next_sync_in_secs: Option<u64>,

    // Outcome of the most recent completed sync, if any: how long ago it
    // finished in seconds (relative, as above), photos new to the display,
    // and the number of problems logged.
    pub last_finished_secs_ago: Option<u64>,
    pub last_new_photos: u32,
    pub last_errors: u32,
}

/// Disk space used by the display application, and left on its disk, in bytes
#[derive(Clone, Copy, Debug, PartialEq, Archive, Serialize, Deserialize)]
#[rkyv(derive(Debug))]
pub struct StorageUsage {
    // Everything in the display's data directory: photos, database, downloads
    pub reflection_bytes: u64,
    // The photos alone (originals, thumbnails and display-sized copies)
    pub photo_bytes: u64,
    // Space left on the disk holding the data directory, for this user
    pub disk_available: u64,
    pub disk_total: u64,
}

/// One line of the display's sync activity log
#[derive(Clone, Debug, PartialEq, Archive, Serialize, Deserialize)]
#[rkyv(derive(Debug))]
pub struct SyncLogEntry {
    // Seconds ago this happened, as of sending
    pub secs_ago: u64,
    pub error: bool,
    pub text: String,
}

// TODO SECURITY

// Communication channel between display / control application
#[derive(Clone, Debug, Archive, Serialize, Deserialize)]
#[rkyv(derive(Debug))]
pub enum ControlToDisplay {
    
    // Request state
    // The control application has just connected
    // Therefore, it needs to know the state of the display application
    // This includes:
    // - User, AuthState
    // - Album, Owner
    // - Selected Album
    RequestUsers,

    // When request albums is called, every time an album is received a request
    // to get the cover of the album should be sent
    RequestAlbums,
    RequestActive,

    // Authentication: TODO Security
    // It is IMPERATIVE that the display application immediately use this token
    // This is because it has a very limited lifetime
    // TOKEN, PKCE_VERIFIER
    Authenticated(String, String),

    // Request the cover image of an album
    // If this doesn't exist, give a random one (or None)
    // This expects a single
    // - Photo, Option<Thumbnail>
    RequestAlbumCover(Album),

    // Request all photos in an album
    // This expects a stream of both
    // - Photo
    // - Photo, Thumbnail
    // If no thumbnail exists, never send the second packet
    RequestPhotosInAlbum(Album),

    // Tell the display application which albums to show: any number, their
    // photos shuffled together when there is more than one; none clears the
    // screen. The display echoes the result back as SelectedAlbums.
    SetActiveAlbums(Vec<Album>),

    // Request the albums owned by a User, so that the control application
    // Can select to add an album to the database
    RequestAlbumsBelongingToUser(ObfuscatedUser),
    AddAlbum(Album),

    // Ask the display application for the current timing settings
    // This expects a single SettingsInformation in response
    RequestSettings,

    // Set the display timing settings: (period, blur_duration), both in seconds.
    // The display application clamps these before storing them, and echoes back
    // the clamped result so the control application's sliders stay in sync.
    SetSettings(f32, f32),

    // Liveness probe. The transport gives no connection-state signal of its own,
    // so the control application polls with this and treats the arrival of any
    // packet (Pong included) as proof the link is still up.
    Ping,

    // Sign an existing user in again, replacing a login Microsoft no longer
    // accepts: USER_ID, TOKEN, PKCE_VERIFIER.
    // Unlike `Authenticated`, the display checks the account signed in to is
    // the one named, and refuses it otherwise, so choosing the wrong account
    // in the browser cannot quietly add a second user while the first stays
    // broken. Answered with UserInformation, or AuthenticationRejected.
    Reauthenticate(String, String, String),

    // Ask for the current SyncStatus and the recent sync activity log.
    // Answered with one SyncStatus followed by a SyncLog per remembered entry.
    RequestSyncStatus,

    // Start a sync now rather than waiting for the next scheduled one. If one
    // is already running, another follows straight after it.
    SyncNow,

    // Change how photos are presented (fill mode, overlays). Applied at once,
    // saved, and echoed back as AppearanceInformation.
    SetAppearance(Appearance),

    // Shuffle the active album's order and switch to a random photo now
    Shuffle,

    // Switch the screen on (true) or off (false) now. Holds until the screen
    // schedule next changes over, if it is on.
    SetScreen(bool),
}

#[derive(Clone, Debug, Archive, Serialize, Deserialize)]
#[rkyv(derive(Debug))]
pub enum DisplayToControl {
    
    // Responses to 'RequestState'

    // UserInformation
    // The state of the authentication can be derived from the expiry
    // This serves to give the control application a basis to work off
    // The control application may choose to reauthenticate a 'dead' user
    // The control application may remove a user or add a new one
    // The control application may also manage albums per user.
    // This is sent whenever a new user is acquired
    UserInformation(ObfuscatedUser),

    // AlbumInformation
    // Provide the state of a current album, including the corresponding user id
    // It is expected that the user for each album have been transmitted previously
    // This is sent whenever a new album is added, OR a state is requested
    AlbumInformation(Album),

    // The albums being shown. Sent whenever they change, or are requested
    SelectedAlbums(Vec<Album>),

    // Response to RequestAlbumCover
    // This includes the thumbnail bytes
    ReturnAlbumCover(Album, ReflectionImage),

    // Response to RequestPhotosInAlbum
    ReturnPhoto(Photo),
    ReturnPhotoWithThumbnail(Photo, ReflectionImage),

    // When the active photo changes, send the change to the control application
    ActivePhoto(Photo, ReflectionImage),

    // Return the albums owned by a user
    ReturnAlbumsBelongingToUser(Album, bool),

    // The current timing settings: (period, blur_duration), both in seconds.
    // Sent in response to RequestSettings / SetSettings, always post-clamping.
    SettingsInformation(f32, f32),

    // Reply to Ping
    Pong,

    // A sign-in sent by the control application (`Authenticated` or
    // `Reauthenticate`) did not succeed; the text says why, for display.
    AuthenticationRejected(String),

    // The synchronisation's state changed. Broadcast to every control
    // application, and sent in answer to RequestSyncStatus.
    SyncStatus(SyncStatus),

    // A line of sync activity, broadcast as it happens
    SyncLog(SyncLogEntry),

    // How much of an album the display holds: USER_ID, ALBUM_ID, photos
    // downloaded, photos listed. The display's own count, so it is right
    // whatever this control application has or has not been sent. Sent after
    // each sync, as each download lands, and in answer to RequestAlbums.
    AlbumProgress(String, String, u32, u32),

    // Disk space used and left on the display. Measured at start-up and after
    // every sync; broadcast then, and sent in answer to RequestSyncStatus.
    StorageUsage(StorageUsage),

    // How photos are presented. Sent in answer to RequestSettings, and to
    // every control application when it changes.
    AppearanceInformation(Appearance),

    // Whether the screen is on, and whether that is a manual override of the
    // schedule. Sent on change, and in answer to RequestSyncStatus.
    ScreenStatus(bool, bool),
}
