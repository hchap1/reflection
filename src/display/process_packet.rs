use iced::Task;
use onedrive_albums::api::albums::get_albums;
use onedrive_albums::api::drive::get_user;
use onedrive_albums::authentication::oauth2::api::post_oauth2_code;
use rkyv::Archived;
use rkyv::access;
use lan_tcp::networking::node::RecvPacket;
use rkyv::option::ArchivedOption;

use crate::display::application::Application;
use crate::backend::database::authentication_storage::Authentication;
use crate::backend::database::sql::Album;
use crate::backend::database::sql::ArchivedAlbum;
use crate::backend::database::sql::SQL;
use crate::backend::database::sql::User;
use crate::backend::directories::image::ReflectionImage;
use crate::backend::networking::network_message::ArchivedControlToDisplay;
use crate::backend::networking::network_message::ControlToDisplay;
use crate::backend::networking::network_message::DisplayToControl;
use crate::backend::networking::network_message::SyncLogEntry;
use crate::display::check_all::SyncEvent;
use crate::display::application::Message;
use crate::error::Error;
use crate::error::Res;

/// Authenticate a user, add to the database and then return the new user
///
/// With `expected_user_id`, the sign-in renews that existing user and is
/// refused, storing nothing, if it turns out to be a different account.
async fn authenticate(
    temporary_token: String,
    pkce_verifier: String,
    expected_user_id: Option<String>
) -> Res<User> {
    let token_set = post_oauth2_code(temporary_token, pkce_verifier).await?;
    let drive_user = get_user(token_set.access_token.clone()).await?;

    if let Some(expected_id) = expected_user_id
        && drive_user.id != expected_id
    {
        let expected = SQL::select_user_by_id(expected_id.clone())
            .await?
            .and_then(|user| user.email.or(user.name))
            .unwrap_or(expected_id);

        let got = drive_user.email
            .or(drive_user.display_name)
            .unwrap_or(drive_user.id);

        return Err(Error::WrongAccount(format!(
            "expected {expected}, but the browser signed in as {got}"
        )));
    }

    let mut user = User {
        id: drive_user.id,
        email: drive_user.email,
        name: drive_user.display_name,
        refresh_token: token_set.refresh_token.clone(),
        expiry_date_time: token_set.absolute_expiration as i64
    };

    // Saves the user and caches the access token, replacing any token held
    // from an earlier (possibly expired) login of the same account.
    Authentication::store(&mut user, token_set).await?;

    Ok(user)
}

/// Report the outcome of a sign-in to the control applications.
///
/// A new or renewed login may unblock albums that could not be synced before,
/// so a successful one syncs straight away rather than at the next poll. A
/// failed one is reported back, since the person who just finished signing in
/// in a browser is otherwise left with no sign anything went wrong.
fn authentication_result(res: Res<User>) -> Message {
    match res {
        Ok(user) => Message::Batch(vec![
            Message::Send(DisplayToControl::UserInformation(user.into())),
            Message::SynchronisePhotos
        ]),
        Err(e) => Message::Batch(vec![
            Message::Send(DisplayToControl::AuthenticationRejected(match &e {
                Error::WrongAccount(reason) => format!("Wrong account: {reason}"),
                other => format!("Sign-in failed: {other}")
            })),
            Message::Error(e)
        ])
    }
}

pub fn own_album(album: &ArchivedAlbum) -> Album {
    Album {
        id: album.id.to_string(),
        user_id: album.user_id.to_string(),
        name: album.name.to_string(),
        num_items: match album.num_items {
            ArchivedOption::Some(v) => Some(v.to_native()),
            ArchivedOption::None => None
        },
        cover_image_id: match &album.cover_image_id {
            ArchivedOption::Some(v) => Some(v.to_string()),
            ArchivedOption::None => None
        }
    }
}

async fn load_thumbnail_by_id(album: Album) -> Res<(Album, ReflectionImage)> {

    let photo_id = album.cover_image_id
        .as_ref()
        .ok_or(Error::NoThumbnail)?;

    let photo = SQL::select_photo_by_id(
        photo_id,
        &album.id,
        &album.user_id
    ).await?;

    let photo = photo.ok_or(Error::NoThumbnail)?;
    ReflectionImage::load_thumbnail(photo).await.map(|f| (album, f))
}

/// Get all the albums belonging to the given user from onedrive, do not touch database
async fn get_albums_belonging_to_user(user_id: String) -> Res<Vec<Album>> {
    let user = SQL::select_user_by_id(user_id).await?;
    let mut user = user.ok_or(Error::NoSuchUserInDatabase)?;
    let access_token = Authentication::get_access_token(&mut user).await?;
    Ok(
        get_albums(access_token)
            .await?
            .into_iter()
            .map(|md| Album {
                id: md.id,
                user_id: user.id.clone(),
                name: md.name,
                num_items: Some(md.num_items as i64),
                cover_image_id: md.cover_image_id
            })
            .collect()
    )
}

/// Save this into the database
/// Update the display server and control application
async fn set_active_album(
    album: Option<Album>
) -> Res<()> {

    // If the album exists
    if let Some(album) = album {
        // Ensure that the album is actually on record
        if !SQL::select_all_albums()
            .await?
            .into_iter()
            .any(|db_album| db_album.id == album.id) {
            Err(Error::InvalidAlbum)?
        }

        // Record the new setting
        let album_id = album.id;
        let user_id = album.user_id;
        let combination = format!(
            "{:04}{}{}",
            album_id.len(),
            album_id,
            user_id
        );
        SQL::insert_or_update_setting("active_album", &combination).await?;
    } else {

        // Delete the current album setting
        SQL::delete_setting_by_name("active_album").await?;
    }

    Ok(())
}

pub fn process_packet(
    application: &mut Application,
    recv_packet: RecvPacket
) -> Res<Task<Message>> {

    println!("PROCESS PACKET CALLED!");
    // It is expected that recv_packet contains a ControlToDisplay
    let control_to_display: &Archived<ControlToDisplay> = access::<
        Archived<ControlToDisplay>,
        rkyv::rancor::Error
    >(&recv_packet.data)?;

    println!("PACKET: {control_to_display:?}");

    // Process the command
    let task = match control_to_display {

        ArchivedControlToDisplay::RequestUsers => Task::perform(
            SQL::select_all_users(),
            |res| match res {
                Ok(users) => Message::Batch(
                    users.into_iter()
                        .map(|user| Message::Send(
                            DisplayToControl::UserInformation(user.into())
                        ))
                        .collect()
                ),
                Err(e) => Message::Error(e)
            }
        ),

        ArchivedControlToDisplay::RequestAlbums => {
            let progress: Vec<Message> = application.album_counts
                .iter()
                .map(|((user_id, album_id), (downloaded, listed))| Message::Send(
                    DisplayToControl::AlbumProgress(
                        user_id.clone(), album_id.clone(), *downloaded, *listed
                    )
                ))
                .collect();

            Task::perform(
                SQL::select_all_albums(),
                move |res| match res {
                    // Albums first, so each progress report has an album to
                    // belong to when it arrives
                    Ok(albums) => Message::Batch(
                        albums.into_iter()
                            .map(|album| Message::Send(
                                DisplayToControl::AlbumInformation(album)
                            ))
                            .chain(progress.clone())
                            .collect()
                    ),
                    Err(e) => Message::Error(e)
                }
            )
        },

        ArchivedControlToDisplay::RequestAlbumCover(album) => Task::perform(
            load_thumbnail_by_id(own_album(album)),
            |res| match res {
                Ok((album, image)) => Message::Send(
                    DisplayToControl::ReturnAlbumCover(album, image)
                ),
                Err(e) => Message::Error(e)
            }
        ),

        // Authenticate with the temporary token
        ArchivedControlToDisplay::Authenticated(temporary_token, pkce_verifier) => Task::perform(
            authenticate(
                temporary_token.to_string(),
                pkce_verifier.to_string(),
                None
            ),
            authentication_result
        ),

        // Sign an existing user in again, checking it is the same account
        ArchivedControlToDisplay::Reauthenticate(user_id, temporary_token, pkce_verifier) => Task::perform(
            authenticate(
                temporary_token.to_string(),
                pkce_verifier.to_string(),
                Some(user_id.to_string())
            ),
            authentication_result
        ),

        ArchivedControlToDisplay::RequestAlbumsBelongingToUser(obfuscated_user) => {
            let id = obfuscated_user.id.to_string();
            Task::perform(
                async {
                    let albums = get_albums_belonging_to_user(id.to_string()).await?;
                    let exists = SQL::select_albums_by_user(id).await?;

                    Ok::<Vec<(bool, Album)>, Error>(
                        albums
                            .into_iter()
                            .map(|x| (exists.contains(&x), x))
                            .collect()
                    )
                },
                |res| match res {
                    Ok(albums) => Message::Batch(
                        albums
                            .into_iter()
                            .map(|(exists, album)| Message::Send(
                                DisplayToControl::ReturnAlbumsBelongingToUser(album, exists)
                            ))
                            .collect()
                    ),
                    Err(e) => Message::Error(e)
                }
            )
        },

        ArchivedControlToDisplay::AddAlbum(album) => {
            let album = own_album(album);
            Task::perform(
                SQL::insert_or_update_album(album.clone()),
                |res| match res {
                    Ok(_) => Message::Batch(vec![
                        Message::Send(
                            DisplayToControl::AlbumInformation(album)
                        ),
                        Message::SynchronisePhotos
                    ]),
                    Err(e) => Message::Error(e)
                }
            )
        },

        ArchivedControlToDisplay::RequestPhotosInAlbum(album) => {
            let album = own_album(album);
            Task::perform(
                SQL::select_photos_by_album(album.id, album.user_id),
                |res| match res {
                    Ok(photos) => Message::Batch(
                        photos
                            .into_iter()
                            .map(|photo| Message::Batch(
                                vec![
                                    Message::Send(
                                        DisplayToControl::ReturnPhoto(photo.clone())
                                    ),
                                    Message::SendThumbnail(
                                        photo
                                    )
                                ]
                            ))
                            .collect()
                    ),
                    Err(e) => Message::Error(e)
                }
            )
        }

        ArchivedControlToDisplay::RequestActive => {
            // Which album is selected must always be reported, even when a photo
            // is already showing. An earlier version returned the photo task
            // directly from here, which silently dropped the SelectedAlbum
            // packet — leaving control applications unable to tell which album
            // was playing.
            let mut tasks = vec![
                Task::done(
                    Message::Send(
                        DisplayToControl::SelectedAlbum(
                            application.active_album.clone()
                        )
                    )
                )
            ];

            // Copy the active photo out from under the lock before awaiting.
            let active_photo = match application.photos_in_album.lock() {
                Ok(photos) => application.current_photo_idx
                    .and_then(|idx| photos.get(idx).cloned()),
                Err(_) => None
            };

            if let Some(photo) = active_photo {
                let photo_for_message = photo.clone();
                tasks.push(Task::perform(
                    ReflectionImage::load_preview(photo),
                    move |res| match res {
                        Ok(res) => Message::Send(
                            DisplayToControl::ActivePhoto(photo_for_message.clone(), res)
                        ),
                        Err(e) => Message::Error(e)
                    }
                ));
            }

            Task::batch(tasks)
        }

        // Report the sync state, then replay the recent activity log so a
        // control application that has just connected sees the history too.
        ArchivedControlToDisplay::RequestSyncStatus => {
            let now = std::time::Instant::now();
            let mut messages = vec![Message::Send(
                DisplayToControl::SyncStatus(application.sync_status())
            )];
            if let Some(usage) = application.storage_usage {
                messages.push(Message::Send(DisplayToControl::StorageUsage(usage)));
            }
            messages.extend(application.sync_log.iter().map(|(at, error, text)| {
                Message::Send(DisplayToControl::SyncLog(SyncLogEntry {
                    secs_ago: now.saturating_duration_since(*at).as_secs(),
                    error: *error,
                    text: text.clone()
                }))
            }));
            Task::done(Message::Batch(messages))
        },

        ArchivedControlToDisplay::SyncNow => Task::done(Message::Batch(vec![
            Message::SyncEvent(SyncEvent::Log {
                error: false,
                text: String::from("Sync requested from a control application")
            }),
            Message::SynchronisePhotos
        ])),

        // Liveness probe from a control application
        ArchivedControlToDisplay::Ping => Task::done(
            Message::Send(DisplayToControl::Pong)
        ),

        // Report the current timing settings to the control application
        ArchivedControlToDisplay::RequestSettings => Task::done(Message::Batch(vec![
            Message::Send(DisplayToControl::SettingsInformation(
                application.settings.period,
                application.settings.blur_duration
            )),
            Message::Send(DisplayToControl::OverlayInformation(
                application.overlays.show_location,
                application.overlays.show_date
            )),
        ])),

        ArchivedControlToDisplay::SetOverlays(show_location, show_date) => Task::done(
            Message::ApplyOverlays(crate::backend::database::settings::Overlays {
                show_location: *show_location,
                show_date: *show_date,
            })
        ),

        ArchivedControlToDisplay::Shuffle => Task::done(Message::Shuffle),

        // Apply new timing settings. Clamping, persistence and the echo back to
        // the control applications all happen in the ApplySettings handler.
        ArchivedControlToDisplay::SetSettings(period, blur_duration) => Task::done(
            Message::ApplySettings(period.to_native(), blur_duration.to_native())
        ),

        // Set the currently active album, return through
        // networking and also save in the database
        ArchivedControlToDisplay::SetActiveAlbum(album) => {
            let album = match album {
                ArchivedOption::Some(album) => Some(own_album(album)),
                ArchivedOption::None => None
            };
            Task::perform(
                set_active_album(album.clone()),
                |res| match res {
                    Ok(()) => Message::Batch(vec![
                        Message::Send(
                            DisplayToControl::SelectedAlbum(
                                album.clone()
                            )
                        ),
                        Message::AlbumChange(album)
                    ]),
                    Err(e) => Message::Error(e)
                }
            )
        }
    };

    Ok(task)

}
