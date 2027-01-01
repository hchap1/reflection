use bytes::Bytes;
use iced::{
    alignment::{Horizontal, Vertical},
    widget::{
        button, checkbox, container, image, image::Handle, pick_list, toggler,
        mouse_area, slider, text, text_input, Column, Row, Scrollable, Space,
    },
    Background, Border, Color, Element, Length, Padding, Subscription, Task,
};
use std::time::{Duration, Instant};
use onedrive_albums::authentication::oauth2;
use rkyv::to_bytes;
use tokio_stream::wrappers::ReceiverStream;
use std::{collections::{HashMap, VecDeque}, sync::Arc};
use lan_tcp::networking::node::{Destination, Node, RecvPacket, SendPacket};

use crate::{
    backend::{
        database::settings::{
            self, Appearance, FillMode, Settings, BLUR_MIN, MAP_SCALE_MAX, MAP_SCALE_MIN,
            MINUTES_PER_DAY, PERIOD_MAX, PERIOD_MIN,
        },
        database::sql::{Album, Photo},
        networking::network_message::{
            ControlToDisplay, ObfuscatedUser, StorageUsage, SyncLogEntry, SyncPhase, SyncStatus,
        },
    },
    control::process_packet::process_packet,
    error::Error,
};

mod mocha {
    use iced::Color;
    pub const BASE: Color     = Color { r: 0.118, g: 0.118, b: 0.180, a: 1.0 }; // #1e1e2e
    pub const MANTLE: Color   = Color { r: 0.102, g: 0.102, b: 0.153, a: 1.0 }; // #181825
    pub const SURFACE0: Color = Color { r: 0.192, g: 0.196, b: 0.267, a: 1.0 }; // #313244
    pub const SURFACE1: Color = Color { r: 0.271, g: 0.278, b: 0.345, a: 1.0 }; // #45475a
    pub const TEXT: Color     = Color { r: 0.804, g: 0.839, b: 0.957, a: 1.0 }; // #cdd6f4
    pub const BLUE: Color     = Color { r: 0.537, g: 0.706, b: 0.980, a: 1.0 }; // #89b4fa
    pub const GREEN: Color    = Color { r: 0.651, g: 0.890, b: 0.631, a: 1.0 }; // #a6e3a1
    pub const MAUVE: Color    = Color { r: 0.796, g: 0.651, b: 0.969, a: 1.0 }; // #cba6f7
    pub const RED: Color      = Color { r: 0.953, g: 0.545, b: 0.659, a: 1.0 }; // #f38ba8
    pub const PEACH: Color = Color { r: 0.980, g: 0.702, b: 0.529, a: 1.0 }; // #fab387
    pub const YELLOW: Color = Color { r: 0.976, g: 0.886, b: 0.686, a: 1.0 }; // #f9e2af
    pub const MODAL_BG: Color = Color { r: 0.0,   g: 0.0,   b: 0.0,   a: 0.72 };
}

fn pill_button_style(
    accent: Color,
    accent_hover: Color,
) -> impl Fn(&iced::Theme, button::Status) -> button::Style {
    move |_, status| button::Style {
        background: Some(Background::Color(match status {
            button::Status::Hovered | button::Status::Pressed => accent_hover,
            _ => accent,
        })),
        text_color: mocha::BASE,
        border: Border { radius: 8.0.into(), ..Border::default() },
        ..button::Style::default()
    }
}

fn ghost_button_style() -> impl Fn(&iced::Theme, button::Status) -> button::Style {
    move |_, status| button::Style {
        background: Some(Background::Color(match status {
            button::Status::Hovered | button::Status::Pressed => mocha::SURFACE1,
            _ => Color::TRANSPARENT,
        })),
        text_color: mocha::TEXT,
        border: Border { radius: 8.0.into(), ..Border::default() },
        ..button::Style::default()
    }
}

fn album_row_style(
    is_active: bool,
) -> impl Fn(&iced::Theme, button::Status) -> button::Style {
    move |_, status| button::Style {
        background: Some(Background::Color(match (is_active, status) {
            (true, _) => mocha::BLUE,
            (false, button::Status::Hovered | button::Status::Pressed) => mocha::SURFACE1,
            _ => mocha::SURFACE0,
        })),
        text_color: if is_active { mocha::BASE } else { mocha::TEXT },
        border: Border { radius: 8.0.into(), ..Border::default() },
        ..button::Style::default()
    }
}

#[derive(Clone, Debug)]
pub enum Message {
    None,
    Initialise,
    NodeCreated(Arc<Node>),
    Error(Error),
    Batch(Vec<Message>),

    // Networking
    Send(ControlToDisplay),
    Recv(RecvPacket),

    Authenticate,

    // Sign an existing user in again after their login stopped working
    Reauthenticate(String),
    DismissNotice,

    // User hover / album loading
    HoverUser(Option<String>),
    LoadUserAlbums(ObfuscatedUser),
    ToggleAddAlbum(usize),
    SubmitAddAlbums,
    CloseAddModal,

    // Album interaction
    // Add an album to, or remove it from, those shown on the display
    ToggleActiveAlbum(Album),
    BrowseAlbum(Album),

    // Connection liveness
    Heartbeat,
    Reconnect,

    // Settings page
    OpenSettings,
    CloseSettings,
    // Position (0.0 – 1.0) of the logarithmic period slider
    PeriodChanged(f32),
    // The typed period, as it is edited and when it is submitted
    PeriodTextChanged(String),
    PeriodTextSubmitted,
    BlurDurationChanged(f32),
    CommitSettings,
    SettingsReceived(f32, f32),

    // Overlay switches and shuffle, in the settings page
    ToggleLocation(bool),
    ToggleDate(bool),
    ToggleTiles(bool),
    ToggleTravelLines(bool),
    MapScaleChanged(f32),
    ToggleSchedule(bool),
    // The screen schedule's two-handled range: the cursor moved to this x,
    // a handle was grabbed, let go
    ScheduleMoved(f32),
    ScheduleGrabbed,
    ScheduleReleased,
    // Send the appearance as it stands to the display
    CommitAppearance,
    // Switch the screen off or on now; the display's answer
    SleepNow,
    WakeNow,
    ScreenStatusReceived(bool, bool),
    SetFillMode(FillMode),
    AppearanceReceived(Appearance),
    Shuffle,

    // Synchronisation
    SyncNow,
    OpenActivity,
    CloseActivity,
    SyncStatusReceived(SyncStatus),
    SyncLogReceived(SyncLogEntry),

    // Once a second while a sync countdown is shown, to redraw it
    Tick,
}

pub struct Application {
    pub node: Option<Arc<Node>>,
    pub users: HashMap<String, ObfuscatedUser>,
    // The albums shown on the display, as (user_id, album_id)
    pub active_albums: Vec<(String, String)>,
    pub albums: HashMap<(String, String), Album>,

    pub album_covers: HashMap<(String, String), Handle>,
    pub album_photos: HashMap<(String, String), HashMap<String, Photo>>,
    pub photo_thumbnails: HashMap<(String, String, String), Handle>,

    pub active_image: Option<Handle>,
    pub add_state: Option<Vec<(bool, Album)>>,
    pub hovered_user: Option<String>,

    // Album whose thumbnails are shown in the browse grid. Kept separate from
    // `active_albums` so an album playing on the display can be inspected
    // without changing it, and vice versa.
    pub browsing_album: Option<(String, String)>,

    // Timing settings as last confirmed by the display application, and whether
    // the settings page is open.
    pub settings: Settings,
    pub appearance: Appearance,

    // Whether the display's screen is on, and whether by a manual override
    pub screen_status: Option<(bool, bool)>,

    // The screen schedule range: the cursor's x over it, and the handle
    // being dragged (true: the sleep time, false: the wake time)
    schedule_cursor: f32,
    schedule_drag: Option<bool>,
    pub show_settings: bool,

    // Connection liveness. `last_seen` is the moment the most recent packet of
    // any kind arrived; `waiting_since` is when the current node was created, so
    // a link that never produced a single packet can still be judged.
    pub last_seen: Option<Instant>,
    pub waiting_since: Option<Instant>,

    // A message from the display for the user, e.g. a refused sign-in
    pub notice: Option<String>,

    // The period as typed into the settings page, and whether the last value
    // submitted could not be understood
    pub period_text: String,
    pub period_text_invalid: bool,

    // The display's sync state and when it arrived (its times are relative to
    // sending, so they are counted from this moment), plus recent activity,
    // oldest first, with the moment each line happened.
    pub sync_status: Option<(Instant, SyncStatus)>,
    pub sync_log: VecDeque<(Instant, bool, String)>,
    pub show_activity: bool,

    // Per album (user_id, album_id), as counted by the display: photos
    // downloaded, photos listed
    pub album_counts: HashMap<(String, String), (u32, u32)>,

    // Disk space on the display, as last reported
    pub storage_usage: Option<StorageUsage>,
}

/// How the control application is currently faring against the display.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionStatus {
    /// No node yet, or one that has not produced any traffic yet.
    Connecting,
    /// A packet arrived recently.
    Live,
    /// Nothing has arrived for long enough that the link should be treated as
    /// down — the display was restarted, went away, or the network dropped.
    Lost,
}

/// How often the control application probes the display.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(2);

/// Silence beyond this is treated as a dead connection. Comfortably more than
/// several heartbeat intervals, so a single dropped probe does not raise a
/// false alarm.
const LIVENESS_TIMEOUT: Duration = Duration::from_secs(7);

#[allow(clippy::derivable_impls)]
impl Default for Application {
    fn default() -> Application {
        Application {
            node: None,
            users: HashMap::new(),
            active_albums: Vec::new(),
            albums: HashMap::new(),
            album_covers: HashMap::new(),
            album_photos: HashMap::new(),
            photo_thumbnails: HashMap::new(),
            active_image: None,
            add_state: None,
            hovered_user: None,
            browsing_album: None,
            settings: Settings::default(),
            appearance: Appearance::default(),
            screen_status: None,
            schedule_cursor: 0.0,
            schedule_drag: None,
            show_settings: false,
            last_seen: None,
            waiting_since: None,
            notice: None,
            period_text: settings::format_duration(Settings::default().period),
            period_text_invalid: false,
            sync_status: None,
            sync_log: VecDeque::new(),
            show_activity: false,
            album_counts: HashMap::new(),
            storage_usage: None,
        }
    }
}

impl Application {
    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Initialise => {
                Task::batch(vec![
                    Task::future(crate::control::discovery::connect_to_display())
                        .map(|res| match res {
                            Ok(node) => Message::NodeCreated(Arc::new(node)),
                            Err(e) => Message::Error(e.into()),
                        }),
                ])
            }

            Message::NodeCreated(mut node) => {
                let task = if let Some(node) = Arc::get_mut(&mut node) {
                    match node.take_receiver() {
                        Some(receiver) => {
                            Task::stream(ReceiverStream::new(receiver)).map(Message::Recv)
                        }
                        None => Task::done(Message::Error(Error::TcpReceiverMissing)),
                    }
                } else {
                    Task::done(Message::Error(Error::CouldNotMutateNodeArc))
                };

                self.node = Some(node);
                self.waiting_since = Some(Instant::now());

                // The display replays its activity log in answer to
                // RequestSyncStatus, so start from empty rather than doubling up.
                self.sync_log.clear();
                self.sync_status = None;

                Task::batch(vec![
                    Task::done(Message::Batch(vec![
                        Message::Send(ControlToDisplay::RequestUsers),
                        Message::Send(ControlToDisplay::RequestAlbums),
                        Message::Send(ControlToDisplay::RequestActive),
                        Message::Send(ControlToDisplay::RequestSettings),
                        Message::Send(ControlToDisplay::RequestSyncStatus),
                    ])),
                    task,
                ])
            }

            Message::Error(e) => {
                eprintln!("ERROR: {e:?}");
                Task::none()
            }

            Message::Send(control_to_display) => {
                match self.node.as_ref() {
                    Some(node_ref) => match to_bytes::<rkyv::rancor::Error>(&control_to_display) {
                        Ok(aligned_vec) => {
                            let sender = node_ref.clone_sender();
                            Task::future(async move {
                                sender
                                    .send(SendPacket {
                                        data: Bytes::from_owner(aligned_vec),
                                        destination: Destination::Server,
                                    })
                                    .await
                            })
                            .map(|res| match res {
                                Ok(()) => Message::None,
                                Err(_) => Message::Error(
                                    lan_tcp::error::Error::MpscChannelFailed.into(),
                                ),
                            })
                        }
                        Err(e) => Task::done(Message::Error(e.into())),
                    },
                    None => Task::done(Message::Error(Error::MissingNode)),
                }
            }

            Message::Batch(messages) => {
                Task::batch(messages.into_iter().map(Task::done))
            }

            // Any packet at all is evidence the link is alive, whatever it says.
            Message::Recv(recv_packet) => {
                self.last_seen = Some(Instant::now());

                match process_packet(self, recv_packet) {
                    Ok(task) => task,
                    Err(e) => Task::done(Message::Error(e)),
                }
            }

            Message::Authenticate => Task::perform(
                oauth2::wrapper::acquire_auth_code(),
                |res| match res {
                    Ok((a, b)) => Message::Send(ControlToDisplay::Authenticated(a, b)),
                    Err(e) => Message::Error(e.into()),
                },
            ),

            // Same browser sign-in as a new user, but sent naming the user it
            // is meant to renew, so the display can refuse a different account.
            Message::Reauthenticate(user_id) => {
                self.notice = None;
                Task::perform(
                    oauth2::wrapper::acquire_auth_code(),
                    move |res| match res {
                        Ok((code, verifier)) => Message::Send(
                            ControlToDisplay::Reauthenticate(user_id.clone(), code, verifier)
                        ),
                        Err(e) => Message::Error(e.into()),
                    },
                )
            }

            Message::DismissNotice => {
                self.notice = None;
                Task::none()
            }

            Message::HoverUser(id) => {
                self.hovered_user = id;
                Task::none()
            }

            Message::LoadUserAlbums(user) => {
                self.add_state = None;
                Task::done(Message::Send(
                    ControlToDisplay::RequestAlbumsBelongingToUser(user),
                ))
            }

            Message::ToggleAddAlbum(index) => {
                if let Some(state) = self.add_state.as_mut() {
                    if let Some((checked, _)) = state.get_mut(index) {
                        *checked = !*checked;
                    }
                }
                Task::none()
            }

            Message::SubmitAddAlbums => {
                // TODO: Also remove albums from the database that were unticked
                let tasks: Vec<Task<Message>> = self
                    .add_state
                    .iter()
                    .flatten()
                    .filter(|(checked, _)| *checked)
                    .map(|(_, album)| {
                        Task::done(Message::Send(ControlToDisplay::AddAlbum(album.clone())))
                    })
                    .collect();
                self.add_state = None;
                Task::batch(tasks)
            }

            Message::CloseAddModal => {
                self.add_state = None;
                Task::none()
            }

            // The display answers with the albums it now shows, which is
            // when the selection here changes.
            Message::ToggleActiveAlbum(album) => {
                let key = (album.user_id.clone(), album.id.clone());
                let mut keys = self.active_albums.clone();
                if let Some(position) = keys.iter().position(|active| *active == key) {
                    keys.remove(position);
                } else {
                    keys.push(key);
                }

                let albums = keys
                    .iter()
                    .filter_map(|key| self.albums.get(key).cloned())
                    .collect();
                Task::done(Message::Send(ControlToDisplay::SetActiveAlbums(albums)))
            }

            // Show an album's contents. Photos and thumbnails stream back one
            // packet at a time, so the grid fills in progressively rather than
            // waiting for the whole album.
            Message::BrowseAlbum(album) => {
                self.browsing_album = Some((album.user_id.clone(), album.id.clone()));
                Task::done(Message::Send(
                    ControlToDisplay::RequestPhotosInAlbum(album),
                ))
            }

            // Probe the display. The reply (or any other traffic) refreshes
            // `last_seen`; continued silence is what marks the link as lost.
            Message::Heartbeat => {
                if self.node.is_some() {
                    Task::done(Message::Send(ControlToDisplay::Ping))
                } else {
                    Task::none()
                }
            }

            // Drop the dead node and build a fresh one. Re-running Initialise
            // also re-requests the full state, so the UI repopulates rather than
            // being left showing whatever it held when the link died.
            Message::Reconnect => {
                self.node = None;
                self.last_seen = None;
                self.waiting_since = None;
                Task::done(Message::Initialise)
            }

            Message::OpenSettings => {
                self.show_settings = true;
                // Re-sync on open so the sliders reflect the display's current
                // state even if another control application changed it.
                Task::done(Message::Send(ControlToDisplay::RequestSettings))
            }

            Message::CloseSettings => {
                self.show_settings = false;
                Task::none()
            }

            // Slider drags only move local state; the change is sent on release
            // so dragging does not flood the display application with packets.
            Message::PeriodChanged(position) => {
                self.settings = Settings::clamped(
                    settings::slider_to_period(position),
                    self.settings.blur_duration,
                );
                self.period_text = settings::format_duration(self.settings.period);
                self.period_text_invalid = false;
                Task::none()
            }

            Message::PeriodTextChanged(text) => {
                self.period_text = text;
                self.period_text_invalid = false;
                Task::none()
            }

            // A typed period is sent as soon as it is submitted, so the display
            // switches to it at once (measured from when the current photo
            // appeared).
            Message::PeriodTextSubmitted => match settings::parse_duration(&self.period_text) {
                Some(period) => {
                    self.settings = Settings::clamped(period, self.settings.blur_duration);
                    self.period_text = settings::format_duration(self.settings.period);
                    self.period_text_invalid = false;
                    Task::done(Message::CommitSettings)
                }
                None => {
                    self.period_text_invalid = true;
                    Task::none()
                }
            },

            Message::BlurDurationChanged(blur_duration) => {
                self.settings = Settings::clamped(self.settings.period, blur_duration);
                Task::none()
            }

            Message::CommitSettings => Task::done(Message::Send(
                ControlToDisplay::SetSettings(
                    self.settings.period,
                    self.settings.blur_duration,
                ),
            )),

            // The display application's authoritative, post-clamp values
            Message::SettingsReceived(period, blur_duration) => {
                self.settings = Settings::clamped(period, blur_duration);
                self.period_text = settings::format_duration(self.settings.period);
                self.period_text_invalid = false;
                Task::none()
            }

            Message::SyncNow => Task::done(Message::Send(ControlToDisplay::SyncNow)),

            // Sent at once: the display shows the change on its next frame
            Message::ToggleLocation(on) => {
                self.appearance.show_location = on;
                Task::done(Message::Send(ControlToDisplay::SetAppearance(self.appearance)))
            }

            Message::ToggleDate(on) => {
                self.appearance.show_date = on;
                Task::done(Message::Send(ControlToDisplay::SetAppearance(self.appearance)))
            }

            Message::ToggleTravelLines(on) => {
                self.appearance.travel_lines = on;
                Task::done(Message::CommitAppearance)
            }

            // Shown while dragging; sent when let go
            Message::MapScaleChanged(scale) => {
                self.appearance.map_scale = scale;
                Task::none()
            }

            Message::ToggleSchedule(on) => {
                self.appearance.screen_schedule = on;
                Task::done(Message::CommitAppearance)
            }

            Message::ScheduleMoved(x) => {
                self.schedule_cursor = x;
                if let Some(sleep_handle) = self.schedule_drag {
                    let minute = schedule_minute(x);
                    if sleep_handle {
                        self.appearance.sleep_at = minute;
                    } else {
                        self.appearance.wake_at = minute;
                    }
                }
                Task::none()
            }

            // Grab whichever handle is nearer the cursor, and move it there
            Message::ScheduleGrabbed => {
                let distance = |minute: u16| (schedule_x(minute) - self.schedule_cursor).abs();
                let sleep_handle = distance(self.appearance.sleep_at) <= distance(self.appearance.wake_at);
                self.schedule_drag = Some(sleep_handle);
                Task::done(Message::ScheduleMoved(self.schedule_cursor))
            }

            Message::ScheduleReleased => match self.schedule_drag.take() {
                Some(_) => Task::done(Message::CommitAppearance),
                None => Task::none(),
            },

            Message::CommitAppearance => {
                Task::done(Message::Send(ControlToDisplay::SetAppearance(self.appearance)))
            }

            Message::SleepNow => Task::done(Message::Send(ControlToDisplay::SetScreen(false))),
            Message::WakeNow => Task::done(Message::Send(ControlToDisplay::SetScreen(true))),

            Message::ScreenStatusReceived(on, manual) => {
                self.screen_status = Some((on, manual));
                Task::none()
            }

            Message::ToggleTiles(on) => {
                self.appearance.tiles = on;
                Task::done(Message::Send(ControlToDisplay::SetAppearance(self.appearance)))
            }

            Message::SetFillMode(fill) => {
                self.appearance.fill = fill;
                Task::done(Message::Send(ControlToDisplay::SetAppearance(self.appearance)))
            }

            // What the display actually saved
            Message::AppearanceReceived(appearance) => {
                // Mid-drag, the schedule handles follow the cursor rather
                // than jumping back to an echo of an earlier position
                let dragging = self.schedule_drag.is_some();
                let (sleep_at, wake_at) = (self.appearance.sleep_at, self.appearance.wake_at);
                self.appearance = appearance;
                if dragging {
                    self.appearance.sleep_at = sleep_at;
                    self.appearance.wake_at = wake_at;
                }
                Task::none()
            }

            Message::Shuffle => Task::done(Message::Send(ControlToDisplay::Shuffle)),

            Message::OpenActivity => {
                self.show_activity = true;
                Task::none()
            }

            Message::CloseActivity => {
                self.show_activity = false;
                Task::none()
            }

            Message::SyncStatusReceived(status) => {
                self.sync_status = Some((Instant::now(), status));
                Task::none()
            }

            Message::SyncLogReceived(entry) => {
                const SYNC_LOG_LENGTH: usize = 300;
                if self.sync_log.len() >= SYNC_LOG_LENGTH {
                    self.sync_log.pop_front();
                }
                let at = Instant::now()
                    .checked_sub(Duration::from_secs(entry.secs_ago))
                    .unwrap_or_else(Instant::now);
                self.sync_log.push_back((at, entry.error, entry.text));
                Task::none()
            }

            // Nothing to do: the redraw that follows every message updates the
            // countdown.
            Message::Tick => Task::none(),

            Message::None => Task::none(),
        }
    }

    /// Poll the display so a dropped link is noticed promptly rather than only
    /// when the user next tries to do something and it silently fails.
    pub fn subscription(&self) -> Subscription<Message> {
        let heartbeat = iced::time::every(HEARTBEAT_INTERVAL).map(|_| Message::Heartbeat);

        // Redraw once a second only while there is a sync time on screen to
        // count.
        if self.sync_status.is_some() {
            Subscription::batch(vec![
                heartbeat,
                iced::time::every(Duration::from_secs(1)).map(|_| Message::Tick),
            ])
        } else {
            heartbeat
        }
    }

    /// Current health of the link to the display.
    ///
    /// Judged purely on when traffic last arrived: the transport reports nothing
    /// about its own state, and a send can appear to succeed into a channel
    /// whose underlying socket has already gone.
    pub fn connection_status(&self) -> ConnectionStatus {
        if self.node.is_none() {
            return ConnectionStatus::Connecting;
        }

        match (self.last_seen, self.waiting_since) {
            // Heard from recently
            (Some(last_seen), _) if last_seen.elapsed() < LIVENESS_TIMEOUT => {
                ConnectionStatus::Live
            }
            // Heard from, but not lately
            (Some(_), _) => ConnectionStatus::Lost,
            // Never heard from; still within the grace period after connecting
            (None, Some(since)) if since.elapsed() < LIVENESS_TIMEOUT => {
                ConnectionStatus::Connecting
            }
            // Never heard from, and long enough that something is wrong
            (None, Some(_)) => ConnectionStatus::Lost,
            (None, None) => ConnectionStatus::Connecting,
        }
    }

    /// What the display's sync is doing, when it last ran and when it next
    /// will, with the controls to run one now and to see the full activity.
    fn sync_bar(&self) -> Element<'_, Message> {
        let live = self.connection_status() == ConnectionStatus::Live;

        let mut row = Row::new()
            .spacing(10)
            .align_y(Vertical::Center)
            .padding([6, 14]);

        let syncing = match &self.sync_status {
            Some((received, status)) => {
                let elapsed = received.elapsed().as_secs();
                let syncing = status.phase != SyncPhase::Idle;

                let (colour, phase) = if syncing {
                    (mocha::BLUE, phase_text(&status.phase))
                } else {
                    (mocha::GREEN, String::from("Sync idle"))
                };

                row = row
                    .push(text("⟳").color(colour).size(14))
                    .push(text(phase).color(mocha::TEXT).size(13));

                if let Some(ago) = status.last_finished_secs_ago {
                    let problems = if status.last_errors == 0 {
                        String::from("no problems")
                    } else {
                        format!("{} problem(s)", status.last_errors)
                    };
                    row = row.push(
                        text(format!(
                            "· last sync {}: {} new photo(s), {problems}",
                            relative_time(ago + elapsed),
                            status.last_new_photos,
                        ))
                        .color(if status.last_errors == 0 { mocha::SURFACE1 } else { mocha::RED })
                        .size(12),
                    );
                }

                row = row.push(Space::new().width(Length::Fill));

                let next = match status.next_sync_in_secs {
                    _ if syncing => String::from("Syncing now"),
                    Some(secs) => format!("Next sync in {}", countdown(secs.saturating_sub(elapsed))),
                    None => String::from("Sync starts once a login works"),
                };
                row = row.push(text(next).color(mocha::TEXT).size(12));

                syncing
            }
            None => {
                row = row
                    .push(text("⟳").color(mocha::SURFACE1).size(14))
                    .push(
                        text(if live { "Waiting for sync status…" } else { "Sync status unavailable" })
                            .color(mocha::SURFACE1)
                            .size(13),
                    )
                    .push(Space::new().width(Length::Fill));
                false
            }
        };

        // Disk space on the display
        if let Some(usage) = &self.storage_usage {
            let used_fraction = 1.0 - usage.disk_available as f64 / usage.disk_total.max(1) as f64;
            row = row.push(
                text(format!(
                    "· Disk: photos {} · {} free of {}",
                    format_bytes(usage.photo_bytes),
                    format_bytes(usage.disk_available),
                    format_bytes(usage.disk_total),
                ))
                // Flag a disk that is nearly full, before downloads start failing
                .color(if used_fraction > 0.9 { mocha::RED } else { mocha::SURFACE1 })
                .size(12),
            );
        }

        // The display's screen, and switching it now
        if let Some((on, manual)) = self.screen_status {
            let state = match (on, manual) {
                (true, false) => "· Screen on",
                (true, true) => "· Screen on (woken)",
                (false, false) => "· Screen off (scheduled)",
                (false, true) => "· Screen off (slept)",
            };
            row = row.push(text(state).color(if on { mocha::SURFACE1 } else { mocha::PEACH }).size(12));

            let mut screen_button = button(text(if on { "Sleep now" } else { "Wake now" }).size(12))
                .style(pill_button_style(if on { mocha::SURFACE1 } else { mocha::PEACH }, mocha::MAUVE))
                .padding([4, 12]);
            if live {
                screen_button = screen_button.on_press(if on { Message::SleepNow } else { Message::WakeNow });
            }
            row = row.push(screen_button);
        }

        // Pressing it mid-sync still works (another sync follows), but the
        // label says so rather than implying nothing is happening.
        let sync_label = if syncing { "Queue another sync" } else { "Sync now" };
        let mut sync_button = button(text(sync_label).size(12))
            .style(pill_button_style(mocha::GREEN, mocha::MAUVE))
            .padding([4, 12]);
        if live {
            sync_button = sync_button.on_press(Message::SyncNow);
        }

        row = row
            .push(sync_button)
            .push(
                button(text(format!("Activity ({})", self.sync_log.len())).size(12))
                    .on_press(Message::OpenActivity)
                    .style(pill_button_style(mocha::SURFACE1, mocha::MAUVE))
                    .padding([4, 12]),
            );

        container(row)
            .style(|_| container::Style {
                background: Some(Background::Color(mocha::BASE)),
                border: Border {
                    color: mocha::SURFACE0,
                    width: 1.0,
                    radius: 0.0.into(),
                },
                ..container::Style::default()
            })
            .width(Length::Fill)
            .into()
    }

    /// The display's recent sync activity, newest first
    fn activity_page(&self) -> Element<'_, Message> {
        let lines = Column::from_iter(self.sync_log.iter().rev().map(|(at, error, line)| {
            Row::new()
                .push(
                    text(relative_time(at.elapsed().as_secs()))
                        .color(mocha::SURFACE1)
                        .size(12)
                        .width(Length::Fixed(90.0)),
                )
                .push(
                    text(line.as_str())
                        .color(if *error { mocha::RED } else { mocha::TEXT })
                        .size(13),
                )
                .spacing(10)
                .into()
        }))
        .spacing(4);

        let body: Element<'_, Message> = if self.sync_log.is_empty() {
            text("No sync activity yet.").color(mocha::SURFACE1).size(13).into()
        } else {
            Scrollable::new(lines).height(Length::Fixed(420.0)).into()
        };

        let mut sync_button = button(text("Sync now").size(13))
            .style(pill_button_style(mocha::GREEN, mocha::MAUVE))
            .padding([8, 16]);
        if self.connection_status() == ConnectionStatus::Live {
            sync_button = sync_button.on_press(Message::SyncNow);
        }

        let page = container(
            Column::new()
                .push(
                    Row::new()
                        .push(text("Sync activity").color(mocha::MAUVE).size(20))
                        .push(Space::new().width(Length::Fill))
                        .push(
                            button(text("✕").size(14).color(mocha::TEXT))
                                .on_press(Message::CloseActivity)
                                .style(ghost_button_style())
                                .padding([4, 8]),
                        )
                        .align_y(Vertical::Center),
                )
                .push(self.sync_bar())
                .push(body)
                .push(
                    Row::new()
                        .push(Space::new().width(Length::Fill))
                        .push(sync_button)
                        .push(
                            button(text("Done").size(13))
                                .on_press(Message::CloseActivity)
                                .style(pill_button_style(mocha::BLUE, mocha::MAUVE))
                                .padding([8, 16]),
                        )
                        .spacing(8)
                        .align_y(Vertical::Center),
                )
                .spacing(16)
                .padding(24),
        )
        .style(|_| container::Style {
            background: Some(Background::Color(mocha::MANTLE)),
            border: Border {
                color: mocha::SURFACE1,
                width: 1.0,
                radius: 12.0.into(),
            },
            ..container::Style::default()
        })
        .max_width(820);

        container(page)
            .style(|_| container::Style {
                background: Some(Background::Color(mocha::MODAL_BG)),
                ..container::Style::default()
            })
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Horizontal::Center)
            .align_y(Vertical::Center)
            .into()
    }

    fn status_bar(&self) -> Element<'_, Message> {
        let status = self.connection_status();

        let (colour, label) = match status {
            ConnectionStatus::Live => (mocha::GREEN, "Connected to display"),
            ConnectionStatus::Connecting => (mocha::BLUE, "Connecting to display…"),
            ConnectionStatus::Lost => (mocha::RED, "Disconnected — display not responding"),
        };

        let mut row = Row::new()
            // A filled dot in the status colour, so the state reads at a glance
            // without parsing the text.
            .push(text("●").color(colour).size(14))
            .push(text(label).color(mocha::TEXT).size(13))
            .spacing(8)
            .align_y(Vertical::Center)
            .padding([6, 14]);

        if let Some(notice) = &self.notice {
            row = row
                .push(Space::new().width(16))
                .push(text(notice.as_str()).color(mocha::RED).size(13))
                .push(
                    button(text("Dismiss").size(12))
                        .on_press(Message::DismissNotice)
                        .style(pill_button_style(mocha::SURFACE1, mocha::MAUVE))
                        .padding([4, 12]),
                );
        }

        row = row.push(Space::new().width(Length::Fill));

        // Offer the remedy next to the diagnosis, rather than making a dead link
        // something the user can only fix by restarting the application.
        if status != ConnectionStatus::Live {
            row = row.push(
                button(text("Reconnect").size(12))
                    .on_press(Message::Reconnect)
                    .style(pill_button_style(mocha::BLUE, mocha::MAUVE))
                    .padding([4, 12]),
            );
        }

        container(row)
            .style(|_| container::Style {
                background: Some(Background::Color(mocha::MANTLE)),
                border: Border {
                    color: mocha::SURFACE0,
                    width: 1.0,
                    radius: 0.0.into(),
                },
                ..container::Style::default()
            })
            .width(Length::Fill)
            .into()
    }

    pub fn view(&self) -> Element<'_, Message> {
        let base: Element<'_, Message> = container(
            Column::new()
                .push(self.status_bar())
                .push(self.sync_bar())
                .push(
                    Row::new()
                        .push(self.users_panel())
                        .push(self.albums_panel())
                        .push(self.active_panel()),
                ),
        )
        .style(|_| container::Style {
            background: Some(Background::Color(mocha::BASE)),
            ..container::Style::default()
        })
        .width(Length::Fill)
        .height(Length::Fill)
        .into();

        if self.show_settings {
            iced::widget::stack([base, self.settings_page()]).into()
        } else if self.show_activity {
            iced::widget::stack([base, self.activity_page()]).into()
        } else if let Some(add_state) = &self.add_state {
            iced::widget::stack([base, self.add_modal(add_state)]).into()
        } else {
            base
        }
    }

    /// Settings page: photo period and crossfade duration.
    ///
    /// The crossfade slider's maximum tracks the period, because a fade that
    /// outlasted the period could never finish before the next photo was due.
    /// Lowering the period therefore drags the crossfade down with it.
    fn settings_page(&self) -> Element<'_, Message> {
        let max_blur = settings::max_blur_for(self.settings.period);

        // The period spans a tenth of a second to a day, so it can be typed
        // exactly, and the slider moves logarithmically so that every value a
        // person would pick is reachable rather than crushed into one end.
        let period_input = text_input("e.g. 45, 90s, 5m, 1h30m", &self.period_text)
            .on_input(Message::PeriodTextChanged)
            .on_submit(Message::PeriodTextSubmitted)
            .size(14)
            .padding([6, 10])
            .width(Length::Fixed(180.0));

        let mut period_row = Column::new()
            .push(
                Row::new()
                    .push(text("Period").color(mocha::TEXT).size(15))
                    .push(Space::new().width(Length::Fill))
                    .push(
                        text(settings::format_duration(self.settings.period))
                            .color(mocha::BLUE)
                            .size(15),
                    )
                    .align_y(Vertical::Center),
            )
            .push(
                Row::new()
                    .push(period_input)
                    .push(
                        button(text("Apply").size(12))
                            .on_press(Message::PeriodTextSubmitted)
                            .style(pill_button_style(mocha::BLUE, mocha::MAUVE))
                            .padding([6, 12]),
                    )
                    .spacing(8)
                    .align_y(Vertical::Center),
            )
            .push(
                slider(
                    0.0..=1.0,
                    settings::period_to_slider(self.settings.period),
                    Message::PeriodChanged,
                )
                .step(0.001_f32)
                .on_release(Message::CommitSettings),
            )
            .spacing(6);

        if self.period_text_invalid {
            period_row = period_row.push(
                text("Not a duration. Try 45, 90s, 5m or 1h30m.")
                    .color(mocha::RED)
                    .size(12),
            );
        }

        let period_row = period_row.push(
            text(format!(
                "Time each photo stays on screen ({} – {}). Applies immediately, counted from when the current photo appeared.",
                settings::format_duration(PERIOD_MIN),
                settings::format_duration(PERIOD_MAX),
            ))
            .color(mocha::SURFACE1)
            .size(12),
        );

        let blur_row = Column::new()
            .push(
                Row::new()
                    .push(text("Blur duration").color(mocha::TEXT).size(15))
                    .push(Space::new().width(Length::Fill))
                    .push(
                        text(format!("{:.1} s", self.settings.blur_duration))
                            .color(mocha::BLUE)
                            .size(15),
                    )
                    .align_y(Vertical::Center),
            )
            .push(
                slider(BLUR_MIN..=max_blur, self.settings.blur_duration, Message::BlurDurationChanged)
                    .step(0.1_f32)
                    .on_release(Message::CommitSettings),
            )
            .push(
                text(format!(
                    "Crossfade between photos (0.1 – 5 s, currently capped at {max_blur:.1} s by the period)"
                ))
                .color(mocha::SURFACE1)
                .size(12),
            )
            .spacing(6);

        let overlay_switch = |label: &'static str, hint: &'static str, on: bool, message: fn(bool) -> Message| {
            Column::new()
                .push(
                    Row::new()
                        .push(text(label).color(mocha::TEXT).size(15))
                        .push(Space::new().width(Length::Fill))
                        .push(toggler(on).on_toggle(message).size(20))
                        .align_y(Vertical::Center),
                )
                .push(text(hint).color(mocha::SURFACE1).size(12))
                .spacing(6)
        };

        let display_rows = Column::new()
            .push(
                Column::new()
                    .push(
                        Row::new()
                            .push(text("Photo size").color(mocha::TEXT).size(15))
                            .push(Space::new().width(Length::Fill))
                            .push(
                                pick_list(FillMode::ALL, Some(self.appearance.fill), Message::SetFillMode)
                                    .text_size(13)
                                    .padding([6, 10]),
                            )
                            .align_y(Vertical::Center),
                    )
                    .push(
                        text("Fit shows the whole photo over a blurred copy of itself; Fill covers the screen and crops what does not fit. Photos closer to square than 4:3 are always shown whole.")
                            .color(mocha::SURFACE1)
                            .size(12),
                    )
                    .spacing(6),
            )
            .push(overlay_switch(
                "Tile 4 photos",
                "Four photos at once in a 2×2 grid, one changing each period.",
                self.appearance.tiles,
                Message::ToggleTiles,
            ))
            .push(overlay_switch(
                "Location map",
                "A small world map in the bottom right, pinned where each photo was taken. Hidden for photos that do not record a location.",
                self.appearance.show_location,
                Message::ToggleLocation,
            ))
            .push(overlay_switch(
                "Travel lines",
                "Gently curved lines on the map tracing the journey from one photo's place to the next. Hops under 50 km, and journeys already drawn, add no line; the 12 latest are kept.",
                self.appearance.travel_lines,
                Message::ToggleTravelLines,
            ))
            .push(
                Column::new()
                    .push(
                        Row::new()
                            .push(text("Map size").color(mocha::TEXT).size(15))
                            .push(Space::new().width(Length::Fill))
                            .push(
                                text(format!("{:.0}%", self.appearance.map_scale * 100.0))
                                    .color(mocha::BLUE)
                                    .size(15),
                            )
                            .align_y(Vertical::Center),
                    )
                    .push(
                        slider(MAP_SCALE_MIN..=MAP_SCALE_MAX, self.appearance.map_scale, Message::MapScaleChanged)
                            .step(0.05_f32)
                            .on_release(Message::CommitAppearance),
                    )
                    .spacing(6),
            )
            .push(overlay_switch(
                "Date",
                "The date each photo was taken, like 12th Nov 2024, in the bottom left.",
                self.appearance.show_date,
                Message::ToggleDate,
            ))
            .push(self.schedule_row())
            .push(
                Column::new()
                    .push(
                        Row::new()
                            .push(text("Order").color(mocha::TEXT).size(15))
                            .push(Space::new().width(Length::Fill))
                            .push(
                                button(text("Shuffle now").size(12))
                                    .on_press(Message::Shuffle)
                                    .style(pill_button_style(mocha::BLUE, mocha::MAUVE))
                                    .padding([6, 12]),
                            )
                            .align_y(Vertical::Center),
                    )
                    .push(
                        text("Puts the album in a new random order and switches to a random photo straight away.")
                            .color(mocha::SURFACE1)
                            .size(12),
                    )
                    .spacing(6),
            )
            .spacing(20);

        let page = container(Scrollable::new(
            Column::new()
                .push(
                    Row::new()
                        .push(text("Settings").color(mocha::MAUVE).size(20))
                        .push(Space::new().width(Length::Fill))
                        .push(
                            button(text("✕").size(14).color(mocha::TEXT))
                                .on_press(Message::CloseSettings)
                                .style(ghost_button_style())
                                .padding([4, 8]),
                        )
                        .align_y(Vertical::Center),
                )
                .push(period_row)
                .push(blur_row)
                .push(display_rows)
                .push(
                    Row::new()
                        .push(Space::new().width(Length::Fill))
                        .push(
                            button(text("Done").size(13))
                                .on_press(Message::CloseSettings)
                                .style(pill_button_style(mocha::BLUE, mocha::MAUVE))
                                .padding([8, 16]),
                        )
                        .align_y(Vertical::Center),
                )
                .spacing(20)
                .padding(24),
        ))
        .style(|_| container::Style {
            background: Some(Background::Color(mocha::MANTLE)),
            border: Border {
                color: mocha::SURFACE1,
                width: 1.0,
                radius: 12.0.into(),
            },
            ..container::Style::default()
        })
        .max_width(480);

        container(page)
            .style(|_| container::Style {
                background: Some(Background::Color(mocha::MODAL_BG)),
                ..container::Style::default()
            })
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Horizontal::Center)
            .align_y(Vertical::Center)
            .into()
    }

    /// The screen schedule: a switch, and a 24-hour track with two handles,
    /// the time the screen goes off and the time it comes back, the span
    /// between them (which may wrap past midnight) shaded.
    fn schedule_row(&self) -> Element<'_, Message> {
        let appearance = &self.appearance;
        let (sleep_x, wake_x) = (schedule_x(appearance.sleep_at), schedule_x(appearance.wake_at));
        let active = appearance.screen_schedule;
        let shade = if active { mocha::MAUVE } else { mocha::SURFACE1 };

        let bar = |from: f32, to: f32, colour: Color| -> Element<'_, Message> {
            Row::new()
                .push(Space::new().width(Length::Fixed(from)))
                .push(
                    container(Space::new())
                        .width(Length::Fixed((to - from).max(0.0)))
                        .height(Length::Fixed(6.0))
                        .style(move |_| container::Style {
                            background: Some(Background::Color(colour)),
                            border: Border { radius: 3.0.into(), ..Border::default() },
                            ..container::Style::default()
                        }),
                )
                .height(Length::Fill)
                .align_y(Vertical::Center)
                .into()
        };
        let knob = |x: f32, colour: Color| -> Element<'_, Message> {
            Row::new()
                .push(Space::new().width(Length::Fixed((x - SCHEDULE_KNOB / 2.0).max(0.0))))
                .push(
                    container(Space::new())
                        .width(Length::Fixed(SCHEDULE_KNOB))
                        .height(Length::Fixed(SCHEDULE_KNOB))
                        .style(move |_| container::Style {
                            background: Some(Background::Color(colour)),
                            border: Border { radius: (SCHEDULE_KNOB / 2.0).into(), color: mocha::BASE, width: 2.0 },
                            ..container::Style::default()
                        }),
                )
                .height(Length::Fill)
                .align_y(Vertical::Center)
                .into()
        };

        let mut layers = iced::widget::Stack::new()
            .width(Length::Fixed(SCHEDULE_WIDTH))
            .height(Length::Fixed(SCHEDULE_HEIGHT))
            .push(bar(0.0, SCHEDULE_WIDTH, mocha::SURFACE0));
        if appearance.sleep_at <= appearance.wake_at {
            layers = layers.push(bar(sleep_x, wake_x, shade));
        } else {
            layers = layers
                .push(bar(0.0, wake_x, shade))
                .push(bar(sleep_x, SCHEDULE_WIDTH, shade));
        }
        let layers = layers
            .push(knob(wake_x, if active { mocha::YELLOW } else { mocha::SURFACE1 }))
            .push(knob(sleep_x, if active { mocha::BLUE } else { mocha::SURFACE1 }));

        let track = mouse_area(layers)
            .on_move(|point| Message::ScheduleMoved(point.x))
            .on_press(Message::ScheduleGrabbed)
            .on_release(Message::ScheduleReleased)
            .on_exit(Message::ScheduleReleased);

        let hours = Row::from_iter(["00:00", "06:00", "12:00", "18:00", "24:00"].into_iter().enumerate().flat_map(|(i, label)| {
            let mut parts: Vec<Element<'_, Message>> = Vec::new();
            if i > 0 {
                parts.push(Space::new().width(Length::Fill).into());
            }
            parts.push(text(label).color(mocha::SURFACE1).size(11).into());
            parts
        }))
        .width(Length::Fixed(SCHEDULE_WIDTH));

        Column::new()
            .push(
                Row::new()
                    .push(text("Screen schedule").color(mocha::TEXT).size(15))
                    .push(Space::new().width(Length::Fill))
                    .push(toggler(active).on_toggle(Message::ToggleSchedule).size(20))
                    .align_y(Vertical::Center),
            )
            .push(
                text(format!(
                    "Off at {} (blue), back on at {} (yellow). Drag either end. Sleep now and Wake now, beside Sync now, hold until the schedule next changes over.",
                    settings::format_time_of_day(appearance.sleep_at),
                    settings::format_time_of_day(appearance.wake_at),
                ))
                .color(mocha::SURFACE1)
                .size(12),
            )
            .push(track)
            .push(hours)
            .spacing(6)
            .into()
    }

    fn users_panel(&self) -> Element<'_, Message> {
        let list = Column::from_iter(self.users.values().map(|user| {
            let is_hovered = self.hovered_user.as_deref() == Some(user.id.as_str());
            let name = user.name.as_deref().unwrap_or("Unknown");

            let mut inner = Column::new()
                .push(text(name).color(mocha::TEXT).size(14))
                .spacing(6)
                .padding([8, 10]);

            // A lapsed login is shown whether or not the card is hovered: it is
            // the reason an album has stopped updating, and the fix is here.
            if user.needs_sign_in {
                let hint = match user.email.as_deref() {
                    Some(email) => format!("Sign-in expired — sign in as {email}"),
                    None => String::from("Sign-in expired"),
                };
                inner = inner
                    .push(text(hint).color(mocha::RED).size(12))
                    .push(
                        button(text("Sign in again").size(12))
                            .on_press(Message::Reauthenticate(user.id.clone()))
                            .style(pill_button_style(mocha::RED, mocha::MAUVE))
                            .padding([4, 10]),
                    );
            }

            if is_hovered {
                inner = inner.push(
                    button(text("Load Albums").size(12))
                        .on_press(Message::LoadUserAlbums(user.clone()))
                        .style(pill_button_style(mocha::BLUE, mocha::MAUVE))
                        .padding([4, 10]),
                );
            }

            let card = container(inner)
                .style(move |_| container::Style {
                    background: Some(Background::Color(if is_hovered {
                        mocha::SURFACE1
                    } else {
                        mocha::SURFACE0
                    })),
                    border: Border { radius: 8.0.into(), ..Border::default() },
                    ..container::Style::default()
                })
                .width(Length::Fill);

            mouse_area(card)
                .on_enter(Message::HoverUser(Some(user.id.clone())))
                .on_exit(Message::HoverUser(None))
                .into()
        }))
        .spacing(6)
        .padding([0, 8]);

        panel(
            "Users",
            Scrollable::new(list).height(Length::Fill).into(),
            Some(
                button(text("Authenticate New").size(13))
                    .on_press(Message::Authenticate)
                    .style(pill_button_style(mocha::GREEN, mocha::MAUVE))
                    .padding([8, 16])
                    .width(Length::Fill)
                    .into(),
            ),
        )
    }

    fn albums_panel(&self) -> Element<'_, Message> {
        let list = Column::from_iter(self.albums.values().map(|album| {
            let key = (album.user_id.clone(), album.id.clone());
            let is_active = self.active_albums.contains(&key);

            let mut row = Row::new()
                .align_y(Vertical::Center)
                .padding([6, 8])
                .spacing(8);

            if let Some(h) = self.album_covers.get(&key) {
                row = row.push(image(h.clone()).width(36).height(36));
            }

            let label = Column::new()
                .push(
                    text(&album.name)
                        .color(if is_active { mocha::BASE } else { mocha::TEXT })
                        .size(14),
                )
                .push(
                    text(match (self.album_counts.get(&key), album.num_items) {
                        (Some((downloaded, listed)), _) if downloaded < listed => {
                            format!("{downloaded} of {listed} downloaded")
                        }
                        (Some((_, listed)), _) => format!("{listed} photos"),
                        (None, Some(count)) => format!("{count} items"),
                        (None, None) => "— items".to_string(),
                    })
                    .color(if is_active { mocha::BASE } else { mocha::SURFACE1 })
                    .size(11),
                )
                .spacing(2);

            row = row.push(label);

            // The checkbox chooses whether the album is shown on the display
            // (any number can be); the rest of the row opens it in the
            // browse grid.
            let toggled = album.clone();
            Row::new()
                .push(
                    checkbox(is_active)
                        .on_toggle(move |_| Message::ToggleActiveAlbum(toggled.clone())),
                )
                .push(
                    button(row)
                        .on_press(Message::BrowseAlbum(album.clone()))
                        .style(album_row_style(is_active))
                        .width(Length::Fill),
                )
                .spacing(6)
                .align_y(Vertical::Center)
                .into()
        }))
        .spacing(4)
        .padding([0, 8]);

        panel(
            "Albums",
            Scrollable::new(list).height(Length::Fill).into(),
            Some(
                button(text("Settings").size(13))
                    .on_press(Message::OpenSettings)
                    .style(pill_button_style(mocha::MAUVE, mocha::BLUE))
                    .padding([8, 16])
                    .width(Length::Fill)
                    .into(),
            ),
        )
    }

    /// How many photos of an album this control application holds a thumbnail
    /// for, against the album's total item count.
    ///
    /// Thumbnails arrive one packet at a time — both in response to browsing an
    /// album and unprompted as downloads finish on the display — so this ratio
    /// climbs on its own and doubles as a download progress readout.
    fn album_progress(&self, key: &(String, String)) -> (Option<usize>, Option<i64>) {
        // Only the display's own count says how much is downloaded. The
        // thumbnails held here depend on what this application happened to be
        // sent while connected, so they are no measure of it; until the
        // display reports, only the album's size is shown.
        match self.album_counts.get(key) {
            Some((downloaded, listed)) => (Some(*downloaded as usize), Some(*listed as i64)),
            None => (None, self.albums.get(key).and_then(|album| album.num_items)),
        }
    }

    fn active_panel(&self) -> Element<'_, Message> {
        let mut body = Column::new().spacing(12).padding([0, 8]);

        // The albums being shown: covers side by side, then their names
        let shown: Vec<_> = self
            .active_albums
            .iter()
            .filter_map(|key| self.albums.get(key).map(|album| (key, album)))
            .collect();

        if !shown.is_empty() {
            let cover_size = if shown.len() == 1 { 100.0 } else { 56.0 };
            let covers = Row::from_iter(shown.iter().take(4).filter_map(|(key, _)| {
                self.album_covers
                    .get(*key)
                    .map(|h| image(h.clone()).width(cover_size).height(cover_size).into())
            }))
            .spacing(6);

            let names = shown
                .iter()
                .map(|(_, album)| album.name.as_str())
                .collect::<Vec<_>>()
                .join(" · ");

            let mut album_col = Column::new()
                .spacing(8)
                .align_x(Horizontal::Center)
                .padding(12)
                .push(covers)
                .push(text(names).color(mocha::TEXT).size(15));

            if shown.len() > 1 {
                album_col = album_col.push(
                    text(format!("{} albums, shuffled together", shown.len()))
                        .color(mocha::SURFACE1)
                        .size(12),
                );
            }

            body = body.push(
                container(album_col)
                    .align_x(Horizontal::Center)
                    .width(Length::Fill),
            );
        }

        if let Some(h) = &self.active_image {
            body = body.push(image(h.clone()).width(Length::Fill));
        } else {
            body = body.push(
                container(
                    text("Waiting for the display to report a photo…")
                        .color(mocha::SURFACE1)
                        .size(13),
                )
                .align_x(Horizontal::Center)
                .width(Length::Fill),
            );
        }

        // Thumbnail grid for the album being browsed
        if let Some(key) = &self.browsing_album {
            let (downloaded, total) = self.album_progress(key);

            let heading = match (downloaded, total) {
                (Some(downloaded), Some(total)) if (downloaded as i64) < total => {
                    format!("{downloaded} of {total} downloaded")
                }
                (Some(_), Some(total)) => format!("All {total} downloaded"),
                (_, Some(total)) => format!("{total} photos"),
                (_, None) => String::new(),
            };

            body = body.push(
                Row::new()
                    .push(text("Photos").color(mocha::MAUVE).size(16))
                    .push(Space::new().width(Length::Fill))
                    .push(text(heading).color(mocha::TEXT).size(13))
                    .align_y(Vertical::Center),
            );

            let mut thumbnails = Row::new().spacing(6).width(Length::Fill);
            let mut shown = 0;

            // Iterate the album's photos so ordering is stable, rather than
            // walking the thumbnail map directly.
            if let Some(photos) = self.album_photos.get(key) {
                let mut ids: Vec<&String> = photos.keys().collect();
                ids.sort();

                for id in ids {
                    let thumb_key =
                        (key.0.clone(), key.1.clone(), id.clone());

                    if let Some(handle) = self.photo_thumbnails.get(&thumb_key) {
                        thumbnails = thumbnails.push(
                            container(image(handle.clone()).width(88).height(88))
                                .style(|_| container::Style {
                                    background: Some(Background::Color(mocha::SURFACE0)),
                                    border: Border {
                                        radius: 6.0.into(),
                                        ..Border::default()
                                    },
                                    ..container::Style::default()
                                }),
                        );
                        shown += 1;
                    }
                }
            }

            if shown == 0 {
                body = body.push(
                    text("No photos downloaded yet — they will appear as they arrive.")
                        .color(mocha::SURFACE1)
                        .size(12),
                );
            } else {
                body = body.push(thumbnails.wrap());
            }
        }

        panel("Active Album", Scrollable::new(body).height(Length::Fill).into(), None)
    }

    fn add_modal<'a>(&'a self, add_state: &'a [(bool, Album)]) -> Element<'a, Message> {
        let album_list = Column::from_iter(add_state.iter().enumerate().map(|(i, (checked, album))| {
            Row::new()
                .push(
                    checkbox(*checked)
                        .on_toggle(move |_| Message::ToggleAddAlbum(i)),
                )
                .push(text(&album.name).color(mocha::TEXT).size(14))
                .align_y(Vertical::Center)
                .spacing(8)
                .into()
        }))
        .spacing(10)
        .padding([4, 0]);

        let modal = container(
            Column::new()
                .push(
                    Row::new()
                        .push(text("Add Albums").color(mocha::MAUVE).size(20))
                        .push(Space::new().width(Length::Fill))
                        .push(
                            button(text("✕").size(14).color(mocha::TEXT))
                                .on_press(Message::CloseAddModal)
                                .style(ghost_button_style())
                                .padding([4, 8]),
                        )
                        .align_y(Vertical::Center),
                )
                .push(Scrollable::new(album_list).height(Length::Fixed(360.0)))
                .push(
                    Row::new()
                        .push(Space::new().width(Length::Fill))
                        .push(
                            button(text("Cancel").size(13))
                                .on_press(Message::CloseAddModal)
                                .style(ghost_button_style())
                                .padding([8, 16]),
                        )
                        .push(
                            button(text("Submit").size(13))
                                .on_press(Message::SubmitAddAlbums)
                                .style(pill_button_style(mocha::BLUE, mocha::MAUVE))
                                .padding([8, 16]),
                        )
                        .spacing(8)
                        .align_y(Vertical::Center),
                )
                .spacing(16)
                .padding(24),
        )
        .style(|_| container::Style {
            background: Some(Background::Color(mocha::MANTLE)),
            border: Border {
                color: mocha::SURFACE1,
                width: 1.0,
                radius: 12.0.into(),
            },
            ..container::Style::default()
        })
        .max_width(480);

        container(modal)
            .style(|_| container::Style {
                background: Some(Background::Color(mocha::MODAL_BG)),
                ..container::Style::default()
            })
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Horizontal::Center)
            .align_y(Vertical::Center)
            .into()
    }
}

fn panel<'a>(
    title: &'static str,
    content: Element<'a, Message>,
    bottom: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    let mut col = Column::new()
        .push(
            container(text(title).color(mocha::MAUVE).size(18))
                .padding(Padding { top: 16.0, right: 16.0, bottom: 10.0, left: 16.0 }),
        )
        .push(content)
        .height(Length::Fill);

    if let Some(b) = bottom {
        col = col.push(
            container(b).padding(Padding { top: 8.0, right: 16.0, bottom: 16.0, left: 16.0 }),
        );
    }

    container(col)
        .style(|_| container::Style {
            background: Some(Background::Color(mocha::MANTLE)),
            border: Border {
                color: mocha::SURFACE0,
                width: 1.0,
                radius: 0.0.into(),
            },
            ..container::Style::default()
        })
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

/// A sync phase in words
fn phase_text(phase: &SyncPhase) -> String {
    match phase {
        SyncPhase::Idle => String::from("Sync idle"),
        SyncPhase::RefreshingLogins => String::from("Renewing logins…"),
        SyncPhase::ListingAlbums(done, total) => {
            format!("Checking albums for new photos ({} of {total})", (done + 1).min(*total))
        }
        SyncPhase::Downloading(done, failed, total) => {
            let mut line = format!("Downloading photos: {} of {total}", done + failed);
            if *failed > 0 {
                line.push_str(&format!(", {failed} failed"));
            }
            line
        }
    }
}

/// "just now", "42 s ago", "5 min ago", "2 h ago"
fn relative_time(secs_ago: u64) -> String {
    match secs_ago {
        0..=4 => String::from("just now"),
        5..=59 => format!("{secs_ago} s ago"),
        60..=3599 => format!("{} min ago", secs_ago / 60),
        _ => format!("{} h ago", secs_ago / 3600),
    }
}

/// A countdown as m:ss, or h:mm:ss past an hour
fn countdown(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Bytes in the largest unit that keeps the number readable: "2.3 GB"
fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// The screen schedule track's size, and its handles' diameter
const SCHEDULE_WIDTH: f32 = 400.0;
const SCHEDULE_HEIGHT: f32 = 28.0;
const SCHEDULE_KNOB: f32 = 16.0;
/// Schedule times move in steps of this many minutes
const SCHEDULE_STEP: u16 = 15;

/// Where on the schedule track a time of day falls
fn schedule_x(minute: u16) -> f32 {
    minute as f32 / MINUTES_PER_DAY as f32 * SCHEDULE_WIDTH
}

/// The time of day at a point on the schedule track, to the nearest step
fn schedule_minute(x: f32) -> u16 {
    let fraction = (x / SCHEDULE_WIDTH).clamp(0.0, 1.0);
    let steps = (fraction * (MINUTES_PER_DAY / SCHEDULE_STEP) as f32).round() as u16;
    (steps * SCHEDULE_STEP).min(MINUTES_PER_DAY - SCHEDULE_STEP)
}
