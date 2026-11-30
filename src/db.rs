//! All SQL lives here. Bulk operations run as one query over unnest arrays.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, RwLock},
};

use anyhow::Result;
use sqlx::{AssertSqlSafe, PgPool, Postgres, Transaction, postgres::PgPoolOptions};

use crate::crypto::Crypto;
use crate::history::{self, CHUNK, Entry};
use crate::lb::Listen;

pub type Tx<'a> = Transaction<'a, Postgres>;

/// Methods take raw Discord ids and hash them here (see `Crypto::id`); the database never sees a raw id.
#[derive(Clone)]
pub struct Db(pub PgPool, pub Arc<Crypto>, pub(crate) Arc<RwLock<HashSet<i64>>>);

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct User {
    pub id: i32,
    pub discord_hash: i64,
    pub lb_name: String,
    /// Only set between /login and the end of the first index.
    pub lb_token: Option<Vec<u8>>,
    pub last_ts: i64,
    pub export_boundary_verified: bool,
    pub listens: i32,
    pub export_id: Option<i64>,
    pub export_requested_at: Option<i64>,
    pub indexed: bool,
    /// IANA time zone name; `None` = UTC.
    pub tz: Option<String>,
}

/// What the stats commands know about a track (see migration 0005).
#[derive(Clone, Debug, PartialEq)]
pub struct TrackFacts {
    pub mbid: Option<String>,
    pub length_ms: Option<i32>,
    /// yyyymmdd; `None` = not looked up yet, 0 = unknown.
    pub released: Option<i32>,
}

#[derive(Debug, sqlx::FromRow)]
pub struct WkRow {
    pub name: String,
    pub lb_name: String,
    pub discord_hash: i64,
    pub plays: i32,
    pub listeners: i64,
    pub total: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Artist,
    Album,
    Track,
}

#[derive(Debug, PartialEq)]
pub enum IdentityMatch {
    Missing,
    Unresolved,
    Found(i32, String),
}

pub async fn connect(url: &str, crypto: Arc<Crypto>) -> Result<Db> {
    let pool = PgPoolOptions::new().max_connections(8).connect(url).await?;
    sqlx::migrate!().run(&pool).await?;
    let mut db = Db(pool, crypto, Arc::default());
    db.migrate_hashed_ids().await?;
    db.backfill_recording_counts().await?;
    let registered: Vec<i64> = sqlx::query_scalar("SELECT discord_hash FROM users").fetch_all(&db.0).await?;
    db.2 = Arc::new(RwLock::new(registered.into_iter().collect()));
    Ok(db)
}

impl Db {
    pub fn is_registered(&self, discord_id: i64) -> bool {
        self.2.read().unwrap().contains(&self.1.id(discord_id))
    }

    /// Extended history already has recording identities; rebuild their counters once on upgrade.
    async fn backfill_recording_counts(&self) -> Result<()> {
        let mut tx = self.0.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(7262872)").execute(&mut *tx).await?;
        let done: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM app_state WHERE name = 'recording_counts')")
            .fetch_one(&mut *tx).await?;
        if !done {
            let users: Vec<i32> = sqlx::query_scalar("SELECT DISTINCT user_id FROM history ORDER BY user_id")
                .fetch_all(&mut *tx).await?;
            for user in users {
                let chunks: Vec<Vec<u8>> = sqlx::query_scalar("SELECT data FROM history WHERE user_id = $1 ORDER BY seq")
                    .bind(user).fetch_all(&mut *tx).await?;
                let mut counts = HashMap::new();
                for chunk in chunks {
                    for entry in history::decode(&chunk)? {
                        if entry.recording != 0 { *counts.entry(entry.recording).or_default() += 1; }
                    }
                }
                if !counts.is_empty() {
                    bump(&mut tx, "user_recording_identities", "track_id", user, &counts).await?;
                }
            }
            sqlx::query("INSERT INTO app_state VALUES ('recording_counts')").execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }
    /// One-time conversion for databases from before migration 0003 (see `hash_ids`), recorded in `app_state`.
    async fn migrate_hashed_ids(&self) -> Result<()> {
        let mut tx = self.0.begin().await?;
        // Two processes starting together must not both convert (and hash the ids twice).
        sqlx::query("SELECT pg_advisory_xact_lock(7262871)").execute(&mut *tx).await?;
        // Hashes made with a different key match nobody; refuse to start instead of orphaning every user.
        let check = format!("key:{}", self.1.key_check());
        let keys: Vec<String> = sqlx::query_scalar("SELECT name FROM app_state WHERE name LIKE 'key:%'").fetch_all(&mut *tx).await?;
        anyhow::ensure!(keys.iter().all(|k| *k == check), "TOKEN_KEY differs from the key this database was set up with");
        if keys.is_empty() {
            sqlx::query("INSERT INTO app_state VALUES ($1)").bind(&check).execute(&mut *tx).await?;
        }
        let done: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM app_state WHERE name = 'hashed_ids')").fetch_one(&mut *tx).await?;
        if done {
            return Ok(tx.commit().await?);
        }
        let (users, guilds) = self.hash_ids(&mut tx).await?;
        sqlx::query("INSERT INTO app_state VALUES ('hashed_ids')").execute(&mut *tx).await?;
        tx.commit().await?;
        tracing::info!(users, guilds, "hashed discord ids");
        Ok(())
    }

    /// Raw Discord ids become keyed hashes, and tokens move to the current format, bound to their owner.
    async fn hash_ids(&self, tx: &mut Tx<'_>) -> Result<(usize, usize)> {
        let users: Vec<(i32, i64, Option<Vec<u8>>)> = sqlx::query_as("SELECT id, discord_hash, lb_token FROM users").fetch_all(&mut **tx).await?;
        for (id, discord_id, token) in &users {
            let hash = self.1.id(*discord_id);
            let token = token.as_ref().map(|t| self.1.decrypt_legacy(t).map(|t| self.1.encrypt(&t, hash))).transpose()?;
            sqlx::query("UPDATE users SET discord_hash = $2, lb_token = $3 WHERE id = $1")
                .bind(id).bind(hash).bind(token).execute(&mut **tx).await?;
        }
        let guilds: Vec<i64> = sqlx::query_scalar("SELECT guild_hash FROM guild_members UNION SELECT guild_hash FROM guilds")
            .fetch_all(&mut **tx).await?;
        for guild in &guilds {
            let hash = self.1.id(*guild);
            sqlx::query("UPDATE guild_members SET guild_hash = $2 WHERE guild_hash = $1").bind(guild).bind(hash).execute(&mut **tx).await?;
            sqlx::query("UPDATE guilds SET guild_hash = $2 WHERE guild_hash = $1").bind(guild).bind(hash).execute(&mut **tx).await?;
        }
        Ok((users.len(), guilds.len()))
    }

    pub async fn user_by_discord(&self, discord_id: i64) -> Result<Option<User>> {
        Ok(sqlx::query_as("SELECT * FROM users WHERE discord_hash = $1").bind(self.1.id(discord_id)).fetch_optional(&self.0).await?)
    }

    pub fn token(&self, user: &User) -> Result<Option<String>> {
        user.lb_token.as_ref().map(|t| self.1.decrypt(t, user.discord_hash)).transpose()
    }

    pub async fn user(&self, id: i32) -> Result<User> {
        Ok(sqlx::query_as("SELECT * FROM users WHERE id = $1").bind(id).fetch_one(&self.0).await?)
    }

    pub async fn indexed_account(&self, user: &User) -> Result<Option<User>> {
        Ok(sqlx::query_as("SELECT * FROM users WHERE id = $1 AND lb_name = $2 AND indexed")
            .bind(user.id).bind(&user.lb_name).fetch_optional(&self.0).await?)
    }

    pub async fn unindexed_users(&self) -> Result<Vec<i32>> {
        Ok(sqlx::query_scalar("SELECT id FROM users WHERE NOT indexed AND lb_token IS NOT NULL").fetch_all(&self.0).await?)
    }

    /// New user, or a switch to another LB account: the history is indexed from scratch.
    pub async fn upsert_user(&self, discord_id: i64, lb_name: &str, token: &str) -> Result<i32> {
        let hash = self.1.id(discord_id);
        let token = self.1.encrypt(token, hash);
        let mut tx = self.0.begin().await?;
        let inserted: Option<i32> = sqlx::query_scalar(
            "INSERT INTO users (discord_hash, lb_name, lb_token) VALUES ($1, $2, $3)
             ON CONFLICT (discord_hash) DO NOTHING RETURNING id",
        )
        .bind(hash).bind(lb_name).bind(&token).fetch_optional(&mut *tx).await?;
        let id = match inserted {
            Some(id) => id,
            None => {
                let old: User = sqlx::query_as("SELECT * FROM users WHERE discord_hash = $1 FOR NO KEY UPDATE")
                    .bind(hash).fetch_one(&mut *tx).await?;
                if !old.lb_name.eq_ignore_ascii_case(lb_name) {
                    clear_listening_data(&mut tx, old.id).await?;
                }
                sqlx::query("UPDATE users SET lb_name = $2, lb_token = $3, indexed = false, export_id = NULL, export_requested_at = NULL WHERE id = $1")
                    .bind(old.id).bind(lb_name).bind(&token).execute(&mut *tx).await?;
                old.id
            }
        };
        tx.commit().await?;
        self.2.write().unwrap().insert(hash);
        Ok(id)
    }

    pub async fn delete_user(&self, id: i32) -> Result<()> {
        let mut tx = self.0.begin().await?;
        sqlx::query("SELECT id FROM users WHERE id = $1 FOR UPDATE").bind(id).fetch_one(&mut *tx).await?;
        clear_listening_data(&mut tx, id).await?;
        let hash: i64 = sqlx::query_scalar("DELETE FROM users WHERE id = $1 RETURNING discord_hash")
            .bind(id).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        self.2.write().unwrap().remove(&hash);
        Ok(())
    }

    /// Indexed users who listened in the last 30 days, for the twice-daily refresh. Uses the newest stored
    /// listen as the activity signal, so the bot doesn't track when people use it.
    pub async fn active_users(&self) -> Result<Vec<User>> {
        Ok(sqlx::query_as("SELECT * FROM users WHERE indexed AND last_ts > extract(epoch FROM now())::bigint - 30 * 86400")
            .fetch_all(&self.0).await?)
    }

    /// A random user for the bot's avatar: indexed, not private, listened in the last 30 days.
    /// Also returns a random number 0..4 for the pick mode.
    pub async fn featured_user(&self) -> Result<Option<(String, i32)>> {
        Ok(sqlx::query_as(
            "SELECT lb_name, floor(random() * 4)::int FROM users
             WHERE indexed AND NOT private AND last_ts > extract(epoch FROM now())::bigint - 30 * 86400
             ORDER BY random() LIMIT 1",
        )
        .fetch_optional(&self.0).await?)
    }

    pub async fn featured_blocked(&self) -> Result<HashSet<String>> {
        let rows: Vec<String> = sqlx::query_scalar("SELECT release_group FROM featured_block").fetch_all(&self.0).await?;
        Ok(rows.into_iter().collect())
    }

    pub async fn featured_avatar(&self) -> Result<Option<(String, String)>> {
        Ok(sqlx::query_as("SELECT release_group, avatar_hash FROM featured_avatar WHERE singleton")
            .fetch_optional(&self.0).await?)
    }

    pub async fn set_featured_avatar(&self, current: Option<(&str, &str)>) -> Result<()> {
        match current {
            Some((release_group, hash)) => {
                sqlx::query("INSERT INTO featured_avatar (release_group, avatar_hash) VALUES ($1, $2)
                     ON CONFLICT (singleton) DO UPDATE SET release_group = $1, avatar_hash = $2")
                    .bind(release_group).bind(hash).execute(&self.0).await?;
            }
            None => { sqlx::query("DELETE FROM featured_avatar").execute(&self.0).await?; }
        }
        Ok(())
    }

    pub async fn block_featured(&self, release_group: &str) -> Result<()> {
        sqlx::query("INSERT INTO featured_block VALUES ($1) ON CONFLICT DO NOTHING").bind(release_group).execute(&self.0).await?;
        Ok(())
    }

    pub async fn toggle_private(&self, id: i32) -> Result<bool> {
        Ok(sqlx::query_scalar("UPDATE users SET private = NOT private WHERE id = $1 RETURNING private")
            .bind(id).fetch_one(&self.0).await?)
    }

    /// Turns names into ids and inserts the missing ones. The result is in the same order as `listens`.
    pub async fn intern(&self, listens: &[Listen]) -> Result<Vec<Entry>> {
        let mut artist_names: Vec<String> = listens.iter().map(|l| l.track_metadata.artist_name.clone()).collect();
        artist_names.sort_unstable();
        artist_names.dedup();
        sqlx::query(
            "INSERT INTO artists (name)
             SELECT DISTINCT ON (lower(x)) x FROM unnest($1::text[]) x
             WHERE NOT EXISTS (SELECT 1 FROM artists a WHERE a.base_id IS NULL AND lower(a.name) = lower(x))
             ORDER BY lower(x), x ON CONFLICT DO NOTHING",
        )
        .bind(&artist_names).execute(&self.0).await?;
        let artists: HashMap<String, i32> = sqlx::query_as(
            "SELECT x, a.id FROM unnest($1::text[]) x JOIN artists a ON a.base_id IS NULL AND lower(a.name) = lower(x)",
        )
        .bind(&artist_names).fetch_all(&self.0).await?.into_iter().collect();

        let artist_of = |l: &Listen| artists[&l.track_metadata.artist_name];
        let albums = self
            .intern_child("albums", listens.iter().filter_map(|l| {
                l.track_metadata.release_name.as_deref().filter(|n| !n.trim().is_empty()).map(|n| (artist_of(l), n))
            }))
            .await?;
        let tracks = self.intern_child("tracks", listens.iter().map(|l| (artist_of(l), l.track_metadata.track_name.as_str()))).await?;
        // The ids are extras that a lookup fills in later; a failure here (a deadlock with another user's index
        // writing the same rows) must not fail the download.
        if let Err(e) = self.save_mapping(listens, &artists, &tracks).await {
            tracing::warn!(error = ?e, "storing mapping ids failed");
        }

        let artist_ids = self.intern_identities("artists", listens.iter().filter_map(|l| {
            l.track_metadata.artist_mbid.as_deref().map(|mbid| (artist_of(l), mbid))
        })).await?;
        let track_ids = self.intern_identities("tracks", listens.iter().filter_map(|l| {
            let m = &l.track_metadata;
            m.recording_mbid.as_deref().map(|mbid| (tracks[&(artist_of(l), m.track_name.clone())], mbid))
        })).await?;

        let lengths: std::collections::BTreeMap<i32, i32> = listens.iter().filter_map(|l| {
            let m = &l.track_metadata;
            let base = tracks[&(artist_of(l), m.track_name.clone())];
            Some((*track_ids.get(&(base, m.recording_mbid.clone()?))?, m.length_ms?))
        }).collect();
        if !lengths.is_empty() {
            let (ids, lengths): (Vec<_>, Vec<_>) = lengths.into_iter().unzip();
            sqlx::query("UPDATE tracks t SET length_ms = x.len
                         FROM unnest($1::int[], $2::int[]) x(id, len) WHERE t.id = x.id AND coalesce(t.length_ms, 0) = 0")
                .bind(ids).bind(lengths).execute(&self.0).await?;
        }
        Ok(listens
            .iter()
            .map(|l| {
                let a = artist_of(l);
                let m = &l.track_metadata;
                let identity = |ids: &HashMap<(i32, String), i32>, base, mbid: &Option<String>| {
                    mbid.as_ref().and_then(|m| ids.get(&(base, m.clone()))).copied().unwrap_or(0)
                };
                let track = tracks[&(a, m.track_name.clone())];
                Entry {
                    ts: l.listened_at as i64,
                    track,
                    album: m.release_name.as_ref().and_then(|n| albums.get(&(a, n.clone()))).copied().unwrap_or(0),
                    recording: identity(&track_ids, track, &m.recording_mbid),
                    artist: identity(&artist_ids, a, &m.artist_mbid),
                    source: l.recording_msid.as_deref().filter(|s| !s.is_empty()).map_or(0, |msid| {
                        u64::from_le_bytes(blake3::hash(msid.as_bytes()).as_bytes()[..8].try_into().unwrap()).max(1)
                    }),
                }
            })
            .collect())
    }

    async fn intern_identities<'a>(
        &self, table: &str, pairs: impl Iterator<Item = (i32, &'a str)>,
    ) -> Result<HashMap<(i32, String), i32>> {
        let set: HashSet<_> = pairs.collect();
        if set.is_empty() {
            return Ok(HashMap::new());
        }
        let (ids, mbids): (Vec<_>, Vec<_>) = set.into_iter().unzip();
        let extra = if table == "tracks" { ", artist_id" } else { "" };
        let select_extra = if table == "tracks" { ", t.artist_id" } else { "" };
        sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO {table} (base_id, mbid, name{extra})
             SELECT x.id, x.mbid::uuid, t.name{select_extra}
             FROM unnest($1::int[], $2::text[]) x(id, mbid) JOIN {table} t ON t.id = x.id
             WHERE NOT EXISTS (SELECT 1 FROM {table} v WHERE v.base_id = x.id AND v.mbid = x.mbid::uuid)
             ORDER BY x.id, x.mbid ON CONFLICT DO NOTHING"
        ))).bind(&ids).bind(&mbids).execute(&self.0).await?;
        let rows: Vec<(i32, String, i32)> = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT t.base_id, t.mbid::text, t.id FROM unnest($1::int[], $2::text[]) x(id, mbid)
             JOIN {table} t ON t.base_id = x.id AND t.mbid = x.mbid::uuid"
        ))).bind(&ids).bind(&mbids).fetch_all(&self.0).await?;
        Ok(rows.into_iter().map(|(base, mbid, id)| ((base, mbid), id)).collect())
    }

    /// MusicBrainz ids and lengths that came with the listens, for entities that don't have them yet. A track that
    /// gets its id here is looked up again for its facts (`released` back to NULL).
    async fn save_mapping(&self, listens: &[Listen], artists: &HashMap<String, i32>, tracks: &HashMap<(i32, String), i32>) -> Result<()> {
        // Sorted, so concurrent writers lock rows in the same order.
        let mut artist_ids: std::collections::BTreeMap<i32, &str> = Default::default();
        let mut track_rows: std::collections::BTreeMap<i32, (Option<&str>, Option<i32>)> = Default::default();
        for l in listens {
            let m = &l.track_metadata;
            let a = artists[&m.artist_name];
            if let Some(mbid) = &m.artist_mbid {
                artist_ids.entry(a).or_insert(mbid);
            }
            if m.recording_mbid.is_some() || m.length_ms.is_some() {
                let row = track_rows.entry(tracks[&(a, m.track_name.clone())]).or_default();
                row.0 = row.0.or(m.recording_mbid.as_deref());
                row.1 = row.1.or(m.length_ms);
            }
        }
        if !artist_ids.is_empty() {
            let (ids, mbids): (Vec<i32>, Vec<&str>) = artist_ids.into_iter().unzip();
            self.set_artist_mbids(&ids, &mbids).await?;
        }
        if track_rows.is_empty() {
            return Ok(());
        }
        let ids: Vec<i32> = track_rows.keys().copied().collect();
        let mbids: Vec<Option<&str>> = ids.iter().map(|i| track_rows[i].0).collect();
        let lengths: Vec<Option<i32>> = ids.iter().map(|i| track_rows[i].1).collect();
        sqlx::query(
            "UPDATE tracks t SET mbid = coalesce(t.mbid, x.m::uuid),
                 released = CASE WHEN t.mbid IS NULL AND x.m IS NOT NULL THEN NULL ELSE t.released END,
                 length_ms = CASE WHEN coalesce(t.length_ms, 0) = 0 THEN coalesce(x.l, t.length_ms) ELSE t.length_ms END
             FROM unnest($1::int[], $2::text[], $3::int[]) x(id, m, l)
             WHERE t.id = x.id AND ((t.mbid IS NULL AND x.m IS NOT NULL) OR (coalesce(t.length_ms, 0) = 0 AND x.l IS NOT NULL))",
        )
        .bind(&ids).bind(&mbids).bind(&lengths).execute(&self.0).await?;
        Ok(())
    }

    /// Sets the MusicBrainz id of artists that have none.
    pub async fn set_artist_mbids(&self, ids: &[i32], mbids: &[&str]) -> Result<()> {
        sqlx::query(
            "UPDATE artists a SET mbid = x.m::uuid FROM unnest($1::int[], $2::text[]) x(id, m) WHERE a.id = x.id AND a.mbid IS NULL",
        )
        .bind(ids).bind(mbids).execute(&self.0).await?;
        Ok(())
    }

    pub async fn artist_mbids(&self, ids: &[i32]) -> Result<HashMap<i32, String>> {
        Ok(sqlx::query_as("SELECT a.id, a.mbid::text FROM artists a WHERE a.id = ANY($1) AND a.mbid IS NOT NULL
             AND NOT EXISTS (SELECT 1 FROM artists v WHERE v.base_id = a.id AND v.mbid <> a.mbid)")
            .bind(ids).fetch_all(&self.0).await?.into_iter().collect())
    }

    pub async fn track_facts(&self, ids: &[i32]) -> Result<HashMap<i32, TrackFacts>> {
        type Row = (i32, Option<String>, Option<i32>, Option<i32>);
        let rows: Vec<Row> = sqlx::query_as("SELECT t.id,
                    CASE WHEN v.conflict THEN NULL ELSE t.mbid::text END,
                    CASE WHEN v.conflict THEN NULL ELSE t.length_ms END,
                    CASE WHEN v.conflict OR (t.mbid IS NULL AND t.lookup_retry_after > now()) THEN 0 ELSE t.released END
             FROM tracks t CROSS JOIN LATERAL (
                 SELECT (
                     EXISTS (SELECT 1 FROM tracks v WHERE v.base_id = t.id AND v.mbid <> t.mbid)
                     OR (t.mbid IS NULL AND (SELECT count(*) FROM tracks v WHERE v.base_id = t.id) > 1)
                 ) AS conflict
             ) v WHERE t.id = ANY($1)").bind(ids).fetch_all(&self.0).await?;
        Ok(rows.into_iter().map(|(id, mbid, length_ms, released)| (id, TrackFacts { mbid, length_ms, released })).collect())
    }

    pub async fn retry_track_lookups_later(&self, ids: &[i32]) -> Result<()> {
        sqlx::query("UPDATE tracks SET lookup_retry_after = now() + interval '1 day' WHERE id = ANY($1) AND mbid IS NULL")
            .bind(ids).execute(&self.0).await?;
        Ok(())
    }

    pub async fn due_track_facts(&self, ids: &[i32]) -> Result<HashSet<i32>> {
        if ids.is_empty() {
            return Ok(HashSet::new());
        }
        Ok(sqlx::query_scalar("SELECT id FROM tracks WHERE id = ANY($1)
             AND (released IS NULL OR released = 0 OR coalesce(length_ms, 0) = 0)
             AND (facts_retry_after IS NULL OR facts_retry_after <= now())")
            .bind(ids).fetch_all(&self.0).await?.into_iter().collect())
    }

    /// Record successful name lookups and clear any previous retry delay.
    pub async fn set_track_mbids(&self, ids: &[i32], mbids: &[&str]) -> Result<()> {
        sqlx::query(
            "UPDATE tracks t SET mbid = x.m::uuid, released = NULL, lookup_retry_after = NULL, facts_retry_after = NULL
             FROM unnest($1::int[], $2::text[]) x(id, m) WHERE t.id = x.id AND t.mbid IS NULL",
        )
        .bind(ids).bind(mbids).execute(&self.0).await?;
        Ok(())
    }

    /// Facts read from MusicBrainz, for tracks that have none yet (a slower concurrent command doesn't overwrite).
    /// A known length from MusicBrainz replaces the player's.
    pub async fn set_track_facts(&self, ids: &[i32], facts: &[crate::lb::RecordingFacts]) -> Result<()> {
        let lengths: Vec<i32> = facts.iter().map(|f| f.length_ms).collect();
        let released: Vec<i32> = facts.iter().map(|f| f.released).collect();
        sqlx::query(
            "UPDATE tracks t SET released = CASE WHEN x.r > 0 THEN x.r ELSE coalesce(t.released, 0) END,
                 length_ms = CASE WHEN x.l > 0 THEN x.l ELSE coalesce(t.length_ms, 0) END,
                 facts_retry_after = now() + interval '1 day'
             FROM unnest($1::int[], $2::int[], $3::int[]) x(id, l, r) WHERE t.id = x.id
                 AND (t.facts_retry_after IS NULL OR t.facts_retry_after <= now())
                 AND (t.released IS NULL OR t.released = 0 OR coalesce(t.length_ms, 0) = 0)",
        )
        .bind(ids).bind(&lengths).bind(&released).execute(&self.0).await?;
        Ok(())
    }

    /// The most played track that fits the lookup contract for each eligible artist.
    pub async fn artist_lookup_tracks(&self, artists: &[i32]) -> Result<HashMap<i32, i32>> {
        Ok(sqlx::query_as(
            "SELECT DISTINCT ON (t.artist_id) t.artist_id, t.id FROM tracks t JOIN user_tracks c ON c.track_id = t.id
             JOIN artists a ON a.id = t.artist_id
             WHERE t.artist_id = ANY($1) AND t.base_id IS NULL AND a.mbid IS NULL AND
                 length(a.name) + length(t.name) <= $2 AND btrim(a.name) <> '' AND btrim(t.name) <> '' AND
                 (a.lookup_retry_after IS NULL OR a.lookup_retry_after <= now())
             GROUP BY t.artist_id, t.id ORDER BY t.artist_id, sum(c.plays) DESC, t.id",
        )
        .bind(artists).bind(crate::lb::MAX_LOOKUP_CHARS).fetch_all(&self.0).await?.into_iter().collect())
    }

    pub async fn retry_artist_lookups_later(&self, ids: &[i32]) -> Result<()> {
        sqlx::query("UPDATE artists SET lookup_retry_after = now() + interval '1 day'
                     WHERE id = ANY($1) AND mbid IS NULL")
            .bind(ids).execute(&self.0).await?;
        Ok(())
    }

    /// The server's most played artists, from the members' counters: (artist, plays).
    pub async fn server_artist_counts(&self, guild: i64) -> Result<Vec<(i32, i64)>> {
        Ok(sqlx::query_as(
            "WITH exact AS (
                 SELECT c.artist_id, sum(c.plays)::bigint AS plays
                 FROM guild_members gm JOIN user_artist_identities c ON c.user_id = gm.user_id
                 WHERE gm.guild_hash = $1 GROUP BY c.artist_id
             ), named AS (
                 SELECT c.artist_id, sum(c.plays)::bigint AS plays
                 FROM guild_members gm JOIN user_artists c ON c.user_id = gm.user_id
                 WHERE gm.guild_hash = $1 GROUP BY c.artist_id
             ), known AS (
                 SELECT a.base_id, sum(e.plays)::bigint AS plays
                 FROM exact e JOIN artists a ON a.id = e.artist_id GROUP BY a.base_id
             ), totals AS (
                 SELECT artist_id, plays FROM exact
                 UNION ALL
                 SELECT n.artist_id, n.plays - coalesce(k.plays, 0)
                 FROM named n LEFT JOIN known k ON k.base_id = n.artist_id
                 WHERE n.plays > coalesce(k.plays, 0)
             ), resolved AS (
                 SELECT t.*, CASE WHEN NOT EXISTS (
                     SELECT 1 FROM artists v WHERE v.base_id = a.id AND v.mbid <> a.mbid
                 ) THEN a.mbid END AS mbid
                 FROM totals t JOIN artists a ON a.id = t.artist_id
             )
             SELECT min(artist_id), sum(plays)::bigint FROM resolved
             GROUP BY mbid, CASE WHEN mbid IS NULL THEN artist_id END
             ORDER BY 2 DESC, 1",
        )
        .bind(self.1.id(guild)).fetch_all(&self.0).await?)
    }

    pub async fn set_tz(&self, user_id: i32, tz: Option<&str>) -> Result<()> {
        sqlx::query("UPDATE users SET tz = $2 WHERE id = $1").bind(user_id).bind(tz).execute(&self.0).await?;
        Ok(())
    }

    /// Only while the user is still on `lb_name`: a score computed before a switch of account is dropped.
    pub async fn set_obscurity(&self, user_id: i32, lb_name: &str, score: i16) -> Result<()> {
        sqlx::query("UPDATE users SET obscurity = $2 WHERE id = $1 AND lb_name = $3").bind(user_id).bind(score).bind(lb_name).execute(&self.0).await?;
        Ok(())
    }

    /// Server members who ran `,obscurity`, most underground first: (user id, name, score).
    pub async fn member_obscurity(&self, guild: i64) -> Result<Vec<(i32, String, i16)>> {
        Ok(sqlx::query_as(
            "SELECT u.id, gm.name, u.obscurity FROM guild_members gm JOIN users u ON u.id = gm.user_id
             WHERE gm.guild_hash = $1 AND u.obscurity IS NOT NULL ORDER BY u.obscurity DESC, u.id",
        )
        .bind(self.1.id(guild)).fetch_all(&self.0).await?)
    }

    async fn intern_child<'a>(
        &self,
        table: &str,
        pairs: impl Iterator<Item = (i32, &'a str)>,
    ) -> Result<HashMap<(i32, String), i32>> {
        let set: HashSet<(i32, &str)> = pairs.collect();
        let (ids, names): (Vec<i32>, Vec<&str>) = set.into_iter().unzip();
        let base_only = if table == "tracks" { " AND t.base_id IS NULL" } else { "" };
        sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO {table} (artist_id, name)
             SELECT DISTINCT ON (x.a, lower(x.n)) x.a, x.n FROM unnest($1::int[], $2::text[]) x(a, n)
             WHERE NOT EXISTS (SELECT 1 FROM {table} t WHERE t.artist_id = x.a AND lower(t.name) = lower(x.n){base_only})
             ORDER BY x.a, lower(x.n), x.n ON CONFLICT DO NOTHING"
        )))
        .bind(&ids).bind(&names).execute(&self.0).await?;
        let rows: Vec<(i32, String, i32)> = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT x.a, x.n, t.id FROM unnest($1::int[], $2::text[]) x(a, n)
             JOIN {table} t ON t.artist_id = x.a AND lower(t.name) = lower(x.n){base_only}"
        )))
        .bind(&ids).bind(&names).fetch_all(&self.0).await?;
        Ok(rows.into_iter().map(|(a, n, id)| ((a, n), id)).collect())
    }

    pub async fn begin_export_request(&self, user_id: i32) -> Result<()> {
        sqlx::query("UPDATE users SET export_requested_at =
            coalesce(export_requested_at, extract(epoch FROM clock_timestamp())::bigint - 1)
            WHERE id = $1")
            .bind(user_id).execute(&self.0).await?;
        Ok(())
    }

    pub async fn set_export_id(&self, user_id: i32, export_id: Option<i64>) -> Result<()> {
        sqlx::query("UPDATE users SET export_id = $2, export_requested_at = NULL WHERE id = $1")
            .bind(user_id).bind(export_id).execute(&self.0).await?;
        Ok(())
    }

    pub async fn begin_import(&self, user_id: i32) -> Result<Tx<'static>> {
        let mut tx = self.0.begin().await?;
        // Membership writes only need a key-share lock. Import never changes the user key.
        sqlx::query("SELECT id FROM users WHERE id = $1 FOR NO KEY UPDATE").bind(user_id).fetch_one(&mut *tx).await?;
        clear_listening_data(&mut tx, user_id).await?;
        Ok(tx)
    }

    /// Appends a bounded page set, reconciling overlap with the last stored second.
    pub async fn append_listens(&self, user_id: i32, entries: Vec<Entry>) -> Result<usize> {
        let mut tx = self.0.begin().await?;
        sqlx::query("SELECT id FROM users WHERE id = $1 FOR NO KEY UPDATE").bind(user_id).fetch_one(&mut *tx).await?;
        let added = Self::write_listens(&mut tx, user_id, entries, true).await?;
        tx.commit().await?;
        Ok(added)
    }

    #[cfg(test)]
    pub async fn store(&self, user_id: i32, entries: Vec<Entry>, replace: bool) -> Result<()> {
        if replace {
            let mut tx = self.begin_import(user_id).await?;
            Self::write_listens(&mut tx, user_id, entries, false).await?;
            tx.commit().await?;
        } else {
            self.append_listens(user_id, entries).await?;
        }
        Ok(())
    }

    /// The caller holds the user's row lock. Export batches are ordered and already disjoint.
    pub async fn write_listens(tx: &mut Tx<'_>, user_id: i32, mut entries: Vec<Entry>, overlap: bool) -> Result<usize> {
        if entries.is_empty() {
            return Ok(0);
        }
        entries.sort_by_key(|e| e.ts);
        // Open the last chunk and write it back together with the new listens.
        let last: Option<(i32, Vec<u8>)> =
            sqlx::query_as("SELECT seq, data FROM history WHERE user_id = $1 ORDER BY seq DESC LIMIT 1")
                .bind(user_id).fetch_optional(&mut **tx).await?;
        let (seq, mut pending) = match last {
            Some((seq, data)) => (seq, history::decode(&data)?),
            None => (0, Vec::new()),
        };
        let newest_stored = pending.last().map_or(i64::MIN, |e| e.ts);
        if overlap {
            let mut edge = Vec::new();
            if entries[0].ts <= newest_stored {
                let mut previous = seq;
                let mut page = &pending;
                let mut older;
                loop {
                    edge.extend(page.iter().rev().take_while(|e| e.ts == newest_stored).copied());
                    if previous == 0 || page.first().is_none_or(|e| e.ts < newest_stored) {
                        break;
                    }
                    previous -= 1;
                    let data: Vec<u8> = sqlx::query_scalar("SELECT data FROM history WHERE user_id = $1 AND seq = $2")
                        .bind(user_id).bind(previous).fetch_one(&mut **tx).await?;
                    older = history::decode(&data)?;
                    page = &older;
                }
            }
            entries = reconcile_overlap(&edge, newest_stored, entries);
        } else {
            anyhow::ensure!(entries[0].ts >= newest_stored, "export listens are out of order");
        }
        if entries.is_empty() {
            return Ok(0);
        }
        pending.extend_from_slice(&entries);
        let chunks = tokio::task::spawn_blocking(move || pending.chunks(CHUNK).map(history::encode).collect::<Vec<_>>()).await?;
        for (batch, chunks) in chunks.chunks(32).enumerate() {
            let start = seq + (batch * 32) as i32;
            sqlx::query("INSERT INTO history (user_id, seq, data)
                         SELECT $1, $2 + ord::int - 1, data FROM unnest($3::bytea[]) WITH ORDINALITY AS x(data, ord)
                         ON CONFLICT (user_id, seq) DO UPDATE SET data = EXCLUDED.data")
                .bind(user_id).bind(start).bind(chunks).execute(&mut **tx).await?;
        }

        let mut tracks: HashMap<i32, i32> = HashMap::new();
        let mut albums: HashMap<i32, i32> = HashMap::new();
        let mut identities: HashMap<i32, i32> = HashMap::new();
        let mut recordings = HashMap::new();
        for e in &entries {
            if e.recording != 0 { *recordings.entry(e.recording).or_default() += 1; }
            *tracks.entry(e.track).or_default() += 1;
            if e.artist != 0 {
                *identities.entry(e.artist).or_default() += 1;
            }
            if e.album != 0 {
                *albums.entry(e.album).or_default() += 1;
            }
        }
        bump(tx, "user_tracks", "track_id", user_id, &tracks).await?;
        if !albums.is_empty() {
            bump(tx, "user_albums", "album_id", user_id, &albums).await?;
        }
        if !recordings.is_empty() {
            bump(tx, "user_recording_identities", "track_id", user_id, &recordings).await?;
        }
        if !identities.is_empty() {
            bump(tx, "user_artist_identities", "artist_id", user_id, &identities).await?;
        }
        let track_ids: Vec<i32> = tracks.keys().copied().collect();
        let track_plays: Vec<i32> = track_ids.iter().map(|t| tracks[t]).collect();
        sqlx::query(
            "INSERT INTO user_artists (artist_id, user_id, plays)
             SELECT t.artist_id, $1, sum(x.p) FROM unnest($2::int[], $3::int[]) x(t, p) JOIN tracks t ON t.id = x.t
             GROUP BY t.artist_id
             ON CONFLICT (artist_id, user_id) DO UPDATE SET plays = user_artists.plays + EXCLUDED.plays",
        )
        .bind(user_id).bind(&track_ids).bind(&track_plays).execute(&mut **tx).await?;

        let newest = entries.last().map(|e| e.ts).unwrap_or(0);
        sqlx::query("UPDATE users SET last_ts = greatest(last_ts, $2), listens = listens + $3,
                export_boundary_verified = export_boundary_verified AND last_ts >= $2 WHERE id = $1")
            .bind(user_id).bind(newest).bind(entries.len() as i32).execute(&mut **tx).await?;
        Ok(entries.len())
    }

    pub async fn complete_import(tx: &mut Tx<'_>, user_id: i32, verified_boundary: bool) -> Result<()> {
        sqlx::query("UPDATE users SET indexed = true, lb_token = NULL, export_id = NULL, export_requested_at = NULL,
                            export_boundary_verified = $2 WHERE id = $1")
            .bind(user_id).bind(verified_boundary).execute(&mut **tx).await?;
        Ok(())
    }

    #[cfg(test)]
    pub async fn finish_index(&self, user_id: i32) -> Result<()> {
        let mut tx = self.0.begin().await?;
        Self::complete_import(&mut tx, user_id, false).await?;
        Ok(tx.commit().await?)
    }

    /// Artist id for `artist`; for an album or track, the id of the (artist, name) pair.
    /// A typed query is made canonical the same way as listens (see `lb::TrackMetadata`).
    pub async fn find(&self, kind: Kind, artist: &str, name: Option<&str>) -> Result<Option<(i32, String)>> {
        let artist = &crate::lb::artist_key(artist);
        let name = name.map(|n| if matches!(kind, Kind::Album) { crate::lb::album_key(n) } else { crate::lb::title_key(n) });
        let name = name.as_deref();
        let row = match (kind, name) {
            (Kind::Artist, _) => {
                sqlx::query_as("SELECT id, name FROM artists WHERE base_id IS NULL AND lower(name) = lower($1)").bind(artist).fetch_optional(&self.0).await?
            }
            (Kind::Album | Kind::Track, Some(name)) => {
                let table = if matches!(kind, Kind::Album) { "albums" } else { "tracks" };
                let base_only = if kind == Kind::Track { " AND t.base_id IS NULL" } else { "" };
                sqlx::query_as(AssertSqlSafe(format!(
                    "SELECT t.id, a.name || ' - ' || t.name FROM {table} t JOIN artists a ON a.id = t.artist_id
                     WHERE a.base_id IS NULL AND lower(a.name) = lower($1) AND lower(t.name) = lower($2){base_only}"
                )))
                .bind(artist).bind(name).fetch_optional(&self.0).await?
            }
            _ => None,
        };
        Ok(row)
    }

    pub async fn history_identities(&self, kind: Kind, ids: &[i32]) -> Result<HashMap<i32, i32>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let table = if kind == Kind::Artist { "artists" } else { "tracks" };
        Ok(sqlx::query_as(AssertSqlSafe(format!(
            "SELECT v.id, CASE WHEN EXISTS (SELECT 1 FROM {table} other
                 WHERE (other.base_id = v.base_id OR other.id = v.base_id) AND other.mbid <> v.mbid)
                 THEN v.id ELSE v.base_id END FROM {table} v WHERE v.id = ANY($1) AND v.base_id IS NOT NULL"
        ))).bind(ids).fetch_all(&self.0).await?.into_iter().collect())
    }

    pub async fn ambiguous_name(&self, kind: Kind, id: i32) -> Result<bool> {
        if kind == Kind::Album { return Ok(false); }
        let table = if kind == Kind::Artist { "artists" } else { "tracks" };
        Ok(sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT count(DISTINCT mbid) > 1 FROM {table} WHERE id = $1 OR base_id = $1"
        ))).bind(id).fetch_one(&self.0).await?)
    }

    /// Use the playing listen's identity instead of combining known namesakes.
    pub async fn find_mapped(&self, kind: Kind, artist: &str, name: Option<&str>, mapping: &serde_json::Value) -> Result<IdentityMatch> {
        let Some((base, title)) = self.find(kind, artist, name).await? else { return Ok(IdentityMatch::Missing) };
        let mbid = match kind {
            Kind::Artist => crate::lb::uuid(&mapping["artist_mbids"][0])
                .or_else(|| crate::lb::uuid(&mapping["artists"][0]["artist_mbid"])),
            Kind::Track => crate::lb::uuid(&mapping["recording_mbid"]),
            Kind::Album => None,
        };
        let Some(mbid) = mbid else {
            return Ok(if self.ambiguous_name(kind, base).await? { IdentityMatch::Unresolved } else { IdentityMatch::Found(base, title) });
        };
        let table = if kind == Kind::Artist { "artists" } else { "tracks" };
        let exact: Option<i32> = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT id FROM {table} WHERE (base_id = $1 OR id = $1) AND mbid = $2::uuid ORDER BY (base_id IS NULL), id LIMIT 1"
        ))).bind(base).bind(mbid).fetch_optional(&self.0).await?;
        let Some(exact) = exact else { return Ok(IdentityMatch::Unresolved) };
        let resolved = self.history_identities(kind, &[exact]).await?.get(&exact).copied().unwrap_or(exact);
        Ok(IdentityMatch::Found(resolved, title))
    }

    async fn selected_counter(&self, kind: Kind, id: i32) -> Result<(&'static str, &'static str)> {
        if kind != Kind::Album {
            let table = if kind == Kind::Artist { "artists" } else { "tracks" };
            let exact: bool = sqlx::query_scalar(AssertSqlSafe(format!("SELECT base_id IS NOT NULL FROM {table} WHERE id = $1")))
                .bind(id).fetch_optional(&self.0).await?.unwrap_or(false);
            if exact {
                return Ok(if kind == Kind::Artist { ("user_artist_identities", "artist_id") } else { ("user_recording_identities", "track_id") });
            }
        }
        Ok(counter_table(kind))
    }

    /// Server WhoKnows when `guild` is given, otherwise bot-wide (private users excluded).
    pub async fn who_knows(&self, kind: Kind, id: i32, guild: Option<i64>) -> Result<Vec<WkRow>> {
        let (table, col) = self.selected_counter(kind, id).await?;
        Ok(match guild {
            Some(guild) => sqlx::query_as(AssertSqlSafe(format!(
                "SELECT gm.name, u.lb_name, u.discord_hash, c.plays, count(*) OVER () AS listeners, sum(c.plays) OVER () AS total
                 FROM {table} c JOIN guild_members gm ON gm.user_id = c.user_id AND gm.guild_hash = $2
                 JOIN users u ON u.id = c.user_id
                 WHERE c.{col} = $1 ORDER BY c.plays DESC, u.id LIMIT 15"
            )))
            .bind(id).bind(self.1.id(guild)).fetch_all(&self.0).await?,
            None => sqlx::query_as(AssertSqlSafe(format!(
                "SELECT u.lb_name AS name, u.lb_name, u.discord_hash, c.plays, count(*) OVER () AS listeners, sum(c.plays) OVER () AS total
                 FROM {table} c JOIN users u ON u.id = c.user_id
                 WHERE c.{col} = $1 AND NOT u.private ORDER BY c.plays DESC, u.id LIMIT 15"
            )))
            .bind(id).fetch_all(&self.0).await?,
        })
    }

    pub async fn plays(&self, kind: Kind, id: i32, user_id: i32, global: bool) -> Result<i32> {
        let (table, col) = self.selected_counter(kind, id).await?;
        Ok(sqlx::query_scalar(AssertSqlSafe(format!("SELECT c.plays FROM {table} c JOIN users u ON u.id = c.user_id WHERE c.{col} = $1 AND u.id = $2 AND (NOT $3 OR NOT u.private)")))
            .bind(id).bind(user_id).bind(global).fetch_optional(&self.0).await?.unwrap_or(0))
    }

    #[cfg(test)]
    async fn history(&self, user: &User, guild: Option<i64>) -> Result<Option<Vec<Entry>>> {
        Ok(self.history_since(user, guild, i64::MIN).await?.map(|(entries, _)| entries))
    }

    /// The selected listens and the account's total in the same database snapshot.
    pub async fn history_since(&self, user: &User, guild: Option<i64>, from: i64) -> Result<Option<(Vec<Entry>, i32)>> {
        let guild = guild.map(|id| self.1.id(id));
        if from == i64::MIN {
            let rows = Self::history_chunks(&self.0, user, guild, None, None).await?;
            let Some(&(total, _, _)) = rows.first() else { return Ok(None) };
            let entries = tokio::task::spawn_blocking(move || -> Result<Vec<Entry>> {
                let mut entries = Vec::with_capacity(rows.len() * CHUNK);
                for (_, _, data) in rows.into_iter().rev() {
                    if let Some(data) = data {
                        entries.extend(history::decode(&data)?);
                    }
                }
                Ok(entries)
            }).await??;
            return Ok(Some((entries, total)));
        }

        const BATCH: i64 = 4;
        let mut tx = self.0.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY").execute(&mut *tx).await?;
        let (mut total, mut before) = (None, None);
        let mut entries = Vec::new();
        'read: loop {
            let rows = Self::history_chunks(&mut *tx, user, guild, before, Some(BATCH)).await?;
            let count = rows.len();
            for (listens, seq, data) in rows {
                total = Some(listens);
                let (Some(seq), Some(data)) = (seq, data) else { break 'read };
                let chunk = history::decode(&data)?;
                let first = chunk.partition_point(|entry| entry.ts < from);
                entries.extend(chunk[first..].iter().rev().copied());
                if first > 0 || seq == 0 {
                    break 'read;
                }
                before = Some(seq);
            }
            if count < BATCH as usize {
                break;
            }
        }
        tx.commit().await?;
        entries.reverse();
        Ok(total.map(|total| (entries, total)))
    }

    async fn history_chunks<'e>(
        executor: impl sqlx::PgExecutor<'e>, user: &User, guild: Option<i64>, before: Option<i32>, limit: Option<i64>,
    ) -> Result<Vec<(i32, Option<i32>, Option<Vec<u8>>)>> {
        Ok(sqlx::query_as(
            "SELECT u.listens, h.seq, h.data FROM users u LEFT JOIN LATERAL (
                 SELECT seq, data FROM history
                 WHERE user_id = u.id AND ($4::int IS NULL OR seq < $4) ORDER BY seq DESC LIMIT $5
             ) h ON true
             WHERE u.id = $1 AND u.lb_name = $2 AND ($3::bigint IS NULL OR EXISTS (
                 SELECT 1 FROM guild_members m WHERE m.guild_hash = $3 AND m.user_id = u.id
             )) ORDER BY h.seq DESC",
        ).bind(user.id).bind(&user.lb_name).bind(guild).bind(before).bind(limit).fetch_all(executor).await?)
    }

    /// Only the requested history block is decoded. The count and block share one snapshot.
    pub async fn milestone(&self, user: &User, requested: Option<i64>) -> Result<Option<(i64, i64, Option<Entry>)>> {
        let mut tx = self.0.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY").execute(&mut *tx).await?;
        let total: Option<i32> = sqlx::query_scalar("SELECT listens FROM users WHERE id = $1 AND lb_name = $2")
            .bind(user.id).bind(&user.lb_name).fetch_optional(&mut *tx).await?;
        let Some(total) = total.map(i64::from) else {
            tx.commit().await?;
            return Ok(None);
        };
        let n = requested.unwrap_or_else(|| crate::stats::last_milestone(total));
        let entry = if (1..=total).contains(&n) {
            let i = (n - 1) as usize;
            let data: Option<Vec<u8>> = sqlx::query_scalar("SELECT data FROM history WHERE user_id = $1 AND seq = $2")
                .bind(user.id).bind((i / CHUNK) as i32).fetch_optional(&mut *tx).await?;
            match data {
                Some(data) => history::decode(&data)?.get(i % CHUNK).copied(),
                None => None,
            }
        } else {
            None
        };
        tx.commit().await?;
        Ok(Some((total, n, entry)))
    }

    pub async fn top_names(&self, user: &User, kind: Kind, limit: i64) -> Result<Vec<(String, u32)>> {
        let (counters, id) = counter_table(kind);
        let (table, title, artist) = match kind {
            Kind::Artist => ("artists", "item.name", ""),
            Kind::Album => ("albums", "a.name || ' - ' || item.name", "JOIN artists a ON a.id = item.artist_id"),
            Kind::Track => ("tracks", "a.name || ' - ' || item.name", "JOIN artists a ON a.id = item.artist_id"),
        };
        let rows: Vec<(String, i32)> = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT {title}, top.plays FROM users u
             CROSS JOIN LATERAL (
                 SELECT c.{id} AS id, c.plays FROM {counters} c WHERE c.user_id = u.id
                 ORDER BY c.plays DESC, c.{id} LIMIT $3
             ) top
             JOIN {table} item ON item.id = top.id {artist}
             WHERE u.id = $1 AND u.lb_name = $2 ORDER BY top.plays DESC, top.id",
        ))).bind(user.id).bind(&user.lb_name).bind(limit).fetch_all(&self.0).await?;
        Ok(rows.into_iter().map(|(name, plays)| (name, plays as u32)).collect())
    }

    /// The artist of each track.
    pub async fn track_artists(&self, tracks: &[i32]) -> Result<HashMap<i32, i32>> {
        Ok(sqlx::query_as("SELECT id, artist_id FROM tracks WHERE id = ANY($1)").bind(tracks).fetch_all(&self.0).await?.into_iter().collect())
    }

    /// Display names: the artist, or `Artist - Name` for albums and tracks.
    pub async fn names(&self, kind: Kind, ids: &[i32]) -> Result<HashMap<i32, String>> {
        if kind == Kind::Artist {
            return Ok(sqlx::query_as("SELECT id, name FROM artists WHERE id = ANY($1)").bind(ids).fetch_all(&self.0).await?.into_iter().collect());
        }
        Ok(self.name_parts(kind, ids).await?.into_iter().map(|(id, (artist, name))| (id, format!("{artist} - {name}"))).collect())
    }

    /// (artist, name) of albums or tracks.
    pub async fn name_parts(&self, kind: Kind, ids: &[i32]) -> Result<HashMap<i32, (String, String)>> {
        let table = if kind == Kind::Album { "albums" } else { "tracks" };
        let sql = format!("SELECT t.id, a.name, t.name FROM {table} t JOIN artists a ON a.id = t.artist_id WHERE t.id = ANY($1)");
        let rows: Vec<(i32, String, String)> = sqlx::query_as(AssertSqlSafe(sql)).bind(ids).fetch_all(&self.0).await?;
        Ok(rows.into_iter().map(|(id, artist, name)| (id, (artist, name))).collect())
    }

    /// Server members' plays of the given artists, with their name and total listens: (user id, name, total, artist, plays).
    /// Limits the counters to the requested artists.
    pub async fn member_artist_plays(&self, guild: i64, artists: &[i32]) -> Result<Vec<(i32, String, i64, i32, i64)>> {
        Ok(sqlx::query_as(
            "WITH exact AS (
                 SELECT c.user_id, c.artist_id, a.base_id, c.plays::bigint,
                     EXISTS (SELECT 1 FROM artists v WHERE (v.base_id = a.base_id OR v.id = a.base_id) AND v.mbid <> a.mbid) AS ambiguous
                 FROM user_artist_identities c JOIN artists a ON a.id = c.artist_id
                 JOIN guild_members gm ON gm.user_id = c.user_id AND gm.guild_hash = $1
                 WHERE a.base_id = ANY($2) OR c.artist_id = ANY($2)
             ), counts AS (
                 SELECT c.user_id, c.artist_id, c.plays::bigint - coalesce((
                     SELECT sum(e.plays)::bigint FROM exact e WHERE e.user_id = c.user_id AND e.base_id = c.artist_id AND e.ambiguous
                 ), 0) AS plays FROM user_artists c WHERE c.artist_id = ANY($2)
                 UNION ALL
                 SELECT user_id, artist_id, plays FROM exact WHERE ambiguous AND artist_id = ANY($2)
             )
             SELECT u.id, gm.name, u.listens::bigint, c.artist_id, c.plays
             FROM counts c JOIN guild_members gm ON gm.user_id = c.user_id AND gm.guild_hash = $1
             JOIN users u ON u.id = c.user_id WHERE c.plays > 0",
        )
        .bind(self.1.id(guild)).bind(artists).fetch_all(&self.0).await?)
    }

    /// Whether the bot has this registered user in the server's member list.
    pub async fn is_member(&self, guild: i64, user_id: i32) -> Result<bool> {
        Ok(sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM guild_members WHERE guild_hash = $1 AND user_id = $2)")
            .bind(self.1.id(guild)).bind(user_id).fetch_one(&self.0).await?)
    }

    /// Only users registered with the bot are kept.
    pub async fn add_members(&self, guild: i64, members: &[(i64, String)]) -> Result<()> {
        let hashed: Vec<(i64, &str)> = members.iter().map(|(id, name)| (self.1.id(*id), name.as_str())).collect();
        self.write_members(&self.0, guild, &hashed).await
    }

    pub async fn replace_members(&self, guild: i64, members: Vec<(i64, String)>) -> Result<()> {
        let mut tx = self.0.begin().await?;
        let hashed: Vec<(i64, &str)> = members.iter().map(|(id, name)| (self.1.id(*id), name.as_str())).collect();
        let ids: Vec<i64> = hashed.iter().map(|(id, _)| *id).collect();
        sqlx::query("DELETE FROM guild_members gm WHERE gm.guild_hash = $1 AND NOT EXISTS (
                     SELECT 1 FROM users u JOIN unnest($2::bigint[]) h ON h = u.discord_hash WHERE u.id = gm.user_id)")
            .bind(self.1.id(guild)).bind(&ids).execute(&mut *tx).await?;
        self.write_members(&mut *tx, guild, &hashed).await?;
        Ok(tx.commit().await?)
    }

    async fn write_members<'e>(&self, executor: impl sqlx::PgExecutor<'e>, guild: i64, members: &[(i64, &str)]) -> Result<()> {
        let (ids, names): (Vec<i64>, Vec<&str>) = members.iter().copied().unzip();
        sqlx::query(
            "INSERT INTO guild_members (guild_hash, user_id, name)
             SELECT $1, u.id, m.n FROM unnest($2::bigint[], $3::text[]) m(d, n) JOIN users u ON u.discord_hash = m.d
             ORDER BY u.id FOR KEY SHARE OF u
             ON CONFLICT (guild_hash, user_id) DO UPDATE SET name = EXCLUDED.name WHERE guild_members.name <> EXCLUDED.name",
        )
        .bind(self.1.id(guild)).bind(&ids).bind(&names).execute(executor).await?;
        Ok(())
    }

    pub async fn remove_member(&self, guild: i64, discord_id: i64) -> Result<()> {
        sqlx::query("DELETE FROM guild_members WHERE guild_hash = $1 AND user_id = (SELECT id FROM users WHERE discord_hash = $2)")
            .bind(self.1.id(guild)).bind(self.1.id(discord_id)).execute(&self.0).await?;
        Ok(())
    }

    /// The bot was removed from a server: drop its member list and prefix.
    pub async fn forget_guild(&self, guild: i64) -> Result<()> {
        let mut tx = self.0.begin().await?;
        sqlx::query("DELETE FROM guild_members WHERE guild_hash = $1").bind(self.1.id(guild)).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM guilds WHERE guild_hash = $1").bind(self.1.id(guild)).execute(&mut *tx).await?;
        Ok(tx.commit().await?)
    }

    pub async fn prefix(&self, guild: i64) -> Result<Option<String>> {
        Ok(sqlx::query_scalar("SELECT prefix FROM guilds WHERE guild_hash = $1").bind(self.1.id(guild)).fetch_optional(&self.0).await?)
    }

    pub async fn set_prefix(&self, guild: i64, prefix: &str) -> Result<()> {
        sqlx::query("INSERT INTO guilds (guild_hash, prefix) VALUES ($1, $2) ON CONFLICT (guild_hash) DO UPDATE SET prefix = $2")
            .bind(self.1.id(guild)).bind(prefix).execute(&self.0).await?;
        Ok(())
    }
}

/// Filters `entries` against stored listens at `newest_stored`, matching recording MSIDs first then (track, album) counts.
pub(crate) fn reconcile_overlap(edge: &[Entry], newest_stored: i64, entries: Vec<Entry>) -> Vec<Entry> {
    let mut sources = HashMap::<u64, Vec<(i32, i32)>>::new();
    let mut names = HashMap::<(i32, i32, bool), usize>::new();
    for e in edge {
        if e.ts == newest_stored {
            if e.source != 0 {
                sources.entry(e.source).or_default().push((e.track, e.album));
            }
            *names.entry((e.track, e.album, e.source != 0)).or_default() += 1;
        }
    }
    let mut unmatched = Vec::new();
    for e in entries {
        if e.ts > newest_stored {
            unmatched.push(e);
        } else if e.ts == newest_stored {
            let matched = (e.source != 0).then(|| sources.get_mut(&e.source)).flatten().and_then(Vec::pop);
            if let Some((track, album)) = matched {
                // A mapping can change the names after import. Consume the stored names.
                *names.get_mut(&(track, album, true)).expect("stored source has names") -= 1;
            } else {
                unmatched.push(e);
            }
        }
    }
    unmatched.retain(|e| {
        if e.ts != newest_stored {
            return true;
        }
        for known in [false, true] {
            if known && e.source != 0 {
                break;
            }
            if let Some(count) = names.get_mut(&(e.track, e.album, known)) && *count > 0 {
                *count -= 1;
                return false;
            }
        }
        true
    });
    unmatched
}

fn counter_table(kind: Kind) -> (&'static str, &'static str) {
    match kind {
        Kind::Artist => ("user_artists", "artist_id"),
        Kind::Album => ("user_albums", "album_id"),
        Kind::Track => ("user_tracks", "track_id"),
    }
}

async fn bump(tx: &mut Tx<'_>, table: &str, col: &str, user_id: i32, counts: &HashMap<i32, i32>) -> Result<()> {
    let (ids, plays): (Vec<i32>, Vec<i32>) = counts.iter().map(|(k, v)| (*k, *v)).unzip();
    sqlx::query(AssertSqlSafe(format!(
        "INSERT INTO {table} ({col}, user_id, plays) SELECT x.i, $1, x.p FROM unnest($2::int[], $3::int[]) x(i, p)
         ON CONFLICT ({col}, user_id) DO UPDATE SET plays = {table}.plays + EXCLUDED.plays"
    )))
    .bind(user_id).bind(&ids).bind(&plays).execute(&mut **tx).await?;
    Ok(())
}

async fn clear_listening_data(tx: &mut Tx<'_>, user_id: i32) -> Result<()> {
    sqlx::query("DELETE FROM user_recording_identities WHERE user_id = $1").bind(user_id).execute(&mut **tx).await?;
    sqlx::query("DELETE FROM user_tracks WHERE user_id = $1").bind(user_id).execute(&mut **tx).await?;
    sqlx::query("DELETE FROM user_albums WHERE user_id = $1").bind(user_id).execute(&mut **tx).await?;
    sqlx::query("DELETE FROM user_artist_identities WHERE user_id = $1").bind(user_id).execute(&mut **tx).await?;
    sqlx::query("DELETE FROM user_artists WHERE user_id = $1").bind(user_id).execute(&mut **tx).await?;
    sqlx::query("DELETE FROM history WHERE user_id = $1").bind(user_id).execute(&mut **tx).await?;
    sqlx::query("UPDATE users SET listens = 0, last_ts = 0, obscurity = NULL, export_boundary_verified = false WHERE id = $1").bind(user_id).execute(&mut **tx).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lb::{Listen, TrackMetadata};

    fn listen(ts: i64, artist: &str, track: &str, album: Option<&str>) -> Listen {
        Listen {
            listened_at: ts as f64,
            recording_msid: None,
            track_metadata: TrackMetadata {
                artist_name: artist.into(),
                track_name: track.into(),
                release_name: album.map(Into::into),
                ..Default::default()
            },
        }
    }

    #[tokio::test]
    async fn history_grouping_preserves_exact_metadata_when_base_mapping_is_missing() -> Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let db = connect(&url, Arc::new(crate::crypto::test_crypto())).await?;
        let id = db.upsert_user(9011, "exact-metadata-regression", "token").await?;
        let recording = "5da64f24-f9a1-4800-aaee-000000000111";
        let artist = "5da64f24-f9a1-4800-aaee-000000000110";
        let entry = db.intern(&[Listen { listened_at: 100.0, recording_msid: None,
            track_metadata: TrackMetadata { artist_name: "Exact Metadata Artist".into(),
                track_name: "Mapped recording".into(), recording_mbid: Some(recording.into()),
                artist_mbid: Some(artist.into()), length_ms: Some(600_000), ..Default::default() } }]).await?[0];
        let legacy = Entry { ts: 101, artist: 0, recording: 0, ..entry };
        db.store(id, vec![entry, legacy], true).await?;
        // intern tolerates a failed base mapping write before creating the exact identity rows.
        sqlx::query("UPDATE tracks SET mbid = NULL, length_ms = NULL WHERE id = $1").bind(entry.track).execute(&db.0).await?;
        let named_artist = db.find(Kind::Artist, "Exact Metadata Artist", None).await?.unwrap().0;
        sqlx::query("UPDATE artists SET mbid = NULL WHERE id = $1").bind(named_artist).execute(&db.0).await?;
        let bot = crate::meta::tests::bot(db.clone(), crate::lb::Lb::new(String::new()));
        let h = bot.load(&db.user(id).await?).await?.unwrap();
        assert_eq!(h.entries, [entry, legacy]);
        assert_eq!(crate::stats::top(&h.entries, h.key(Kind::Track)), [(entry.track, 2)]);
        assert_eq!(crate::stats::top(&h.entries, h.key(Kind::Artist)), [(named_artist, 2)]);
        let facts = db.track_facts(&[entry.recording, entry.track]).await?;
        assert_eq!(facts[&h.entries[0].recording_key()].mbid.as_deref(), Some(recording));
        assert_eq!(crate::stats::average_length(&h.entries, |track| facts.get(&track).and_then(|f| f.length_ms).map(i64::from)), Some((600_000.0, 0.5)));
        db.delete_user(id).await?;
        Ok(())
    }

    #[tokio::test]
    async fn recent_history_keeps_order_total_and_membership_across_chunks() -> Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let db = connect(&url, Arc::new(crate::crypto::test_crypto())).await?;
        let id = db.upsert_user(351, "history-window", "token").await?;
        let first = db.intern(&[listen(100, "History Window", "Track", None)]).await?[0];
        let length = CHUNK * 6 + 1;
        let entries: Vec<_> = (0..length).map(|i| Entry { ts: first.ts + i as i64, ..first }).collect();
        db.store(id, entries.clone(), true).await?;
        let user = db.user(id).await?;
        db.add_members(352, &[(351, "History Window".into())]).await?;
        let start = CHUNK + 10;
        let cut = entries[start].ts;
        assert_eq!(db.history_since(&user, Some(352), cut).await?, Some((entries[start..].to_vec(), length as i32)));
        assert_eq!(db.history_since(&user, None, first.ts + length as i64).await?, Some((Vec::new(), length as i32)));
        let boundary = (CHUNK + 1) as i64;
        assert_eq!(db.milestone(&user, Some(boundary)).await?, Some((length as i64, boundary, Some(entries[CHUNK]))));
        assert_eq!(db.milestone(&user, Some(0)).await?, Some((length as i64, 0, None)));
        let default = crate::stats::last_milestone(length as i64);
        assert_eq!(db.milestone(&user, None).await?, Some((length as i64, default, Some(entries[default as usize - 1]))));
        db.remove_member(352, 351).await?;
        assert!(db.history_since(&user, Some(352), cut).await?.is_none());
        db.delete_user(id).await?;
        Ok(())
    }

    /// Needs a real Postgres: skipped when `TEST_DATABASE_URL` is not set.
    #[tokio::test]
    async fn store_who_knows_and_clear() -> Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let db = connect(&url, Arc::new(crate::crypto::test_crypto())).await?;
        let a = db.upsert_user(1, "alice", "token-a").await?;
        let b = db.upsert_user(2, "bob", "token-b").await?;
        assert_eq!(db.token(&db.user(a).await?)?.as_deref(), Some("token-a"));
        let raw: i64 = sqlx::query_scalar("SELECT count(*) FROM users WHERE discord_hash IN (1, 2)").fetch_one(&db.0).await?;
        assert_eq!(raw, 0, "raw discord ids must not be stored");
        db.add_members(10, &[(1, "Alice".into()), (2, "Bob".into())]).await?;

        let first = vec![listen(100, "Radiohead", "Creep", Some("Pablo Honey")), listen(200, "radiohead", "creep", None)];
        db.store(a, db.intern(&first).await?, true).await?;
        db.store(a, db.intern(&[listen(300, "Radiohead", "Airbag", Some("OK Computer"))]).await?, false).await?;
        // A repeated timestamp is not counted.
        db.store(a, db.intern(&[listen(300, "Radiohead", "Airbag", Some("OK Computer"))]).await?, false).await?;
        db.store(b, db.intern(&[listen(150, "Radiohead", "Creep", None)]).await?, true).await?;

        let (artist, _) = db.find(Kind::Artist, "RADIOHEAD", None).await?.unwrap();
        let rows = db.who_knows(Kind::Artist, artist, Some(10)).await?;
        assert_eq!(rows.iter().map(|r| (r.name.as_str(), r.plays)).collect::<Vec<_>>(), [("Alice", 3), ("Bob", 1)]);
        assert_eq!((rows[0].listeners, rows[0].total), (2, 4));
        let (track, _) = db.find(Kind::Track, "radiohead", Some("CREEP")).await?.unwrap();
        assert_eq!(db.plays(Kind::Track, track, a, false).await?, 2);
        // History commands read the blobs back and name what they count.
        assert_eq!(db.history(&db.user(a).await?, None).await?.unwrap().iter().map(|e| e.ts).collect::<Vec<_>>(), [100, 200, 300]);
        assert_eq!(db.track_artists(&[track]).await?[&track], artist);
        assert!(db.names(Kind::Track, &[track]).await?[&track].eq_ignore_ascii_case("Radiohead - Creep"));
        assert!(db.names(Kind::Artist, &[artist]).await?[&artist].eq_ignore_ascii_case("Radiohead"));
        let user = db.user(a).await?;
        let artist_suggestions = db.top_names(&user, Kind::Artist, 1).await?;
        assert_eq!(artist_suggestions[0].1, 3);
        assert!(artist_suggestions[0].0.eq_ignore_ascii_case("Radiohead"));
        let track_suggestions = db.top_names(&user, Kind::Track, 1).await?;
        assert_eq!(track_suggestions[0].1, 2);
        assert!(track_suggestions[0].0.eq_ignore_ascii_case("Radiohead - Creep"));
        let album_suggestions = db.top_names(&user, Kind::Album, 5).await?;
        assert_eq!(album_suggestions.iter().map(|(_, plays)| *plays).collect::<Vec<_>>(), [1, 1]);
        assert!(album_suggestions.iter().any(|(name, _)| name.eq_ignore_ascii_case("Radiohead - Pablo Honey")));
        let mut plays = db.member_artist_plays(10, &[artist]).await?;
        plays.sort_by(|a, b| a.1.cmp(&b.1));
        assert_eq!(plays, [(a, "Alice".into(), 3, artist, 3), (b, "Bob".into(), 1, artist, 1)]);
        assert!(db.is_member(10, b).await? && !db.is_member(11, b).await?);
        // A hand-typed query is cleaned the same way as stored listens.
        assert_eq!(db.find(Kind::Track, "Radiohead feat. X", Some("Creep (Remastered)")).await?.map(|r| r.0), Some(track));
        assert_eq!(db.user(a).await?.last_ts, 300);
        assert_eq!(db.user(a).await?.listens, 3, "duplicate timestamp must not be counted");
        db.finish_index(a).await?;
        assert!(db.user(a).await?.indexed);
        assert_eq!(db.user(a).await?.lb_token, None, "the token is deleted once the first index is done");
        // Only users who listened in the last 30 days get the background refresh.
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs() as i64;
        sqlx::query("UPDATE users SET indexed = true WHERE id = $1").bind(b).execute(&db.0).await?;
        db.store(b, db.intern(&[listen(now, "Radiohead", "Creep", None)]).await?, false).await?;
        let active: Vec<i32> = db.active_users().await?.iter().map(|u| u.id).collect();
        assert!(active.contains(&b) && !active.contains(&a), "{active:?}");

        // Clearing an account must not depend on being able to decode its history.
        sqlx::query("UPDATE history SET data = $2 WHERE user_id = $1")
            .bind(a).bind(&b"corrupt history"[..]).execute(&db.0).await?;
        db.delete_user(a).await?;
        let rows = db.who_knows(Kind::Artist, artist, None).await?;
        assert_eq!(rows.iter().map(|r| r.plays).collect::<Vec<_>>(), [2], "only bob is left, with his two listens");
        let left: i64 = sqlx::query_scalar("SELECT count(*) FROM user_tracks WHERE user_id = $1").bind(a).fetch_one(&db.0).await?;
        assert_eq!(left, 0);
        let albums_left: i64 = sqlx::query_scalar("SELECT count(*) FROM user_albums WHERE user_id = $1").bind(a).fetch_one(&db.0).await?;
        assert_eq!(albums_left, 0);
        db.delete_user(b).await?;
        Ok(())
    }

    #[tokio::test]
    async fn membership_write_finishes_during_an_import() -> Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let db = connect(&url, Arc::new(crate::crypto::test_crypto())).await?;
        let discord_id = 108;
        let id = db.upsert_user(discord_id, "membership-import-test", "token").await?;
        let import = db.begin_import(id).await?;
        let result = tokio::time::timeout(std::time::Duration::from_secs(2),
            db.add_members(108, &[(discord_id, "Display name".into())]),
        ).await;
        import.rollback().await?;
        let is_member = db.is_member(108, id).await?;
        db.delete_user(id).await?;
        result??;
        assert!(is_member);
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_membership_write_cannot_survive_account_deletion() -> Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let db = connect(&url, Arc::new(crate::crypto::test_crypto())).await?;
        let discord_id = 106;
        let id = db.upsert_user(discord_id, "membership-delete-test", "token").await?;
        let members = [(discord_id, "Display name".into())];
        db.add_members(106, &members).await?;

        let mut deletion = db.0.begin().await?;
        sqlx::query("DELETE FROM users WHERE id = $1").bind(id).execute(&mut *deletion).await?;
        let write = db.add_members(107, &members);
        tokio::pin!(write);
        // A different guild has no row to contend on. The writer must wait for the parent user.
        tokio::select! {
            result = &mut write => panic!("membership write finished before deletion committed: {result:?}"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
        }
        deletion.commit().await?;
        tokio::time::timeout(std::time::Duration::from_secs(5), write).await??;

        let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM guild_members WHERE user_id = $1")
            .bind(id).fetch_one(&db.0).await?;
        assert_eq!(remaining, 0);
        Ok(())
    }

    #[tokio::test]
    async fn reindex_accounts_and_private_rows() -> Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let db = connect(&url, Arc::new(crate::crypto::test_crypto())).await?;
        let discord_id = 101;
        let id = db.upsert_user(discord_id, "first", "token").await?;
        let history = db.intern(&[listen(200, "Audit Artist", "Song", None)]).await?;
        let track = history[0].track;
        db.store(id, history.clone(), true).await?;
        db.finish_index(id).await?;
        let first = db.user(id).await?;

        db.toggle_private(id).await?;
        assert_eq!(db.plays(Kind::Track, track, id, true).await?, 0);
        assert_eq!(db.plays(Kind::Track, track, id, false).await?, 1);
        db.add_members(110, &[(discord_id, "Old name".into())]).await?;
        assert_eq!(db.history(&first, Some(110)).await?, Some(history.clone()));
        db.replace_members(110, Vec::new()).await?;
        assert!(db.history(&first, Some(110)).await?.is_none());
        assert!(!db.is_member(110, id).await?);
        db.set_prefix(110, "!").await?;
        db.add_members(110, &[(discord_id, "Previous installation".into())]).await?;
        db.forget_guild(110).await?;
        assert!(db.prefix(110).await?.is_none());
        assert!(!db.is_member(110, id).await?);

        db.store(id, vec![Entry { ts: 100, ..history[0] }], true).await?;
        assert_eq!(db.user(id).await?.last_ts, 100);
        db.store(id, Vec::new(), true).await?;
        assert_eq!(db.user(id).await?.last_ts, 0);
        assert!(db.history(&first, None).await?.unwrap().is_empty());
        assert_eq!(db.upsert_user(discord_id, "second", "token").await?, id);
        assert!(!db.user(id).await?.indexed);
        db.finish_index(id).await?;
        db.store(id, history.clone(), false).await?;
        assert!(db.history(&first, None).await?.is_none());
        assert_eq!(db.history(&db.user(id).await?, None).await?, Some(history.clone()));
        assert!(db.indexed_account(&first).await?.is_none());
        db.delete_user(id).await?;
        assert!(db.store(id, history, false).await.is_err());
        assert!(db.history(&first, None).await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn incomplete_recording_facts_retry_without_losing_known_fields() -> Result<()> {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let db = connect(&url, Arc::new(crate::crypto::test_crypto())).await?;
        let entries = db.intern(&[listen(1, "Metadata Retry Audit", "Missing date", None),
            listen(1, "Metadata Retry Audit", "Missing duration", None)]).await?;
        let ids: Vec<_> = entries.iter().map(|e| e.track).collect();
        db.set_track_mbids(&ids, &["5da64f24-f9a1-4800-aaee-000000000001", "5da64f24-f9a1-4800-aaee-000000000002"]).await?;
        use crate::lb::RecordingFacts;
        db.set_track_facts(&ids, &[RecordingFacts { length_ms: 200_000, released: 0 },
            RecordingFacts { length_ms: 0, released: 19_940_822 }]).await?;
        assert!(db.due_track_facts(&ids).await?.is_empty());
        sqlx::query("UPDATE tracks SET facts_retry_after = now() - interval '1 second' WHERE id = ANY($1)")
            .bind(&ids).execute(&db.0).await?;
        assert_eq!(db.due_track_facts(&ids).await?.len(), 2);
        const RESPONSE: &str = r#"{
            "5da64f24-f9a1-4800-aaee-000000000001": {"recording": {"first_release_date": "1994-08-22"}},
            "5da64f24-f9a1-4800-aaee-000000000002": {"recording": {"length": 200000}}
        }"#;
        let (addr, server) = crate::lb::tests::fake_lb(&[(200, 10, RESPONSE)]).await;
        let bot = crate::meta::tests::bot(db.clone(), crate::lb::Lb::with_base(&format!("http://{addr}"), String::new()));
        let facts = bot.track_facts(&ids, crate::meta::TrackField::RecordingDetails).await?;
        for facts in facts.values() {
            assert_eq!((facts.length_ms, facts.released), (Some(200_000), Some(19_940_822)));
        }
        assert!(db.due_track_facts(&ids).await?.is_empty());
        assert_eq!(server.await?.len(), 1);
        // Return the reusable dictionary fixtures to an unqueried state for another run.
        sqlx::query("UPDATE tracks SET length_ms = NULL, released = NULL, facts_retry_after = NULL WHERE id = ANY($1)")
            .bind(&ids).execute(&db.0).await?;
        Ok(())
    }

    /// Ids and lengths that come with listens are kept; lookups and facts fill in the rest. Needs Postgres.
    #[tokio::test]
    async fn name_counters_and_exact_identities_survive_the_same_second() -> Result<()> {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let db = connect(&url, Arc::new(crate::crypto::test_crypto())).await?;
        let id = db.upsert_user(402, "exact-identities", "token").await?;
        db.add_members(402, &[(402, "Exact".into())]).await?;
        let mapped = |n: u32| Listen {
            listened_at: 100.0 + f64::from(n) / 10.0,
            recording_msid: Some(format!("source-{n}")),
            track_metadata: crate::lb::TrackMetadata {
                artist_name: "Exact Namesakes".into(),
                track_name: "Same title".into(),
                artist_mbid: Some(format!("35a89430-bac3-4172-9c87-{n:012x}")),
                recording_mbid: Some(format!("3cc2a71a-9376-4c4e-8563-{n:012x}")),
                ..Default::default()
            },
        };
        let entries = db.intern(&[mapped(1), mapped(2)]).await?;
        assert_eq!(entries[0].track, entries[1].track);
        assert_ne!(entries[0].recording_key(), entries[1].recording_key());
        assert_ne!(entries[0].artist, entries[1].artist);
        db.store(id, vec![entries[0]], true).await?;
        assert_eq!(db.append_listens(id, entries.clone()).await?, 1);
        assert_eq!(db.append_listens(id, entries.clone()).await?, 0);
        let user = db.user(id).await?;
        assert_eq!(db.history(&user, None).await?.unwrap(), entries);
        assert_eq!(db.plays(Kind::Track, entries[0].track, id, false).await?, 2);
        assert!(db.track_facts(&[entries[0].track]).await?[&entries[0].track].mbid.is_none());
        assert_eq!(db.server_artist_counts(402).await?, [(entries[0].artist.min(entries[1].artist), 1), (entries[0].artist.max(entries[1].artist), 1)]);
        let bot = crate::meta::tests::bot(db.clone(), crate::lb::Lb::new(String::new()));
        let h = bot.load(&user).await?.unwrap();
        for kind in [Kind::Artist, Kind::Track] {
            assert_eq!(crate::stats::top(&h.entries, h.key(kind)).len(), 2);
            assert_eq!(crate::stats::streak(&h.entries, h.key(kind)).unwrap().1, 1);
        }
        for entry in &entries {
            for (kind, exact) in [(Kind::Artist, entry.artist), (Kind::Track, entry.recording)] {
                assert_eq!(db.plays(kind, exact, id, false).await?, 1);
                let rows = db.who_knows(kind, exact, Some(402)).await?;
                assert_eq!((rows[0].plays, rows[0].total), (1, 1));
            }
        }
        let mapping = serde_json::json!({"recording_mbid": mapped(2).track_metadata.recording_mbid,
            "artist_mbids": [mapped(2).track_metadata.artist_mbid]});
        assert!(matches!(db.find_mapped(Kind::Track, "Exact Namesakes", Some("Same title"), &mapping).await?, IdentityMatch::Found(id, _) if id == entries[1].recording));
        assert!(matches!(db.find_mapped(Kind::Artist, "Exact Namesakes", None, &mapping).await?, IdentityMatch::Found(id, _) if id == entries[1].artist));
        assert_eq!(db.find_mapped(Kind::Artist, "Exact Namesakes", None, &serde_json::Value::Null).await?, IdentityMatch::Unresolved);
        assert!(bot.subject(&user, Kind::Artist, Some("Exact Namesakes".into())).await?.is_err());
        let artists = [entries[0].artist, entries[1].artist];
        assert_eq!(db.member_artist_plays(402, &artists).await?.len(), 2);
        // Unmapped legacy listens remain separate when the name is ambiguous.
        db.append_listens(id, vec![Entry { ts: 101, artist: 0, recording: 0, ..entries[0] }]).await?;
        let h = bot.load(&db.user(id).await?).await?.unwrap();
        assert_eq!(crate::stats::top(&h.entries, h.key(Kind::Artist)).len(), 3);
        let base_artist = db.find(Kind::Artist, "Exact Namesakes", None).await?.unwrap().0;
        assert_eq!(db.member_artist_plays(402, &[base_artist]).await?[0].4, 1);
        db.delete_user(id).await?;
        Ok(())
    }

    #[tokio::test]
    async fn artist_rankings_merge_legacy_and_exact_rows_before_limiting() -> Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let db = connect(&url, Arc::new(crate::crypto::test_crypto())).await?;
        let id = db.upsert_user(405, "merged-ranking", "token").await?;
        db.add_members(405, &[(405, "Merged".into())]).await?;
        let branded = format!("Merged Artist {}", std::process::id());
        let other = format!("Other Artist {}", std::process::id());
        let mut first = listen(100, &branded, "Song", None);
        first.track_metadata.artist_mbid = Some("bafcac03-4635-4b1c-86ef-9842b41dbf7d".into());
        first.track_metadata.recording_mbid = Some("5da64f24-f9a1-4800-aaee-000000000004".into());
        let mut second = listen(100, &other, "Other", None);
        second.track_metadata.artist_mbid = Some("2758e04b-16f9-491e-b653-2ac5aa1ceb8c".into());
        let exact = db.intern(&[first, second]).await?;
        let old = Entry { artist: 0, recording: 0, ..exact[0] };
        let entries = [vec![old; 30], vec![exact[0]; 20], vec![exact[1]; 40]].concat();
        db.store(id, entries, true).await?;
        let named = db.find(Kind::Artist, &branded, None).await?.unwrap().0;
        assert_eq!(db.server_artist_counts(405).await?.first(), Some(&(named, 50)));
        let bot = crate::meta::tests::bot(db.clone(), crate::lb::Lb::new(String::new()));
        assert_eq!(bot.ranked_artists(vec![(exact[1].artist, 40), (named, 30), (exact[0].artist, 20)], 1).await?.0, [(named, 50)]);
        let h = bot.load(&db.user(id).await?).await?.unwrap();
        assert_eq!(crate::stats::top(&h.entries, h.key(Kind::Artist))[0], (named, 50));
        assert_eq!(crate::stats::top(&h.entries, h.key(Kind::Track))[0], (exact[0].track, 50));
        db.delete_user(id).await?;
        Ok(())
    }

    #[tokio::test]
    async fn server_ranking_resolves_aliases_before_selecting_the_winner() -> Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let db = connect(&url, Arc::new(crate::crypto::test_crypto())).await?;
        let id = db.upsert_user(406, "ranking-alias", "token").await?;
        db.add_members(406, &[(406, "Alias".into())]).await?;
        let alias = format!("Artist Alias {}", std::process::id());
        let mbid = "bafcac03-4635-4b1c-86ef-9842b41dbf7d";
        let mut artist = listen(100, "Ranked Artist", "Song", None);
        artist.track_metadata.artist_mbid = Some(mbid.into());
        let mut other = listen(100, "Ranked Other", "Other", None);
        other.track_metadata.artist_mbid = Some("2758e04b-16f9-491e-b653-2ac5aa1ceb8c".into());
        let entries = db.intern(&[artist, other, listen(100, &alias, "Another Song", None)]).await?;
        db.store(id, [vec![entries[0]; 30], vec![entries[1]; 40], vec![entries[2]; 20]].concat(), true).await?;
        let candidates = db.server_artist_counts(406).await?;
        assert_eq!(candidates[0], (entries[1].artist, 40));
        let response: &'static str = format!(r#"[{{"index":0,"artist_credit_name":"{alias}","artist_mbids":["{mbid}"],"recording_mbid":"d08a3fd4-93c4-49fc-b3ac-827c543124c0"}}]"#).leak();
        let (addr, server) = crate::lb::tests::fake_lb(Box::leak(Box::new([(200, 20, response)]))).await;
        let lb = crate::lb::Lb::with_base(&format!("http://{addr}"), String::new());
        let bot = crate::meta::tests::bot(db.clone(), lb);
        let (ranked, mbids) = bot.ranked_artists(candidates, 1).await?;
        assert_eq!(ranked, [(entries[0].artist, 50)]);
        assert_eq!(mbids[&ranked[0].0], mbid);
        assert_eq!(server.await?.len(), 1);
        db.delete_user(id).await?;
        Ok(())
    }

    #[tokio::test]
    async fn mapping_facts_and_settings() -> Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let db = connect(&url, Arc::new(crate::crypto::test_crypto())).await?;
        // Names are new on every run: the name tables are shared and keep what earlier runs found.
        let tag = std::process::id();
        let (mapped_artist, other_artist) = (format!("Mapped {tag}"), format!("Unmapped {tag}"));
        let u = db.upsert_user(201, "carol", "token-c").await?;
        db.add_members(210, &[(201, "Carol".into())]).await?;
        let (artist_mbid, recording_mbid) = ("8f6bd1e4-fbe1-4f50-aa9b-94c450ec0f11", "e97f805a-ab48-4c52-855e-07049142113d");
        let mut mapped = listen(100, &mapped_artist, "Song", None);
        mapped.track_metadata.artist_mbid = Some(artist_mbid.into());
        mapped.track_metadata.recording_mbid = Some(recording_mbid.into());
        let mut timed = listen(200, &other_artist, "Tune", None);
        timed.track_metadata.length_ms = Some(180_000);
        let listens = [mapped, timed, listen(300, &other_artist, "Tune", None), listen(400, &other_artist, "Other", None)];
        db.store(u, db.intern(&listens).await?, true).await?;

        let (a, _) = db.find(Kind::Artist, &mapped_artist, None).await?.unwrap();
        let (o, _) = db.find(Kind::Artist, &other_artist, None).await?.unwrap();
        let (song, _) = db.find(Kind::Track, &mapped_artist, Some("Song")).await?.unwrap();
        let (tune, _) = db.find(Kind::Track, &other_artist, Some("Tune")).await?.unwrap();
        let (lone, _) = db.find(Kind::Track, &other_artist, Some("Other")).await?.unwrap();
        assert_eq!(db.artist_mbids(&[a, o]).await?, HashMap::from([(a, artist_mbid.to_owned())]));
        let facts = db.track_facts(&[song, tune, lone]).await?;
        assert_eq!(facts[&song], TrackFacts { mbid: Some(recording_mbid.into()), length_ms: None, released: None });
        assert_eq!(facts[&tune], TrackFacts { mbid: None, length_ms: Some(180_000), released: None });

        // A lookup that finds nothing marks the track as looked up; one that finds an id leaves its facts to fetch.
        let found = "13dd61c7-0000-4000-8000-000000000001";
        db.retry_track_lookups_later(&[tune]).await?;
        db.set_track_mbids(&[lone], &[found]).await?;
        db.set_track_facts(&[song], &[crate::lb::RecordingFacts { length_ms: 200_000, released: 19_940_822 }]).await?;
        // A late answer for the same track doesn't replace what is known.
        db.set_track_facts(&[song], &[crate::lb::RecordingFacts::default()]).await?;
        let facts = db.track_facts(&[song, tune, lone]).await?;
        assert_eq!(facts[&song], TrackFacts { mbid: Some(recording_mbid.into()), length_ms: Some(200_000), released: Some(19_940_822) });
        assert_eq!(facts[&tune], TrackFacts { mbid: None, length_ms: Some(180_000), released: Some(0) });
        assert_eq!(facts[&lone], TrackFacts { mbid: Some(found.into()), length_ms: None, released: None });

        assert_eq!(db.artist_lookup_tracks(&[o]).await?[&o], tune, "two plays beat one");
        let exact = db.history(&db.user(u).await?, None).await?.unwrap()[0].artist;
        assert_ne!(a, exact);
        assert_eq!(db.server_artist_counts(210).await?, [(o, 3), (exact, 1)]);
        db.set_tz(u, Some("Europe/Istanbul")).await?;
        assert_eq!(db.user(u).await?.tz.as_deref(), Some("Europe/Istanbul"));
        db.set_obscurity(u, "carol", 63).await?;
        db.set_obscurity(u, "carols-old-account", 5).await?;
        assert_eq!(db.member_obscurity(210).await?, [(u, "Carol".to_owned(), 63)]);
        db.delete_user(u).await?;
        Ok(())
    }

    /// Rows written before migration 0003 (raw ids, old token format) are converted at startup and still work.
    /// Uses its own database, because the conversion rewrites every row.
    #[tokio::test]
    async fn old_rows_get_hashed_ids_and_new_tokens() -> Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let name = format!("lbbot_migration_test_{}", std::process::id());
        let admin = PgPoolOptions::new().max_connections(1).connect(&url).await?;
        sqlx::query(AssertSqlSafe(format!("DROP DATABASE IF EXISTS {name}"))).execute(&admin).await?;
        sqlx::query(AssertSqlSafe(format!("CREATE DATABASE {name}"))).execute(&admin).await?;
        let (base, _) = url.rsplit_once('/').expect("database url has a path");
        let db = connect(&format!("{base}/{name}"), Arc::new(crate::crypto::test_crypto())).await?;

        let (discord, guild) = (555_000_000_000_000_001i64, 555_000_000_000_000_002i64);
        let id: i32 = sqlx::query_scalar("INSERT INTO users (discord_hash, lb_name, lb_token) VALUES ($1, 'old', $2) RETURNING id")
            .bind(discord).bind(db.1.encrypt_legacy("old-token")).fetch_one(&db.0).await?;
        sqlx::query("INSERT INTO guild_members VALUES ($1, $2, 'Old')").bind(guild).bind(id).execute(&db.0).await?;
        sqlx::query("INSERT INTO guilds VALUES ($1, '!')").bind(guild).execute(&db.0).await?;
        let mut mapped = listen(100, "Migration Artist", "Existing recording", None);
        mapped.track_metadata.recording_mbid = Some("5da64f24-f9a1-4800-aaee-000000000003".into());
        let entry = db.intern(&[mapped]).await?[0];
        db.store(id, vec![entry], true).await?;
        // Simulate extended history written before recording counters existed.
        sqlx::query("DELETE FROM user_recording_identities").execute(&db.0).await?;
        sqlx::query("DELETE FROM app_state").execute(&db.0).await?;

        db.migrate_hashed_ids().await?;
        db.backfill_recording_counts().await?;
        db.migrate_hashed_ids().await?;
        db.backfill_recording_counts().await?; // a second start must not duplicate counts or hash ids again
        assert_eq!(db.plays(Kind::Track, entry.recording, id, false).await?, 1);
        let other = Db(
            db.0.clone(),
            Arc::new(crate::crypto::Crypto::from_base64("HxwdHh8AAQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRo=")?),
            Arc::default(),
        );
        assert!(other.migrate_hashed_ids().await.is_err(), "a different TOKEN_KEY must be refused");
        let user = db.user_by_discord(discord).await?.expect("user found by its raw discord id");
        assert_eq!((user.id, user.discord_hash), (id, db.1.id(discord)));
        assert_eq!(db.token(&user)?.as_deref(), Some("old-token"));
        assert_eq!(db.prefix(guild).await?.as_deref(), Some("!"));
        let members: i64 = sqlx::query_scalar("SELECT count(*) FROM guild_members WHERE guild_hash = $1").bind(db.1.id(guild)).fetch_one(&db.0).await?;
        assert_eq!(members, 1);

        db.0.close().await;
        sqlx::query(AssertSqlSafe(format!("DROP DATABASE {name}"))).execute(&admin).await?;
        Ok(())
    }

    #[tokio::test]
    async fn single_exact_track_identity_does_not_conflict_with_null_base_and_is_excluded_from_artist_lookup() -> Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let db = connect(&url, Arc::new(crate::crypto::test_crypto())).await?;
        let u = db.upsert_user(212, "single-identity", "token").await?;
        assert!(db.is_registered(212));

        let uniq = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let artist = format!("Identity Conflict Artist {uniq}");
        let unmapped = listen(100, &artist, "Exact First", None);
        let entries = db.intern(&[unmapped]).await?;
        let track = entries[0].track;
        db.store(u, entries, true).await?;

        let exact_mbid = "7a3c9e00-0000-4000-8000-000000000001";
        // intern_identities + save_mapping would set base mbid via save_mapping; simulate a base row whose
        // mbid stays NULL while a single exact identity row exists for the base track.
        db.intern_identities("tracks", std::iter::once((track, exact_mbid))).await?;
        let facts = db.track_facts(&[track]).await?;
        assert_eq!(facts[&track], TrackFacts { mbid: None, length_ms: None, released: None });

        let (artist_id, _) = db.find(Kind::Artist, &artist, None).await?.unwrap();
        let identity_id: i32 = sqlx::query_scalar("SELECT id FROM tracks WHERE base_id = $1").bind(track).fetch_one(&db.0).await?;
        assert_ne!(identity_id, track);
        // If only identity rows appear with no eligible base track, artist_lookup_tracks must not return an identity row.
        sqlx::query("UPDATE tracks SET name = '   ' WHERE id = $1").bind(track).execute(&db.0).await?;
        assert!(db.artist_lookup_tracks(&[artist_id]).await?.is_empty());

        db.delete_user(u).await?;
        assert!(!db.is_registered(212));
        Ok(())
    }

    #[tokio::test]
    async fn cross_chunk_same_second_overlap_reconciles() -> Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let db = connect(&url, Arc::new(crate::crypto::test_crypto())).await?;
        let u = db.upsert_user(213, "chunk-edge", "token").await?;
        // Store CHUNK + 2 listens all at ts=500 so seq 0 and seq 1 both hold ts=500.
        let mut batch = vec![listen(500, "Edge Artist", "Edge Track", None); CHUNK + 2];
        for (i, l) in batch.iter_mut().enumerate() {
            l.recording_msid = Some(format!("msid-{i}"));
        }
        let entries = db.intern(&batch).await?;
        db.store(u, entries, true).await?;

        // Appending the trailing listen again (same second and msid) must deduplicate across chunks.
        let overlap = db.intern(&[batch.last().unwrap().clone()]).await?;
        assert_eq!(db.append_listens(u, overlap).await?, 0);
        assert_eq!(db.user(u).await?.listens, CHUNK as i32 + 2);
        db.delete_user(u).await?;
        Ok(())
    }
}
