use std::collections::{BTreeMap, BTreeSet};
use std::time::{SystemTime, UNIX_EPOCH};

use onedrive_albums::authentication::oauth2::api::TokenSet;
use onedrive_albums::authentication::oauth2::refresh::refresh_tokenset;
use tokio::sync::Mutex;

use crate::backend::database::sql::SQL;
use crate::backend::database::sql::User;
use crate::error::Error;
use crate::error::Res;

/// How long before an access token's stated expiry it is treated as expired.
///
/// A token handed out moments before it lapses can expire mid-request — a sync
/// walks every page of an album and then downloads each new photo — so it is
/// renewed while there is still comfortably enough lifetime left to finish.
const EXPIRY_MARGIN_SECS: i64 = 5 * 60;

/// Access tokens currently held, keyed by user id.
///
/// Always present rather than created by a first successful sign-in: an
/// earlier version built this only once every user had refreshed, so a single
/// expired login left it missing and every later request failed with no way
/// to recover short of a restart.
///
/// The lock is held across a refresh on purpose. Microsoft rotates the refresh
/// token on every use, so two refreshes racing for one user could store the
/// older of the two rotated tokens; serialising them costs nothing noticeable
/// at the rate a photo frame refreshes.
static TOKENS: Mutex<BTreeMap<String, CachedToken>> = Mutex::const_new(BTreeMap::new());

/// Users whose stored login Microsoft refused at the last attempt to renew it.
///
/// A plain mutex, held only for a lookup or an insert and never across an
/// await, so the conversion to `ObfuscatedUser` can consult it synchronously.
static NEEDS_SIGN_IN: std::sync::Mutex<BTreeSet<String>> =
    std::sync::Mutex::new(BTreeSet::new());

/// Record whether `user_id` needs signing in again; true if that changed.
fn set_needs_sign_in(user_id: &str, needs: bool) -> bool {
    match NEEDS_SIGN_IN.lock() {
        Ok(mut set) if needs => set.insert(user_id.to_owned()),
        Ok(mut set) => set.remove(user_id),
        Err(_) => false,
    }
}

/// Whether Microsoft refused this error as a login, as opposed to the request
/// failing to get there at all. Only a refusal means signing in again will
/// help: a network failure clears up on its own.
fn is_refusal(error: &Error) -> bool {
    matches!(
        error,
        Error::OneDriveError(onedrive_albums::error::Error::OAUTH2ApiError(_))
    )
}

struct CachedToken {
    access_token: String,

    /// Unix time, in seconds, at which Microsoft stops accepting the token
    expires_at: i64,
}

impl CachedToken {
    fn is_fresh(&self) -> bool {
        self.expires_at - EXPIRY_MARGIN_SECS > now()
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The outcome of refreshing every stored user
pub struct RefreshSummary {
    pub users: usize,
    pub failures: Vec<(User, Error)>,

    /// Users whose need to sign in again changed during this refresh — a login
    /// just refused, or one that works again — so control applications can be
    /// told.
    pub changed: Vec<User>,
}

impl RefreshSummary {
    /// True when there were users and not one of them could be refreshed —
    /// almost always no internet yet, rather than every login having expired.
    pub fn all_failed(&self) -> bool {
        self.users > 0 && self.failures.len() == self.users
    }
}

pub struct Authentication;

impl Authentication {

    /// Make sure every stored user holds an access token that is not about to
    /// expire, refreshing those that do not.
    ///
    /// Users are refreshed independently: one whose login has lapsed is
    /// reported in the summary and does not stop the others from syncing.
    /// Calling this regularly also keeps each refresh token in use, which
    /// matters because Microsoft discards refresh tokens left unused for about
    /// ninety days.
    pub async fn refresh_all() -> Res<RefreshSummary> {
        let users = SQL::select_all_users().await?;
        let mut summary = RefreshSummary {
            users: users.len(),
            failures: Vec::new(),
            changed: Vec::new(),
        };

        for mut user in users {
            let needed_before = Self::needs_sign_in(&user.id);

            if let Err(error) = Self::get_access_token(&mut user).await {
                summary.failures.push((user.clone(), error));
            }

            if Self::needs_sign_in(&user.id) != needed_before {
                summary.changed.push(user);
            }
        }

        Ok(summary)
    }

    /// An access token for `user` that is valid for at least the expiry
    /// margin, refreshing it first if the one held is missing or near expiry.
    ///
    /// The rotated refresh token is written back to both `user` and the
    /// database.
    pub async fn get_access_token(user: &mut User) -> Res<String> {
        let mut tokens = TOKENS.lock().await;

        if let Some(token) = tokens.get(&user.id)
            && token.is_fresh()
        {
            return Ok(token.access_token.clone());
        }

        // Read the refresh token from the database rather than trusting the
        // caller's copy: the caller may have loaded the user before another
        // refresh rotated it, and Microsoft may refuse a superseded token.
        if let Some(latest) = SQL::select_user_by_id(user.id.clone()).await? {
            user.refresh_token = latest.refresh_token;
        }

        let tokenset = match refresh_tokenset(user.refresh_token.clone()).await {
            Ok(tokenset) => tokenset,
            Err(error) => {
                let error = Error::from(error);
                if is_refusal(&error) {
                    set_needs_sign_in(&user.id, true);
                }
                return Err(error);
            }
        };

        Self::record(&mut tokens, user, tokenset).await
    }

    /// Whether Microsoft refused this user's login at the last renewal
    pub fn needs_sign_in(user_id: &str) -> bool {
        NEEDS_SIGN_IN
            .lock()
            .map(|set| set.contains(user_id))
            .unwrap_or(false)
    }

    /// Adopt a token set obtained by signing in afresh, so it is used at once
    /// instead of being refreshed again on first use.
    pub async fn store(user: &mut User, tokenset: TokenSet) -> Res<String> {
        let mut tokens = TOKENS.lock().await;
        Self::record(&mut tokens, user, tokenset).await
    }

    async fn record(
        tokens: &mut BTreeMap<String, CachedToken>,
        user: &mut User,
        tokenset: TokenSet,
    ) -> Res<String> {
        user.refresh_token = tokenset.refresh_token;
        user.expiry_date_time = tokenset.absolute_expiration as i64;

        // Persist before caching: if the write fails, the rotated refresh token
        // would otherwise live only in memory and be lost on restart.
        SQL::insert_or_update_user(user).await?;

        tokens.insert(user.id.clone(), CachedToken {
            access_token: tokenset.access_token.clone(),
            expires_at: user.expiry_date_time,
        });

        set_needs_sign_in(&user.id, false);

        Ok(tokenset.access_token)
    }
}
