//! Fetches history from ListenBrainz and writes it to the database.
//! Import the user's export ZIP, then fetch bounded incremental pages with `min_ts`.

use std::{
    collections::{HashMap, HashSet},
    io::{BufRead, BufReader, Read, Seek},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::{Arc, Mutex, atomic::{AtomicU64, Ordering}},
    time::Duration,
};

use anyhow::{Context, Result};
use futures_util::{StreamExt, stream};
use tokio::{io::AsyncSeekExt, sync::{Semaphore, mpsc}};

use crate::{
    db::{Db, User},
    history::Entry,
    lb::{Lb, Listen, PAGE, Prio, RequestFailure},
};

const REFRESH_TTL: Duration = Duration::from_secs(30);
const COMMAND_FETCH_LIMIT: Duration = Duration::from_secs(5);
const SCHEDULED_FETCH_LIMIT: Duration = Duration::from_secs(15);
const MAX_INCREMENTAL_PAGES: usize = 10;
const EXPORT_POLL_BUDGET: Duration = Duration::from_secs(2 * 3600);
const EXPORT_DOWNLOAD_BUDGET: Duration = Duration::from_secs(30 * 60);
const EXPORT_VERIFICATION_BUDGET: Duration = Duration::from_secs(60);

#[derive(Debug, PartialEq, Eq)]
pub enum SyncStatus {
    Current,
    DifferentCount,
    NeedsExport,
    Unverified,
}

#[derive(Debug)]
enum PagingLimit {
    SaturatedSecond(i64),
    TooManyPages,
}

impl std::fmt::Display for PagingLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SaturatedSecond(ts) => write!(f, "ListenBrainz filled a page at second {ts}; run /login to reconcile from an export"),
            Self::TooManyPages => write!(f, "incremental page limit reached; run ,update again to continue"),
        }
    }
}

impl std::error::Error for PagingLimit {}

#[derive(Debug)]
struct InvalidExport;

impl std::fmt::Display for InvalidExport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid ListenBrainz export archive")
    }
}

#[derive(Debug)]
enum Refresh {
    Skipped,
    Complete(usize),
    TimedOut { added: usize, last_failure: Option<RequestFailure> },
    Failed { added: usize, error: anyhow::Error },
}

pub struct Ingest {
    pub db: Db,
    pub lb: Lb,
    busy: Mutex<HashSet<i64>>,
    recent: Mutex<HashMap<i32, std::time::Instant>>,
    /// Full indexes processed at the same time: download and parse (or page through) a whole history and write it.
    /// The rest wait their turn in order, so many logins at once don't spike memory and disk.
    heavy: Semaphore,
    idle: tokio::sync::Notify,
}

/// Removes the user from the busy set when the work ends.
pub(crate) struct BusyGuard(Arc<Ingest>, i64);
impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.busy.lock().unwrap().remove(&self.1);
        self.0.idle.notify_waiters();
    }
}

impl Ingest {
    pub fn new(db: Db, lb: Lb) -> Arc<Self> {
        Arc::new(Self { db, lb, busy: Mutex::default(), recent: Mutex::default(), heavy: Semaphore::new(2), idle: tokio::sync::Notify::new() })
    }

    pub(crate) fn claim(self: &Arc<Self>, discord_hash: i64) -> Option<BusyGuard> {
        self.busy.lock().unwrap().insert(discord_hash).then(|| BusyGuard(self.clone(), discord_hash))
    }

    pub fn is_busy(&self, discord_hash: i64) -> bool {
        self.busy.lock().unwrap().contains(&discord_hash)
    }

    pub(crate) async fn wait_for_index(&self, user_id: i32) -> Result<Option<i32>> {
        let user = self.db.user(user_id).await?;
        loop {
            // Create the waiter before checking the claim so completion cannot be missed.
            let idle = self.idle.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            if !self.is_busy(user.discord_hash) {
                break;
            }
            idle.await;
        }
        let user = self.db.user(user_id).await?;
        anyhow::ensure!(user.indexed, "history import did not complete");
        Ok(Some(user.listens))
    }

    /// Indexes the whole history from scratch. Runs in the background.
    pub fn spawn_index(self: &Arc<Self>, user_id: i32) {
        let this = self.clone();
        tokio::spawn(async move {
            if let Ok(user) = this.db.user(user_id).await
                && let Some(guard) = this.claim(user.discord_hash)
            {
                let _ = this.index_now(user_id, guard).await;
            }
        });
    }

    /// Hold the same claim from account changes through the import.
    pub(crate) async fn index_now(&self, user_id: i32, _guard: BusyGuard) -> Result<Option<i32>> {
        let result = self.index(user_id, EXPORT_POLL_BUDGET, EXPORT_VERIFICATION_BUDGET).await;
        if let Err(e) = &result {
            tracing::error!(user_id, error = ?e, "index failed");
        }
        result
    }

    async fn index(&self, user_id: i32, export_budget: Duration, verification_budget: Duration) -> Result<Option<i32>> {
        self.recent.lock().unwrap().remove(&user_id);
        let user = self.db.user(user_id).await?;
        if user.indexed || user.lb_token.is_none() {
            return Ok(None);
        }
        let token = self.db.token(&user)?.context("no token stored; run /login again")?;
        let export_deadline = tokio::time::Instant::now() + export_budget;
        let export_id = match user.export_id {
            Some(id) => id,
            None => {
                self.db.begin_export_request(user_id).await?;
                let id = tokio::time::timeout_at(export_deadline, self.lb.export(&token, user.export_requested_at))
                    .await.context("export lookup or creation exceeded its deadline")??;
                self.db.set_export_id(user_id, Some(id)).await?;
                id
            }
        };
        self.wait_export(
            &token, export_id, user_id, user.export_id.is_none() && user.export_requested_at.is_none(),
            export_deadline,
        ).await?;
        let _permit = self.heavy.acquire().await?;
        let archive = tokio::time::timeout(EXPORT_DOWNLOAD_BUDGET, self.download_archive(&token, export_id, user_id))
            .await.context("export download exceeded its time budget")??;
        let mut entries = match self.import_archive(archive).await {
            Ok(entries) => entries,
            Err(error) if error.is::<InvalidExport>() => {
                self.db.set_export_id(user_id, None).await?;
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        let verification = tokio::time::timeout(
            verification_budget, self.verify_import(&user, &mut entries),
        ).await.context("export verification exceeded its time budget")?;
        let verified_boundary = match verification {
            Ok(Some(verified_boundary)) => verified_boundary,
            Ok(None) => {
                self.db.set_export_id(user_id, None).await?;
                anyhow::bail!("export and catch-up are missing listens from the ListenBrainz count");
            }
            Err(error) if error.is::<PagingLimit>() => {
                self.db.set_export_id(user_id, None).await?;
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        let total = i32::try_from(entries.len())?;
        // Hold the import transaction only for the final local write, not across archive streaming or HTTP checks.
        let mut tx = self.db.begin_import(user_id).await?;
        Db::write_listens(&mut tx, user_id, entries, false).await?;
        Db::complete_import(&mut tx, user_id, verified_boundary).await?;
        tx.commit().await?;
        Ok(Some(total))
    }

    async fn verify_import(&self, user: &User, entries: &mut Vec<Entry>) -> Result<Option<bool>> {
        for _ in 0..2 {
            let last_ts = entries.last().map_or(0, |e| e.ts);
            let before = self.lb.listen_count(&user.lb_name, Prio::Background).await?;
            let rest = self.pages(&user.lb_name, last_ts, Prio::Background).await;
            let verified_boundary = match rest {
                Ok(rest) => {
                    let start = entries.partition_point(|e| e.ts < last_ts);
                    let mut extra = crate::db::reconcile_overlap(&entries[start..], last_ts, rest);
                    extra.sort_by_key(|e| e.ts);
                    entries.extend(extra);
                    false
                }
                // An export can already contain more than one API page at its last second.
                Err(ref e) if matches!(e.downcast_ref(), Some(PagingLimit::SaturatedSecond(ts)) if *ts == last_ts)
                    && usize::try_from(before).ok() == Some(entries.len()) => true,
                Err(e) => return Err(e),
            };
            let after = self.lb.listen_count(&user.lb_name, Prio::Background).await?;
            if before == after {
                let total = entries.len();
                let upstream_count = usize::try_from(after)?;
                if total < upstream_count {
                    tracing::warn!(user_id = user.id, total, upstream_count = after, "export is missing listens");
                    return Ok(None);
                }
                if total > upstream_count {
                    // A lower LB count can reflect pending deletions; it does not prove the export is incomplete.
                    tracing::warn!(user_id = user.id, total, upstream_count = after, "export count mismatch");
                }
                return Ok(Some(verified_boundary));
            }
        }
        anyhow::bail!("ListenBrainz listen count changed during import verification")
    }

    /// Refresh public listens and check the total as a signal for changes behind the cursor.
    pub async fn sync(self: &Arc<Self>, user: &User) -> Result<(usize, SyncStatus)> {
        let Some(_guard) = self.claim(user.discord_hash) else { return Ok((0, SyncStatus::Unverified)) };
        let mut added = 0;
        for _ in 0..2 {
            let Some(fresh) = self.db.indexed_account(user).await? else { return Ok((added, SyncStatus::Unverified)) };
            let before = self.lb.listen_count(&fresh.lb_name, Prio::Command).await?;
            let (entries, complete) = self.read_pages(
                &fresh.lb_name, incremental_cursor(&fresh), fresh.export_boundary_verified, Prio::Command,
                Some(tokio::time::Instant::now() + SCHEDULED_FETCH_LIMIT), &mut None,
            ).await;
            added += self.store_new(fresh.id, entries).await?;
            match complete {
                Ok(true) => {}
                Ok(false) => return Ok((added, SyncStatus::Unverified)),
                Err(e) => match e.downcast_ref::<PagingLimit>() {
                    Some(PagingLimit::SaturatedSecond(_)) => return Ok((added, SyncStatus::NeedsExport)),
                    Some(PagingLimit::TooManyPages) => return Ok((added, SyncStatus::Unverified)),
                    None => return Err(e),
                },
            }
            let after = self.lb.listen_count(&fresh.lb_name, Prio::Command).await?;
            if before == after {
                self.mark_recent(fresh.id);
                let stored = self.db.user(user.id).await?;
                let status = if after == i64::from(stored.listens) { SyncStatus::Current } else { SyncStatus::DifferentCount };
                return Ok((added, status));
            }
        }
        Ok((added, SyncStatus::Unverified))
    }

    async fn update(self: &Arc<Self>, user: &User, prio: Prio) -> Result<Refresh> {
        if !user.indexed {
            return Ok(Refresh::Skipped);
        }
        let Some(_guard) = self.claim(user.discord_hash) else { return Ok(Refresh::Skipped) };
        if self.recent.lock().unwrap().get(&user.id).is_some_and(|at| at.elapsed() < REFRESH_TTL) {
            return Ok(Refresh::Skipped);
        }
        let Some(fresh) = self.db.indexed_account(user).await? else { return Ok(Refresh::Skipped) };
        let limit = match prio {
            Prio::Command => COMMAND_FETCH_LIMIT,
            Prio::Background => SCHEDULED_FETCH_LIMIT,
        };
        self.refresh_until(&fresh, prio, tokio::time::Instant::now() + limit).await
    }

    async fn refresh_until(&self, user: &User, prio: Prio, deadline: tokio::time::Instant) -> Result<Refresh> {
        let mut last_failure = None;
        let (entries, complete) = self.read_pages(
            &user.lb_name, incremental_cursor(user), user.export_boundary_verified, prio, Some(deadline), &mut last_failure,
        ).await;
        let n = self.store_new(user.id, entries).await?;
        match complete {
            Ok(true) => {
                self.mark_recent(user.id);
                Ok(Refresh::Complete(n))
            }
            Ok(false) => Ok(Refresh::TimedOut { added: n, last_failure }),
            Err(error) => Ok(Refresh::Failed { added: n, error }),
        }
    }

    fn mark_recent(&self, user_id: i32) {
        let mut recent = self.recent.lock().unwrap();
        if recent.len() >= 4096 {
            recent.retain(|_, at| at.elapsed() < REFRESH_TTL);
            if recent.len() >= 4096 && !recent.contains_key(&user_id) {
                return;
            }
        }
        recent.insert(user_id, std::time::Instant::now());
    }

    async fn store_new(&self, user_id: i32, entries: Vec<Entry>) -> Result<usize> {
        if entries.is_empty() {
            return Ok(0);
        }
        self.db.append_listens(user_id, entries).await
    }

    /// Wait briefly for fresh counts and let an already-started refresh finish in the background.
    pub async fn refresh_for_command(self: &Arc<Self>, user: &User) -> Result<Option<usize>> {
        let ingest = self.clone();
        let user = user.clone();
        let mut task = tokio::spawn(async move {
            let result = match ingest.update(&user, Prio::Command).await {
                Ok(Refresh::Failed { error, .. }) | Err(error) => Err(error),
                Ok(Refresh::Complete(added)) => Ok(Some(added)),
                Ok(Refresh::Skipped) => Ok(ingest.recent.lock().unwrap().get(&user.id)
                    .is_some_and(|at| at.elapsed() < REFRESH_TTL).then_some(0)),
                Ok(Refresh::TimedOut { .. }) => Ok(None),
            };
            if let Err(error) = &result {
                tracing::warn!(user_id = user.id, ?error, "command refresh failed");
            }
            result
        });
        match tokio::time::timeout(Duration::from_secs(2), &mut task).await {
            Ok(result) => result?,
            Err(_) => Ok(None),
        }
    }

    async fn pages(&self, lb_name: &str, after: i64, prio: Prio) -> Result<Vec<Entry>> {
        let (entries, complete) = self.read_pages(lb_name, after.saturating_sub(1), false, prio, None, &mut None).await;
        complete?;
        Ok(entries)
    }

    async fn read_pages(
        &self, lb_name: &str, cursor: i64, verified: bool, prio: Prio, deadline: Option<tokio::time::Instant>,
        last_failure: &mut Option<RequestFailure>,
    ) -> (Vec<Entry>, Result<bool>) {
        let mut entries = Vec::new();
        let mut safe_through = cursor;
        let fetch = async {
            let mut pager = Pager::new(cursor);
            for _ in 0..MAX_INCREMENTAL_PAGES {
                let page = self.lb.listens_after(lb_name, pager.cursor, prio, last_failure).await?;
                let (fresh, done) = match pager.take(page) {
                    // The API accepts whole-second bounds. Fractional rows from the verified
                    // second can still fill the forward page. Use one bounded recent query
                    // and accept it only if it reaches the already verified boundary.
                    Err(e) if verified && pager.cursor == cursor
                        && matches!(e.downcast_ref(), Some(PagingLimit::SaturatedSecond(_))) =>
                    {
                        let mut recent = self.lb.newest_listen_page(lb_name, prio, last_failure).await?;
                        if recent.len() >= PAGE && recent.iter().all(|l| l.listened_at as i64 > cursor) {
                            return Err(e);
                        }
                        recent.retain(|l| l.listened_at as i64 > cursor);
                        (recent, true)
                    }
                    result => result?,
                };
                if !fresh.is_empty() {
                    entries.extend(self.db.intern(&fresh).await?);
                }
                if done {
                    return anyhow::Ok(());
                }
                // The cursor normally sits one second before the last timestamp. Do not commit
                // that last second until the following page finishes it.
                safe_through = pager.cursor;
            }
            Err(PagingLimit::TooManyPages.into())
        };
        let complete = if let Some(deadline) = deadline {
            match tokio::time::timeout_at(deadline, fetch).await {
                Ok(result) => result.map(|()| true),
                Err(_) => Ok(false),
            }
        } else {
            fetch.await.map(|()| true)
        };
        if !matches!(complete, Ok(true)) {
            entries.retain(|entry| entry.ts <= safe_through);
        }
        (entries, complete)
    }

    async fn wait_export(
        &self, token: &str, id: i64, user_id: i32, new_job: bool, deadline: tokio::time::Instant,
    ) -> Result<()> {
        let mut delay = if new_job { 30 } else { 0 };
        loop {
            let jitter = rand_jitter(id, delay);
            tokio::time::sleep_until((tokio::time::Instant::now() + Duration::from_secs(delay + jitter)).min(deadline)).await;
            anyhow::ensure!(tokio::time::Instant::now() < deadline, "export {id} still pending after 2h");
            let status = tokio::time::timeout_at(deadline, self.lb.export_status(token, id))
                .await.with_context(|| format!("export {id} status exceeded its deadline"))?;
            let export = match status {
                Ok(export) => export,
                Err(error) => {
                    if error.downcast_ref::<reqwest::Error>().and_then(reqwest::Error::status) == Some(reqwest::StatusCode::NOT_FOUND) {
                        self.db.set_export_id(user_id, None).await?;
                    }
                    return Err(error);
                }
            };
            match export.status.as_str() {
                "completed" => {
                    let expired = export.available_until.as_deref().and_then(|s| s.parse::<jiff::Timestamp>().ok())
                        .is_some_and(|t| t <= jiff::Timestamp::now());
                    if expired {
                        self.db.set_export_id(user_id, None).await?;
                        anyhow::bail!("export {id} has expired");
                    }
                    return Ok(());
                }
                "failed" => {
                    self.db.set_export_id(user_id, None).await?;
                    anyhow::bail!("export {id} failed");
                }
                "waiting" | "in_progress" => {}
                status => anyhow::bail!("export {id}: unknown status {status}"),
            }
            delay = (delay * 2).clamp(30, 120);
        }
    }

    async fn download_archive(&self, token: &str, id: i64, user_id: i32) -> Result<std::fs::File> {
        let mut missing_once = false;
        for attempt in 0..3 {
            let mut file = tokio::fs::File::from_std(tokio::task::spawn_blocking(new_export_file).await??);
            let error = match self.lb.download_export(token, id, &mut file).await {
                Ok(()) => {
                    file.rewind().await?;
                    return Ok(file.into_std().await);
                }
                Err(error) => error,
            };
            if error.is::<crate::lb::RetryableDownload>() {
                if attempt == 2 {
                    return Err(error);
                }
                tokio::time::sleep(Duration::from_secs(2 << attempt)).await;
                continue;
            }
            let Some(http) = error.downcast_ref::<reqwest::Error>() else { return Err(error) };
            let status = http.status();
            if status == Some(reqwest::StatusCode::NOT_FOUND) {
                match self.lb.export_status(token, id).await {
                    Ok(export) if export.status == "completed" && !missing_once && attempt < 2 => missing_once = true,
                    Ok(export) if matches!(export.status.as_str(), "waiting" | "in_progress") => return Err(error),
                    Ok(_) => {
                        self.db.set_export_id(user_id, None).await?;
                        return Err(error).context("export archive unavailable; retry to request a new export");
                    }
                    Err(status_error) if status_error.downcast_ref::<reqwest::Error>().and_then(reqwest::Error::status)
                        == Some(reqwest::StatusCode::NOT_FOUND) => {
                        self.db.set_export_id(user_id, None).await?;
                        return Err(status_error).context("export no longer exists; retry to request a new export");
                    }
                    Err(status_error) => return Err(status_error),
                }
            } else if attempt == 2 || !(http.is_body() || http.is_timeout() || http.is_connect() || http.is_request()
                || status.is_some_and(|s| s.is_server_error() || s == reqwest::StatusCode::TOO_MANY_REQUESTS))
            {
                return Err(error);
            }
            tokio::time::sleep(Duration::from_secs(2 << attempt)).await;
        }
        unreachable!("last attempt returns")
    }

    async fn import_archive(&self, archive: std::fs::File) -> Result<Vec<Entry>> {
        let (sender, mut receiver) = mpsc::channel::<Vec<Listen>>(2);
        let reader = tokio::task::spawn_blocking(move || read_export(archive, sender));
        let mut entries = Vec::new();
        while let Some(batch) = receiver.recv().await {
            entries.extend(self.db.intern(&batch).await?);
        }
        if let Err(error) = reader.await? {
            use std::io::{Error as IoError, ErrorKind};
            use zip::result::ZipError;

            let zip = error.downcast_ref::<ZipError>();
            let io = match zip {
                Some(ZipError::Io(error)) => Some(error),
                _ => error.downcast_ref::<IoError>(),
            };
            if matches!(zip, Some(ZipError::InvalidArchive(_)))
                || io.is_some_and(|e| matches!(e.kind(), ErrorKind::InvalidData | ErrorKind::UnexpectedEof))
                || error.is::<serde_json::Error>() || error.is::<std::num::ParseIntError>()
            {
                return Err(error.context(InvalidExport));
            }
            return Err(error);
        }
        entries.sort_by_key(|e| e.ts);
        Ok(entries)
    }
}

fn incremental_cursor(user: &User) -> i64 {
    if user.export_boundary_verified { user.last_ts } else { user.last_ts.saturating_sub(1) }
}

fn rand_jitter(id: i64, delay: u64) -> u64 {
    let clock = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    (u64::from(clock.subsec_nanos()) ^ id as u64) % (delay / 10 + 1)
}

/// Cursor for paging. Imports often have many listens in the same second, so the next page starts again
/// at that second (one less, since `min_ts` is exclusive) and overlapping listens are dropped by identity and occurrence count.
struct Pager {
    cursor: i64,
    edge_ts: i64,
    edge: HashMap<ListenKey, usize>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum ListenKey {
    Recording(String),
    Names(String, String, Option<String>),
}

impl From<&Listen> for ListenKey {
    fn from(listen: &Listen) -> Self {
        match listen.recording_msid.as_deref().filter(|id| !id.is_empty()) {
            Some(id) => Self::Recording(id.to_owned()),
            None => {
                let m = &listen.track_metadata;
                Self::Names(m.artist_name.clone(), m.track_name.clone(), m.release_name.clone())
            }
        }
    }
}

impl Pager {
    fn new(after: i64) -> Self {
        Self { cursor: after, edge_ts: i64::MIN, edge: HashMap::new() }
    }

    /// Returns the page's new listens and whether there are no more pages.
    fn take(&mut self, page: Vec<Listen>) -> Result<(Vec<Listen>, bool)> {
        let full = page.len() >= PAGE;
        let Some(newest) = page.iter().map(|l| l.listened_at as i64).max() else {
            return Ok((page, true));
        };
        let mut overlaps = std::mem::take(&mut self.edge);
        let mut fresh = Vec::with_capacity(page.len());
        for listen in page {
            let ts = listen.listened_at as i64;
            if ts <= self.cursor {
                continue;
            }
            let key = (ts == newest || ts == self.edge_ts).then(|| ListenKey::from(&listen));
            if ts == newest {
                *self.edge.entry(key.as_ref().unwrap().clone()).or_default() += 1;
            }
            if ts == self.edge_ts
                && let Some(count) = key.as_ref().and_then(|key| overlaps.get_mut(key))
                && *count > 0
            {
                *count -= 1;
                continue;
            }
            fresh.push(listen);
        }
        self.edge_ts = newest;
        if full && newest.saturating_sub(1) <= self.cursor {
            return Err(PagingLimit::SaturatedSecond(newest).into());
        }
        self.cursor = newest - 1;
        Ok((fresh, !full))
    }
}

/// Like fmbot, twice a day: fetches new listens for users who don't run commands, so WhoKnows lists show
/// everyone's current counts. Users who ran a command meanwhile only cost one request.
pub async fn refresh_loop(ingest: Arc<Ingest>) {
    loop {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
        tokio::time::sleep(Duration::from_secs(secs_until_refresh(now))).await;
        let users = match ingest.db.active_users().await {
            Ok(users) => users,
            Err(e) => {
                tracing::warn!(error = ?e, "refresh: listing users failed");
                continue;
            }
        };
        let total = users.len();
        let (completed, added) = ingest.refresh_users(users).await;
        tracing::info!(users = total, completed, added, "refreshed listens");
    }
}

impl Ingest {
    async fn refresh_users(self: &Arc<Self>, users: Vec<User>) -> (usize, usize) {
        let updates = stream::iter(users).map(|user: User| {
            let ingest = self;
            async move { (user.id, ingest.update(&user, Prio::Background).await) }
        }).buffer_unordered(3);
        finish_refreshes(updates).await
    }
}

async fn finish_refreshes(updates: impl futures_util::Stream<Item = (i32, Result<Refresh>)>) -> (usize, usize) {
    let (mut added, mut failures, mut completed) = (0, 0, 0);
    tokio::pin!(updates);
    while let Some((user_id, result)) = updates.next().await {
        completed += 1;
        let failed = match result {
            Ok(Refresh::Complete(n)) => {
                added += n;
                failures = 0;
                false
            }
            Ok(Refresh::TimedOut { added: n, last_failure: None }) => {
                added += n;
                if n > 0 {
                    failures = 0;
                }
                tracing::debug!(user_id, added = n, "refresh reached its fetch budget");
                false
            }
            Ok(Refresh::TimedOut { added: n, last_failure: Some(failure) }) => {
                added += n;
                tracing::warn!(user_id, ?failure, added = n, "refresh reached its fetch budget while ListenBrainz was failing");
                true
            }
            Ok(Refresh::Skipped) => false,
            Ok(Refresh::Failed { added: n, error }) if error.is::<PagingLimit>() => {
                added += n;
                // The service answered normally. Only this account hit a paging boundary.
                failures = 0;
                tracing::debug!(user_id, added = n, %error, "account refresh is incomplete");
                false
            }
            Ok(Refresh::Failed { added: n, error }) if error.downcast_ref::<reqwest::Error>()
                .and_then(reqwest::Error::status) == Some(reqwest::StatusCode::NOT_FOUND) =>
            {
                added += n;
                failures = 0;
                tracing::warn!(user_id, added = n, %error, "ListenBrainz account was not found");
                false
            }
            Ok(Refresh::Failed { added: n, error }) => {
                added += n;
                tracing::warn!(user_id, added = n, ?error, "refresh failed");
                true
            }
            Err(e) => {
                tracing::warn!(user_id, error = ?e, "refresh failed");
                true
            }
        };
        if failed {
            failures += 1;
            if failures == 5 {
                tracing::warn!("refresh stopped after 5 failures in a row; trying again at the next slot");
                break;
            }
        }
    }
    (completed, added)
}

/// Seconds until the next 06:00 or 14:00 UTC (fmbot's update times).
fn secs_until_refresh(now: u64) -> u64 {
    const DAY: u64 = 86_400;
    let today = now - now % DAY;
    [6, 14, 30].iter().map(|h| today + h * 3600).find(|&t| t > now).expect("06:00 tomorrow is later") - now
}

fn read_export(file: impl Read + Seek, tx: mpsc::Sender<Vec<Listen>>) -> Result<()> {
    let mut zip = zip::ZipArchive::new(file)?;
    let mut batch = Vec::with_capacity(5000);
    let mut months = Vec::new();
    for i in 0..zip.len() {
        let file = zip.by_index(i)?;
        let name = file.name()?;
        if let Some((year, month)) = name.strip_prefix("listens/").and_then(|name| name.strip_suffix(".jsonl"))
            .and_then(|name| name.split_once('/'))
        {
            months.push(((year.parse::<u32>()?, month.parse::<u32>()?), i));
        }
    }
    months.sort_unstable();
    let mut total_bytes = 0;
    for (_, i) in months {
        let file = zip.by_index(i)?;
        let name = file.name()?.into_owned();
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        let mut month = Vec::new();
        loop {
            line.clear();
            let bytes = (&mut reader).take(65_537).read_until(b'\n', &mut line)?;
            if bytes == 0 {
                break;
            }
            total_bytes += bytes as u64;
            anyhow::ensure!(bytes <= 65_536 && total_bytes <= 8_u64 << 30, "export JSONL exceeds import limits");
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let listen: Listen = serde_json::from_slice(&line).with_context(|| format!("bad listen in {name}"))?;
            anyhow::ensure!(listen.listened_at >= 1.0,
                anyhow::anyhow!("missing or invalid listen timestamp in {name}").context(InvalidExport));
            month.push(listen);
        }
        month.sort_by(|a, b| a.listened_at.total_cmp(&b.listened_at));
        for listen in month {
            batch.push(listen);
            if batch.len() == 5000 {
                tx.blocking_send(std::mem::take(&mut batch)).context("receiver gone")?;
            }
        }
    }
    if !batch.is_empty() {
        tx.blocking_send(batch).context("receiver gone")?;
    }
    Ok(())
}

fn new_export_file() -> Result<std::fs::File> {
    static NEXT_FILE: AtomicU64 = AtomicU64::new(0);
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos();
    let seq = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("lbbot-export-{}-{stamp}-{seq}.zip", std::process::id()));
    open_unlinked_export(&path)
}

fn open_unlinked_export(path: &Path) -> Result<std::fs::File> {
    let file = std::fs::OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(path)?;
    // Remove the directory entry before writing any account data. The descriptor
    // remains readable until it closes, including on abrupt process termination.
    std::fs::remove_file(path)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use crate::lb::{Listen, PAGE, TrackMetadata};

    fn listen(ts: i64, msid: usize) -> Listen {
        Listen {
            listened_at: ts as f64,
            recording_msid: Some(format!("m{msid}")),
            track_metadata: TrackMetadata { artist_name: "A".into(), track_name: "T".into(), ..Default::default() },
        }
    }

    /// Behaves like LB: the first PAGE listens after `min_ts`.
    fn drain(all: &[Listen], after: i64) -> Vec<Listen> {
        let mut pager = super::Pager::new(after);
        let mut out = Vec::new();
        for _ in 0..100 {
            let page: Vec<Listen> = all.iter().filter(|l| l.listened_at as i64 > pager.cursor).take(PAGE).cloned().collect();
            let (fresh, done) = pager.take(page).unwrap();
            out.extend(fresh);
            if done {
                return out;
            }
        }
        panic!("pager did not finish");
    }

    #[test]
    fn pager_keeps_listens_that_share_a_second_across_pages() {
        // The page edge (the 999th and 1000th listen) falls in the middle of a group of 5 listens in the same second.
        let mut all: Vec<Listen> = (0..997).map(|i| listen(100 + i, i as usize)).collect();
        all.extend((0..5).map(|j| listen(2000, 5000 + j)));
        all.extend((0..1500).map(|i| listen(3000 + i, 10_000 + i as usize)));
        let got = drain(&all, 0);
        let mut ids: Vec<_> = got.iter().map(|l| l.recording_msid.clone().unwrap()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!((got.len(), ids.len()), (all.len(), all.len()));
    }

    /// Real API: `LB_USER=<name> cargo test -- --ignored live_pager --nocapture`
    #[tokio::test]
    #[ignore]
    async fn live_pager() {
        let user = std::env::var("LB_USER").unwrap_or_else(|_| "rob".into());
        let lb = crate::lb::Lb::new(String::new());
        let mut pager = super::Pager::new(0);
        let mut ids = std::collections::HashSet::new();
        let mut total = 0;
        loop {
            let page = lb.listens_after(&user, pager.cursor, crate::lb::Prio::Background, &mut None).await.unwrap();
            let (fresh, done) = pager.take(page).unwrap();
            total += fresh.len();
            ids.extend(fresh.into_iter().map(|l| (l.listened_at as i64, l.recording_msid)));
            if done {
                break;
            }
        }
        println!("{user}: {total} listens, {} unique", ids.len());
        assert_eq!(total, ids.len(), "pager returned duplicates");
    }

    #[test]
    fn refresh_runs_at_six_and_fourteen_utc() {
        let day = 20_000 * 86_400;
        assert_eq!(super::secs_until_refresh(day), 6 * 3600);
        assert_eq!(super::secs_until_refresh(day + 6 * 3600), 8 * 3600);
        assert_eq!(super::secs_until_refresh(day + 14 * 3600 - 1), 1);
        assert_eq!(super::secs_until_refresh(day + 20 * 3600), 10 * 3600);
    }

    #[tokio::test]
    async fn scheduled_refresh_can_finish_other_accounts_while_one_response_waits() -> anyhow::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let db = crate::db::connect(&url, std::sync::Arc::new(crate::crypto::test_crypto())).await?;
        let one = db.upsert_user(354, "scheduled-one", "token").await?;
        let two = db.upsert_user(355, "scheduled-two", "token").await?;
        db.finish_index(one).await?;
        db.finish_index(two).await?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let lb = crate::lb::Lb::with_base(&format!("http://{}", listener.local_addr()?), String::new());
        let server = tokio::spawn(async move {
            const EMPTY: &str = r#"{"payload":{"listens":[]}}"#;
            let response = |body: &str| format!(
                "HTTP/1.1 200 OK\r\nx-ratelimit-remaining: 25\r\nx-ratelimit-reset-in: 10\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len(),
            );
            let (mut warm, _) = listener.accept().await?;
            let mut buffer = [0; 1024];
            assert!(warm.read(&mut buffer).await? > 0);
            warm.write_all(response(r#"{"payload":{"count":0}}"#).as_bytes()).await?;
            let (mut first, _) = listener.accept().await?;
            assert!(first.read(&mut buffer).await? > 0);
            let (mut second, _) = listener.accept().await?;
            assert!(second.read(&mut buffer).await? > 0);
            let empty = response(EMPTY);
            second.write_all(empty.as_bytes()).await?;
            first.write_all(empty.as_bytes()).await?;
            anyhow::Ok(())
        });
        lb.listen_count("warm", crate::lb::Prio::Command).await?;
        let ingest = super::Ingest::new(db.clone(), lb);
        let users = vec![db.user(one).await?, db.user(two).await?];
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), ingest.refresh_users(users)).await?;
        assert_eq!(result, (2, 0));
        server.await??;
        db.delete_user(one).await?;
        db.delete_user(two).await?;
        Ok(())
    }

    #[tokio::test]
    async fn slow_accounts_do_not_trip_the_whole_refresh_cutoff() {
        use super::{Refresh, finish_refreshes};
        let slow = (1..=5).map(|id| {
            (id, Ok(Refresh::TimedOut { added: if id == 1 { 2 } else { 0 }, last_failure: None }))
        });
        let updates = futures_util::stream::iter(slow.chain([(6, Ok(Refresh::Complete(3)))]));
        assert_eq!(finish_refreshes(updates).await, (6, 5));

        let failed = (1..=5).map(|id| (id, Err(anyhow::anyhow!("fetch failed"))));
        let updates = futures_util::stream::iter(failed.chain([(6, Ok(Refresh::Complete(3)))]));
        assert_eq!(finish_refreshes(updates).await, (5, 0));
    }

    #[tokio::test]
    async fn account_paging_limits_do_not_stop_the_scheduled_run() {
        let backlog = (1..=6).map(|id| {
            let limit = if id % 2 == 0 { super::PagingLimit::TooManyPages } else { super::PagingLimit::SaturatedSecond(100) };
            (id, Ok(super::Refresh::Failed { added: 1_000, error: limit.into() }))
        });
        let updates = futures_util::stream::iter(backlog.chain([(7, Ok(super::Refresh::Complete(3)))]));
        assert_eq!(super::finish_refreshes(updates).await, (7, 6_003));
    }

    #[tokio::test]
    async fn scheduled_refresh_stops_on_persistent_http_503() -> anyhow::Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let (addr, server) = crate::lb::tests::fake_lb(&[(503, 25, r#"{"error":"unavailable"}"#); 30]).await;
        let lb = crate::lb::Lb::with_base(&format!("http://{addr}"), String::new());
        let result = outage_refresh(&url, lb, 370).await;
        server.abort();
        assert_eq!(result?, (5, 0));
        Ok(())
    }

    #[tokio::test]
    async fn scheduled_refresh_stops_on_persistent_bot_check_html() -> anyhow::Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let (addr, server) = crate::lb::tests::fake_lb(&[(200, 25, "<html>bot check</html>"); 30]).await;
        let lb = crate::lb::Lb::with_base(&format!("http://{addr}"), String::new());
        let result = outage_refresh(&url, lb, 901).await;
        server.abort();
        assert_eq!(result?, (5, 0));
        Ok(())
    }

    #[tokio::test]
    async fn scheduled_refresh_stops_on_cold_connection_refusals() -> anyhow::Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let lb = crate::lb::Lb::with_base(&format!("http://{}", listener.local_addr()?), String::new());
        drop(listener);
        assert_eq!(outage_refresh(&url, lb, 377).await?, (5, 0));
        Ok(())
    }

    #[tokio::test]
    async fn scheduled_refresh_stops_on_cold_connections_closing_without_headers() -> anyhow::Result<()> {
        use tokio::io::AsyncReadExt;

        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let lb = crate::lb::Lb::with_base(&format!("http://{}", listener.local_addr()?), String::new());
        let server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let _ = socket.read(&mut [0; 1024]).await;
            }
        });
        let result = outage_refresh(&url, lb, 389).await;
        server.abort();
        assert_eq!(result?, (5, 0));
        Ok(())
    }

    #[tokio::test]
    async fn scheduled_refresh_stops_when_connections_close_without_a_response() -> anyhow::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let lb = crate::lb::Lb::with_base(&format!("http://{}", listener.local_addr()?), String::new());
        let server = tokio::spawn(async move {
            let mut request = [0; 1024];
            let (mut socket, _) = listener.accept().await?;
            assert!(socket.read(&mut request).await? > 0);
            let body = r#"{"payload":{"count":0}}"#;
            let headers = format!("HTTP/1.1 200 OK\r\nX-RateLimit-Remaining: 25\r\nX-RateLimit-Reset-In: 60\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            socket.write_all(headers.as_bytes()).await?;
            socket.write_all(body.as_bytes()).await?;
            drop(socket);
            for _ in 0..25 {
                let (mut socket, _) = listener.accept().await?;
                assert!(socket.read(&mut request).await? > 0);
            }
            anyhow::Ok(())
        });
        assert_eq!(lb.listen_count("quota", super::Prio::Command).await?, 0);
        let result = outage_refresh(&url, lb, 383).await;
        server.abort();
        assert_eq!(result?, (5, 0));
        Ok(())
    }

    async fn outage_refresh(url: &str, lb: super::Lb, first_discord: i64) -> anyhow::Result<(usize, usize)> {
        let db = crate::db::connect(url, std::sync::Arc::new(crate::crypto::test_crypto())).await?;
        let mut users = Vec::new();
        for discord in first_discord..first_discord + 6 {
            let id = db.upsert_user(discord, &format!("outage-refresh-{discord}"), "token").await?;
            db.finish_index(id).await?;
            users.push(db.user(id).await?);
        }
        let ingest = super::Ingest::new(db.clone(), lb);
        let result = ingest.refresh_users(users.clone()).await;
        for user in users {
            db.delete_user(user.id).await?;
        }
        Ok(result)
    }

    #[tokio::test]
    async fn a_later_page_error_keeps_complete_seconds_and_reports_the_error() -> anyhow::Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let db = crate::db::connect(&url, std::sync::Arc::new(crate::crypto::test_crypto())).await?;
        let id = db.upsert_user(395, "failed-page-checkpoint", "token").await?;
        db.finish_index(id).await?;
        let listens: Vec<_> = (100..1100).map(|ts| serde_json::json!({
            "listened_at": ts, "track_metadata": {"artist_name": "Checkpoint", "track_name": "Song"}
        })).collect();
        let page = serde_json::json!({"payload":{"listens":listens}}).to_string().leak();
        let responses = Box::leak(Box::new([
            (200, 20, &*page),
            (404, 20, r#"{"error":"unavailable"}"#),
            (200, 20, r#"{"payload":{"listens":[{"listened_at":1099,"track_metadata":{"artist_name":"Checkpoint","track_name":"Song"}}]}}"#),
        ]));
        let (addr, server) = crate::lb::tests::fake_lb(responses).await;
        let lb = super::Lb::with_base(&format!("http://{addr}"), String::new());
        let ingest = super::Ingest::new(db.clone(), lb);
        let result = ingest.update(&db.user(id).await?, super::Prio::Background).await;
        assert!(matches!(&result, Ok(super::Refresh::Failed { added: 999, error }) if error.to_string().contains("404")));
        let failures = (1..=4).map(|id| (id, Err(anyhow::anyhow!("fetch failed"))));
        let updates = futures_util::stream::iter(
            failures.chain([(id, result), (6, Ok(super::Refresh::Complete(10)))]),
        );
        assert_eq!(super::finish_refreshes(updates).await, (6, 1009));
        let user = db.user(id).await?;
        assert_eq!((user.last_ts, user.listens), (1098, 999));
        assert!(matches!(ingest.update(&user, super::Prio::Background).await?, super::Refresh::Complete(1)));
        let requests = server.await?;
        assert!(requests[2].1.contains("min_ts=1097"));
        assert_eq!(db.user(id).await?.listens, 1000);
        db.delete_user(id).await?;
        Ok(())
    }

    #[tokio::test]
    async fn timed_out_refresh_saves_complete_seconds_and_resumes() -> anyhow::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let db = crate::db::connect(&url, std::sync::Arc::new(crate::crypto::test_crypto())).await?;
        let id = db.upsert_user(367, "refresh-checkpoint", "token").await?;
        db.finish_index(id).await?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let lb = crate::lb::Lb::with_base(&format!("http://{}", listener.local_addr()?), String::new());
        let server = tokio::spawn(async move {
            let response = |times: Vec<i64>| {
                let listens: Vec<_> = times.into_iter().map(|ts| serde_json::json!({
                    "listened_at": ts, "track_metadata": {"artist_name": "Checkpoint", "track_name": "Song"}
                })).collect();
                let body = serde_json::json!({"payload":{"listens":listens}}).to_string();
                format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nX-RateLimit-Remaining: 20\r\nConnection: close\r\n\r\n{body}", body.len())
            };
            let mut request = [0; 1024];
            let (mut unavailable, _) = listener.accept().await?;
            assert!(unavailable.read(&mut request).await? > 0);
            unavailable.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nX-RateLimit-Remaining: 20\r\nConnection: close\r\n\r\n").await?;
            drop(unavailable);
            let (mut first, _) = listener.accept().await?;
            assert!(first.read(&mut request).await? > 0);
            first.write_all(response((100..1100).collect()).as_bytes()).await?;
            drop(first);
            let (mut second, _) = listener.accept().await?;
            let n = second.read(&mut request).await?;
            assert!(std::str::from_utf8(&request[..n])?.contains("min_ts=1098"));
            assert_eq!(second.read(&mut request).await?, 0);
            let (mut third, _) = listener.accept().await?;
            let n = third.read(&mut request).await?;
            assert!(std::str::from_utf8(&request[..n])?.contains("min_ts=1097"));
            third.write_all(response(vec![1099, 1099, 1100]).as_bytes()).await?;
            anyhow::Ok(())
        });
        let ingest = super::Ingest::new(db.clone(), lb);
        let user = db.user(id).await?;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(4);
        assert!(matches!(
            ingest.refresh_until(&user, super::Prio::Background, deadline).await?,
            super::Refresh::TimedOut { added: 999, last_failure: None },
        ));
        let user = db.user(id).await?;
        assert_eq!((user.last_ts, user.listens), (1098, 999));
        assert!(matches!(ingest.update(&user, super::Prio::Background).await?, super::Refresh::Complete(3)));
        let user = db.user(id).await?;
        assert_eq!((user.last_ts, user.listens), (1100, 1002));
        server.await??;
        db.delete_user(id).await?;
        Ok(())
    }

    #[tokio::test]
    async fn automatic_refreshes_release_the_account_after_a_slow_fetch() -> anyhow::Result<()> {
        let (command, scheduled) = tokio::join!(
            slow_refresh_releases_account(365, super::Prio::Command),
            slow_refresh_releases_account(366, super::Prio::Background),
        );
        command?;
        scheduled
    }

    async fn slow_refresh_releases_account(discord: i64, prio: super::Prio) -> anyhow::Result<()> {
        use tokio::io::AsyncReadExt;
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let lb = crate::lb::Lb::with_base(&format!("http://{}", listener.local_addr()?), String::new());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            let mut request = [0; 1024];
            assert!(socket.read(&mut request).await? > 0);
            // Keep the response open until the client drops its fetch.
            assert_eq!(socket.read(&mut request).await?, 0);
            anyhow::Ok(())
        });
        let db = crate::db::connect(&url, std::sync::Arc::new(crate::crypto::test_crypto())).await?;
        let id = db.upsert_user(discord, &format!("slow-refresh-{discord}"), "token").await?;
        db.finish_index(id).await?;
        let user = db.user(id).await?;
        let ingest = super::Ingest::new(db.clone(), lb);
        if prio == super::Prio::Command {
            ingest.refresh_for_command(&user).await?;
            assert!(ingest.is_busy(user.discord_hash), "command returns before the fetch deadline");
        } else {
            let result = tokio::time::timeout(
                super::SCHEDULED_FETCH_LIMIT + std::time::Duration::from_secs(2), ingest.update(&user, prio),
            ).await?;
            assert!(matches!(result?, super::Refresh::TimedOut { added: 0, last_failure: Some(crate::lb::RequestFailure::Transport) }));
        }
        tokio::time::timeout(super::COMMAND_FETCH_LIMIT, server).await???;
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while ingest.is_busy(user.discord_hash) {
                tokio::task::yield_now().await;
            }
        }).await?;
        let _guard = ingest.claim(user.discord_hash).expect("account deletion can acquire the lock");
        db.delete_user(id).await?;
        assert!(db.user_by_discord(discord).await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn repeated_refresh_reuses_recent_data_but_explicit_sync_checks_counts() -> anyhow::Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        const ZERO: &str = r#"{"payload":{"count":0}}"#;
        const EMPTY: &str = r#"{"payload":{"listens":[]}}"#;
        let (addr, server) = crate::lb::tests::fake_lb(&[(200, 20, EMPTY), (200, 19, ZERO), (200, 18, EMPTY), (200, 17, ZERO)]).await;
        let db = crate::db::connect(&url, std::sync::Arc::new(crate::crypto::test_crypto())).await?;
        let id = db.upsert_user(353, "recent-refresh", "token").await?;
        db.finish_index(id).await?;
        let user = db.user(id).await?;
        let ingest = super::Ingest::new(db.clone(), crate::lb::Lb::with_base(&format!("http://{addr}"), String::new()));
        assert!(matches!(ingest.update(&user, crate::lb::Prio::Command).await?, super::Refresh::Complete(0)));
        assert!(matches!(ingest.update(&user, crate::lb::Prio::Command).await?, super::Refresh::Skipped));
        assert_eq!(ingest.sync(&user).await?, (0, super::SyncStatus::Current));
        assert_eq!(server.await?.len(), 4);
        db.delete_user(id).await?;
        Ok(())
    }

    #[tokio::test]
    async fn index_does_not_page_when_export_fails() -> anyhow::Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let (addr, server) = crate::lb::tests::fake_lb(&[(404, 20, "{}")]).await;
        let db = crate::db::connect(&url, std::sync::Arc::new(crate::crypto::test_crypto())).await?;
        let id = db.upsert_user(102, "export-failure", "token").await?;
        let ingest = super::Ingest::new(db.clone(), crate::lb::Lb::with_base(&format!("http://{addr}"), String::new()));
        let guard = ingest.claim(db.user(id).await?.discord_hash).unwrap();
        assert!(ingest.index_now(id, guard).await.is_err());
        let user = db.user(id).await?;
        assert!(!user.indexed && user.lb_token.is_some());
        assert_eq!(server.await?.len(), 1);
        db.delete_user(id).await?;
        Ok(())
    }

    #[tokio::test]
    async fn export_lookup_timeout_keeps_the_request_timestamp() -> anyhow::Result<()> {
        use tokio::io::AsyncReadExt;

        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let db = crate::db::connect(&url, std::sync::Arc::new(crate::crypto::test_crypto())).await?;
        let id = db.upsert_user(412, "export-lookup-deadline", "token").await?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let lb = super::Lb::with_base(&format!("http://{}", listener.local_addr()?), String::new());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            let mut request = [0; 2048];
            let n = socket.read(&mut request).await?;
            assert!(request[..n].starts_with(b"GET /1/export/list "));
            assert_eq!(socket.read(&mut request).await?, 0);
            anyhow::Ok(())
        });
        let ingest = super::Ingest::new(db.clone(), lb);
        let result = tokio::time::timeout(std::time::Duration::from_secs(3), ingest.index(
            id, std::time::Duration::from_millis(500), super::EXPORT_VERIFICATION_BUDGET,
        )).await?;
        assert!(result.unwrap_err().to_string().contains("lookup or creation exceeded its deadline"));
        let user = db.user(id).await?;
        assert!(user.export_requested_at.is_some() && user.export_id.is_none());
        tokio::time::timeout(std::time::Duration::from_secs(2), server).await???;
        db.delete_user(id).await?;
        Ok(())
    }

    #[tokio::test]
    async fn export_status_wait_respects_the_deadline_and_keeps_the_saved_job() -> anyhow::Result<()> {
        use tokio::io::AsyncReadExt;

        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let db = crate::db::connect(&url, std::sync::Arc::new(crate::crypto::test_crypto())).await?;
        let id = db.upsert_user(413, "poll-deadline", "token").await?;
        db.set_export_id(id, Some(42)).await?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let lb = super::Lb::with_base(&format!("http://{}", listener.local_addr()?), String::new());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            let mut request = [0; 2048];
            let n = socket.read(&mut request).await?;
            assert!(request[..n].starts_with(b"GET /1/export/42 "));
            assert_eq!(socket.read(&mut request).await?, 0);
            anyhow::Ok(())
        });
        let ingest = super::Ingest::new(db.clone(), lb);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(500);
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(3), ingest.wait_export("token", 42, id, false, deadline),
        ).await?;
        assert!(result.unwrap_err().to_string().contains("status exceeded its deadline"));
        assert_eq!(db.user(id).await?.export_id, Some(42));
        tokio::time::timeout(std::time::Duration::from_secs(2), server).await???;
        db.delete_user(id).await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_corrupt_export_is_forgotten_without_losing_the_token() -> anyhow::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let db = crate::db::connect(&url, std::sync::Arc::new(crate::crypto::test_crypto())).await?;
        let id = db.upsert_user(414, "corrupt-export", "token").await?;
        db.set_export_id(id, Some(42)).await?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let lb = super::Lb::with_base(&format!("http://{}", listener.local_addr()?), String::new());
        let server = tokio::spawn(async move {
            for (path, mime, body) in [
                ("/1/export/42", "application/json", r#"{"export_id":42,"status":"completed"}"#),
                ("/1/export/42/download", "application/zip", "broken ZIP"),
            ] {
                let (mut socket, _) = listener.accept().await?;
                let mut request = [0; 2048];
                let n = socket.read(&mut request).await?;
                assert!(request[..n].starts_with(format!("GET {path} ").as_bytes()));
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await?;
            }
            anyhow::Ok(())
        });
        let ingest = super::Ingest::new(db.clone(), lb);
        let result = tokio::time::timeout(std::time::Duration::from_secs(5),
            ingest.index(id, super::EXPORT_POLL_BUDGET, super::EXPORT_VERIFICATION_BUDGET)).await?;
        assert!(result.is_err());
        let user = db.user(id).await?;
        assert_eq!(user.export_id, None);
        assert!(!user.indexed && user.lb_token.is_some());
        assert_eq!(user.listens, 0);
        server.await??;
        db.delete_user(id).await?;
        Ok(())
    }

    #[tokio::test]
    async fn verification_timeout_rolls_back_then_the_same_export_resumes() -> anyhow::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let database = crate::db::connect(&url, std::sync::Arc::new(crate::crypto::test_crypto())).await?;
        let id = database.upsert_user(401, "resumed-export", "token").await?;
        database.store(id, Vec::new(), true).await?;
        database.set_export_id(id, Some(42)).await?;
        let first = r#"{"listened_at":100.1,"recording_msid":"first","track_metadata":{"artist_name":"Resumed","track_name":"First"}}"#;
        let next = r#"{"listened_at":100.9,"recording_msid":"next","track_metadata":{"artist_name":"Resumed","track_name":"Next"}}"#;
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        zip.start_file("listens/2024/1.jsonl", zip::write::SimpleFileOptions::default())?;
        writeln!(zip, "{first}")?;
        let archive = zip.finish()?.into_inner();
        for (stalled, upstream_count) in [(true, 2), (false, 2), (false, 1), (false, 3)] {
            if database.user(id).await?.indexed {
                database.upsert_user(401, "resumed-export", "token").await?;
                database.set_export_id(id, Some(42)).await?;
            }
            if upstream_count == 3 {
                let saved = database.intern(&[listen(50, 7), listen(60, 8), listen(70, 9)]).await?;
                database.store(id, saved, true).await?;
            }
            let archive = archive.clone();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let lb = super::Lb::with_base(&format!("http://{}", listener.local_addr()?), String::new());
            let server = tokio::spawn(async move {
                let count = format!(r#"{{"payload":{{"count":{upstream_count}}}}}"#).into_bytes();
                let replies = [
                    ("/1/export/42", "application/json", br#"{"export_id":42,"status":"completed"}"#.to_vec()),
                    ("/1/export/42/download", "application/zip", archive),
                    ("/1/user/resumed-export/listen-count", "application/json", count.clone()),
                    ("/1/user/resumed-export/listens?count=1000&min_ts=99", "application/json",
                        format!(r#"{{"payload":{{"listens":[{next},{first}]}}}}"#).into_bytes()),
                    ("/1/user/resumed-export/listen-count", "application/json", count),
                ];
                for (path, mime, body) in replies {
                    let (mut socket, _) = listener.accept().await?;
                    let mut req = [0; 2048];
                    let n = socket.read(&mut req).await?;
                    assert!(req[..n].starts_with(format!("GET {path} ").as_bytes()), "unexpected request");
                    if stalled && path.ends_with("/listen-count") {
                        assert_eq!(socket.read(&mut req).await?, 0);
                        return anyhow::Ok(());
                    }
                    let header = format!("HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nX-RateLimit-Remaining: 20\r\nConnection: close\r\n\r\n", body.len());
                    socket.write_all(header.as_bytes()).await?;
                    socket.write_all(&body).await?;
                }
                anyhow::Ok(())
            });
            let ingest = super::Ingest::new(database.clone(), lb);
            let guard = ingest.claim(database.user(id).await?.discord_hash).unwrap();
            if stalled {
                let result = ingest.index(id, super::EXPORT_POLL_BUDGET, std::time::Duration::from_millis(500)).await;
                assert!(result.unwrap_err().to_string().contains("verification exceeded"));
                let user = database.user(id).await?;
                assert!(!user.indexed && user.lb_token.is_some() && user.export_id == Some(42));
                assert_eq!(user.listens, 0);
            } else if upstream_count == 3 {
                let error = ingest.index_now(id, guard).await.unwrap_err();
                assert!(error.to_string().contains("missing listens"));
                let user = database.user(id).await?;
                assert!(!user.indexed && user.lb_token.is_some() && user.export_id.is_none());
                assert_eq!((user.listens, user.last_ts), (3, 70));
                assert_eq!(database.token(&user)?.as_deref(), Some("token"));
                let (history, _) = database.history_since(&user, None, i64::MIN).await?.unwrap();
                assert_eq!(history.iter().map(|entry| entry.ts).collect::<Vec<_>>(), [50, 60, 70]);
            } else {
                assert_eq!(tokio::time::timeout(std::time::Duration::from_secs(5), ingest.index_now(id, guard)).await??, Some(2));
                let user = database.user(id).await?;
                assert!(user.indexed && user.lb_token.is_none() && user.export_id.is_none());
                assert_eq!(user.listens, 2);
            }
            tokio::time::timeout(std::time::Duration::from_secs(2), server).await???;
        }
        database.delete_user(id).await?;
        Ok(())
    }

    #[tokio::test]
    async fn verified_export_boundary_does_not_block_newer_listens() -> anyhow::Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let db = crate::db::connect(&url, std::sync::Arc::new(crate::crypto::test_crypto())).await?;
        let id = db.upsert_user(403, "verified-edge", "token").await?;
        let saved = vec![listen(100, 1); PAGE];
        let entries = db.intern(&saved).await?;
        let mut tx = db.begin_import(id).await?;
        crate::db::Db::write_listens(&mut tx, id, entries, false).await?;
        crate::db::Db::complete_import(&mut tx, id, true).await?;
        tx.commit().await?;

        // Fractional listens from the verified second can still fill min_ts=100.
        let old = serde_json::json!({"listened_at":100.1,"recording_msid":"m1",
            "track_metadata":{"artist_name":"A","track_name":"T"}});
        let new = serde_json::json!({"listened_at":101,"recording_msid":"m2",
            "track_metadata":{"artist_name":"A","track_name":"T"}});
        let mut blocked = vec![old.clone(); PAGE - 1];
        blocked.insert(0, new.clone());
        let full = serde_json::json!({"payload":{"listens":blocked}}).to_string().leak();
        let recent = serde_json::json!({"payload":{"listens":[new,old]}}).to_string().leak();
        let responses = Box::leak(Box::new([(200, 20, &*full), (200, 19, &*recent)]));
        let (addr, server) = crate::lb::tests::fake_lb(responses).await;
        let ingest = super::Ingest::new(db.clone(), super::Lb::with_base(&format!("http://{addr}"), String::new()));
        assert!(matches!(ingest.update(&db.user(id).await?, super::Prio::Command).await?, super::Refresh::Complete(1)));
        let user = db.user(id).await?;
        assert_eq!((user.last_ts, user.listens, user.export_boundary_verified), (101, PAGE as i32 + 1, false));
        let requests = server.await?;
        assert!(requests[0].1.ends_with("min_ts=100"));
        assert!(requests[1].1.ends_with("?count=1000"));
        db.delete_user(id).await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_completed_job_with_a_missing_archive_is_retried_then_forgotten() -> anyhow::Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let db = crate::db::connect(&url, std::sync::Arc::new(crate::crypto::test_crypto())).await?;
        let id = db.upsert_user(404, "missing-archive", "token").await?;
        db.set_export_id(id, Some(42)).await?;
        const COMPLETED: &str = r#"{"export_id":42,"status":"completed"}"#;
        let (addr, server) = crate::lb::tests::fake_lb(&[
            (404, 20, "{}"), (200, 19, COMPLETED), (404, 18, "{}"), (200, 17, COMPLETED),
        ]).await;
        let ingest = super::Ingest::new(db.clone(), super::Lb::with_base(&format!("http://{addr}"), String::new()));
        assert!(ingest.download_archive("token", 42, id).await.is_err());
        assert!(db.user(id).await?.export_id.is_none());
        assert_eq!(server.await?.len(), 4);
        db.delete_user(id).await?;
        Ok(())
    }

    #[test]
    fn pager_reports_a_saturated_second() {
        let mut pager = super::Pager::new(499);
        assert!(pager.take(vec![listen(500, 1); PAGE]).is_err());
    }

    #[test]
    fn export_files_are_unlinked_before_their_open_descriptors_receive_data() -> anyhow::Result<()> {
        use std::io::{Read, Seek};

        let path = std::env::temp_dir().join(format!("lbbot-anonymous-test-{}.zip", std::process::id()));
        let mut first = super::open_unlinked_export(&path)?;
        assert!(!path.exists());
        let mut second = super::open_unlinked_export(&path)?;
        first.write_all(b"first")?;
        second.write_all(b"second")?;
        assert!(!path.exists());
        first.rewind()?;
        second.rewind()?;
        let mut first_data = String::new();
        let mut second_data = String::new();
        first.read_to_string(&mut first_data)?;
        second.read_to_string(&mut second_data)?;
        assert_eq!((first_data.as_str(), second_data.as_str()), ("first", "second"));
        Ok(())
    }

    #[test]
    fn read_export_reads_all_listen_files() {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let line = |ts: u32| format!(r#"{{"listened_at":{ts}.0,"track_metadata":{{"artist_name":"A","track_name":"T{ts}"}}}}"#);
        for (name, body) in [
            ("user.json", "{}".to_owned()),
            ("listens/2024/1.jsonl", format!("{}\n{}\n", line(1), line(2))),
            ("listens/2025/12.jsonl", format!("{}\n\n", line(3))),
            ("feedback.jsonl", line(9)),
        ] {
            zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        }
        let archive = zip.finish().unwrap().into_inner();

        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        super::read_export(std::io::Cursor::new(archive), tx).unwrap();
        let mut ts = Vec::new();
        while let Ok(batch) = rx.try_recv() {
            ts.extend(batch.into_iter().map(|l| l.listened_at as i64));
        }
        assert_eq!(ts, [1, 2, 3]);
    }

    #[test]
    fn read_export_sorts_reverse_ordered_listens_across_batch_split() {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let body: String = (1..=5_050)
            .rev()
            .map(|ts| format!(r#"{{"listened_at":{ts}.0,"track_metadata":{{"artist_name":"A","track_name":"T{ts}"}}}}"#))
            .collect::<Vec<_>>()
            .join("\n");
        zip.start_file("listens/2025/01.jsonl", zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(body.as_bytes()).unwrap();
        let archive = zip.finish().unwrap().into_inner();

        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        super::read_export(std::io::Cursor::new(archive), tx).unwrap();
        let mut ts = Vec::new();
        while let Ok(batch) = rx.try_recv() {
            ts.extend(batch.into_iter().map(|l| l.listened_at as i64));
        }
        assert_eq!(ts.len(), 5_050);
        assert!(ts.windows(2).all(|w| w[0] <= w[1]));
    }
}
