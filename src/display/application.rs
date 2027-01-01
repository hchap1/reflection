use std::sync::Arc;
use std::sync::Mutex;
use std::time::Instant;

use bytes::Bytes;
use iced::widget::{container, Shader};
use crate::display::slideshow::{self, Slide, Slideshow, Texture};
use crate::display::screen;
use iced::{
    Element,
    Length,
    Subscription,
    Task
};

use lan_tcp::networking::node::Destination;
use lan_tcp::networking::node::Node;
use lan_tcp::networking::node::RecvPacket;
use lan_tcp::networking::node::SendPacket;
use futures_util::StreamExt;
use tokio::sync::Semaphore;
use tokio_stream::wrappers::{IntervalStream, ReceiverStream};
use rkyv::to_bytes;

use crate::IDENTIFIER;
use crate::PORT;
use crate::backend::database::authentication_storage::Authentication;
use crate::backend::database::database_backend::Database;
use crate::backend::database::sql::Album;
use crate::backend::database::sql::Photo;
use crate::backend::database::sql::SQL;
use crate::backend::database::settings::{Appearance, Settings};
use crate::backend::directories::image::{PREVIEW_SIZE, ReflectionImage};
use crate::backend::networking::network_message::DisplayToControl;
use crate::backend::networking::network_message::{StorageUsage, SyncLogEntry, SyncPhase, SyncStatus};
use crate::backend::directories::storage::Storage;
use crate::display::check_all::{SyncEvent, run_sync};
use crate::display::process_packet::process_packet;
use crate::error::Error;

#[derive(Clone, Debug)]
pub enum AuthenticatedMessage {
    Download(Photo)
}

#[derive(Clone, Debug)]
pub enum Message {
    None,

    // Initialise database and networking
    Initialise,
    DatabaseReady,
    RestoreActiveAlbum,
    RunAuthentication,
    AuthenticationReady,
    AuthenticationFailed(Error),
    StartServer,
    ServerStartFailed(Error),
    NodeCreated(Arc<Node>),

    // The server task stopped of its own accord — see the handler for why this
    // is not the same thing as the process losing networking.
    ServerDied,

    // Incoming TCP packet (recv packet)
    RecvPacket(RecvPacket),

    // Send to all Control applications
    Send(DisplayToControl),

    // Produce many messages all at once,
    Batch(Vec<Message>),

    // Load and send thumbnail to the control application
    SendThumbnail(Photo),

    // Messages that require authentication
    // Run an authenticated messaged by user_id
    Authenticate(AuthenticatedMessage, String),
    AuthenticatedMessage(String, AuthenticatedMessage),
    DownloadComplete(Photo),

    // Timing settings
    SettingsLoaded(Settings),
    ApplySettings(f32, f32),

    // Overlay switches restored from the database, or changed by a control
    // application
    AppearanceLoaded(Appearance),
    ApplyAppearance(Appearance),

    // Shuffle the album's order and switch to a random photo now
    Shuffle,

    // Bring the screen's power in line with the schedule and any manual
    // override; a manual sleep (false) or wake (true); a switch completed
    ScreenTick,
    SetScreen(bool),
    ScreenPowered(bool, Result<&'static str, String>),

    // Advance the crossfade between the outgoing and incoming photo
    FadeTick,

    // The active album has been changed
    AlbumChange(Vec<Album>),
    AlbumChangeByIDs(Vec<(String, String)>),
    ReloadPhotosInActive(Vec<Photo>),
    LoadNextImage,
    ImageDataLoaded(Box<LoadedSwitch>),
    SwitchFailed(u64),

    // Decode the following photo ahead of time, once the screen has settled
    PreloadNext,
    NextImageLoaded(u64, usize, ReflectionImage),
    NextImageUnavailable(u64),
    
    // Request a synchronisation with OneDrive
    SynchronisePhotos,

    // A report from the running synchronisation
    SyncEvent(SyncEvent),

    // Send the current SyncStatus to every control application
    BroadcastSyncStatus,

    // Measure disk usage, and the measurement once taken
    MeasureStorage,
    StorageMeasured(StorageUsage),

    // Add photos newly recorded in the database to the album on screen:
    // (album_id, user_id, every photo the database holds for that album)
    MergeActiveAlbum(Album),
    MergePhotosInActive(String, String, Vec<Photo>),

    // Tell control applications about users whose login status changed
    BroadcastUsers(Vec<crate::backend::database::sql::User>),
    
    Error(Error),

}

/// Everything a completed image switch produces: the photo to show now, its
/// blurred backdrop, a small preview for the control applications, and the
/// next photo decoded ahead of time.
///
/// Grouped into a struct (and boxed in the message) because these are always
/// produced and consumed together, and a seven-field message variant would
/// otherwise be passed around positionally.
#[derive(Clone, Debug)]
pub struct LoadedSwitch {
    pub generation: u64,
    pub current_idx: usize,
    pub current: ReflectionImage,
    pub background: Texture,
    pub preview: ReflectionImage,
}

/// A photo on screen: its textures, and its record for the overlays
#[derive(Clone, Debug)]
struct Shown {
    photo: Texture,
    backdrop: Texture,
    record: Option<Photo>,
}

impl Shown {
    fn slide(&self) -> Slide {
        Slide {
            photo: self.photo.clone(),
            backdrop: self.backdrop.clone(),
            location: self.record.as_ref().and_then(|photo| {
                Some((photo.latitude? as f32, photo.longitude? as f32))
            }),
        }
    }

    fn date(&self) -> Option<String> {
        self.record
            .as_ref()
            .map(|photo| slideshow::format_date(photo.created_date_time))
    }
}

/// The grid of tile mode: two by two, with thin black gaps
const TILE_COUNT: usize = 4;
const TILE_GAP: f32 = 6.0;
/// Overlays are drawn smaller in a tile than full screen
const TILE_OVERLAY_SCALE: f32 = 0.6;

/// An in-progress crossfade in one tile (the whole screen outside tile mode)
/// from the photo previously there to the one there now. The outgoing photo
/// is held here (rather than being dropped as soon as the new photo loads) so
/// both can be drawn while the fade runs; None fades up from black.
struct Fade {
    started: Instant,
    duration: std::time::Duration,
    tile: usize,
    previous: Option<Shown>,
    // Whether this switch added a line to the travel trail, which is then
    // drawn out in step with the fade
    trail_grew: bool,
}

/// Hops shorter than this (km) are the same place, and draw no travel line
const TRAIL_MIN_HOP_KM: f32 = 50.0;
/// The most travel lines kept; the oldest goes when another is added
pub const TRAIL_MAX: usize = 12;

/// Great-circle distance in km between two (latitude, longitude) points
fn distance_km(a: (f32, f32), b: (f32, f32)) -> f32 {
    let (lat_a, lon_a) = (a.0.to_radians(), a.1.to_radians());
    let (lat_b, lon_b) = (b.0.to_radians(), b.1.to_radians());
    let h = ((lat_b - lat_a) / 2.0).sin().powi(2)
        + lat_a.cos() * lat_b.cos() * ((lon_b - lon_a) / 2.0).sin().powi(2);
    2.0 * 6371.0 * h.sqrt().min(1.0).asin()
}

/// How often the screen's power is checked against its schedule
const SCREEN_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(20);

/// How long to keep drawing frames after a crossfade has finished.
///
/// Ending a fade drops the outgoing photo's handles, and the renderer frees the
/// atlas space they occupied. A frame drawn while that is in progress can come
/// out damaged — and because a still photo needs no redraws, that damaged frame
/// would otherwise stay on screen until the next photo change several seconds
/// later. Continuing to draw briefly guarantees the last frame the viewer is
/// left looking at is a correct one.
const SETTLE_DURATION: std::time::Duration = std::time::Duration::from_millis(500);

/// How long to wait before the first retry of a failed server start, and the
/// ceiling the backoff climbs to. Retries continue indefinitely — a photo frame
/// left running should heal itself whenever the network eventually appears,
/// without anyone needing to intervene.
const SERVER_RETRY_MIN: std::time::Duration = std::time::Duration::from_secs(1);
const SERVER_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(30);

/// How long to wait before retrying authentication, and the ceiling its backoff
/// climbs to.
///
/// Authentication needs the internet, which after a power cut is routinely not
/// available yet when the desktop session — and with it this application —
/// starts. It must therefore be able to fail without that being terminal.
const AUTH_RETRY_MIN: std::time::Duration = std::time::Duration::from_secs(2);
const AUTH_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(60);

/// How often the albums are checked against OneDrive for new photos.
///
/// Each check lists every album, so it is kept well clear of Graph's rate
/// limits, while a photo added from a phone still shows up within minutes. It
/// also renews access tokens as they near expiry, which keeps the long-lived
/// refresh tokens in regular use.
const SYNC_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5 * 60);

impl Fade {
    /// 0.0 at the start of the fade, 1.0 once it has finished.
    fn progress(&self) -> f32 {
        let duration = self.duration.as_secs_f32();
        if duration <= 0.0 {
            return 1.0;
        }
        (self.started.elapsed().as_secs_f32() / duration).clamp(0.0, 1.0)
    }

    fn is_complete(&self) -> bool {
        self.progress() >= 1.0
    }
}

pub struct Application {
    node: Option<Arc<Node>>,
    // The albums being shown, their photos mixed together in `photos_in_album`
    pub active_albums: Vec<Album>,
    download_permit: Arc<Semaphore>,

    // Photo cycling period and crossfade duration, persisted in the database
    // and editable from the control application.
    pub settings: Settings,
    pub appearance: Appearance,
    fade: Option<Fade>,

    // Deadline until which frames keep being drawn after a crossfade ends.
    // See `SETTLE_DURATION`.
    settling_until: Option<Instant>,

    // Current backoff between attempts to start the server
    server_retry_delay: std::time::Duration,

    // Current backoff between attempts to authenticate
    auth_retry_delay: std::time::Duration,

    // Periodic synchronisation. Only one sync runs at a time; a request made
    // while one is running (a new album, a new login, the sync button) is
    // remembered and run straight after, rather than dropped until the next
    // poll.
    sync_in_flight: bool,
    sync_pending: bool,
    sync_phase: SyncPhase,

    // When the next scheduled sync is due: SYNC_INTERVAL after the previous
    // one finished, so a manual sync also pushes the next one back. None
    // until the first sync completes, which starts polling.
    next_sync_at: Option<Instant>,

    // When the last sync finished, the photos it found, the problems it hit
    last_sync: Option<(Instant, u32, u32)>,

    // Recent sync activity, oldest first, replayed to control applications as
    // they connect so the history is visible, not just what happens next.
    pub sync_log: std::collections::VecDeque<(Instant, bool, String)>,

    // Per album (user_id, album_id): photos downloaded, photos listed.
    // Counted by each sync and kept current as downloads land.
    pub album_counts: std::collections::HashMap<(String, String), (u32, u32)>,

    // The latest disk usage measurement, if one has been taken
    pub storage_usage: Option<StorageUsage>,

    // Cycle timing. `cycle_generation` and `first_delay` together identify the
    // current cycling timer; changing either rebuilds the subscription. They are
    // recomputed only when a photo changes or the period changes, so the
    // subscription stays stable in between rather than being torn down on every
    // update. `last_switch` anchors the cycle so a new period is measured from
    // when the current photo actually appeared.
    last_switch: Instant,
    cycle_generation: u64,
    first_delay: std::time::Duration,

    // Manage display
    pub photos_in_album: Arc<Mutex<Vec<Photo>>>,
    pub current_photo_idx: Option<usize>,
    // The photos on screen: only `focus` outside tile mode, one per tile in
    // it. `focus` is where the latest photo went; in tile mode each switch
    // fills an empty tile, or replaces the one after `focus`.
    tiles: [Option<Shown>; TILE_COUNT],
    focus: usize,

    // Travel lines between the places photos were taken, oldest first, as
    // ((latitude, longitude), (latitude, longitude)), and the last place a
    // photo was taken. A hop within TRAIL_MIN_HOP_KM of the last place, or
    // retracing a line already drawn, adds nothing.
    trail: std::collections::VecDeque<((f32, f32), (f32, f32))>,
    last_place: Option<(f32, f32)>,

    // Screen power. None until first set, so a screen left off by an earlier
    // run is switched back on. `screen_override` is a manual sleep or wake:
    // what was asked, and whether the schedule wanted the screen on then; it
    // lapses when the schedule next changes over.
    screen_on: Option<bool>,
    screen_switching: bool,
    screen_override: Option<(bool, bool)>,
    next_photo_idx: Option<usize>,
    next_handle: Option<ReflectionImage>,

    // GPU-bound copies of the upcoming photo, uploaded ahead of time so the
    // crossfade never waits on an upload (see `slideshow`). `next_gpu` pairs
    // with `next_handle`; `switch_gpu` is the same texture carried through a
    // switch in flight, with the index it belongs to.
    next_gpu: Option<Texture>,
    switch_gpu: Option<(usize, Texture)>,

    // Guards against overlapping / stale image switches (e.g. a switch that's
    // still decoding when the next tick fires, or one that belongs to an album
    // that has since been replaced).
    switch_in_flight: bool,
    switch_generation: u64,

    // Guards against stacking up lookahead decodes
    preload_in_flight: bool
}

impl Default for Application {
    fn default() -> Self {
        Self::new()
    }
}

impl Application {
    /// Build a new Application initial state
    pub fn new() -> Self {
        Self {
            node: None,
            active_albums: Vec::new(),
            // Kept low: OneDrive starts refusing requests (429) well before ten
            // full-size downloads at once, and the Pi gains little from more.
            download_permit: Arc::new(Semaphore::new(4)),
            settings: Settings::default(),
            appearance: Appearance::default(),
            fade: None,
            last_switch: Instant::now(),
            cycle_generation: 0,
            first_delay: Settings::default().period_duration(),
            photos_in_album: Arc::new(Mutex::new(Vec::new())),
            current_photo_idx: None,
            tiles: Default::default(),
            focus: 0,
            trail: std::collections::VecDeque::new(),
            last_place: None,
            screen_on: None,
            screen_switching: false,
            screen_override: None,
            next_photo_idx: None,
            next_handle: None,
            next_gpu: None,
            switch_gpu: None,
            switch_in_flight: false,
            switch_generation: 0,
            preload_in_flight: false,
            settling_until: None,
            server_retry_delay: SERVER_RETRY_MIN,
            auth_retry_delay: AUTH_RETRY_MIN,
            sync_in_flight: false,
            sync_pending: false,
            sync_phase: SyncPhase::Idle,
            next_sync_at: None,
            last_sync: None,
            sync_log: std::collections::VecDeque::new(),
            album_counts: std::collections::HashMap::new(),
            storage_usage: None
        }
    }
    
    /// Handle the internal state of the application
    pub fn update(&mut self, message: Message) -> Task<Message> {
        
        match message {

            // Called from the creation of the application
            // Used to gain asynchronous context for initialisation
            Message::Initialise => {
                Task::batch(vec![
                    Task::future(Database::initialise())
                    .map(|res| match res {
                        Ok(()) => Message::DatabaseReady,
                        Err(e) => Message::Error(e)
                    }),
                    Task::done(Message::StartServer),
                ])
                // Photo cycling is driven by `subscription` rather than a stream
                // started here, so that changing the period from the control
                // application re-times the cycle immediately.
            },

            // Try to bring up the TCP/UDP server that control applications talk to
            Message::StartServer => {
                Task::future(Node::spawn_server(IDENTIFIER, PORT, 100))
                .map(|res| match res {
                    Ok(node) => Message::NodeCreated(Arc::new(node)),
                    Err(e) => Message::ServerStartFailed(e.into())
                })
            },

            // The server could not be started — try again shortly.
            //
            // This matters most at boot: the display autostarts the moment the
            // desktop session begins, which on a Raspberry Pi is routinely
            // before wifi has associated. Without a retry the bind fails once
            // and the photo frame runs indefinitely with no networking, showing
            // photos perfectly while being invisible to every control
            // application until someone restarts it by hand.
            Message::ServerStartFailed(error) => {
                let delay = self.server_retry_delay;

                eprintln!(
                    "Could not start server ({error:?}); retrying in {}s",
                    delay.as_secs()
                );

                // Back off so a persistent failure does not spin, but stay
                // responsive enough to recover promptly once the network is up.
                self.server_retry_delay = (delay * 2).min(SERVER_RETRY_MAX);

                Task::future(async move { tokio::time::sleep(delay).await })
                    .map(|_| Message::StartServer)
            },

            // The server stopped running. Crucially this is not rare, nor is it
            // reported by `spawn_server`, which returns `Ok` as soon as the
            // listening socket is bound: the task it spawns then looks for a
            // non-loopback IPv4 address of its own, and gives up immediately if
            // there is not one yet. On a Raspberry Pi that starts this
            // application the moment its desktop session begins, wifi has
            // routinely not associated by then — so the listener is bound,
            // "TCP Server established correctly" is printed, and the socket is
            // silently closed a moment later. The frame then runs indefinitely
            // showing photos while being invisible to every control
            // application, which is precisely what a power cut used to produce.
            //
            // Drop the dead node and start over on the same backoff as an
            // outright failure to bind.
            Message::ServerDied => {
                eprintln!("Server stopped; restarting it.");
                self.node = None;
                Task::done(Message::ServerStartFailed(Error::ServerStopped))
            },

            // Database is ready — everything that needs only local state can now
            // proceed. Note that restoring the album is deliberately *not*
            // sequenced behind authentication: the photos of the previously
            // active album are already on disk, so the frame must resume showing
            // them whether or not the internet happens to be reachable.
            Message::DatabaseReady => {
                Task::batch(vec![
                    Task::done(Message::RestoreActiveAlbum),
                    Task::done(Message::RunAuthentication),
                    Task::done(Message::MeasureStorage),
                    // Restore the persisted timing settings now the tables exist
                    Task::future(Settings::load())
                    .map(|res| match res {
                        Ok(settings) => Message::SettingsLoaded(settings),
                        Err(e) => Message::Error(e)
                    }),
                    Task::future(Appearance::load())
                    .map(|res| match res {
                        Ok(overlays) => Message::AppearanceLoaded(overlays),
                        Err(e) => Message::Error(e)
                    }),
                ])
            },

            // Check to see if the database has a stored active album to resume.
            // This is a length prefixed setting of the form abcd:DATA, where the
            // first four characters give the length of the album_id and the
            // remainder is the user_id.
            Message::RestoreActiveAlbum => {
                Task::future(async {
                    if let Some(value) = SQL::select_setting_by_name(
                        crate::display::process_packet::ACTIVE_ALBUMS_KEY
                    ).await? {
                        return Ok(value
                            .lines()
                            .filter_map(|line| line.split_once('\t'))
                            .map(|(album_id, user_id)| (album_id.to_string(), user_id.to_string()))
                            .collect::<Vec<_>>());
                    }

                    // The single-album setting from before several albums
                    // could be shown: length-prefixed, "abcd" giving the
                    // length of the album id, followed by the album id and
                    // then the user id.
                    let Some(hybrid_id) = SQL::select_setting_by_name("active_album").await? else {
                        return Ok(Vec::new());
                    };
                    let mut chars = hybrid_id.chars();
                    let size = chars
                        .by_ref()
                        .take(4)
                        .collect::<String>()
                        .parse::<usize>()
                        .map_err(|_| Error::InvalidAlbum)?;
                    let album_id = chars.by_ref().take(size).collect::<String>();
                    let user_id = chars.collect::<String>();
                    Ok(vec![(album_id, user_id)])
                })
                .map(|res: crate::error::Res<Vec<(String, String)>>| match res {
                    Ok(ids) if ids.is_empty() => Message::None,
                    Ok(ids) => Message::AlbumChangeByIDs(ids),
                    Err(e) => Message::Error(e)
                })
            },

            // Obtain a usable access token
            //
            // Users are refreshed independently. Only when every one of them
            // fails is this treated as "no internet yet" and retried; a single
            // login that has expired is logged, and the rest carry on syncing.
            Message::RunAuthentication => {
                Task::future(Authentication::refresh_all())
                .map(|res| match res {
                    Ok(mut summary) => {
                        let broadcast = Message::BroadcastUsers(
                            std::mem::take(&mut summary.changed)
                        );
                        if summary.all_failed() {
                            let (_, error) = summary.failures.swap_remove(0);
                            return Message::Batch(vec![
                                broadcast,
                                Message::AuthenticationFailed(error)
                            ]);
                        }
                        log_refresh_failures(&summary.failures);
                        Message::Batch(vec![broadcast, Message::AuthenticationReady])
                    },
                    Err(e) => Message::AuthenticationFailed(e)
                })
            },

            // Authentication failed — almost always because there is no internet
            // yet. Retry indefinitely with a backoff rather than treating it as
            // fatal, so the frame starts syncing on its own once the network
            // appears instead of needing a manual restart.
            Message::AuthenticationFailed(error) => {
                let delay = self.auth_retry_delay;

                eprintln!(
                    "Authentication failed ({error:?}); retrying in {}s",
                    delay.as_secs()
                );

                self.auth_retry_delay = (delay * 2).min(AUTH_RETRY_MAX);

                Task::future(async move { tokio::time::sleep(delay).await })
                    .map(|_| Message::RunAuthentication)
            },

            // Timing settings restored from (or written to) the database
            Message::SettingsLoaded(settings) => {
                self.settings = settings;
                self.retime_cycle();
                Task::none()
            },

            // A control application changed the settings — clamp, persist, and
            // echo the clamped result back to every control application so their
            // sliders reflect what was actually stored.
            Message::ApplySettings(period, blur_duration) => {
                let settings = Settings::clamped(period, blur_duration);
                self.settings = settings;
                self.retime_cycle();

                Task::future(async move { settings.save().await })
                    .map(|res| match res {
                        Ok(saved) => Message::Batch(vec![
                            Message::SettingsLoaded(saved),
                            Message::Send(DisplayToControl::SettingsInformation(
                                saved.period,
                                saved.blur_duration
                            ))
                        ]),
                        Err(e) => Message::Error(e)
                    })
            },

            Message::AppearanceLoaded(appearance) => {
                self.appearance = appearance;
                Task::done(Message::ScreenTick)
            },

            Message::ScreenTick => {
                let wanted = self.wanted_screen();
                if self.screen_switching || self.screen_on == Some(wanted) {
                    return Task::none();
                }
                self.screen_switching = true;
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || screen::set_power(wanted))
                            .await
                            .unwrap_or_else(|error| Err(error.to_string()))
                    },
                    move |result| Message::ScreenPowered(wanted, result)
                )
            },

            // A sleep or wake from a control application. Matching what the
            // schedule wants anyway, it simply cancels any earlier override.
            Message::SetScreen(on) => {
                let scheduled = self.scheduled_on();
                self.screen_override = (on != scheduled).then_some((on, scheduled));
                Task::batch(vec![
                    Task::done(Message::ScreenTick),
                    Task::done(Message::Send(self.screen_status())),
                ])
            },

            Message::ScreenPowered(on, result) => {
                self.screen_switching = false;
                let woke = on && self.screen_on == Some(false);
                // Even if the switch failed, a screen meant to be off shows
                // black rather than carrying on with the slideshow.
                self.screen_on = Some(on);

                let state = if on { "on" } else { "off" };
                let (error, text) = match result {
                    Ok(tool) => (false, format!("Screen switched {state} ({tool})")),
                    Err(error) => (true, format!("Could not switch the screen {state}: {error}")),
                };
                println!("{text}");

                let mut tasks = vec![
                    Task::done(Message::SyncEvent(SyncEvent::Log { error, text })),
                    Task::done(Message::Send(self.screen_status())),
                    // The wanted state may have changed while switching
                    Task::done(Message::ScreenTick),
                ];

                // Waking: a fresh photo, with a full period ahead of it
                if woke {
                    self.last_switch = Instant::now();
                    self.retime_cycle();
                    tasks.push(Task::done(Message::LoadNextImage));
                }
                Task::batch(tasks)
            },

            // Shown from the next frame; saved, then echoed to every control
            // application so their switches agree.
            Message::ApplyAppearance(appearance) => {
                let appearance = appearance.clamped();
                let was_tiled = self.appearance.tiles;
                let schedule_changed = (self.appearance.screen_schedule, self.appearance.sleep_at, self.appearance.wake_at)
                    != (appearance.screen_schedule, appearance.sleep_at, appearance.wake_at);
                self.appearance = appearance;

                // A new schedule replaces any manual sleep or wake
                if schedule_changed {
                    self.screen_override = None;
                }

                let save = Task::future(async move { appearance.save().await })
                    .map(|res| match res {
                        Ok(saved) => Message::Send(DisplayToControl::AppearanceInformation(saved)),
                        Err(e) => Message::Error(e)
                    });
                let save = match schedule_changed {
                    true => Task::batch(vec![save, Task::done(Message::ScreenTick)]),
                    false => save,
                };

                match (was_tiled, appearance.tiles) {
                    // Leaving tile mode: the latest photo carries on full
                    // screen, and the other tiles' photos are let go
                    (true, false) => {
                        let latest = self.tiles[self.focus].take();
                        self.tiles = Default::default();
                        self.tiles[0] = latest;
                        self.focus = 0;
                        self.fade = None;
                        save
                    }
                    // Entering tile mode: start filling the empty tiles
                    (false, true) if !self.switch_in_flight => {
                        Task::batch(vec![save, Task::done(Message::LoadNextImage)])
                    }
                    _ => save,
                }
            },

            // Reorder the album at random and switch straight to the first
            // photo of the new order. Anything decoded ahead for the old order
            // is discarded, exactly as when the album changes.
            Message::Shuffle => {
                let Ok(mut photos) = self.photos_in_album.lock() else {
                    return Task::done(Message::Error(Error::MutexLockFailed));
                };
                if photos.len() < 2 {
                    return Task::none();
                }

                fastrand::shuffle(&mut photos);

                // Never "switch" to the photo already on screen
                if let Some(on_screen) = self.tiles[self.focus].as_ref().and_then(|shown| shown.record.as_ref()) {
                    if photos[0].id == on_screen.id {
                        let last = photos.len() - 1;
                        photos.swap(0, last);
                    }
                }
                drop(photos);

                self.switch_generation += 1;
                self.switch_in_flight = false;
                self.preload_in_flight = false;
                self.next_handle = None;
                self.next_gpu = None;
                self.switch_gpu = None;
                self.next_photo_idx = Some(0);

                Task::done(Message::LoadNextImage)
            },

            // Drive the crossfade; drop it once it has run its course so the
            // per-frame subscription can go idle again.
            Message::FadeTick => {
                if self.fade.as_ref().is_some_and(Fade::is_complete) {
                    self.fade = None;

                    // Keep drawing for a moment while the renderer releases the
                    // outgoing photo's atlas space, so the frame left on screen
                    // is a settled one.
                    self.settling_until = Some(Instant::now() + SETTLE_DURATION);

                    // The animation is over and the screen is static again —
                    // now is the cheapest moment to decode the next photo.
                    return Task::done(Message::PreloadNext);
                }

                // Stop the extra redraws once things have settled
                if self.settling_until.is_some_and(|until| Instant::now() >= until) {
                    self.settling_until = None;
                }

                Task::none()
            },

            // Authentication is ready — start the tasks that need the network
            Message::AuthenticationReady => {
                // A working token means the internet is reachable, so the next
                // failure deserves a prompt retry rather than the long delay
                // this attempt may have climbed to.
                self.auth_retry_delay = AUTH_RETRY_MIN;

                Task::done(Message::SynchronisePhotos)
            },

            // Synchronise with OneDrive: renew logins, list albums, download
            // missing photos. See `check_all` for the steps and what each
            // reports.
            //
            // Runs at start-up, on every poll, whenever an album or login is
            // added, and on request from a control application.
            Message::SynchronisePhotos => {
                if self.sync_in_flight {
                    self.sync_pending = true;
                    return Task::done(Message::SyncEvent(SyncEvent::Log {
                        error: false,
                        text: String::from("A sync is already running; another will start when it finishes"),
                    }));
                }
                self.sync_in_flight = true;

                Task::stream(run_sync(self.download_permit.clone()))
                    .map(Message::SyncEvent)
            },

            Message::SyncEvent(event) => match event {
                SyncEvent::Phase(phase) => {
                    self.sync_phase = phase;
                    Task::done(Message::BroadcastSyncStatus)
                },

                SyncEvent::Log { error, text } => {
                    const SYNC_LOG_LENGTH: usize = 200;
                    if self.sync_log.len() >= SYNC_LOG_LENGTH {
                        self.sync_log.pop_front();
                    }
                    self.sync_log.push_back((Instant::now(), error, text.clone()));

                    if self.node.is_none() {
                        return Task::none();
                    }
                    Task::done(Message::Send(DisplayToControl::SyncLog(SyncLogEntry {
                        secs_ago: 0,
                        error,
                        text
                    })))
                },

                SyncEvent::UsersChanged(users) => Task::done(Message::BroadcastUsers(users)),

                // New photo records are in the database, so add them to the
                // rotation before their files arrive. Until a file has
                // downloaded, the switch simply skips that photo, exactly as it
                // does for an album still downloading at start-up.
                SyncEvent::AlbumUpdated(album) => {
                    if self.active_albums.contains(&album) {
                        Task::done(Message::MergeActiveAlbum(album))
                    } else {
                        Task::none()
                    }
                },

                SyncEvent::Downloaded(photo) => Task::done(Message::DownloadComplete(photo)),

                SyncEvent::AlbumInfo(album) => {
                    if self.node.is_none() {
                        return Task::none();
                    }
                    Task::done(Message::Send(DisplayToControl::AlbumInformation(album)))
                },

                SyncEvent::AlbumCounts(counts) => {
                    let mut messages = Vec::new();
                    self.album_counts.clear();
                    for (user_id, album_id, downloaded, listed) in counts {
                        self.album_counts.insert((user_id.clone(), album_id.clone()), (downloaded, listed));
                        messages.push(Message::Send(DisplayToControl::AlbumProgress(
                            user_id, album_id, downloaded, listed
                        )));
                    }
                    if self.node.is_none() {
                        return Task::none();
                    }
                    Task::done(Message::Batch(messages))
                },

                SyncEvent::Finished { new_photos, errors } => {
                    self.sync_in_flight = false;
                    let now = Instant::now();
                    self.last_sync = Some((now, new_photos, errors));
                    self.next_sync_at = Some(now + SYNC_INTERVAL);

                    let mut tasks = vec![
                        Task::done(Message::BroadcastSyncStatus),
                        Task::done(Message::MeasureStorage),
                    ];

                    // Nothing was showing (an album whose photos had not
                    // downloaded yet): try now rather than at the next tick.
                    if self.nothing_shown() {
                        tasks.push(Task::done(Message::LoadNextImage));
                    }

                    if self.sync_pending {
                        self.sync_pending = false;
                        tasks.push(Task::done(Message::SynchronisePhotos));
                    }

                    Task::batch(tasks)
                },
            },

            Message::MeasureStorage => Task::future(async {
                tokio::task::spawn_blocking(|| Storage::get_storage()?.measure_usage())
                    .await
                    .map_err(Error::from)?
            }).map(|res| match res {
                Ok(usage) => Message::StorageMeasured(usage),
                Err(e) => Message::Error(e)
            }),

            Message::StorageMeasured(usage) => {
                self.storage_usage = Some(usage);
                if self.node.is_none() {
                    return Task::none();
                }
                Task::done(Message::Send(DisplayToControl::StorageUsage(usage)))
            },

            Message::BroadcastSyncStatus => {
                if self.node.is_none() {
                    return Task::none();
                }
                Task::done(Message::Send(DisplayToControl::SyncStatus(self.sync_status())))
            },

            // Connected control applications refresh their user list from
            // these. Nothing is sent while no server is running: a control
            // application that connects later asks for every user anyway.
            Message::BroadcastUsers(users) => {
                if users.is_empty() || self.node.is_none() {
                    return Task::none();
                }
                Task::batch(users.into_iter().map(|user| Task::done(
                    Message::Send(DisplayToControl::UserInformation(user.into()))
                )))
            },

            // Re-read one shown album's photos from the database
            Message::MergeActiveAlbum(album) => {
                let album_id = album.id.clone();
                let user_id = album.user_id.clone();
                Task::perform(
                    SQL::select_photos_by_album(album_id.clone(), user_id.clone()),
                    move |res| match res {
                        Ok(photos) => Message::MergePhotosInActive(
                            album_id.clone(), user_id.clone(), photos
                        ),
                        Err(e) => Message::Error(e)
                    }
                )
            },

            // Append photos the rotation does not have yet.
            //
            // Appending, rather than replacing the list as an album change does,
            // keeps every index already held — the photo on screen, the decoded
            // lookahead, a switch in flight — pointing at the same photo, so the
            // slideshow carries on undisturbed and reaches the new photos in turn.
            Message::MergePhotosInActive(album_id, user_id, photos) => {
                let still_active = self.active_albums
                    .iter()
                    .any(|album| album.id == album_id && album.user_id == user_id);

                if !still_active {
                    return Task::none();
                }

                match self.photos_in_album.lock() {
                    Ok(mut photos_in_album) => {
                        let known: std::collections::HashSet<String> = photos_in_album
                            .iter()
                            .map(|photo| photo.id.clone())
                            .collect();

                        let before = photos_in_album.len();
                        photos_in_album.extend(
                            photos.into_iter().filter(|photo| !known.contains(&photo.id))
                        );

                        let added = photos_in_album.len() - before;
                        if added > 0 {
                            println!("Added {added} new photo(s) to the rotation");
                        }

                        Task::none()
                    },
                    Err(_) => Task::done(Message::Error(Error::MutexLockFailed))
                }
            },

            // Once the node has been successfully initialised
            // Take the receiver from the node and keep it in a stream
            Message::NodeCreated(mut node) => {

                println!("Received creation of node.");

                // Try and mutate the node to retrieve the receiver
                // This fails if something else has a weak reference
                let task = if let Some(node) = Arc::get_mut(&mut node) {
                    match node.take_receiver() {
                        // The server task owns the sending half of this channel,
                        // so the stream ending is exactly the signal that the
                        // server has stopped. Appending a sentinel turns that
                        // into a message we can act on — see `ServerDied`.
                        Some(receiver) => Task::stream(
                            ReceiverStream::new(receiver)
                                .map(Message::RecvPacket)
                                .chain(futures_util::stream::once(
                                    async { Message::ServerDied }
                                ))
                        ),
                        None => Task::done(Message::Error(Error::TcpReceiverMissing))
                    }
                } else {
                    Task::done(Message::Error(Error::CouldNotMutateNodeArc))
                };
                self.node = Some(node);
                println!("Set node, spawning stream task.");
                task
            }

            // Process an outgoing tcp packet
            Message::Send(display_to_control) => {
                match self.node.as_ref() {
                    Some(node_ref) => {
                        let sender = node_ref.clone_sender();
                        Task::future(async move {
                            // Serialising a full-resolution image is CPU bound and can
                            // stall the UI thread if run inline in `update` — push it
                            // onto a blocking-friendly thread instead.
                            let aligned_vec = tokio::task::spawn_blocking(move || {
                                to_bytes::<rkyv::rancor::Error>(&display_to_control)
                            }).await.map_err(Error::from)?.map_err(Error::from)?;

                            sender.send(
                                SendPacket {
                                    data: Bytes::from_owner(aligned_vec),
                                    destination: Destination::All
                                }
                            ).await.map_err(|_| lan_tcp::error::Error::MpscChannelFailed.into())
                        }).map(|res: Result<(), Error>| match res {
                            Ok(()) => Message::None,
                            Err(e) => Message::Error(e)
                        })
                    },
                    None => Task::done(Message::Error(Error::MissingNode))
                }
            },

            // The album has been changed, reload display
            //
            // Several albums are mixed together, shuffled so that each album's
            // photos are spread through the rotation rather than shown one
            // album after another. A single album keeps its own order.
            Message::AlbumChange(albums) => {
                self.active_albums = albums.clone();

                Task::perform(
                    async move {
                        let mut photos = Vec::new();
                        for album in &albums {
                            photos.extend(
                                SQL::select_photos_by_album(album.id.clone(), album.user_id.clone()).await?
                            );
                        }
                        if albums.len() > 1 {
                            fastrand::shuffle(&mut photos);
                        }
                        Ok::<Vec<Photo>, Error>(photos)
                    },
                    |res| match res {
                        Ok(photos) => Message::ReloadPhotosInActive(photos),
                        Err(e) => Message::Error(e)
                    }
                )
            },

            // A new set of photos is to be loaded for the active album
            Message::ReloadPhotosInActive(mut photos) => {
                if let Ok(mut photos_in_album) = self.photos_in_album.lock() {
                    let empty = photos.is_empty();

                    // Bump the generation and drop the switch-in-flight guard so any
                    // result from a previously started switch (which now refers to a
                    // stale album/index) is ignored rather than clobbering state, and
                    // so the LoadNextImage below is free to start immediately.
                    self.switch_generation += 1;
                    self.switch_in_flight = false;
                    self.next_handle = None;
                    self.next_gpu = None;
                    self.switch_gpu = None;
                    // Any lookahead decode still running belongs to the old
                    // album; its result will be discarded by generation, so free
                    // the guard for the new one straight away.
                    self.preload_in_flight = false;

                    if empty {
                        // Nothing to show for this album — clear the display.
                        self.current_photo_idx = None;
                        self.next_photo_idx = None;
                        self.tiles = Default::default();
                        self.fade = None;
                    } else {
                        // Keep showing the previous image (if any) until the new
                        // album's first image has actually loaded.
                        self.current_photo_idx = Some(0);
                        self.next_photo_idx = Some(0);
                    }

                    photos_in_album.clear();
                    photos_in_album.append(&mut photos);
                    Task::done(Message::LoadNextImage)
                } else {
                    Task::done(Message::Error(Error::MutexLockFailed))
                }

            },

            // Load the current and next photo handle
            Message::LoadNextImage => {
                // A switch is already decoding/blurring — let it finish rather than
                // starting an overlapping one (this is what caused the flicker: a
                // slow switch was still in flight when the next tick fired, and the
                // two completions could arrive out of order).
                if self.switch_in_flight {
                    return Task::none();
                }

                // Clone ARC for future
                let current_photos_vec = match self.photos_in_album.lock() {
                    Ok(current_photos_vec) => current_photos_vec.clone(),
                    _ => return Task::done(Message::Error(Error::MutexLockFailed))
                };

                if current_photos_vec.is_empty() {
                    return Task::none();
                }

                // Normally the lookahead has already chosen and decoded the next
                // photo. If it has not finished yet — a very short period, or a
                // slow disk — fall back to the one after the current photo and
                // let the task below decode it inline.
                let idx = match (self.next_photo_idx, self.current_photo_idx) {
                    (Some(idx), _) => idx,
                    (None, Some(current)) => (current + 1) % current_photos_vec.len(),
                    (None, None) => 0
                };

                self.current_photo_idx = Some(idx);

                let next = self.next_handle.take();

                // Keep the preloaded GPU copy alive (and drawn hidden) while the
                // switch derives the backdrop, then hand it to ImageDataLoaded.
                self.switch_gpu = match (next.is_some(), self.next_gpu.take()) {
                    (true, Some(handle)) => Some((idx, handle)),
                    _ => None
                };
                let generation = self.switch_generation;
                self.switch_in_flight = true;

                Task::perform(
                    async move {

                        let mut messages = Vec::new();

                        // Walk forward from the chosen photo, wrapping, until one
                        // loads or every photo has been tried exactly once.
                        //
                        // The bound matters: an album whose photos have not been
                        // downloaded yet has nothing loadable at all, and an
                        // earlier unbounded version of this scan spun on a stale
                        // snapshot forever — pinning a core, never drawing
                        // anything, and never releasing `switch_in_flight`, so
                        // the frame stayed blank permanently.
                        //
                        // Load failures are not reported individually here. While
                        // an album is still downloading, most photos are expected
                        // to be missing, and one message per photo per cycle would
                        // bury the log. Failing to find any is reported once below.
                        let count = current_photos_vec.len();

                        let current = match next {
                            Some(next) => Some((next, idx)),
                            None => {
                                let mut found = None;

                                for offset in 0..count {
                                    let candidate = (idx + offset) % count;

                                    let photo = match current_photos_vec.get(candidate) {
                                        Some(photo) => photo.clone(),
                                        None => continue
                                    };

                                    if let Ok(image) = ReflectionImage::load(photo).await {
                                        found = Some((image, candidate));
                                        break;
                                    }
                                }

                                found
                            }
                        };

                        let (current_handle, current_idx) = match current {
                            Some(current) => current,
                            None => {
                                messages.push(Message::SwitchFailed(generation));
                                messages.push(Message::Error(Error::NoValidImageInAlbum));
                                return messages;
                            }
                        };

                        // Derive the backdrop and the control-application preview
                        // from the already-decoded image on a blocking-friendly
                        // thread rather than reading the file a second time.
                        //
                        // The preview is produced first and the blur taken from
                        // it: blurring a 512px copy costs a fraction of blurring
                        // the full display-sized image, and the result is
                        // downscaled to 64px and blurred anyway.
                        let derive_from = current_handle.clone();
                        let derived = tokio::task::spawn_blocking(move || {
                            let preview = derive_from.fitted(PREVIEW_SIZE);
                            let background = Texture::new(preview.blurred_background());
                            (background, preview)
                        }).await;

                        let (background, preview) = match derived {
                            Ok(derived) => derived,
                            Err(_) => (
                                Texture::new(current_handle.clone()),
                                current_handle.clone()
                            )
                        };

                        messages.push(Message::ImageDataLoaded(Box::new(LoadedSwitch {
                            generation,
                            current_idx,
                            current: current_handle,
                            background,
                            preview
                        })));

                        messages
                    },
                    Message::Batch
                )
            },

            // Decode the photo that follows the one on screen, so the next
            // switch is a cache hit rather than a decode.
            //
            // Deliberately kept out of the switch itself: decoding a full
            // resolution photo costs over a second of CPU, and doing it as part
            // of the switch delayed the new photo appearing and starved the
            // crossfade of the frames it needed to animate smoothly. The photo
            // is not needed for another whole period, so it is decoded once the
            // screen has settled instead.
            Message::PreloadNext => {
                if self.preload_in_flight || self.next_handle.is_some() {
                    return Task::none();
                }

                let from_idx = match self.current_photo_idx {
                    Some(idx) => idx,
                    None => return Task::none()
                };

                let photos = match self.photos_in_album.lock() {
                    Ok(photos) => photos.clone(),
                    _ => return Task::done(Message::Error(Error::MutexLockFailed))
                };

                if photos.is_empty() {
                    return Task::none();
                }

                let generation = self.switch_generation;
                self.preload_in_flight = true;

                Task::perform(
                    async move {
                        let count = photos.len();
                        let mut messages = Vec::new();

                        // Walk forward from the current photo, wrapping, until
                        // one decodes or every candidate has been tried.
                        for offset in 1..=count {
                            let idx = (from_idx + offset) % count;

                            let photo = match photos.get(idx) {
                                Some(photo) => photo.clone(),
                                None => continue
                            };

                            // Quiet on failure for the same reason as the scan in
                            // LoadNextImage: missing files are the normal case
                            // while an album is still downloading.
                            if let Ok(image) = ReflectionImage::load(photo).await {
                                messages.push(Message::NextImageLoaded(
                                    generation, idx, image
                                ));
                                return messages;
                            }
                        }

                        messages.push(Message::NextImageUnavailable(generation));
                        messages
                    },
                    Message::Batch
                )
            },

            // The lookahead decode finished
            Message::NextImageLoaded(generation, idx, image) => {
                self.preload_in_flight = false;

                // Discard a decode that belongs to an album since replaced
                if generation == self.switch_generation {
                    self.next_photo_idx = Some(idx);
                    self.next_gpu = Some(Texture::new(image.clone()));
                    self.next_handle = Some(image);
                }

                Task::none()
            },

            // Nothing in the album could be decoded; drop the guard so a later
            // attempt (e.g. after a download completes) can try again.
            Message::NextImageUnavailable(generation) => {
                if generation == self.switch_generation {
                    self.preload_in_flight = false;
                }
                Task::none()
            },

            // A switch (current + next lookahead) failed to find any valid image.
            // Release the in-flight guard so the next tick can try again — but only
            // if this failure still belongs to the current album; a stale failure
            // from a since-replaced album should not affect the new one's guard.
            Message::SwitchFailed(generation) => {
                if generation == self.switch_generation {
                    self.switch_in_flight = false;
                }
                Task::none()
            }

            // An image has been loaded
            Message::ImageDataLoaded(loaded) => {
                let LoadedSwitch {
                    generation,
                    current_idx,
                    current,
                    background,
                    preview
                } = *loaded;

                // The active album changed while this switch was in flight — its
                // index/handles no longer refer to anything meaningful, discard it.
                if generation != self.switch_generation {
                    return Task::none();
                }

                // Control applications get the small preview, never the full
                // size image — a display-resolution photo is far too large to
                // push over the network on every switch.
                //
                // Scoped so the lock is released before the rest of this handler
                // touches `self` again.
                let shown_photo = match self.photos_in_album.lock() {
                    Ok(current_photos_vec) => current_photos_vec.get(current_idx).cloned(),
                    _ => return Task::done(Message::Error(Error::MutexLockFailed))
                };

                let message = match &shown_photo {
                    Some(photo) => Message::Send(
                        DisplayToControl::ActivePhoto(photo.clone(), preview)
                    ),
                    None => Message::None
                };

                // Use the texture already uploaded when this switch showed the
                // preloaded photo. A new one, even of identical pixels, would
                // be uploaded all over again.
                let current_handle = match self.switch_gpu.take() {
                    Some((idx, handle)) if idx == current_idx => handle,
                    _ => Texture::new(current)
                };

                // Full screen the photo replaces the one on screen. In tile
                // mode it fills the first empty tile, else the tile after the
                // last one changed, so the tiles take turns.
                let tiled = self.appearance.tiles;
                let target = match tiled {
                    false => self.focus,
                    true => self.tiles
                        .iter()
                        .position(Option::is_none)
                        .unwrap_or((self.focus + 1) % TILE_COUNT),
                };

                // Crossfade from whatever was there. The very first photo full
                // screen appears at once rather than fading up from a blank
                // screen; an empty tile fades up from black.
                let trail_grew = self.extend_trail(shown_photo.as_ref());

                let previous = self.tiles[target].take();
                self.fade = match (&previous, tiled) {
                    (None, false) => None,
                    _ => Some(Fade {
                        started: Instant::now(),
                        duration: self.settings.blur_duration(),
                        tile: target,
                        previous,
                        trail_grew,
                    }),
                };

                let fading = self.fade.is_some();

                self.tiles[target] = Some(Shown {
                    photo: current_handle,
                    backdrop: background,
                    record: shown_photo,
                });
                self.focus = target;
                self.current_photo_idx = Some(current_idx);

                // Fill the rest of the grid straight away, rather than one
                // tile per period
                let fill_grid = tiled && self.tiles.iter().any(Option::is_none);
                // The cached decode has been consumed by this switch
                self.next_photo_idx = None;
                self.next_handle = None;
                self.next_gpu = None;
                self.switch_in_flight = false;

                // Anchor the next cycle to when this photo actually appeared, so
                // a slow decode does not shorten the time it stays on screen.
                self.last_switch = Instant::now();
                self.retime_cycle();

                // With a crossfade running, the lookahead decode waits until it
                // finishes (see FadeTick) so the animation gets the CPU. Without
                // one there is nothing to protect, so start immediately.
                if fill_grid {
                    Task::batch(vec![
                        Task::done(message),
                        Task::done(Message::LoadNextImage)
                    ])
                } else if fading {
                    Task::done(message)
                } else {
                    Task::batch(vec![
                        Task::done(message),
                        Task::done(Message::PreloadNext)
                    ])
                }
            }

            // Set album by ID
            // Albums no longer on record are dropped
            Message::AlbumChangeByIDs(ids) => {
                Task::perform(
                    async move {
                        let mut albums = Vec::new();
                        for (album_id, user_id) in ids {
                            if let Some(album) = SQL::select_album_by_id(album_id, user_id).await? {
                                albums.push(album);
                            }
                        }
                        Ok::<Vec<Album>, Error>(albums)
                    },
                    |res| match res {
                        Ok(albums) => Message::AlbumChange(albums),
                        Err(e) => Message::Error(e)
                    }
                )
            }

            // Load the thumbnail from storage
            // Then use Send to send to control application
            Message::SendThumbnail(photo) => Task::perform(
               ReflectionImage::load_thumbnail(photo.clone()),
               |res| match res {
                    Ok(thumbnail) => Message::Send(
                        DisplayToControl::ReturnPhotoWithThumbnail(photo, thumbnail)
                    ),
                    Err(e) => Message::Error(e)
               }
            ),

            // Authenticate then execute
            Message::Authenticate(message, user_id) => {
                Task::perform(
                    async {
                        let mut user = SQL::select_user_by_id(user_id)
                            .await?
                            .ok_or(Error::NoSuchUserInDatabase)?;

                        Authentication::get_access_token(&mut user).await
                    },
                    |res| match res {
                        Ok(token) => Message::AuthenticatedMessage(token, message),
                        Err(e) => Message::Error(e)
                    }
                )
            }

            // Process a message that requires authentication
            Message::AuthenticatedMessage(access_token, message) => match message {
                AuthenticatedMessage::Download(photo) => {
                    let semaphore_arc = self.download_permit.clone();
                    let photo_clone = photo.clone();
                    Task::perform(
                        async {
                            let permit = semaphore_arc.acquire_owned().await?;
                            ReflectionImage::download(permit, access_token, photo_clone)
                                .await
                        },
                        |res| match res {
                            Ok(()) => Message::DownloadComplete(photo),
                            Err(e) => Message::Error(e)
                        }
                    )
                }
            }

            // Handle a completed download
            Message::DownloadComplete(photo) => {
                // The photo is usually in the rotation already, added when its
                // record was listed; only add it if it is not.
                if self.active_albums
                    .iter()
                    .any(|album| album.id == photo.album_id && album.user_id == photo.user_id)
                    && let Ok(mut photos_vec) = self.photos_in_album.lock()
                    && !photos_vec.iter().any(|known| known.id == photo.id)
                {
                    photos_vec.push(photo.clone())
                }

                // One more photo of its album is on disk
                let progress = self.album_counts
                    .get_mut(&(photo.user_id.clone(), photo.album_id.clone()))
                    .map(|(downloaded, listed)| {
                        *downloaded = (*downloaded + 1).min(*listed);
                        (*downloaded, *listed)
                    });

                if self.node.is_none() {
                    return if self.nothing_shown() {
                        Task::done(Message::LoadNextImage)
                    } else {
                        Task::none()
                    };
                }

                // Push the newly available photo to the control applications so
                // an album appears to fill in as it downloads, rather than only
                // when the whole synchronisation finishes.
                let mut announcements = vec![
                    Task::done(Message::Send(DisplayToControl::ReturnPhoto(photo.clone()))),
                ];
                if let Some((downloaded, listed)) = progress {
                    announcements.push(Task::done(Message::Send(DisplayToControl::AlbumProgress(
                        photo.user_id.clone(), photo.album_id.clone(), downloaded, listed
                    ))));
                }
                announcements.push(Task::done(Message::SendThumbnail(photo)));
                let announce = Task::batch(announcements);

                if self.nothing_shown() {
                    Task::batch(vec![announce, Task::done(Message::LoadNextImage)])
                } else {
                    announce
                }
            }

            // Process an incoming tcp packet
            Message::RecvPacket(recv_packet) => {
                // A packet arriving proves the server is genuinely carrying
                // traffic, which binding the socket does not. Resetting the
                // backoff here rather than on `NodeCreated` means a server that
                // dies the instant it starts keeps backing off, instead of
                // retrying once a second forever while the network is down.
                self.server_retry_delay = SERVER_RETRY_MIN;

                match process_packet(self, recv_packet) {
                    Ok(task) => task,
                    Err(e) => Task::done(Message::Error(e))
                }
            },

            // Produce each message individually
            Message::Batch(messages) => {
                Task::batch(messages
                    .into_iter()
                    .map(Task::done)
                )
            }

            // Process an error. For now, this is just printed
            Message::Error(e) => {
                eprintln!("ERROR: {e:?}");
                Task::none()
            },

            // Do nothing
            Message::None => Task::none()
        }

    }

    /// The synchronisation's current state, for control applications
    pub fn sync_status(&self) -> SyncStatus {
        let now = Instant::now();
        let (last_finished_secs_ago, last_new_photos, last_errors) = match self.last_sync {
            Some((at, new_photos, errors)) => (
                Some(now.saturating_duration_since(at).as_secs()),
                new_photos,
                errors
            ),
            None => (None, 0, 0)
        };

        SyncStatus {
            phase: self.sync_phase.clone(),
            next_sync_in_secs: self.next_sync_at
                .map(|at| at.saturating_duration_since(now).as_secs()),
            last_finished_secs_ago,
            last_new_photos,
            last_errors,
        }
    }

    /// Re-anchor the cycling timer against the photo currently on screen.
    ///
    /// Called whenever the period changes so the new value applies immediately:
    /// the next switch lands one *new* period after the current photo appeared,
    /// rather than after the old interval finishes running down. If that moment
    /// has already passed — the period was shortened below the time already
    /// elapsed — the delay collapses to zero and the photo changes at once.
    fn retime_cycle(&mut self) {
        self.first_delay = self.settings
            .period_duration()
            .saturating_sub(self.last_switch.elapsed());
        self.cycle_generation = self.cycle_generation.wrapping_add(1);
    }

    /// Timed events the application reacts to.
    ///
    /// The cycling timer's identity is `(cycle_generation, first_delay, period)`,
    /// all of which change only on a photo switch or a settings change — so the
    /// subscription is stable between those events, and rebuilt precisely when
    /// the timing needs to change. The per-frame fade ticks are only subscribed
    /// to while a crossfade is actually running, so an idle photo frame is not
    /// redrawing continuously.
    pub fn subscription(&self) -> Subscription<Message> {
        let cycle = Subscription::run_with(
            (self.cycle_generation, self.first_delay, self.settings.period_duration()),
            |(_, first_delay, period)| {
                let first_delay = *first_delay;
                let period = *period;

                IntervalStream::new(tokio::time::interval_at(
                    tokio::time::Instant::now() + first_delay,
                    period
                ))
            }
        ).map(|_| Message::LoadNextImage);

        // Poll OneDrive for new photos. Keyed on when the next sync is due,
        // which changes only when a sync finishes, so photo switches and
        // settings changes never rebuild it. If a sync outlasts the interval,
        // the extra tick just queues one more after it.
        let sync = match self.next_sync_at {
            Some(next_sync_at) => Subscription::run_with(next_sync_at, |next_sync_at| {
                IntervalStream::new(tokio::time::interval_at(
                    tokio::time::Instant::from_std(*next_sync_at),
                    SYNC_INTERVAL
                ))
            }).map(|_| Message::SynchronisePhotos),
            None => Subscription::none()
        };

        // Check the screen's power against its schedule
        let screen_check = Subscription::run_with(SCREEN_CHECK_INTERVAL, |interval| {
            IntervalStream::new(tokio::time::interval(*interval))
        }).map(|_| Message::ScreenTick);

        // While the screen is off photos stand still and nothing is drawn:
        // syncing, networking and the screen check carry on.
        if self.screen_on == Some(false) {
            return Subscription::batch(vec![sync, screen_check]);
        }

        // Frames are drawn while a crossfade runs, and for a short while after it
        // ends (see `SETTLE_DURATION`). A photo sitting still needs none.
        let mut subscriptions = vec![cycle, sync, screen_check];
        if self.fade.is_some() || self.settling_until.is_some() {
            subscriptions.push(iced::window::frames().map(|_| Message::FadeTick));
        }
        Subscription::batch(subscriptions)
    }

    /// View logic of the application
    ///
    /// Renders the photo on screen (or, in tile mode, four in a grid), each
    /// fitted or filled with its blurred surround, crossfading from the one
    /// before while a fade runs. Each screen or tile is drawn by one shader
    /// pass; see `slideshow`.
    pub fn view(&self) -> Element<'_, Message> {
        // Nothing to draw while the screen is off; the output is powered
        // down, and a still, black view gives the renderer no work.
        if self.screen_on == Some(false) {
            return container(iced::widget::Space::new())
                .width(Length::Fill)
                .height(Length::Fill)
                .style(|_| container::Style {
                    background: Some(iced::Color::BLACK.into()),
                    ..Default::default()
                })
                .into();
        }

        if self.nothing_shown() {
            return container(iced::widget::text("No selected handle..."))
                .width(Length::Fill)
                .height(Length::Fill)
                .center_x(Length::Fill)
                .center_y(Length::Fill)
                .into();
        }

        // The upcoming photo is uploaded as soon as it is decoded, so its
        // crossfade never waits on it.
        let preload: Vec<Texture> = [self.next_gpu.as_ref(), self.switch_gpu.as_ref().map(|(_, t)| t)]
            .into_iter()
            .flatten()
            .cloned()
            .collect();

        if !self.appearance.tiles {
            return self.tile_view(self.focus, 1.0, preload);
        }

        // Two by two. The preload rides along with the first tile drawn.
        let mut preload = Some(preload);
        let mut cells: Vec<Element<'_, Message>> = (0..TILE_COUNT)
            .map(|tile| {
                let preload = match self.tiles[tile] {
                    Some(_) => preload.take().unwrap_or_default(),
                    None => Vec::new(),
                };
                self.tile_view(tile, TILE_OVERLAY_SCALE, preload)
            })
            .collect();
        let bottom: Vec<_> = cells.split_off(2);

        container(
            iced::widget::Column::new()
                .push(iced::widget::Row::from_vec(cells).spacing(TILE_GAP).height(Length::Fill))
                .push(iced::widget::Row::from_vec(bottom).spacing(TILE_GAP).height(Length::Fill))
                .spacing(TILE_GAP),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .style(|_| container::Style {
            background: Some(iced::Color::BLACK.into()),
            ..Default::default()
        })
        .into()
    }

    /// One tile (or the whole screen): its photo, a crossfade into it if one
    /// is running there, and its overlays at the given scale.
    fn tile_view(&self, tile: usize, overlay_scale: f32, preload: Vec<Texture>) -> Element<'_, Message> {
        let Some(shown) = &self.tiles[tile] else {
            return container(iced::widget::Space::new())
                .width(Length::Fill)
                .height(Length::Fill)
                .style(|_| container::Style {
                    background: Some(iced::Color::BLACK.into()),
                    ..Default::default()
                })
                .into();
        };

        let fade = self.fade.as_ref().filter(|fade| fade.tile == tile);

        // The newest travel line is drawn out as the fade that added it runs
        let trail = match self.appearance.travel_lines {
            true => self.trail.iter().copied().collect(),
            false => Vec::new(),
        };
        let trail_progress = match fade {
            Some(fade) if fade.trail_grew => fade.progress(),
            _ => 1.0,
        };

        let photo = Shader::new(Slideshow {
            slot: tile,
            current: shown.slide(),
            previous: fade.map(|fade| (fade.previous.as_ref().map(Shown::slide), fade.progress())),
            preload,
            show_map: self.appearance.show_location,
            show_date: self.appearance.show_date,
            fill: self.appearance.fill == crate::backend::database::settings::FillMode::Fill,
            overlay_scale,
            map_scale: self.appearance.map_scale,
            trail,
            trail_progress,
        })
            .width(Length::Fill)
            .height(Length::Fill);

        if !self.appearance.show_date {
            return photo.into();
        }

        // The date's plate is drawn by the shader; its text is laid over it
        // here, in the same fixed rectangle. Fading up from black, the date
        // fades in from nothing.
        let date_text = slideshow::date_plate(
            shown.date(),
            fade.map(|fade| (
                fade.previous.as_ref().and_then(Shown::date).unwrap_or_default(),
                fade.progress(),
            )),
            overlay_scale,
        );

        iced::widget::stack![photo, date_text]
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    /// Whether no photo is on screen at all
    fn nothing_shown(&self) -> bool {
        self.tiles.iter().all(Option::is_none)
    }

    /// Note where a newly shown photo was taken, adding a travel line from
    /// the last place unless it is the same place or retraces a line already
    /// drawn (either way round). Returns whether a line was added.
    fn extend_trail(&mut self, photo: Option<&Photo>) -> bool {
        let Some(here) = photo.and_then(|photo| Some((photo.latitude? as f32, photo.longitude? as f32))) else {
            return false;
        };
        let Some(last) = self.last_place else {
            self.last_place = Some(here);
            return false;
        };
        if distance_km(last, here) <= TRAIL_MIN_HOP_KM {
            return false;
        }
        self.last_place = Some(here);

        let same = |a: (f32, f32), b: (f32, f32)| distance_km(a, b) <= TRAIL_MIN_HOP_KM;
        let retraced = self.trail.iter().any(|(from, to)| {
            (same(*from, last) && same(*to, here)) || (same(*from, here) && same(*to, last))
        });
        if retraced {
            return false;
        }

        if self.trail.len() >= TRAIL_MAX {
            self.trail.pop_front();
        }
        self.trail.push_back((last, here));
        true
    }

    /// Whether the schedule wants the screen on now (local time)
    fn scheduled_on(&self) -> bool {
        use chrono::Timelike;
        let now = chrono::Local::now();
        let minute = (now.hour() * 60 + now.minute()) as u16;
        !self.appearance.scheduled_off_at(minute)
    }

    /// Whether the screen should be on: a manual sleep or wake while it
    /// lasts, else the schedule. An override lapses once the schedule has
    /// changed over since it was made.
    fn wanted_screen(&mut self) -> bool {
        let scheduled = self.scheduled_on();
        match self.screen_override {
            Some((wanted, scheduled_then)) if scheduled_then == scheduled => wanted,
            Some(_) => {
                self.screen_override = None;
                scheduled
            }
            None => scheduled,
        }
    }

    /// The screen's state for control applications
    pub fn screen_status(&self) -> DisplayToControl {
        DisplayToControl::ScreenStatus(self.screen_on != Some(false), self.screen_override.is_some())
    }
}

/// Report each user whose access token could not be renewed.
///
/// Repeated on every poll on purpose: a login that has expired needs someone
/// to sign in again from a control application, and the log is where that
/// shows.
fn log_refresh_failures(failures: &[(crate::backend::database::sql::User, Error)]) {
    for (user, error) in failures {
        eprintln!(
            "Could not refresh the login for {} ({}): {error:?}. Sign in again from a control application if this persists.",
            user.name.as_deref().unwrap_or("unnamed user"),
            user.id
        );
    }
}
