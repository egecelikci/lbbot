//! Fetches history from ListenBrainz and writes it to the database.
//! First index: the user's export ZIP (a few requests), paging as a fallback. After that: incremental with `min_ts`.

use std::{
    collections::{HashMap, HashSet},
    io::{BufRead, BufReader},
    path::PathBuf,
    sync::{Arc, Mutex, atomic::{AtomicU64, Ordering}},
    time::Duration,
};

use anyhow::{Context, Result};
use tokio::sync::{Semaphore, mpsc};

use crate::{
    db::{Db, User},
    history::Entry,
    lb::{Lb, Listen, PAGE, Prio},
};

pub struct Ingest {
    pub db: Db,
    pub lb: Lb,
    busy: Mutex<HashSet<i64>>,
    /// Full indexes processed at the same time: download and parse (or page through) a whole history and write it.
    /// The rest wait their turn in order, so many logins at once don't spike memory and disk.
    heavy: Semaphore,
}

/// Removes the user from the busy set when the work ends.
pub(crate) struct BusyGuard(Arc<Ingest>, i64);
impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.busy.lock().unwrap().remove(&self.1);
    }
}

impl Ingest {
    pub fn new(db: Db, lb: Lb) -> Arc<Self> {
        Arc::new(Self { db, lb, busy: Mutex::default(), heavy: Semaphore::new(2) })
    }

    pub(crate) fn claim(self: &Arc<Self>, discord_hash: i64) -> Option<BusyGuard> {
        self.busy.lock().unwrap().insert(discord_hash).then(|| BusyGuard(self.clone(), discord_hash))
    }

    pub fn is_busy(&self, discord_hash: i64) -> bool {
        self.busy.lock().unwrap().contains(&discord_hash)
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
        let result = self.index(user_id).await;
        if let Err(e) = &result {
            tracing::error!(user_id, error = ?e, "index failed");
        }
        result
    }

    async fn index(&self, user_id: i32) -> Result<Option<i32>> {
        let user = self.db.user(user_id).await?;
        if user.indexed || user.lb_token.is_none() {
            return Ok(None);
        }
        // Every full index starts from /login, which stores the token until this index finishes.
        let token = self.db.token(&user)?.context("no token stored; the user has to /login again")?;
        // Waiting for LB to build the export holds no slot; everything after it does.
        let export = self.wait_export(&token).await;
        let _permit = self.heavy.acquire().await?;
        let entries = match async { self.export_entries(&token, export?).await }.await {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!(user_id, error = ?e, "export failed, falling back to paging");
                self.pages(&user.lb_name, 0, Prio::Background).await?
            }
        };
        tracing::info!(user_id, listens = entries.len(), "indexed");
        self.db.store(user_id, entries, true).await?;
        // Only set the baseline when the total was stable around catch-up.
        let mut stable_count = None;
        for _ in 0..2 {
            let user = self.db.user(user_id).await?;
            let before = self.lb.listen_count(&user.lb_name, Prio::Background).await?;
            let rest = self.pages(&user.lb_name, user.last_ts, Prio::Background).await?;
            self.db.store(user_id, rest, false).await?;
            let after = self.lb.listen_count(&user.lb_name, Prio::Background).await?;
            if before == after {
                stable_count = Some(after);
                break;
            }
        }
        self.db.finish_index(user_id, stable_count).await?;
        Ok(Some(self.db.user(user_id).await?.listens))
    }

    /// `update` plus a comparison with LB's total count. After a backdated import or a deletion the counts
    /// differ: `true` then means the stored history is out of date. Nothing is refetched automatically,
    /// because a full download needs the user's token again (`/login`) and paging all of it is wasteful.
    pub async fn sync(self: &Arc<Self>, user: &User) -> Result<(usize, bool)> {
        let Some(_guard) = self.claim(user.discord_hash) else { return Ok((0, false)) };
        let mut added = 0;
        for _ in 0..2 {
            let Some(fresh) = self.db.indexed_account(user).await? else { return Ok((added, false)) };
            let before = self.lb.listen_count(&fresh.lb_name, Prio::Command).await?;
            added += self.append(&fresh, Prio::Command).await?;
            let after = self.lb.listen_count(&fresh.lb_name, Prio::Command).await?;
            if before == after {
                let stored = self.db.user(user.id).await?;
                return Ok((added, after - i64::from(stored.listens) != stored.count_offset()));
            }
        }
        Ok((added, false))
    }

    /// Fetches recent listens and returns how many were new.
    /// `None`: the user isn't indexed or another job holds them; nothing was done.
    pub async fn update(self: &Arc<Self>, user: &User, prio: Prio) -> Result<Option<usize>> {
        if !user.indexed {
            return Ok(None);
        }
        let Some(_guard) = self.claim(user.discord_hash) else { return Ok(None) };
        let Some(fresh) = self.db.indexed_account(user).await? else { return Ok(None) };
        Ok(Some(self.append(&fresh, prio).await?))
    }

    async fn append(&self, user: &User, prio: Prio) -> Result<usize> {
        let entries = self.pages(&user.lb_name, user.last_ts, prio).await?;
        let n = entries.len();
        self.db.store(user.id, entries, false).await?;
        Ok(n)
    }

    async fn pages(&self, lb_name: &str, after: i64, prio: Prio) -> Result<Vec<Entry>> {
        let mut out = Vec::new();
        let mut pager = Pager::new(after);
        loop {
            let page = self.lb.listens_after(lb_name, pager.cursor, prio).await?;
            let (fresh, done) = pager.take(page);
            if !fresh.is_empty() {
                out.extend(self.db.intern(&fresh).await?);
            }
            if done {
                break;
            }
        }
        Ok(out)
    }

    /// Asks LB for an export and waits until it is ready; returns its id.
    async fn wait_export(&self, token: &str) -> Result<i64> {
        let id = self.lb.export(token).await?;
        let mut delay = 30;
        let mut waited = 0;
        loop {
            match self.lb.export_status(token, id).await?.as_str() {
                "completed" => break,
                "failed" => anyhow::bail!("export {id} failed"),
                _ if waited > 2 * 3600 => anyhow::bail!("export {id} still pending after 2h"),
                _ => {}
            }
            tokio::time::sleep(Duration::from_secs(delay)).await;
            waited += delay;
            delay = (delay * 2).min(120);
        }
        Ok(id)
    }

    async fn export_entries(&self, token: &str, id: i64) -> Result<Vec<Entry>> {
        let (archive, mut file) = RemoveOnDrop::create().await?;
        self.lb.download_export(token, id, &mut file).await?;
        drop(file);
        let path = archive.0.clone();

        // Read the ZIP on a blocking thread and send batches of 5000; memory stays bounded.
        let (tx, mut rx) = mpsc::channel::<Vec<Listen>>(2);
        let reader = tokio::task::spawn_blocking(move || read_export(&path, tx));
        let mut out = Vec::new();
        while let Some(batch) = rx.recv().await {
            out.extend(self.db.intern(&batch).await?);
        }
        reader.await??;
        Ok(out)
    }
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
        match &listen.recording_msid {
            Some(id) => Self::Recording(id.clone()),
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
    fn take(&mut self, page: Vec<Listen>) -> (Vec<Listen>, bool) {
        let full = page.len() >= PAGE;
        let Some(newest) = page.iter().map(|l| l.listened_at as i64).max() else {
            return (page, true);
        };
        let mut overlaps = std::mem::take(&mut self.edge);
        let mut fresh = Vec::with_capacity(page.len());
        for listen in page {
            let ts = listen.listened_at as i64;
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
        if fresh.is_empty() && full && self.cursor < newest {
            // shortcut: paging cannot reach past a full page at a single timestamp.
            tracing::warn!(timestamp = newest, "listen page filled by one timestamp; advancing past it");
            self.cursor = newest;
            return (fresh, false);
        }
        self.cursor = newest - 1;
        let done = !full || fresh.is_empty();
        (fresh, done)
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
        let (mut added, mut failures) = (0, 0);
        for user in &users {
            match ingest.update(user, Prio::Background).await {
                Ok(n) => {
                    added += n.unwrap_or(0);
                    failures = 0;
                }
                Err(e) => {
                    tracing::warn!(user_id = user.id, error = ?e, "refresh failed");
                    failures += 1;
                    // Several users failing in a row means LB is down; each failure already waited through retries.
                    if failures == 5 {
                        tracing::warn!("refresh stopped after 5 failures in a row; trying again at the next slot");
                        break;
                    }
                }
            }
        }
        tracing::info!(users = users.len(), added, "refreshed listens");
    }
}

/// Seconds until the next 06:00 or 14:00 UTC (fmbot's update times).
fn secs_until_refresh(now: u64) -> u64 {
    const DAY: u64 = 86_400;
    let today = now - now % DAY;
    [6, 14, 30].iter().map(|h| today + h * 3600).find(|&t| t > now).expect("06:00 tomorrow is later") - now
}

fn read_export(path: &std::path::Path, tx: mpsc::Sender<Vec<Listen>>) -> Result<()> {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(path)?)?;
    let mut batch = Vec::with_capacity(5000);
    for i in 0..zip.len() {
        let file = zip.by_index(i)?;
        let name = file.name()?.into_owned();
        if !(name.starts_with("listens/") && name.ends_with(".jsonl")) {
            continue;
        }
        for line in BufReader::new(file).lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let listen: Listen = serde_json::from_str(&line).with_context(|| format!("bad listen in {name}"))?;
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

struct RemoveOnDrop(PathBuf);
impl RemoveOnDrop {
    async fn create() -> Result<(Self, tokio::fs::File)> {
        static NEXT_FILE: AtomicU64 = AtomicU64::new(0);
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos();
        let seq = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("lbbot-export-{}-{stamp}-{seq}.zip", std::process::id()));
        let file = tokio::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path).await?;
        Ok((Self(path), file))
    }
}

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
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
            let (fresh, done) = pager.take(page);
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
            let page = lb.listens_after(&user, pager.cursor, crate::lb::Prio::Background).await.unwrap();
            let (fresh, done) = pager.take(page);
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

    #[test]
    fn pager_terminates_when_one_second_fills_a_page() {
        let mut all: Vec<Listen> = (0..10).map(|i| listen(100 + i, i as usize)).collect();
        all.extend((0..1200).map(|j| listen(500, 1000 + j)));
        all.push(listen(900, 9999));
        let got = drain(&all, 0);
        assert!(got.iter().any(|l| l.listened_at as i64 == 900), "listens after the crowded second must still arrive");
    }

    #[tokio::test]
    async fn index_leaves_no_offset_when_a_new_listen_arrives_during_catch_up() -> anyhow::Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        const ONE: &str = r#"{"payload":{"count":1}}"#;
        const TWO: &str = r#"{"payload":{"count":2}}"#;
        const FIRST: &str = r#"{"payload":{"listens":[{"listened_at":100,"track_metadata":{"artist_name":"Catch-up","track_name":"First"}}]}}"#;
        const NEXT: &str = r#"{"payload":{"listens":[{"listened_at":200,"track_metadata":{"artist_name":"Catch-up","track_name":"Next"}}]}}"#;
        const EMPTY: &str = r#"{"payload":{"listens":[]}}"#;
        let (addr, server) = crate::lb::tests::fake_lb(&[
            (404, 20, "{}"), (200, 19, FIRST),
            (200, 18, ONE), (200, 17, NEXT), (200, 16, TWO),
            (200, 15, TWO), (200, 14, EMPTY), (200, 13, TWO),
        ]).await;
        let db = crate::db::connect(&url, std::sync::Arc::new(crate::crypto::test_crypto())).await?;
        let id = db.upsert_user(102, "catchup", "token").await?;
        let hash = db.user(id).await?.discord_hash;
        let ingest = super::Ingest::new(db.clone(), crate::lb::Lb::with_base(&format!("http://{addr}"), String::new()));
        let guard = ingest.claim(hash).unwrap();
        assert!(ingest.claim(hash).is_none());
        assert_eq!(ingest.index_now(id, guard).await?, Some(2));
        let user = db.user(id).await?;
        assert_eq!(user.count_offset(), 0);
        assert!(user.indexed && user.lb_token.is_none());
        assert!(ingest.claim(hash).is_some());
        assert_eq!(server.await?.len(), 8);
        db.delete_user(id).await?;
        Ok(())
    }

    #[test]
    fn pager_advances_past_repeated_rows_without_ids() {
        let mut repeated = listen(500, 1);
        repeated.recording_msid = None;
        let mut all = vec![repeated; PAGE + 2];
        all.push(listen(900, 2));
        let got = drain(&all, 0);
        assert_eq!(got.len(), PAGE + 1);
        assert_eq!(got.last().unwrap().listened_at as i64, 900);
    }

    #[tokio::test]
    async fn simultaneous_downloads_have_separate_files_and_cleanup() -> anyhow::Result<()> {
        let (first, second) = tokio::join!(super::RemoveOnDrop::create(), super::RemoveOnDrop::create());
        let (first, _) = first?;
        let (second, _) = second?;
        assert_ne!(first.0, second.0);
        let path = first.0.clone();
        drop(first);
        assert!(!path.exists());
        assert!(second.0.exists());
        Ok(())
    }

    #[test]
    fn read_export_reads_all_listen_files() {
        let dir = std::env::temp_dir().join(format!("bb-export-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("e.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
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
        zip.finish().unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        super::read_export(&path, tx).unwrap();
        let mut ts = Vec::new();
        while let Ok(batch) = rx.try_recv() {
            ts.extend(batch.into_iter().map(|l| l.listened_at as i64));
        }
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(ts, [1, 2, 3]);
    }
}
