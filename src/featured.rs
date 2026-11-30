//! Changes the bot's avatar every hour to an album cover from a random user, like fmbot's "featured".
//! Mode is picked at random: the user's recent listens, or their top albums of the week, month or all time.

use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::Result;
use tokio::sync::Mutex;
use twilight_http::Client;

use crate::ingest::Ingest;

const MODES: [(Option<&str>, &str); 4] =
    [(None, "recent listens"), (Some("week"), "top albums this week"), (Some("month"), "top albums this month"), (Some("all_time"), "top albums of all time")];
/// fmbot doesn't feature the same album again within 28 days.
const RECENT: usize = 28 * 24;
/// Users tried per hour before giving up until the next hour.
const TRIES: usize = 5;

/// Shared with the bot for `,featured block`. One lock, so the hourly change and the command never run at once.
#[derive(Default)]
pub struct Featured(Mutex<State>);

#[derive(Default)]
struct State {
    // shortcut: kept in memory, so a restart may feature a recent album again; store it in the DB if that matters.
    recent: VecDeque<String>,
    /// Release group of the current avatar.
    current: Option<String>,
}

impl State {
    async fn restore(&mut self, db: &crate::db::Db, avatar: Option<&twilight_model::util::image_hash::ImageHash>) -> Result<()> {
        if self.current.is_none() {
            self.current = db.featured_avatar().await?
                .filter(|(_, hash)| avatar.is_some_and(|avatar| avatar.to_string() == *hash))
                .map(|(release_group, _)| release_group);
        }
        Ok(())
    }
}

pub async fn run(featured: Arc<Featured>, http: Arc<Client>, ingest: Arc<Ingest>) {
    // A bot without any avatar gets one right away; otherwise restarts wait for the hour (avatar change limit).
    match async { anyhow::Ok(http.current_user().await?.model().await?) }.await {
        Ok(me) if me.avatar.is_none() => {
            if let Err(e) = rotate(&mut *featured.0.lock().await, &http, &ingest).await {
                tracing::warn!(error = ?e, "first featured avatar failed");
            }
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(error = ?e, "couldn't read the bot's avatar"),
    }
    loop {
        // On the hour, not at startup: frequent restarts would hit Discord's avatar change limit.
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        tokio::time::sleep(Duration::from_secs(3600 - now % 3600)).await;
        let mut state = featured.0.lock().await;
        if let Err(e) = rotate(&mut state, &http, &ingest).await {
            tracing::warn!(error = ?e, "featured avatar failed");
        }
    }
}

impl Featured {
    /// Bans the current avatar's album and replaces it at once. If no replacement can be set, the avatar falls
    /// back to Discord's default, so a blocked (e.g. explicit) cover never stays up. Returns the reply text.
    pub async fn block(&self, http: &Client, ingest: &Ingest) -> Result<String> {
        let mut state = self.0.lock().await;
        if state.current.is_none() {
            let me = http.current_user().await?.model().await?;
            state.restore(&ingest.db, me.avatar.as_ref()).await?;
        }
        let Some(rg) = state.current.clone() else { return Ok("The current avatar has no saved album to block.".into()) };
        ingest.db.block_featured(&rg).await?;
        let why = match rotate(&mut state, http, ingest).await {
            Ok(Some(label)) => return Ok(format!("Blocked release group {rg}. New avatar: {label}.")),
            Ok(None) => "no new album was found".to_owned(),
            Err(e) => {
                tracing::warn!(error = ?e, "featured avatar after block failed");
                format!("setting a new avatar failed ({e})")
            }
        };
        http.update_current_user().avatar(None).await?;
        state.current = None;
        ingest.db.set_featured_avatar(None).await?;
        Ok(format!("Blocked release group {rg}, but {why}; the avatar is back to Discord's default."))
    }
}

/// Picks the first fresh, unblocked album whose cover downloads cleanly.
async fn pick_cover<'a, F, Fut>(
    state: &State, blocked: &std::collections::HashSet<String>, albums: &'a [crate::lb::FeaturedAlbum],
    user: &str, mut fetch: F,
) -> Option<(&'a crate::lb::FeaturedAlbum, String)>
where
    F: FnMut(&'a str) -> Fut,
    Fut: std::future::Future<Output = Result<String>>,
{
    let fresh = |a: &&crate::lb::FeaturedAlbum| !state.recent.contains(&a.release_group) && !blocked.contains(&a.release_group);
    for album in albums.iter().filter(fresh) {
        match fetch(&album.cover).await {
            Ok(data) => return Some((album, data)),
            Err(error) => tracing::warn!(%user, release_group = %album.release_group, ?error, "featured cover download failed"),
        }
    }
    None
}

/// Sets a new avatar and returns its "Album - Artist", or `None` when no user had a new album with a cover.
async fn rotate(state: &mut State, http: &Client, ingest: &Ingest) -> Result<Option<String>> {
    // shortcut: no automatic check for explicit covers (fmbot keeps a hand-made list too); the owner blocks them.
    let blocked = ingest.db.featured_blocked().await?;
    for _ in 0..TRIES {
        let Some((user, mode)) = ingest.db.featured_user().await? else {
            tracing::info!("featured: no eligible user");
            return Ok(None);
        };
        let (range, mode_name) = MODES[mode as usize % MODES.len()];
        let albums = match ingest.lb.featured_albums(&user, range).await {
            Ok(albums) => albums,
            Err(error) => {
                tracing::warn!(%user, ?error, "featured album lookup failed");
                continue;
            }
        };
        let Some((album, data)) = pick_cover(state, &blocked, &albums, &user, |url| ingest.lb.image_data_uri(url, 8 << 20)).await else {
            continue;
        };
        let me = http.update_current_user().avatar(Some(&data)).await?.model().await?;
        tracing::info!(%user, mode = mode_name, album = %album.label, release_group = %album.release_group, "featured avatar changed");
        if state.recent.len() == RECENT {
            state.recent.pop_front();
        }
        state.recent.push_back(album.release_group.clone());
        state.current = Some(album.release_group.clone());
        match me.avatar.as_ref().map(ToString::to_string) {
            Some(hash) => {
                if let Err(error) = ingest.db.set_featured_avatar(Some((&album.release_group, &hash))).await {
                    tracing::warn!(?error, "couldn't save featured release group");
                }
            }
            None => tracing::warn!("Discord returned no avatar after updating it"),
        }
        return Ok(Some(album.label.clone()));
    }
    tracing::info!("featured: no new album with a cover after {TRIES} users");
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rotate_skips_failing_cover() -> Result<()> {
        let state = State::default();
        let blocked = std::collections::HashSet::new();
        let albums = vec![
            crate::lb::FeaturedAlbum { label: "Broken - A".into(), cover: "https://invalid.example/broken.jpg".into(), release_group: "rg-broken".into() },
            crate::lb::FeaturedAlbum { label: "Working - A".into(), cover: "https://valid.example/ok.jpg".into(), release_group: "rg-working".into() },
        ];
        let (picked, data) = pick_cover(&state, &blocked, &albums, "tester", |url| async move {
            if url.contains("broken") { anyhow::bail!("404") } else { Ok("data:image/png;base64,AA==".into()) }
        }).await.expect("second album succeeds");
        assert_eq!((picked.release_group.as_str(), data.as_str()), ("rg-working", "data:image/png;base64,AA=="));
        Ok(())
    }

    #[tokio::test]
    async fn restores_only_the_avatar_still_displayed_by_discord() -> Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let db = crate::db::connect(&url, Arc::new(crate::crypto::test_crypto())).await?;
        let hash = "0123456789abcdef0123456789abcdef";
        db.set_featured_avatar(Some(("saved-release-group", hash))).await?;
        let avatar = hash.parse()?;
        let mut restarted = State::default();
        restarted.restore(&db, Some(&avatar)).await?;
        assert_eq!(restarted.current.as_deref(), Some("saved-release-group"));
        let mut changed = State::default();
        changed.restore(&db, None).await?;
        assert!(changed.current.is_none(), "a manually cleared avatar must not restore the old album");
        let other = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".parse()?;
        changed.restore(&db, Some(&other)).await?;
        assert!(changed.current.is_none(), "a manually replaced avatar must not block the old album");
        db.set_featured_avatar(None).await?;
        Ok(())
    }
}
