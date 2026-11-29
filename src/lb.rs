//! ListenBrainz API client. Pace requests at one per second and respect server quota headers.

use std::{
    collections::HashMap,
    sync::{Mutex as SyncMutex, atomic::{AtomicUsize, Ordering}},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use reqwest::{Method, RequestBuilder, Response, StatusCode, Url};
use serde::Deserialize;
use serde_json::Value;
use tokio::{io::AsyncWriteExt, sync::{Mutex, Notify}, time::Instant};

const API: &str = "https://api.listenbrainz.org";
pub const PAGE: usize = 1000;

#[derive(Debug)]
pub(crate) enum ImageFetchError {
    Missing(reqwest::Error),
    Unavailable(anyhow::Error),
    Invalid(anyhow::Error),
}

impl From<reqwest::Error> for ImageFetchError {
    fn from(error: reqwest::Error) -> Self {
        if matches!(error.status().map(|status| status.as_u16()), Some(404 | 410)) {
            Self::Missing(error)
        } else {
            Self::Unavailable(error.into())
        }
    }
}

impl std::fmt::Display for ImageFetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing(error) => error.fmt(f),
            Self::Unavailable(error) | Self::Invalid(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for ImageFetchError {}

#[derive(Debug)]
pub(crate) struct RetryableDownload;

impl std::fmt::Display for RetryableDownload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("temporary export download failure")
    }
}

impl std::error::Error for RetryableDownload {}

pub struct Lb {
    http: reqwest::Client,
    base: Url,
    /// Requests left in the current window, and when the window ends.
    gate: SyncMutex<Quota>,
    quota_changed: Notify,
    request_interval: Duration,
    commands_waiting: AtomicUsize,
    /// The operator's own LB token (`LB_TOKEN`), for metadata endpoints that require one. Users' tokens
    /// are only used for their own export.
    service_token: String,
    /// MusicBrainz asks for 1 request/s per IP: the earliest time for the next request.
    mb_next: Mutex<Instant>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Listen {
    #[serde(default)]
    pub listened_at: f64,
    #[serde(default)]
    pub recording_msid: Option<String>,
    pub track_metadata: TrackMetadata,
}

/// Canonical names, so the same song gets the same key for every user (see `From<RawMetadata>`): the main
/// artist only, the MusicBrainz track title, no feat./remaster/deluxe suffixes. Raw names are not stored.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(from = "RawMetadata")]
pub struct TrackMetadata {
    pub artist_name: String,
    pub track_name: String,
    pub release_name: Option<String>,
    /// MusicBrainz ids from the server-resolved mapping.
    pub artist_mbid: Option<String>,
    pub recording_mbid: Option<String>,
    /// Track length the player sent.
    pub length_ms: Option<i32>,
}

#[derive(Deserialize)]
struct RawMetadata {
    #[serde(deserialize_with = "clamped")]
    artist_name: String,
    #[serde(deserialize_with = "clamped")]
    track_name: String,
    #[serde(default, deserialize_with = "clamped_opt")]
    release_name: Option<String>,
    /// LB's mapping and the client's free-form field: their shape isn't guaranteed, so they are read as `Value`.
    #[serde(default)]
    mbid_mapping: Value,
    #[serde(default)]
    additional_info: Value,
}

impl From<RawMetadata> for TrackMetadata {
    fn from(r: RawMetadata) -> Self {
        let named = |v: &Value| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(|s| clamp(s.to_owned()));
        // Priority: the first credit in LB's mapping, then the client's artist list, then the raw credit before "feat.".
        let artist = named(&r.mbid_mapping["artists"][0]["artist_credit_name"])
            .or_else(|| named(&r.additional_info["artist_names"][0]))
            .unwrap_or_else(|| r.artist_name.clone());
        let mapped_track = named(&r.mbid_mapping["recording_name"]);
        let artist_mbid = named(&r.mbid_mapping["artists"][0]["artist_credit_name"]).and_then(|_| uuid(&r.mbid_mapping["artists"][0]["artist_mbid"]));
        let recording_mbid = uuid(&r.mbid_mapping["recording_mbid"]);
        let track = mapped_track.unwrap_or(r.track_name);
        // Players send `duration_ms`, or `duration` in seconds.
        let info = &r.additional_info;
        let ms = info["duration_ms"].as_f64().or_else(|| info["duration"].as_f64().map(|s| s * 1000.0));
        Self {
            artist_name: artist_key(&artist),
            track_name: title_key(&track),
            release_name: r.release_name.map(|a| album_key(&a)),
            artist_mbid,
            recording_mbid,
            length_ms: ms.filter(|ms| (1000.0..=86_400_000.0).contains(ms)).map(|ms| ms as i32),
        }
    }
}

/// A MusicBrainz id in canonical form, lowercase. Anything else is `None`: one bad id would make Postgres refuse
/// the whole batch of listens it is stored with.
pub fn uuid(v: &Value) -> Option<String> {
    let s = v.as_str()?.to_ascii_lowercase();
    let ok = s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| if matches!(i, 8 | 13 | 18 | 23) { b == b'-' } else { b.is_ascii_hexdigit() });
    ok.then_some(s)
}

/// "A feat. B" → "A". `&` and `,` are not split: "Simon & Garfunkel", "Tyler, The Creator".
pub fn artist_key(credit: &str) -> String {
    const FEAT: [&str; 6] = [" feat. ", " feat ", " ft. ", " featuring ", " (feat", " (ft."];
    let credit = apostrophes(credit);
    let lower = credit.to_ascii_lowercase();
    match FEAT.iter().filter_map(|s| lower.find(s)).min() {
        Some(0) | None => credit.trim().to_owned(),
        Some(i) => credit[..i].trim().to_owned(),
    }
}

/// MusicBrainz writes typographic apostrophes ("Don’t"); clients and users type a straight '.
fn apostrophes(s: &str) -> String {
    s.replace(['’', '‘'], "'")
}

/// Strips feat. and remaster suffixes from a track title: "Song (feat. X) - 2011 Remaster" → "Song". Live/remix stay.
pub fn title_key(title: &str) -> String {
    strip_tags(title, &["feat.", "feat ", "ft.", "ft ", "featuring ", "with "], &["remaster"])
}

/// Strips edition suffixes from an album title: "Album (Deluxe Edition)" → "Album".
pub fn album_key(album: &str) -> String {
    strip_tags(album, &[], &["remaster", "deluxe", "edition", "expanded", "anniversary", "bonus track"])
}

/// Removes `(...)`/`[...]` groups and a trailing ` - ...` suffix when the inside starts with `prefixes` or contains `words`.
/// A `words` tag mentioning live/remix/acoustic/demo is never removed, so "Song - Live / Remastered" stays apart from the studio take.
fn strip_tags(name: &str, prefixes: &[&str], words: &[&str]) -> String {
    const KEEP: [&str; 4] = ["live", "remix", "acoustic", "demo"];
    let drop = |inner: &str| {
        let l = inner.trim().to_lowercase();
        // A feat. group only names artists, so the guard applies to `words` alone ("feat. Clive" holds "live").
        prefixes.iter().any(|p| l.starts_with(p)) || (!KEEP.iter().any(|k| l.contains(k)) && words.iter().any(|w| l.contains(w)))
    };
    let name = &apostrophes(name);
    let mut out = String::with_capacity(name.len());
    let mut rest = name.as_str();
    while let Some(i) = rest.find(['(', '[']) {
        let (open, close) = if rest.as_bytes()[i] == b'(' { (b'(', b')') } else { (b'[', b']') };
        // Match the closing bracket at the same depth: "Song (feat. A (B))".
        let mut depth = 0;
        let Some(j) = rest.bytes().enumerate().skip(i).find_map(|(k, b)| {
            depth += (b == open) as i32 - (b == close) as i32;
            (depth == 0).then_some(k)
        }) else {
            break;
        };
        out.push_str(&rest[..i]);
        if !drop(&rest[i + 1..j]) {
            out.push_str(&rest[i..=j]);
        }
        rest = &rest[j + 1..];
    }
    out.push_str(rest);
    if let Some((head, tail)) = out.rsplit_once(" - ")
        && drop(tail)
    {
        out.truncate(head.len());
    }
    let out = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if out.is_empty() { name.trim().to_owned() } else { out }
}

/// LB accepts names up to 10 KB; a Postgres btree index row can't exceed ~2.7 KB.
const MAX_NAME_CHARS: usize = 512;

fn clamp(s: String) -> String {
    match s.char_indices().nth(MAX_NAME_CHARS) {
        Some((cut, _)) => s[..cut].to_owned(),
        None => s,
    }
}

fn clamped<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    String::deserialize(d).map(clamp)
}

fn clamped_opt<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Option::<String>::deserialize(d).map(|o| o.map(clamp))
}

#[derive(Debug, Deserialize)]
pub struct Export {
    pub export_id: i64,
    pub status: String,
    /// Another app may have asked for a date-ranged export; both `None` = full history.
    pub start_time: Option<i64>,
    pub end_time: Option<i64>,
    pub created: Option<String>,
    pub available_until: Option<String>,
}

/// While a command request waits, background work (index, export) gives it the turn.
#[derive(Clone, Copy, PartialEq)]
pub enum Prio {
    Command,
    Background,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequestFailure {
    Http(StatusCode),
    Transport,
}

struct Quota {
    remaining: Option<u32>,
    reset: Instant,
    window: u64,
    probes: u8,
    extra_used: bool,
    next: Instant,
}

impl Quota {
    fn new(now: Instant) -> Self {
        Self { remaining: None, reset: now, window: 0, probes: 0, extra_used: false, next: now }
    }

    fn reserve(&mut self, now: Instant, prio: Prio) -> Option<(u64, bool)> {
        if now >= self.reset {
            self.window += 1;
            self.remaining = None;
            self.probes = 1;
            self.extra_used = false;
            self.reset = now + Duration::from_secs(10);
            return Some((self.window, true));
        }
        // A second request can discover quota if the first is slow. Only commands get this slot.
        if self.remaining.is_none() && !self.extra_used && prio == Prio::Command {
            self.extra_used = true;
            self.probes += 1;
            return Some((self.window, true));
        }
        let remaining = self.remaining.as_mut()?;
        *remaining = remaining.checked_sub(1)?;
        Some((self.window, false))
    }

    fn rate_limited(&mut self, reset: Instant) {
        self.remaining = Some(0);
        self.probes = 0;
        self.reset = self.reset.max(reset);
    }

    fn release_probe(&mut self, window: u64, retry_at: Instant) -> bool {
        if self.window != window || self.remaining.is_some() || self.probes == 0 {
            return false;
        }
        self.probes -= 1;
        if self.probes > 0 {
            return false;
        }
        // During cooldown neither the main nor the extra command probe may start.
        self.remaining = Some(0);
        self.reset = retry_at;
        true
    }

    fn observe(&mut self, window: u64, remaining: u32, reset: Instant, is_probe: bool) {
        if window == self.window {
            if is_probe {
                self.probes = self.probes.saturating_sub(1);
            }
            self.reset = if self.remaining.is_none() { reset } else { self.reset.max(reset) };
            // The first response may not account for the other probe yet.
            self.remaining = Some(match self.remaining {
                None => remaining.saturating_sub(u32::from(self.probes)),
                Some(reserved) => reserved.min(remaining),
            });
        }
    }
}

/// Releases an in-flight probe slot if the caller cancels before headers arrive.
struct ProbeGuard<'a> {
    gate: &'a SyncMutex<Quota>,
    changed: &'a Notify,
    window: u64,
    armed: bool,
}

impl<'a> ProbeGuard<'a> {
    fn new(gate: &'a SyncMutex<Quota>, changed: &'a Notify, window: u64, armed: bool) -> Self {
        Self { gate, changed, window, armed }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ProbeGuard<'_> {
    fn drop(&mut self) {
        if self.armed
            && let Ok(mut gate) = self.gate.lock()
            && gate.release_probe(self.window, Instant::now() + Duration::from_secs(1))
        {
            self.changed.notify_waiters();
        }
    }
}

/// Counts waiting command requests; decremented when the request ends.
struct Waiting<'a>(&'a AtomicUsize);
impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn is_public_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let oct = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || v4.is_multicast()
                || (oct[0] == 100 && (oct[1] & 0b1100_0000) == 64))
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_ip(std::net::IpAddr::V4(v4));
            }
            let s0 = v6.segments()[0];
            !(v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() || (s0 & 0xfe00) == 0xfc00 || (s0 & 0xffc0) == 0xfe80)
        }
    }
}

fn is_public_url(url: &Url) -> bool {
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    let Some(host) = url.host_str() else { return false };
    let bare = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    if let Ok(ip) = bare.parse::<std::net::IpAddr>() {
        return is_public_ip(ip);
    }
    let lower = host.to_ascii_lowercase();
    lower != "localhost" && !lower.ends_with(".localhost") && !lower.ends_with(".local") && !lower.ends_with(".internal")
}

async fn read_body(mut resp: Response, max_bytes: usize) -> Result<Vec<u8>> {
    anyhow::ensure!(resp.content_length().unwrap_or(0) <= max_bytes as u64, "response exceeds {max_bytes} bytes");
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        anyhow::ensure!(chunk.len() <= max_bytes - bytes.len(), "response exceeds {max_bytes} bytes");
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

impl Lb {
    pub fn new(service_token: String) -> Self {
        Self::with_base(API, service_token)
    }

    pub(crate) fn with_base(base: &str, service_token: String) -> Self {
        let http = reqwest::Client::builder()
            // MusicBrainz asks for a contact address in the User-Agent.
            .user_agent(concat!("lbbot/", env!("CARGO_PKG_VERSION"), " ( https://github.com/zoltrons/lbbot )"))
            // Keep default request timeout under the 15s scheduled refresh budget so hung calls record a transport failure.
            .timeout(Duration::from_secs(12))
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 5 {
                    attempt.error("too many redirects")
                } else if !cfg!(test) && !is_public_url(attempt.url()) {
                    attempt.error("blocked redirect target")
                } else {
                    attempt.follow()
                }
            }))
            .build()
            .expect("reqwest client");
        let base = Url::parse(base).expect("valid base url");
        let request_interval = if cfg!(test) && base.scheme() == "http" { Duration::ZERO } else { Duration::from_secs(1) };
        Self { http, base, request_interval, gate: SyncMutex::new(Quota::new(Instant::now())), quota_changed: Notify::new(), commands_waiting: AtomicUsize::new(0), service_token, mb_next: Mutex::new(Instant::now()) }
    }

    /// Path segments are encoded one by one: MusicBrainz usernames can contain `/`, `?` and `#`.
    fn url(&self, segments: &[&str], query: &[(&str, i64)]) -> Url {
        let mut url = self.base.clone();
        url.path_segments_mut().expect("base url has a path").extend(segments);
        for (k, v) in query {
            url.query_pairs_mut().append_pair(k, &v.to_string());
        }
        url
    }

    fn req(&self, method: Method, segments: &[&str], token: Option<&str>) -> RequestBuilder {
        self.req_query(method, segments, &[], token)
    }

    fn req_query(&self, method: Method, segments: &[&str], query: &[(&str, i64)], token: Option<&str>) -> RequestBuilder {
        let r = self.http.request(method, self.url(segments, query));
        match token {
            Some(t) => r.header("Authorization", format!("Token {t}")),
            None => r,
        }
    }

    /// Waits for quota and sends the request; retries on 429 and transient 5xx errors.
    async fn send(&self, req: RequestBuilder, prio: Prio, last_failure: &mut Option<RequestFailure>) -> Result<Response> {
        self.send_with_attempts(req, prio, last_failure, 5).await
    }

    async fn send_with_attempts(
        &self, req: RequestBuilder, prio: Prio, last_failure: &mut Option<RequestFailure>, attempts: u32,
    ) -> Result<Response> {
        for attempt in 0..attempts {
            let waiting = (prio == Prio::Command).then(|| {
                self.commands_waiting.fetch_add(1, Ordering::Relaxed);
                Waiting(&self.commands_waiting)
            });
            let (window, is_probe) = loop {
                if prio == Prio::Background && self.commands_waiting.load(Ordering::Relaxed) > 0 {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
                let changed = self.quota_changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                let step = {
                    let mut gate = self.gate.lock().unwrap();
                    let now = Instant::now();
                    if now < gate.next {
                        Err(Ok(gate.next))
                    } else if let Some((window, is_probe)) = gate.reserve(now, prio) {
                        gate.next = now + self.request_interval;
                        Ok((window, is_probe))
                    } else {
                        Err(Err(gate.reset))
                    }
                };
                match step {
                    Ok(slot) => break slot,
                    Err(Ok(at)) => tokio::time::sleep_until(at).await,
                    Err(Err(until)) => tokio::select! {
                        _ = &mut changed => {}
                        _ = tokio::time::sleep_until(until) => {}
                    },
                }
            };
            drop(waiting);
            let mut probe = ProbeGuard::new(&self.gate, &self.quota_changed, window, is_probe);
            let resp = req.try_clone().context("request not cloneable")?.send().await;
            probe.disarm();
            let resp = match resp {
                Ok(r) => r,
                Err(e) => {
                    let connect_failed = e.is_connect();
                    *last_failure = Some(RequestFailure::Transport);
                    if is_probe {
                        let retry_at = Instant::now() + if connect_failed {
                            Duration::ZERO
                        } else {
                            // The server may have received the request even though no headers came back.
                            Duration::from_secs(1)
                        };
                        if self.gate.lock().unwrap().release_probe(window, retry_at) {
                            self.quota_changed.notify_waiters();
                        }
                    }
                    if attempt + 1 == attempts {
                        return Err(e.into());
                    }
                    tracing::warn!(error = %e, "listenbrainz request failed, retrying");
                    tokio::time::sleep(Duration::from_secs(2u64 << attempt)).await;
                    continue;
                }
            };
            let status = resp.status();
            // The caller's fetch deadline can interrupt a retry after an upstream failure.
            *last_failure = (status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS).then_some(RequestFailure::Http(status));
            let header = |name| resp.headers().get(name).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
            let reset_in = header("x-ratelimit-reset-in").or_else(|| {
                let epoch = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
                Some(header("x-ratelimit-reset")?.saturating_sub(epoch))
            }).unwrap_or(10);
            let reset = Instant::now() + Duration::from_secs(reset_in.clamp(1, 60));
            if status == StatusCode::TOO_MANY_REQUESTS {
                self.gate.lock().unwrap().rate_limited(reset);
                self.quota_changed.notify_waiters();
                if attempt + 1 == attempts {
                    return Ok(resp);
                }
                continue;
            }
            let remaining = header("x-ratelimit-remaining").unwrap_or(1).min(u64::from(u32::MAX)) as u32;
            self.gate.lock().unwrap().observe(window, remaining, reset, is_probe);
            self.quota_changed.notify_waiters();
            match status {
                s if s.is_server_error() && attempt + 1 < attempts => {
                    tokio::time::sleep(Duration::from_secs(2u64 << attempt)).await;
                    continue;
                }
                _ => return Ok(resp),
            }
        }
        bail!("listenbrainz: retries exhausted")
    }

    async fn json(&self, req: RequestBuilder, prio: Prio) -> Result<Value> {
        self.json_tracking_failure(req, prio, &mut None).await
    }

    async fn json_tracking_failure(
        &self, req: RequestBuilder, prio: Prio, last_failure: &mut Option<RequestFailure>,
    ) -> Result<Value> {
        for attempt in 0..4u32 {
            let resp = self.send(req.try_clone().context("request not cloneable")?, prio, last_failure).await?;
            let status = resp.status();
            // LB answers 204 with an empty body when it has no stats for the user yet.
            if status == StatusCode::NO_CONTENT {
                return Ok(Value::Null);
            }
            if let Err(error) = resp.error_for_status_ref() {
                let detail = read_body(resp, 64 << 10).await.ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
                let detail = detail.as_ref().and_then(|body| body["error"].as_str()).unwrap_or("unknown error");
                return Err(error).context(format!("listenbrainz {status}: {detail}"));
            }
            let bytes = read_body(resp, 16 << 20).await?;
            match serde_json::from_slice::<Value>(&bytes) {
                Ok(body) if status.is_success() => return Ok(body),
                Ok(body) => bail!("listenbrainz {status}: {}", body["error"].as_str().unwrap_or("unknown error")),
                // The bot protection in front of LB sometimes returns a "Verifying your browser" HTML page with 200; it is temporary.
                // HTML with an error status (502 etc.) was already retried in `send`, so it isn't retried here.
                Err(_) if status.is_success() && attempt < 3 => {
                    *last_failure = Some(RequestFailure::Transport);
                    tracing::warn!(%status, attempt, "listenbrainz returned non-json (bot check page?), retrying");
                    tokio::time::sleep(Duration::from_secs(2u64 << attempt)).await;
                }
                Err(e) => {
                    *last_failure = Some(RequestFailure::Transport);
                    return Err(e).context(format!("listenbrainz {status} returned non-json"));
                }
            }
        }
        unreachable!("last attempt returns")
    }

    /// Albums with a cover for the bot's avatar, best first.
    /// `range` is an LB stats range (week, month, all_time); `None` = the user's 50 newest listens.
    pub async fn featured_albums(&self, user: &str, range: Option<&str>) -> Result<Vec<FeaturedAlbum>> {
        let req = match range {
            None => self.req_query(Method::GET, &["1", "user", user, "listens"], &[("count", 50)], None),
            Some(r) => {
                let mut url = self.url(&["1", "stats", "user", user, "release-groups"], &[("count", 50)]);
                url.query_pairs_mut().append_pair("range", r);
                self.http.get(url)
            }
        };
        Ok(featured_candidates(&self.json(req, Prio::Background).await?))
    }

    /// Downloads and validates a JPEG or PNG within the byte limit before returning a data URI.
    pub async fn image_data_uri(&self, url: &str, max_bytes: usize) -> Result<String> {
        let (kind, bytes) = self.image_bytes(url, max_bytes).await?;
        tokio::task::spawn_blocking(move || {
            use base64::Engine;
            decode_cover(&kind, &bytes)?;
            Ok(format!("data:{kind};base64,{}", base64::engine::general_purpose::STANDARD.encode(&bytes)))
        }).await?
    }

    pub(crate) async fn image_bytes(&self, url: &str, max_bytes: usize) -> Result<(String, Vec<u8>), ImageFetchError> {
        let parsed = Url::parse(url).map_err(|e| ImageFetchError::Invalid(e.into()))?;
        if !cfg!(test) && !is_public_url(&parsed) {
            return Err(ImageFetchError::Invalid(anyhow::anyhow!("blocked cover url {url}")));
        }
        let mut resp = self.http.get(parsed).send().await?.error_for_status()?;
        let kind = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or_default()
            .split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
        if kind == "text/html" {
            return Err(ImageFetchError::Unavailable(anyhow::anyhow!("cover {url} returned HTML")));
        }
        if !matches!(kind.as_str(), "image/jpeg" | "image/png") {
            return Err(ImageFetchError::Invalid(anyhow::anyhow!("cover {url} has content-type {kind:?}")));
        }
        let too_large = || ImageFetchError::Invalid(anyhow::anyhow!("cover {url} exceeds {max_bytes} bytes"));
        if resp.content_length().is_some_and(|n| n > max_bytes as u64) {
            return Err(too_large());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            if chunk.len() > max_bytes - bytes.len() {
                return Err(too_large());
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok((kind, bytes))
    }

    /// Returns the owner's username when the token is valid.
    pub async fn validate_token(&self, token: &str) -> Result<Option<String>> {
        let body = self.json(self.req(Method::GET, &["1", "validate-token"], Some(token)), Prio::Command).await?;
        Ok(if body["valid"].as_bool() == Some(true) { body["user_name"].as_str().map(str::to_owned) } else { None })
    }

    /// The oldest `PAGE` listens after second `after` (order not guaranteed; the caller sorts).
    pub async fn listens_after(
        &self, user: &str, after: i64, prio: Prio, last_failure: &mut Option<RequestFailure>,
    ) -> Result<Vec<Listen>> {
        // min_ts=0 counts as "not given" on LB and returns the newest listens; 1 covers the whole history.
        self.listen_page(user, &[("count", PAGE as i64), ("min_ts", after.max(1))], prio, last_failure).await
    }

    pub(crate) async fn newest_listen_page(
        &self, user: &str, prio: Prio, last_failure: &mut Option<RequestFailure>,
    ) -> Result<Vec<Listen>> {
        self.listen_page(user, &[("count", PAGE as i64)], prio, last_failure).await
    }

    async fn listen_page(
        &self, user: &str, query: &[(&str, i64)], prio: Prio, last_failure: &mut Option<RequestFailure>,
    ) -> Result<Vec<Listen>> {
        let req = self.req_query(Method::GET, &["1", "user", user, "listens"], query, None);
        let mut body = self.json_tracking_failure(req, prio, last_failure).await?;
        let listens: Vec<Listen> = serde_json::from_value(body["payload"]["listens"].take())?;
        anyhow::ensure!(listens.len() <= PAGE && listens.iter().all(|listen| listen.listened_at >= 1.0),
            "invalid listen page");
        Ok(listens)
    }

    pub async fn listen_count(&self, user: &str, prio: Prio) -> Result<i64> {
        let body = self.json(self.req(Method::GET, &["1", "user", user, "listen-count"], None), prio).await?;
        body["payload"]["count"].as_i64().context("listen-count: missing count")
    }

    /// The track playing now, or else the last one listened to. `true` = playing now.
    /// The third value is the listen's `mbid_mapping` (`Null` when missing; playing-now usually has none).
    pub async fn now_or_last(&self, user: &str) -> Result<Option<(TrackMetadata, bool, Value)>> {
        let body = self.json(self.req(Method::GET, &["1", "user", user, "playing-now"], None), Prio::Command).await?;
        let first = |b: &Value| {
            b["payload"]["listens"].get(0).map(|l| {
                serde_json::from_value::<Listen>(l.clone()).map(|x| (x.track_metadata, l["track_metadata"]["mbid_mapping"].clone()))
            })
        };
        if let Some(l) = first(&body) {
            let (t, m) = l?;
            return Ok(Some((t, true, m)));
        }
        let req = self.req_query(Method::GET, &["1", "user", user, "listens"], &[("count", 1)], None);
        let body = self.json(req, Prio::Command).await?;
        Ok(first(&body).transpose()?.map(|(t, m)| (t, false, m)))
    }

    /// MusicBrainz mapping from names (same fields as `mbid_mapping`); an empty or mismatched result becomes `Null`.
    pub async fn lookup(&self, artist: &str, recording: &str, release: Option<&str>) -> Result<Value> {
        let Some(release) = lookup_release(artist, recording, release) else { return Ok(Value::Null) };
        let mut url = self.url(&["1", "metadata", "lookup", ""], &[]);
        url.query_pairs_mut().append_pair("artist_name", artist).append_pair("recording_name", recording);
        if let Some(r) = release {
            url.query_pairs_mut().append_pair("release_name", r);
        }
        let req = self.http.get(url).header("Authorization", format!("Token {}", self.service_token));
        let mut result = self.json(req, Prio::Command).await?;
        anyhow::ensure!(result.is_object(), "lookup: expected a result object");
        if result["recording_mbid"].is_null() {
            return Ok(result);
        }
        if uuid(&result["recording_mbid"]).is_none() || !lookup_artist_matches(artist, &result) {
            return Ok(Value::Null);
        }
        if result["artist_mbids"].get(0).is_some_and(|v| uuid(v).is_none()) {
            result["artist_mbids"] = Value::Null;
        }
        Ok(result)
    }

    /// MusicBrainz ws/2 request; keeps to the 1 request/s per IP queue. Reading needs no credentials.
    async fn mb_get(&self, path: &[&str], query: &[(&str, &str)]) -> Result<Value> {
        // MusicBrainz returns 503 now and then when busy; one more try is usually enough.
        match self.mb_get_once(path, query).await {
            Err(e) if e.to_string().starts_with("musicbrainz 503") => self.mb_get_once(path, query).await,
            r => r,
        }
    }

    async fn wait_for_musicbrainz_slot(&self) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(2);
        tokio::time::timeout_at(deadline, async {
            let mut next = self.mb_next.lock().await;
            if *next > deadline {
                bail!("musicbrainz queue full");
            }
            tokio::time::sleep_until(*next).await;
            // A caller canceled while waiting never reserves a slot.
            *next = Instant::now() + Duration::from_secs(1);
            Ok(())
        }).await.context("musicbrainz queue full")?
    }

    async fn mb_get_once(&self, path: &[&str], query: &[(&str, &str)]) -> Result<Value> {
        let mut url = Url::parse("https://musicbrainz.org/ws/2/").expect("static url");
        url.path_segments_mut().expect("has path").pop_if_empty().extend(path);
        url.query_pairs_mut().extend_pairs(query).append_pair("fmt", "json");
        self.wait_for_musicbrainz_slot().await?;
        let resp = self.http.get(url).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = read_body(resp, 64 << 10).await.unwrap_or_default();
            let text = String::from_utf8_lossy(&body);
            bail!("musicbrainz {status}: {}", text.chars().take(200).collect::<String>());
        }
        let bytes = read_body(resp, 2 << 20).await?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// First reliable result of a MusicBrainz search (`entity`: artist, release-group…).
    pub async fn mb_search(&self, entity: &str, query: &str) -> Result<Option<Value>> {
        let body = self.mb_get(&[entity], &[("query", query), ("limit", "1")]).await?;
        // Plural key: artists, release-groups.
        let first = body[format!("{entity}s")].get(0).cloned();
        Ok(first.filter(|v| v["score"].as_i64().unwrap_or(0) >= 90))
    }

    /// Record of an artist with a known id: tags and links (including the Apple Music page).
    pub async fn mb_artist(&self, mbid: &str) -> Result<Value> {
        self.mb_get(&["artist", mbid], &[("inc", "url-rels tags")]).await
    }

    /// Apple Music photo from the name alone, used when the id is unknown. Ignored unless the name matches exactly.
    pub async fn itunes_artist_image(&self, artist: &str) -> Result<Option<String>> {
        let mut url = Url::parse("https://itunes.apple.com/search").expect("static url");
        url.query_pairs_mut().append_pair("term", artist).append_pair("entity", "musicArtist").append_pair("limit", "1");
        let resp = self.http.get(url).send().await?;
        if !resp.status().is_success() {
            bail!("itunes search {}", resp.status());
        }
        let body: Value = serde_json::from_slice(&read_body(resp, 2 << 20).await?)?;
        let hit = &body["results"][0];
        let (Some(name), Some(page)) = (hit["artistName"].as_str(), hit["artistLinkUrl"].as_str()) else { return Ok(None) };
        if name.to_lowercase() != artist.to_lowercase() {
            return Ok(None);
        }
        let Ok(page_url) = Url::parse(page) else { return Ok(None) };
        if page_url.scheme() != "https" || !matches!(page_url.host_str(), Some("music.apple.com" | "itunes.apple.com")) {
            return Ok(None);
        }
        self.page_photo(page).await
    }

    /// Photo of an Apple Music or Tidal artist page (`og:image`); their APIs don't return photos.
    pub async fn page_photo(&self, page: &str) -> Result<Option<String>> {
        let url = Url::parse(page)?;
        anyhow::ensure!(cfg!(test) || is_public_url(&url), "blocked artist page {page}");
        let resp = self.http.get(url).send().await?;
        if !resp.status().is_success() {
            bail!("artist page {page}: {}", resp.status());
        }
        let bytes = read_body(resp, 2 << 20).await?;
        let html = String::from_utf8_lossy(&bytes);
        Ok(og_image(&html).and_then(|img| artist_photo(&img)))
    }

    /// The release the track's ListenBrainz page shows (including `caa_id` and `caa_release_mbid`). A lookup or the
    /// listen's mapping may pick another release (single, deluxe); taking it from here keeps the cover in line with the page.
    pub async fn recording_release(&self, recording_mbid: &str) -> Result<Value> {
        Ok(self.recording_releases(&[recording_mbid]).await?.remove(recording_mbid).unwrap_or_default())
    }

    /// `recording_release` for up to 50 recordings in one request, by recording id. The release also carries
    /// `release_group_mbid` and `year`.
    pub async fn recording_releases(&self, mbids: &[&str]) -> Result<HashMap<String, Value>> {
        if mbids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut url = self.url(&["1", "metadata", "recording", ""], &[]);
        url.query_pairs_mut().append_pair("recording_mbids", &mbids.join(",")).append_pair("inc", "release");
        let req = self.http.get(url).header("Authorization", format!("Token {}", self.service_token));
        let body = self.json(req, Prio::Command).await?;
        Ok(body.as_object().context("metadata: expected an MBID-keyed object")?.iter().map(|(k, v)| (k.clone(), v["release"].clone())).collect())
    }

    /// Release groups (`type` such as Album or Single, first release `date`, cover) for up to 50 ids, by id.
    pub async fn release_groups(&self, mbids: &[&str]) -> Result<HashMap<String, Value>> {
        if mbids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut url = self.url(&["1", "metadata", "release_group", ""], &[]);
        url.query_pairs_mut().append_pair("release_group_mbids", &mbids.join(","));
        let req = self.http.get(url).header("Authorization", format!("Token {}", self.service_token));
        let body = self.json(req, Prio::Command).await?;
        Ok(body.as_object().context("metadata: expected an MBID-keyed object")?.iter().map(|(k, v)| (k.clone(), v["release_group"].clone())).collect())
    }

    /// MusicBrainz mappings of up to 50 `(artist, track, album)` names in one request, in the same order. `Null` when
    /// unmatched, or when the match is credited to another artist (a wrong mapping).
    pub async fn lookup_many(&self, items: &[(&str, &str, Option<&str>)]) -> Result<Vec<Value>> {
        anyhow::ensure!(items.len() <= 50, "too many metadata lookups");
        let sent: Vec<(usize, Value)> = items.iter().enumerate().filter_map(|(i, &(artist, track, album))| {
            let release = lookup_release(artist, track, album)?;
            let mut v = serde_json::json!({"artist_name": artist, "recording_name": track});
            if let Some(release) = release {
                v["release_name"] = release.into();
            }
            Some((i, v))
        }).collect();
        let mut out = vec![Value::Null; items.len()];
        if sent.is_empty() {
            return Ok(out);
        }
        let recordings: Vec<&Value> = sent.iter().map(|(_, v)| v).collect();
        let req = self
            .http
            .post(self.url(&["1", "metadata", "lookup", ""], &[]))
            .header("Authorization", format!("Token {}", self.service_token))
            .json(&serde_json::json!({ "recordings": recordings }));
        // Results carry the request's `index`.
        let body = self.json(req, Prio::Command).await?;
        let rows = body.as_array().context("lookup: expected a result array")?;
        let mut seen = vec![false; sent.len()];
        for r in rows {
            let index = r["index"].as_u64().and_then(|n| usize::try_from(n).ok())
                .filter(|&n| n < sent.len()).context("lookup: invalid result index")?;
            anyhow::ensure!(!std::mem::replace(&mut seen[index], true), "lookup: duplicate result index");
            let i = sent[index].0;
            if r["recording_mbid"].is_null() {
                out[i] = r.clone();
                continue;
            }
            if lookup_artist_matches(items[i].0, r) {
                out[i] = r.clone();
            }
        }
        anyhow::ensure!(seen.iter().all(|&present| present), "lookup: missing results");
        Ok(out)
    }

    /// Length and first release of up to 1000 recordings, by id. Recordings LB doesn't know are left out.
    pub async fn recording_facts(&self, mbids: &[&str]) -> Result<HashMap<String, RecordingFacts>> {
        let req = self
            .http
            .post(self.url(&["1", "metadata", "recording", ""], &[]))
            .header("Authorization", format!("Token {}", self.service_token))
            .json(&serde_json::json!({ "recording_mbids": mbids, "inc": "release" }));
        let body = self.json(req, Prio::Command).await?;
        Ok(body.as_object().context("metadata: expected an MBID-keyed object")?.iter().map(|(k, v)| (k.to_ascii_lowercase(), RecordingFacts::from(v))).collect())
    }

    /// LB-wide `(listeners, listens)` of up to 1000 artists or recordings (`entity`: "artist", "recording"), by id.
    /// Ids LB has no stats for yet are left out.
    pub async fn popularity(&self, entity: &str, mbids: &[&str]) -> Result<HashMap<String, (i64, i64)>> {
        let key = format!("{entity}_mbid");
        let req = self.http.post(self.url(&["1", "popularity", entity], &[])).json(&serde_json::json!({ format!("{key}s"): mbids }));
        let body = self.json(req, Prio::Command).await?;
        let rows = body.as_array().context("popularity: expected a result array")?;
        anyhow::ensure!(rows.len() == mbids.len(), "popularity: unexpected number of results");
        let mut counts = HashMap::new();
        for (row, expected) in rows.iter().zip(mbids) {
            let id = row[&key].as_str().context("popularity: missing MBID")?;
            anyhow::ensure!(id.eq_ignore_ascii_case(expected), "popularity: unexpected MBID");
            match (row.get("total_user_count"), row.get("total_listen_count")) {
                (Some(Value::Null), Some(Value::Null)) => {}
                (Some(users), Some(listens)) => {
                    let users = users.as_i64().filter(|n| *n >= 0).context("popularity: invalid user count")?;
                    let listens = listens.as_i64().filter(|n| *n >= 0).context("popularity: invalid listen count")?;
                    counts.insert(id.to_ascii_lowercase(), (users, listens));
                }
                _ => bail!("popularity: missing counts"),
            }
        }
        Ok(counts)
    }

    /// Cover of the artist's most popular album; LB/MB have no artist photos.
    pub async fn artist_cover(&self, artist_mbid: &str) -> Result<Option<String>> {
        let req = self.req(Method::GET, &["1", "popularity", "top-release-groups-for-artist", artist_mbid], Some(&self.service_token));
        let body = self.json(req, Prio::Command).await?;
        Ok(body.as_array().into_iter().flatten().find_map(|rg| cover_url(&rg["release_group"])))
    }

    async fn exports(&self, token: &str) -> Result<Vec<Export>> {
        let list = self.json(self.req(Method::GET, &["1", "export", "list"], Some(token)), Prio::Background).await?;
        Ok(serde_json::from_value(list)?)
    }

    /// Reuse a pending full export, or create one for this import.
    pub async fn export(&self, token: &str, resume_since: Option<i64>) -> Result<i64> {
        let full = |e: &Export| e.start_time.is_none() && e.end_time.is_none();
        let pending = |e: &Export| matches!(e.status.as_str(), "waiting" | "in_progress");
        let list = self.exports(token).await?;
        if let Some(e) = list.iter().find(|e| full(e) && pending(e)) {
            return Ok(e.export_id);
        }
        if let Some(since) = resume_since
            && let Some(e) = list.iter().find(|e| full(e) && e.status == "completed"
                && e.created.as_deref().and_then(|s| s.parse::<jiff::Timestamp>().ok()).is_some_and(|t| t.as_second() >= since)
                && e.available_until.as_deref().and_then(|s| s.parse::<jiff::Timestamp>().ok()).is_some_and(|t| t > jiff::Timestamp::now()))
        {
            return Ok(e.export_id);
        }
        anyhow::ensure!(!list.iter().any(pending), "a date-ranged ListenBrainz export is already pending");
        let req = self.req(Method::POST, &["1", "export", ""], Some(token));
        // A lost response can hide a successfully queued job. Check the list before sending another POST.
        for attempt in 0..3 {
            let mut failure = None;
            let result = async {
                let response = self.send_with_attempts(req.try_clone().context("export request not cloneable")?, Prio::Background, &mut failure, 1).await?;
                let status = response.status();
                if !status.is_success() {
                    failure = Some(RequestFailure::Http(status));
                }
                let bytes = read_body(response.error_for_status()?, 1 << 20).await?;
                Ok::<Export, anyhow::Error>(serde_json::from_slice(&bytes)?)
            }.await;
            match result {
                Ok(created) => return Ok(created.export_id),
                Err(error) => {
                    let retry = match failure {
                        Some(RequestFailure::Http(status)) => status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS,
                        _ => true,
                    };
                    if attempt < 2 && retry {
                        tokio::time::sleep(Duration::from_secs(2 << attempt)).await;
                    }
                    if let Some(e) = self.exports(token).await?.into_iter().find(|e| {
                        full(e) && (pending(e) || (e.status == "completed" && !list.iter().any(|old| old.export_id == e.export_id)))
                    }) {
                        return Ok(e.export_id);
                    }
                    if attempt == 2 || !retry {
                        return Err(error);
                    }
                }
            }
        }
        unreachable!("last attempt returns")
    }

    pub async fn export_status(&self, token: &str, id: i64) -> Result<Export> {
        let id = id.to_string();
        let req = self.req(Method::GET, &["1", "export", &id], Some(token));
        Ok(serde_json::from_value(self.json(req, Prio::Background).await?)?)
    }

    /// Streams the archive to a file without holding it in memory.
    pub async fn download_export(&self, token: &str, id: i64, file: &mut tokio::fs::File) -> Result<()> {
        let id = id.to_string();
        let req = self.req(Method::GET, &["1", "export", &id, "download"], Some(token)).timeout(Duration::from_secs(1800));
        let mut resp = self.send_with_attempts(req, Prio::Background, &mut None, 1).await?.error_for_status()?;
        let kind = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("")
            .split(';').next().unwrap_or("").trim().to_ascii_lowercase();
        if !resp.status().is_success() || !kind.starts_with("application/zip") {
            let err = anyhow::anyhow!("export download failed: {} ({kind})", resp.status());
            return Err(if kind == "text/html" { err.context(RetryableDownload) } else { err });
        }
        const MAX_EXPORT_BYTES: u64 = 512 << 20;
        anyhow::ensure!(resp.content_length().unwrap_or(0) <= MAX_EXPORT_BYTES, "export exceeds 512 MiB");
        let mut bytes = 0;
        while let Some(chunk) = resp.chunk().await? {
            bytes += chunk.len() as u64;
            anyhow::ensure!(bytes <= MAX_EXPORT_BYTES, "export exceeds 512 MiB");
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        Ok(())
    }
}

pub(crate) const MAX_LOOKUP_CHARS: i32 = 250;

pub(crate) fn lookup_release<'a>(artist: &str, track: &str, release: Option<&'a str>) -> Option<Option<&'a str>> {
    let base = artist.chars().count() + track.chars().count();
    if artist.trim().is_empty() || track.trim().is_empty() || base > MAX_LOOKUP_CHARS as usize {
        return None;
    }
    Some(release.filter(|r| !r.trim().is_empty() && base + r.chars().count() <= MAX_LOOKUP_CHARS as usize))
}

pub(crate) fn decode_cover(kind: &str, bytes: &[u8]) -> Result<resvg::tiny_skia::Pixmap> {
    use resvg::tiny_skia::{IntSize, Pixmap};
    const EDGE: u32 = 1200;
    if kind == "image/jpeg" {
        use zune_jpeg::zune_core::{colorspace::ColorSpace, options::DecoderOptions};
        let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGBA)
            .set_max_width(EDGE as usize).set_max_height(EDGE as usize);
        let mut decoder = zune_jpeg::JpegDecoder::new_with_options(std::io::Cursor::new(bytes), options);
        decoder.decode_headers()?;
        if decoder.output_colorspace() != Some(ColorSpace::RGBA) {
            bail!("unsupported JPEG color space");
        }
        let pixels = decoder.decode()?;
        let info = decoder.info().context("missing JPEG dimensions")?;
        let size = IntSize::from_wh(info.width.into(), info.height.into()).context("invalid JPEG dimensions")?;
        return Pixmap::from_vec(pixels, size).context("invalid JPEG pixels");
    }
    crate::draw::decode_png(bytes, EDGE)
}

/// The `og:image` URL in an HTML page.
fn og_image(html: &str) -> Option<String> {
    let mut rest = html;
    while let Some(i) = rest.find('<') {
        rest = &rest[i + 1..];
        let Some(end) = rest.find('>') else { break };
        let tag = &rest[..end];
        rest = &rest[end + 1..];
        if !tag.get(..4).is_some_and(|s| s.eq_ignore_ascii_case("meta"))
            || !tag.as_bytes().get(4).is_some_and(|b| b.is_ascii_whitespace())
        {
            continue;
        }
        if !tag.contains(r#"property="og:image""#) && !tag.contains("property='og:image'") {
            continue;
        }
        let img = ["content=\"", "content='"].into_iter().find_map(|pat| {
            let start = tag.find(pat)? + pat.len();
            let quote = pat.as_bytes()[pat.len() - 1] as char;
            Some(&tag[start..start + tag[start..].find(quote)?])
        });
        if let Some(img) = img.filter(|img| img.starts_with("https://")) {
            return Some(img.to_owned());
        }
    }
    None
}

fn is_mzstatic_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.host_str().is_some_and(|h| h == "mzstatic.com" || h.ends_with(".mzstatic.com"))
}

/// Pages with photos in a MusicBrainz artist record, in order of preference: Apple Music (1200px), Tidal (750px).
pub fn photo_pages(artist: &Value) -> Vec<String> {
    let urls: Vec<&str> = artist["relations"].as_array().into_iter().flatten().filter_map(|r| r["url"]["resource"].as_str()).collect();
    let pick = |prefix: &str| urls.iter().find(|u| u.starts_with(prefix) && u.contains("/artist/")).map(|u| u.to_string());
    pick("https://music.apple.com/").into_iter().chain(pick("https://tidal.com/")).collect()
}

/// Artist photo from a page's `og:image`. The Apple thumbnail is turned into a 1200x1200 square; Tidal's is
/// already square (nothing above 750px). Any other URL (e.g. a generic logo) gives `None`, falling back to the album cover.
fn artist_photo(img: &str) -> Option<String> {
    let url = Url::parse(img).ok()?;
    if url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.host_str() == Some("resources.tidal.com")
        && url.path().starts_with("/images/")
    {
        return Some(img.to_owned());
    }
    if !(is_mzstatic_url(&url) && url.path().contains("/image/thumb/")) {
        return None;
    }
    let (base, _) = img.rsplit_once('/')?;
    Some(format!("{base}/1200x1200cc.jpg"))
}

/// Title link when no id is found: a ListenBrainz search (`search_type`: artist, album, track).
pub fn search_url(search_type: &str, term: &str) -> String {
    let mut url = Url::parse("https://listenbrainz.org/search/").expect("static url");
    let term: String = term.chars().take(120).collect();
    url.query_pairs_mut().append_pair("search_term", &term).append_pair("search_type", search_type);
    url.into()
}

/// Whether the lookup credit matches `artist` (whole credit, or the first of several credited artists).
fn lookup_artist_matches(artist: &str, r: &Value) -> bool {
    let credit = artist_key(r["artist_credit_name"].as_str().unwrap_or_default()).to_lowercase();
    let name = artist_key(artist).to_lowercase();
    let several = r["artist_mbids"].as_array().is_some_and(|a| a.len() > 1);
    let sign = |rest: &str| rest.starts_with(char::is_whitespace) && rest.trim_start().starts_with(|c: char| !c.is_alphanumeric());
    let first = |rest: &str| SEPARATORS.iter().any(|s| rest.starts_with(s)) || sign(rest);
    credit == name || (several && credit.strip_prefix(&name).is_some_and(first))
}

/// Main (first) artist of a multi-artist credit: "A feat. B", "A & B", "A, B", "A x B" → "A". Unchanged without a separator.
pub fn main_artist(credit: &str) -> &str {
    // ASCII lowercasing keeps byte positions, so the cut point is valid in the original too.
    let lower = credit.to_ascii_lowercase();
    match SEPARATORS.iter().filter_map(|s| lower.find(s)).min() {
        Some(0) | None => credit,
        Some(i) => credit[..i].trim(),
    }
}

/// What joins artists in a credit, lowercase.
const SEPARATORS: [&str; 12] = [" feat. ", " feat ", " ft. ", " ft ", " featuring ", " & ", ", ", " x ", " and ", " with ", " vs. ", " + "];

/// Quoted phrase for a Lucene query.
pub fn phrase(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The 4 most voted tags of a MusicBrainz result, joined with ` - ` like fmbot.
pub fn tags(v: &Value) -> Option<String> {
    let mut tags: Vec<(i64, &str)> =
        v["tags"].as_array()?.iter().filter_map(|t| Some((t["count"].as_i64()?, t["name"].as_str()?))).collect();
    tags.sort_by_key(|t| std::cmp::Reverse(t.0));
    let names: Vec<&str> = tags.iter().take(4).map(|t| t.1).collect();
    (!names.is_empty()).then(|| names.join(" - "))
}

/// A smaller copy of a cover or photo URL made in this file: the Cover Art Archive has 250 and 500px thumbnails,
/// Apple any size. Other URLs (Tidal's 750px photos) stay as they are.
pub fn thumb(url: &str, px: u32) -> String {
    if url.starts_with("https://coverartarchive.org/")
        && let Some((head, tail)) = url.rsplit_once("-1200")
    {
        return format!("{head}-{}{tail}", if px <= 250 { 250 } else { 500 });
    }
    match url.strip_suffix("/1200x1200cc.jpg") {
        Some(base) if Url::parse(url).ok().is_some_and(|u| is_mzstatic_url(&u)) => format!("{base}/{px}x{px}cc.jpg"),
        _ => url.to_owned(),
    }
}

/// 1200px cover URL from an object with `caa_id` + `caa_release_mbid`; otherwise the front cover of `release_mbid`.
pub fn cover_url(v: &Value) -> Option<String> {
    match (uuid(&v["caa_release_mbid"]), v["caa_id"].as_i64().filter(|&id| id >= 0)) {
        (Some(mbid), Some(id)) => Some(format!("https://coverartarchive.org/release/{mbid}/{id}-1200.jpg")),
        _ => uuid(&v["release_mbid"]).map(|mbid| format!("https://coverartarchive.org/release/{mbid}/front-1200")),
    }
}

/// What the stats commands read about a recording. 0 = unknown.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RecordingFacts {
    pub length_ms: i32,
    /// First release as yyyymmdd, yyyy0000 when only the year is known.
    pub released: i32,
}

impl From<&Value> for RecordingFacts {
    fn from(v: &Value) -> Self {
        let rec = &v["recording"];
        let length_ms = rec["length"].as_i64().filter(|l| (1..=86_400_000).contains(l)).unwrap_or(0) as i32;
        let year = v["release"]["year"].as_i64().filter(|y| (1000..=9999).contains(y)).map_or(0, |y| y as i32 * 10_000);
        Self { length_ms, released: rec["first_release_date"].as_str().and_then(date_number).unwrap_or(year) }
    }
}

/// "1994-08-22" → 19940822, "1994-08" → 19940800, "1994" → 19940000.
fn date_number(s: &str) -> Option<i32> {
    let mut parts = s.split('-').map(|p| p.parse::<i32>().ok());
    let y = parts.next()??;
    let m = parts.next().unwrap_or(Some(0))?;
    let d = parts.next().unwrap_or(Some(0))?;
    ((1000..=9999).contains(&y) && (0..=12).contains(&m) && (0..=31).contains(&d)).then_some(y * 10_000 + m * 100 + d)
}

#[derive(Debug, PartialEq)]
pub struct FeaturedAlbum {
    /// One album has many releases, each with its own cover URL; repeats are checked by release group.
    pub release_group: String,
    pub cover: String,
    /// "Album - Artist", for the log.
    pub label: String,
}

/// Candidates from a listens page or a release-group stats page; entries without a cover or release group are skipped.
fn featured_candidates(body: &Value) -> Vec<FeaturedAlbum> {
    // Only the cover LB itself picked (caa_id); `release_mbid` alone may have no front image.
    let album = |v: &Value, album: &Value, artist: &Value| {
        v["caa_id"].as_i64()?;
        Some(FeaturedAlbum {
            release_group: v["release_group_mbid"].as_str()?.to_owned(),
            cover: cover_url(v)?,
            label: format!("{} - {}", album.as_str()?, artist.as_str()?),
        })
    };
    let listens = body["payload"]["listens"].as_array().into_iter().flatten().filter_map(|l| {
        let m = &l["track_metadata"];
        album(&m["mbid_mapping"], &m["release_name"], &m["artist_name"])
    });
    let stats = body["payload"]["release_groups"].as_array().into_iter().flatten()
        .filter_map(|g| album(g, &g["release_group_name"], &g["artist_name"]));
    listens.chain(stats).collect()
}

/// ListenBrainz entity page: `artist`/mbid, `album`/release-group mbid, `track`/recording mbid.
pub fn page_url(kind: &str, mbid: &str) -> String {
    let mut url = Url::parse("https://listenbrainz.org").expect("static url");
    url.path_segments_mut().expect("has path").extend([kind, mbid, ""]);
    url.into()
}

/// The user's ListenBrainz profile URL.
pub fn profile_url(user: &str) -> String {
    let mut url = Url::parse("https://listenbrainz.org").expect("static url");
    url.path_segments_mut().expect("has path").extend(["user", user, ""]);
    url.into()
}

#[cfg(test)]
pub(crate) mod tests {
    #[test]
    fn cover_urls() {
        let (r1, r2) = ("00000000-0000-0000-0000-000000000001", "00000000-0000-0000-0000-000000000002");
        let caa = serde_json::json!({"caa_release_mbid": r1, "caa_id": 5, "release_mbid": r2});
        assert_eq!(super::cover_url(&caa).unwrap(), format!("https://coverartarchive.org/release/{r1}/5-1200.jpg"));
        let rel = serde_json::json!({"release_mbid": r2});
        assert_eq!(super::cover_url(&rel).unwrap(), format!("https://coverartarchive.org/release/{r2}/front-1200"));
        assert!(super::cover_url(&serde_json::json!({"caa_release_mbid": "bad", "caa_id": 5, "release_mbid": "../etc"})).is_none());
        assert!(super::cover_url(&serde_json::json!({"caa_release_mbid": r1, "caa_id": -1})).is_none());
        assert!(super::cover_url(&serde_json::json!({})).is_none());
        assert_eq!(super::thumb("https://coverartarchive.org/release/a-1200b/5-1200.jpg", 300), "https://coverartarchive.org/release/a-1200b/5-500.jpg");
        assert_eq!(super::thumb("https://coverartarchive.org/release-group/r/front-1200", 200), "https://coverartarchive.org/release-group/r/front-250");
        assert_eq!(super::thumb("https://is1.mzstatic.com/image/thumb/x/1200x1200cc.jpg", 300), "https://is1.mzstatic.com/image/thumb/x/300x300cc.jpg");
        assert_eq!(super::thumb("https://evil.example/.mzstatic.com/1200x1200cc.jpg", 300), "https://evil.example/.mzstatic.com/1200x1200cc.jpg");
        assert_eq!(super::thumb("https://resources.tidal.com/images/a/750x750.jpg", 300), "https://resources.tidal.com/images/a/750x750.jpg");
        let html = r#"<meta property="og:image" content="https://is1.mzstatic.com/x/a.png/1200x630cw.png">"#;
        assert_eq!(super::og_image(html).unwrap(), "https://is1.mzstatic.com/x/a.png/1200x630cw.png");
        let reversed = r#"<meta content="https://is1.mzstatic.com/x/b.png" property="og:image">"#;
        assert_eq!(super::og_image(reversed).unwrap(), "https://is1.mzstatic.com/x/b.png");
        let cross_tag = r#"<meta property="og:image"><meta content="https://is1.mzstatic.com/wrong.png">"#;
        assert!(super::og_image(cross_tag).is_none());
        assert!(super::og_image("<meta>").is_none());
        assert_eq!(super::artist_photo("https://is1.mzstatic.com/image/thumb/x/a.png/1200x630cw.png").unwrap(), "https://is1.mzstatic.com/image/thumb/x/a.png/1200x1200cc.jpg");
        assert!(super::artist_photo("https://169.254.169.254/.mzstatic.com/image/thumb/a/b").is_none());
        assert!(super::artist_photo("https://music.apple.com/assets/meta/apple-music.png").is_none());
        let tidal = "https://resources.tidal.com/images/7b/93/750x750.jpg";
        assert_eq!(super::artist_photo(tidal).unwrap(), tidal);
        assert!(super::is_public_url(&super::Url::parse("https://coverartarchive.org/release/x").unwrap()));
        for blocked in ["http://coverartarchive.org/x", "https://127.0.0.1/x", "https://169.254.169.254/latest", "https://[::1]/x", "https://localhost/x", "https://db.local/x"] {
            assert!(!super::is_public_url(&super::Url::parse(blocked).unwrap()), "{blocked}");
        }
        let mb = serde_json::json!({"relations": [
            {"url": {"resource": "https://tidal.com/artist/2"}},
            {"url": {"resource": "https://itunes.apple.com/us/artist/id1"}},
            {"url": {"resource": "https://music.apple.com/us/artist/1"}}]});
        assert_eq!(super::photo_pages(&mb), ["https://music.apple.com/us/artist/1", "https://tidal.com/artist/2"]);
        assert_eq!(super::search_url("artist", "a b"), "https://listenbrainz.org/search/?search_term=a+b&search_type=artist");
        assert!(super::search_url("track", &"ä".repeat(500)).len() <= 1200);
        assert_eq!(super::main_artist("Travis Scott feat. Drake"), "Travis Scott");
        assert_eq!(super::main_artist("Şebnem Ferah & Teoman"), "Şebnem Ferah");
        assert_eq!(super::main_artist("Rosalía, The Weeknd"), "Rosalía");
        assert_eq!(super::main_artist("Charli XCX x Lorde"), "Charli XCX");
        assert_eq!(super::main_artist("Twenty One Pilots"), "Twenty One Pilots");
        assert_eq!(super::page_url("track", "r1"), "https://listenbrainz.org/track/r1/");
        assert_eq!(super::phrase(r#"a"b\c"#), r#""a\"b\\c""#);
        let t = serde_json::json!({"tags": [{"count": 1, "name": "x"}, {"count": 5, "name": "rock"}]});
        assert_eq!(super::tags(&t).unwrap(), "rock - x");
    }

    /// Hits the real MusicBrainz/Apple: `cargo test -- --ignored live_art --nocapture`
    #[tokio::test]
    #[ignore]
    async fn live_art() {
        let lb = super::Lb::new(std::env::var("LB_TOKEN").unwrap_or_default());
        let a = lb.mb_search("artist", &format!("artist:{}", super::phrase("Twenty One Pilots"))).await.unwrap().expect("artist");
        let mbid = a["id"].as_str().unwrap();
        let info = lb.mb_artist(mbid).await.unwrap();
        let pages = super::photo_pages(&info);
        let page = &pages[0];
        let photo = lb.page_photo(page).await.unwrap().expect("photo");
        let tidal = lb.page_photo(&pages[1]).await.unwrap().expect("tidal photo");
        println!("tidal={tidal}");
        let by_name = lb.itunes_artist_image("Twenty One Pilots").await.unwrap().expect("itunes photo");
        let rg = lb.mb_search("release-group", r#"releasegroup:"Blurryface" AND artist:"Twenty One Pilots""#).await.unwrap().expect("rg");
        println!("mbid={mbid} tags={:?} page={page}\nphoto={photo}\nby_name={by_name}\nrg={}", super::tags(&info), rg["id"]);
    }

    /// Hits the real API: `cargo test -- --ignored live_api`
    #[tokio::test]
    #[ignore]
    async fn live_featured() {
        let lb = super::Lb::new(std::env::var("LB_TOKEN").unwrap_or_default());
        for range in [None, Some("week"), Some("all_time")] {
            let albums = lb.featured_albums("rob", range).await.unwrap();
            println!("{range:?}: {} albums, first {:?}", albums.len(), albums.first());
        }
        let albums = lb.featured_albums("rob", Some("all_time")).await.unwrap();
        let uri = lb.image_data_uri(&albums[0].cover, 8 << 20).await.unwrap();
        assert!(uri.starts_with("data:image/"), "{}", &uri[..40]);
        println!("data uri {} KB", uri.len() / 1024);
    }

    #[tokio::test]
    #[ignore]
    async fn live_api() {
        let lb = super::Lb::new(std::env::var("LB_TOKEN").unwrap_or_default());
        let count = lb.listen_count("rob", super::Prio::Command).await.unwrap();
        let first = lb.listens_after("rob", 0, super::Prio::Command, &mut None).await.unwrap();
        assert_eq!(first.len(), super::PAGE);
        let oldest = first.iter().map(|l| l.listened_at as i64).min().unwrap();
        let newest = first.iter().map(|l| l.listened_at as i64).max().unwrap();
        let next = lb.listens_after("rob", newest, super::Prio::Command, &mut None).await.unwrap();
        assert!(next.iter().all(|l| l.listened_at as i64 > newest), "cursor must move forward");
        assert!(lb.now_or_last("rob").await.unwrap().is_some());
        println!("count={count} first_page={oldest}..{newest} next={}", next.len());
    }

    /// Local fake LB: answers each connection with the next `remaining`; returns the request paths and times.
    pub(crate) async fn fake_lb(
        responses: &'static [(u16, u32, &'static str)],
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<Vec<(tokio::time::Instant, String)>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut seen = Vec::new();
            for (status, remaining, body) in responses {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let path = String::from_utf8_lossy(&buf[..n]).split_whitespace().nth(1).unwrap().to_owned();
                seen.push((tokio::time::Instant::now(), path));
                let resp = format!(
                    "HTTP/1.1 {status} X\r\nx-ratelimit-remaining: {remaining}\r\nx-ratelimit-reset-in: 1\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
            seen
        });
        (addr, server)
    }

    const COUNT: &str = r#"{"payload":{"count":5}}"#;

    #[tokio::test]
    async fn canceled_musicbrainz_wait_does_not_reserve_a_slot() -> anyhow::Result<()> {
        use std::time::Duration;
        use tokio::time::{Instant, timeout};

        let lb = super::Lb::new(String::new());
        let next = Instant::now() + Duration::from_secs(1);
        *lb.mb_next.lock().await = next;
        assert!(timeout(Duration::ZERO, lb.wait_for_musicbrainz_slot()).await.is_err());
        assert_eq!(*lb.mb_next.lock().await, next);
        lb.wait_for_musicbrainz_slot().await?;
        assert!(*lb.mb_next.lock().await >= next + Duration::from_secs(1));
        Ok(())
    }

    /// A completed export can predate an import, so `/login` must ask for a new one; a pending one is reused.
    #[tokio::test]
    async fn export_reuses_only_pending_exports() {
        const COMPLETED: &str = r#"[{"export_id": 1, "status": "completed", "start_time": null, "end_time": null}]"#;
        const CREATED: &str = r#"{"export_id": 2, "status": "waiting", "start_time": null, "end_time": null}"#;
        const PENDING: &str = r#"[{"export_id": 3, "status": "in_progress", "start_time": null, "end_time": null}]"#;
        let (addr, server) = fake_lb(&[(200, 10, COMPLETED), (200, 10, CREATED), (200, 10, PENDING)]).await;
        let lb = super::Lb::with_base(&format!("http://{addr}"), String::new());
        assert_eq!(lb.export("t", None).await.unwrap(), 2);
        assert_eq!(lb.export("t", None).await.unwrap(), 3);
        let paths: Vec<String> = server.await.unwrap().into_iter().map(|(_, p)| p).collect();
        assert_eq!(paths, ["/1/export/list", "/1/export/", "/1/export/list"]);
    }

    /// LB's bot-check page isn't JSON; the request must be retried.
    #[tokio::test]
    async fn retries_bot_check_page() {
        const PAGE_HTML: &str = "<!DOCTYPE html><html><head><title>Verifying your browser</title></head></html>";
        let (addr, server) = fake_lb(&[(200, 10, PAGE_HTML), (200, 10, COUNT)]).await;
        let lb = super::Lb::with_base(&format!("http://{addr}"), String::new());
        assert_eq!(lb.listen_count("x", super::Prio::Command).await.unwrap(), 5);
        assert_eq!(server.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn paced_lb_requests_share_one_slot_across_priorities() {
        use std::time::{Duration, Instant};
        const ANSWER: &str = r#"{"payload":{"count":5}}"#;
        let (addr, server) = fake_lb(&[(200, 20, ANSWER), (200, 19, ANSWER)]).await;
        let mut lb = super::Lb::with_base(&format!("http://{addr}"), String::new());
        lb.request_interval = Duration::from_millis(100);
        let start = Instant::now();
        let (first, second) = tokio::join!(
            lb.listen_count("background", super::Prio::Background),
            lb.listen_count("command", super::Prio::Command),
        );
        assert_eq!((first.unwrap(), second.unwrap()), (5, 5));
        assert!(start.elapsed() >= lb.request_interval);
        assert_eq!(server.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn export_rechecks_the_list_after_an_uncertain_creation() {
        const COMPLETE: &str = r#"[{"export_id":3,"status":"completed","start_time":null,"end_time":null}]"#;
        let (addr, server) = fake_lb(&[(200, 20, "[]"), (503, 19, "{}"), (200, 18, COMPLETE)]).await;
        let lb = super::Lb::with_base(&format!("http://{addr}"), String::new());
        assert_eq!(lb.export("t", None).await.unwrap(), 3);
        let requests = server.await.unwrap();
        assert_eq!(requests.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), ["/1/export/list", "/1/export/", "/1/export/list"]);
    }

    /// An HTML page with an error status (e.g. 404) must fail on the first try, not be retried like the bot check.
    #[tokio::test]
    async fn error_html_is_not_retried() {
        const ERROR_HTML: &str = "<html><body>Not Found</body></html>";
        let (addr, server) = fake_lb(&[(404, 10, ERROR_HTML)]).await;
        let lb = super::Lb::with_base(&format!("http://{addr}"), String::new());
        let started = std::time::Instant::now();
        assert!(lb.listen_count("x", super::Prio::Command).await.is_err());
        assert!(started.elapsed() < std::time::Duration::from_secs(1), "error page was retried");
        assert_eq!(server.await.unwrap().len(), 1);
    }

    #[test]
    fn a_failed_probe_cools_down_commands_and_background_requests() {
        use super::Prio::{Background, Command};

        let now = tokio::time::Instant::now();
        let retry_at = now + std::time::Duration::from_secs(1);
        let mut quota = super::Quota::new(now);
        let (window, is_probe) = quota.reserve(now, Background).unwrap();
        assert!(is_probe);
        assert!(quota.release_probe(window, retry_at));
        assert_eq!(quota.reserve(now, Command), None);
        assert_eq!(quota.reserve(now, Background), None);
        assert_eq!(quota.reserve(retry_at, Background), Some((window + 1, true)));
    }

    #[test]
    fn double_probe_failure_cools_down_without_a_ten_second_blackout() {
        use super::Prio::{Background, Command};

        let now = tokio::time::Instant::now();
        let retry_at = now + std::time::Duration::from_secs(1);
        let mut quota = super::Quota::new(now);
        let (w1, p1) = quota.reserve(now, Background).unwrap();
        let (w2, p2) = quota.reserve(now, Command).unwrap();
        assert!((p1 && p2) && w1 == w2);
        assert!(!quota.release_probe(w1, now), "second probe still in flight");
        assert!(quota.release_probe(w2, retry_at), "last failed probe opens cooldown");
        assert!(quota.reserve(now, Command).is_none());
        assert_eq!(quota.reserve(retry_at, Command), Some((w1 + 1, true)));
    }

    #[test]
    fn quota_reserves_parallel_slots_and_ignores_old_responses() {
        let now = tokio::time::Instant::now();
        let limit = now + std::time::Duration::from_secs(1);
        let mut quota = super::Quota::new(now);
        let (window, p1) = quota.reserve(now, super::Prio::Command).unwrap();
        assert_eq!(quota.reserve(now, super::Prio::Command), Some((window, true)));
        assert!(quota.reserve(now, super::Prio::Command).is_none());
        quota.observe(window, 3, limit, p1);
        assert_eq!(quota.reserve(now, super::Prio::Command), Some((window, false)));
        assert_eq!(quota.reserve(now, super::Prio::Command), Some((window, false)));
        assert!(quota.reserve(now, super::Prio::Command).is_none());
        quota.observe(window, 2, limit, true);
        assert!(quota.reserve(now, super::Prio::Command).is_none());
        let (next, p3) = quota.reserve(limit, super::Prio::Command).unwrap();
        quota.observe(window, 10, limit, false);
        assert!(quota.reserve(limit, super::Prio::Background).is_none());
        quota.observe(next, 1, limit + std::time::Duration::from_secs(1), p3);
        assert_eq!(quota.reserve(limit, super::Prio::Command), Some((next, false)));
    }

    #[test]
    fn late_rate_limit_blocks_the_current_window() {
        use std::time::Duration;
        use super::Prio::Command;

        let now = tokio::time::Instant::now();
        let mut quota = super::Quota::new(now);
        let (old, _) = quota.reserve(now, Command).unwrap();
        let next = now + Duration::from_secs(10);
        let (current, p) = quota.reserve(next, Command).unwrap();
        assert_ne!(old, current);
        quota.observe(current, 20, next + Duration::from_secs(1), p);
        let retry_at = next + Duration::from_secs(5);
        quota.rate_limited(retry_at);
        quota.observe(current, 25, next + Duration::from_secs(1), false);
        assert!(quota.reserve(next + Duration::from_secs(1), Command).is_none());
        assert!(quota.reserve(retry_at, Command).is_some());
    }

    #[tokio::test]
    async fn canceled_probe_releases_the_window_immediately() -> anyhow::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let (seen_first, first_arrived) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await?;
            let mut req = [0; 1024];
            assert!(first.read(&mut req).await? > 0);
            let _ = seen_first.send(());
            // Hold the first probe open until the caller times out, then answer the replacement probe.
            let (mut second, _) = listener.accept().await?;
            assert!(second.read(&mut req).await? > 0);
            let resp = format!("HTTP/1.1 200 OK\r\nx-ratelimit-remaining: 10\r\nx-ratelimit-reset-in: 1\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{COUNT}", COUNT.len());
            second.write_all(resp.as_bytes()).await?;
            anyhow::Ok(())
        });
        let lb = std::sync::Arc::new(super::Lb::with_base(&format!("http://{addr}"), String::new()));
        let first = tokio::spawn({
            let lb = lb.clone();
            async move { tokio::time::timeout(std::time::Duration::from_millis(80), lb.listen_count("slow", super::Prio::Background)).await }
        });
        first_arrived.await?;
        assert!(first.await?.is_err());
        tokio::time::sleep(std::time::Duration::from_millis(1050)).await;
        assert_eq!(tokio::time::timeout(std::time::Duration::from_secs(2), lb.listen_count("after", super::Prio::Command)).await??, 5);
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn extreme_reset_header_is_clamped() -> anyhow::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await?;
            let mut req = [0; 1024];
            assert!(sock.read(&mut req).await? > 0);
            let resp = format!("HTTP/1.1 200 OK\r\nx-ratelimit-remaining: 0\r\nx-ratelimit-reset-in: 999999999999999999\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{COUNT}", COUNT.len());
            sock.write_all(resp.as_bytes()).await?;
            anyhow::Ok(())
        });
        let lb = super::Lb::with_base(&format!("http://{addr}"), String::new());
        assert_eq!(lb.listen_count("x", super::Prio::Command).await?, 5);
        let reset = lb.gate.lock().unwrap().reset;
        assert!(reset - tokio::time::Instant::now() <= std::time::Duration::from_secs(61));
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn single_lookup_rejects_mismatched_artist_credit() -> anyhow::Result<()> {
        const WRONG: &str = r#"{"artist_credit_name":"Edenbridge","artist_mbids":["8f6bd1e4-fbe1-4f50-aa9b-94c450ec0f11"],"recording_mbid":"e97f805a-ab48-4c52-855e-07049142113d"}"#;
        let (addr, server) = fake_lb(&[(200, 10, WRONG)]).await;
        let lb = super::Lb::with_base(&format!("http://{addr}"), String::new());
        assert_eq!(lb.lookup("Eden", "Wake Up", None).await?, serde_json::Value::Null);
        server.await?;
        Ok(())
    }

    #[tokio::test]
    async fn command_can_pass_a_probe_with_slow_headers() -> anyhow::Result<()> {
        command_can_pass_probe(super::Prio::Background).await?;
        command_can_pass_probe(super::Prio::Command).await
    }

    async fn command_can_pass_probe(prio: super::Prio) -> anyhow::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let (background_arrived, arrived) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut background, _) = listener.accept().await?;
            let mut request = [0; 1024];
            let _ = background.read(&mut request).await?;
            let _ = background_arrived.send(());
            let (mut command, _) = listener.accept().await?;
            let _ = command.read(&mut request).await?;
            let response = format!("HTTP/1.1 200 OK\r\nx-ratelimit-remaining: 27\r\nx-ratelimit-reset-in: 10\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{COUNT}", COUNT.len());
            command.write_all(response.as_bytes()).await?;
            background.write_all(response.as_bytes()).await?;
            anyhow::Ok(())
        });
        let lb = super::Lb::with_base(&format!("http://{addr}"), String::new());
        let foreground = async {
            arrived.await?;
            lb.listen_count("command", super::Prio::Command).await
        };
        let (background, command) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            async { tokio::join!(lb.listen_count("background", prio), foreground) },
        ).await?;
        assert_eq!((background?, command?), (5, 5));
        server.await??;
        Ok(())
    }

    /// The first answer uses up the quota; the second request must wait until the window ends.
    #[tokio::test]
    async fn gate_waits_for_window_and_encodes_usernames() {
        let (addr, server) = fake_lb(&[(200, 0, COUNT), (200, 10, COUNT)]).await;
        let lb = super::Lb::with_base(&format!("http://{addr}"), String::new());
        assert_eq!(lb.listen_count("a?b/c#d", super::Prio::Command).await.unwrap(), 5);
        assert_eq!(lb.listen_count("x", super::Prio::Background).await.unwrap(), 5);
        let seen = server.await.unwrap();
        assert_eq!(seen[0].1, "/1/user/a%3Fb%2Fc%23d/listen-count");
        assert!(seen[1].0 - seen[0].0 >= std::time::Duration::from_millis(900), "second request did not wait");
        assert_eq!(super::profile_url("a b/c"), "https://listenbrainz.org/user/a%20b%2Fc/");
    }

    /// When the quota is used up, a background request that queued first must not go before a later command.
    #[tokio::test]
    async fn commands_go_before_background_work() {
        let (addr, server) = fake_lb(&[(200, 0, COUNT), (200, 10, COUNT), (200, 10, COUNT)]).await;
        let lb = std::sync::Arc::new(super::Lb::with_base(&format!("http://{addr}"), String::new()));
        lb.listen_count("first", super::Prio::Command).await.unwrap();
        let bg = tokio::spawn({
            let lb = lb.clone();
            async move { lb.listen_count("bg", super::Prio::Background).await.unwrap() }
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        lb.listen_count("cmd", super::Prio::Command).await.unwrap();
        bg.await.unwrap();
        let order: Vec<String> = server.await.unwrap().into_iter().map(|(_, p)| p).collect();
        assert_eq!(order, ["/1/user/first/listen-count", "/1/user/cmd/listen-count", "/1/user/bg/listen-count"]);
    }

    #[test]
    fn long_names_are_clamped() {
        let long = "ä".repeat(3000);
        let json = serde_json::json!({"artist_name": long, "track_name": "x", "release_name": long});
        let m: super::TrackMetadata = serde_json::from_value(json).unwrap();
        assert_eq!(m.artist_name.chars().count(), super::MAX_NAME_CHARS);
        assert_eq!(m.release_name.unwrap().chars().count(), super::MAX_NAME_CHARS);
        assert_eq!(m.track_name, "x");
    }

    #[test]
    fn names_are_canonical_across_clients() {
        let meta = |v: serde_json::Value| serde_json::from_value::<super::TrackMetadata>(v).unwrap();
        // LB mapping: first credit + MusicBrainz track title.
        let m = meta(serde_json::json!({"artist_name": "Röyksopp feat. Susanne Sundfør", "track_name": "Tell Him - 2022 Remaster",
            "mbid_mapping": {"artists": [{"artist_credit_name": "Röyksopp"}, {"artist_credit_name": "Susanne Sundfør"}], "recording_name": "Tell Him"}}));
        assert_eq!((m.artist_name.as_str(), m.track_name.as_str()), ("Röyksopp", "Tell Him"));
        // No mapping, but the client's list is there.
        let m = meta(serde_json::json!({"artist_name": "Röyksopp, Susanne Sundfør", "track_name": "Tell Him (feat. Susanne Sundfør)",
            "additional_info": {"artist_names": ["Röyksopp", "Susanne Sundfør"]}}));
        assert_eq!((m.artist_name.as_str(), m.track_name.as_str()), ("Röyksopp", "Tell Him"));
        // Neither; a broken additional_info doesn't drop the listen.
        let m = meta(serde_json::json!({"artist_name": "Röyksopp ft. Susanne Sundfør", "track_name": "Tell Him",
            "release_name": "Profound Mysteries II (Deluxe Edition)", "additional_info": {"artist_names": 5}}));
        assert_eq!((m.artist_name.as_str(), m.release_name.as_deref()), ("Röyksopp", Some("Profound Mysteries II")));

        assert_eq!(super::artist_key("Simon & Garfunkel"), "Simon & Garfunkel");
        assert_eq!(super::artist_key("Tyler, The Creator"), "Tyler, The Creator");
        assert_eq!(super::title_key("Song (Live) [2011 Remastered Version]"), "Song (Live)");
        assert_eq!(super::title_key("Song - Remastered 2009"), "Song");
        assert_eq!(super::title_key("Song (with Justin Bieber)"), "Song");
        assert_eq!(super::title_key("Song - Live"), "Song - Live");
        assert_eq!(super::title_key("(Remastered)"), "(Remastered)");
        assert_eq!(super::album_key("Album [Expanded Edition]"), "Album");
    }

    #[test]
    fn mapping_ids_lengths_and_facts() {
        let meta = |v: serde_json::Value| serde_json::from_value::<super::TrackMetadata>(v).unwrap();
        let (a, r) = ("8F6BD1E4-fbe1-4f50-aa9b-94c450ec0f11", "e97f805a-ab48-4c52-855e-07049142113d");
        let m = meta(serde_json::json!({"artist_name": "Portishead", "track_name": "Roads",
            "mbid_mapping": {"artists": [{"artist_credit_name": "Portishead", "artist_mbid": a}], "recording_name": "Roads", "recording_mbid": r},
            "additional_info": {"duration_ms": 305_000}}));
        assert_eq!((m.artist_mbid.as_deref(), m.recording_mbid.as_deref(), m.length_ms), (Some(a.to_lowercase().as_str()), Some(r), Some(305_000)));
        // A recording MBID is usable even when its mapped title is missing.
        let m = meta(serde_json::json!({"artist_name": "X", "track_name": "Y", "mbid_mapping": {"recording_mbid": r, "artists": [{"artist_mbid": a}]},
            "additional_info": {"duration": 200}}));
        assert_eq!((m.artist_mbid, m.recording_mbid, m.length_ms), (None, Some(r.to_owned()), Some(200_000)));
        let m = meta(serde_json::json!({"artist_name": "X", "track_name": "Y", "mbid_mapping": {"recording_name": "Y", "recording_mbid": "'; DROP"},
            "additional_info": {"duration_ms": -5}}));
        assert_eq!((m.recording_mbid, m.length_ms), (None, None));
        assert_eq!(super::uuid(&serde_json::json!("e97f805a-ab48-4c52-855e-07049142113")), None, "too short");

        assert_eq!(super::date_number("1994-08-22"), Some(19_940_822));
        assert_eq!(super::date_number("1994-08"), Some(19_940_800));
        assert_eq!(super::date_number("1994"), Some(19_940_000));
        assert_eq!(super::date_number("199x"), None);
        assert_eq!(super::date_number("1994-13-01"), None);
        let f = super::RecordingFacts::from(&serde_json::json!({"recording": {"length": 373_133, "first_release_date": "1994-08-22"}, "release": {"year": 1997}}));
        assert_eq!(f, super::RecordingFacts { length_ms: 373_133, released: 19_940_822 });
        let f = super::RecordingFacts::from(&serde_json::json!({"recording": {}, "release": {"year": 1997}}));
        assert_eq!(f, super::RecordingFacts { length_ms: 0, released: 19_970_000 });
    }

    /// A lookup result is only kept when it is credited to our artist: the whole name, or the first of several
    /// credited artists. "Eden" must not take the ids of "Edenbridge" or "Eden Project", which would be stored for good.
    #[tokio::test]
    async fn lookup_needs_the_whole_artist_name() {
        const FOUND: &str = r#"[{"index": 0, "artist_credit_name": "Edenbridge", "artist_mbids": ["x"], "recording_mbid": "r0"},
            {"index": 1, "artist_credit_name": "Eden & Someone", "artist_mbids": ["y", "y2"], "recording_mbid": "r1"},
            {"index": 2, "artist_credit_name": "eden", "artist_mbids": ["z"], "recording_mbid": "r2"},
            {"index": 3, "artist_credit_name": "Eden Project", "artist_mbids": ["p"], "recording_mbid": "r3"},
            {"index": 4, "artist_credit_name": "Florence and the Machine", "artist_mbids": ["f"], "recording_mbid": "r4"},
            {"index": 5, "artist_credit_name": "Simon & Garfunkel", "artist_mbids": ["s"], "recording_mbid": "r5"},
            {"index": 6, "artist_credit_name": "Earth, Wind & Fire with The Emotions", "artist_mbids": ["e", "e2"], "recording_mbid": "r6"},
            {"index": 7, "artist_credit_name": "Eden Project & Someone", "artist_mbids": ["q", "q2"], "recording_mbid": "r7"},
            {"index": 8, "artist_credit_name": "Eden × Someone", "artist_mbids": ["m", "m2"], "recording_mbid": "r8"},
            {"index": 9, "artist_credit_name": "Eden / Someone", "artist_mbids": ["n", "n2"], "recording_mbid": "r9"},
            {"index": 10, "artist_credit_name": "Eden's Crew & Someone", "artist_mbids": ["c", "c2"], "recording_mbid": "r10"}]"#;
        let (addr, server) = fake_lb(&[(200, 10, FOUND)]).await;
        let lb = super::Lb::with_base(&format!("http://{addr}"), String::new());
        let items = [
            ("Eden", "Wake Up", None),
            ("Eden", "Duet", None),
            ("Eden", "Solo", None),
            ("Eden", "Gravity", None),
            ("Florence", "Dog Days", None),
            ("Simon & Garfunkel", "The Boxer", None),
            ("Earth, Wind & Fire", "Boogie Wonderland", None),
            ("Eden", "Together", None),
            ("Eden", "Collab", None),
            ("Eden", "Split", None),
            ("Eden", "Crew", None),
        ];
        let found = lb.lookup_many(&items).await.unwrap();
        assert_eq!(found.iter().map(|r| r["recording_mbid"].as_str()).collect::<Vec<_>>(), [None, Some("r1"), Some("r2"), None, None, Some("r5"), Some("r6"), None, Some("r8"), Some("r9"), None]);
        server.await.unwrap();
    }

    /// Popularity and facts come back keyed by id; ids LB has no data for are left out.
    #[tokio::test]
    async fn popularity_and_facts_by_id() {
        const POP: &str = r#"[{"recording_mbid": "AA", "total_listen_count": 1000, "total_user_count": 10},
            {"recording_mbid": "bb", "total_listen_count": null, "total_user_count": null}]"#;
        const FACTS: &str = r#"{"aa": {"recording": {"length": 1000}, "release": {"year": 2001}}}"#;
        let (addr, server) = fake_lb(&[(200, 10, POP), (200, 10, FACTS)]).await;
        let lb = super::Lb::with_base(&format!("http://{addr}"), String::new());
        let pop = lb.popularity("recording", &["aa", "bb"]).await.unwrap();
        assert_eq!(pop, std::collections::HashMap::from([("aa".to_owned(), (10, 1000))]));
        let facts = lb.recording_facts(&["aa", "bb"]).await.unwrap();
        assert_eq!(facts.len(), 1);
        assert_eq!(facts["aa"], super::RecordingFacts { length_ms: 1000, released: 20_010_000 });
        let paths: Vec<String> = server.await.unwrap().into_iter().map(|(_, p)| p).collect();
        assert_eq!(paths, ["/1/popularity/recording", "/1/metadata/recording/"]);
    }

    #[test]
    fn featured_candidates_need_a_cover() {
        let (r1, r2, r3) = ("00000000-0000-0000-0000-000000000001", "00000000-0000-0000-0000-000000000002", "00000000-0000-0000-0000-000000000003");
        let listens = serde_json::json!({"payload": {"listens": [
            {"track_metadata": {"artist_name": "A", "release_name": "X", "mbid_mapping": {"caa_id": 7, "caa_release_mbid": r1, "release_group_mbid": "g1"}}},
            {"track_metadata": {"artist_name": "A", "release_name": "X", "mbid_mapping": {"caa_id": 7, "caa_release_mbid": r1}}},
            {"track_metadata": {"artist_name": "B", "release_name": "Y", "mbid_mapping": {"release_mbid": r2}}},
            {"track_metadata": {"artist_name": "C", "track_name": "Z"}},
        ]}});
        let album = |g: &str, r: &str, id: i64, label: &str| super::FeaturedAlbum {
            release_group: g.into(),
            cover: format!("https://coverartarchive.org/release/{r}/{id}-1200.jpg"),
            label: label.into(),
        };
        assert_eq!(super::featured_candidates(&listens), [album("g1", r1, 7, "X - A")]);
        let stats = serde_json::json!({"payload": {"release_groups": [
            {"artist_name": "P", "release_group_name": "Q", "caa_id": 9, "caa_release_mbid": r3, "release_group_mbid": "g3"},
        ]}});
        assert_eq!(super::featured_candidates(&stats), [album("g3", r3, 9, "Q - P")]);
        assert!(super::featured_candidates(&serde_json::Value::Null).is_empty());
    }

    #[test]
    fn review_cases() {
        // MusicBrainz writes ’, clients write '.
        assert_eq!(super::title_key("Don’t Stop Me Now"), super::title_key("Don't Stop Me Now"));
        assert_eq!(super::artist_key("Guns N’ Roses"), super::artist_key("Guns N' Roses"));
        assert_eq!(super::title_key("Song - Live / Remastered 2011"), "Song - Live / Remastered 2011");
        assert_eq!(super::title_key("Song (Live) [Remix Remastered]"), "Song (Live) [Remix Remastered]");
        assert_eq!(super::title_key("Song (Feathers)"), "Song (Feathers)");
        assert_eq!(super::title_key("Song (feat. A (B))"), "Song");
        assert_eq!(super::title_key("Song (feat. A (B)) (Live)"), "Song (Live)");
        assert_eq!(super::title_key("Song (feat. Clive Davis)"), "Song");
        assert_eq!(super::title_key("Song (with Lil Demon)"), "Song");
    }

    #[test]
    fn decode_cover_formats_and_limits() -> anyhow::Result<()> {
        let mut indexed = Vec::new();
        let mut enc = png::Encoder::new(&mut indexed, 2, 2);
        enc.set_color(png::ColorType::Indexed);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_palette(&[10, 20, 30, 40, 50, 60]);
        let mut w = enc.write_header()?;
        w.write_image_data(&[0, 1, 1, 0])?;
        w.finish()?;
        assert_eq!(super::decode_cover("image/png", &indexed)?.pixel(0, 0).unwrap().red(), 10);

        let mut oversize = Vec::new();
        png::Encoder::new(&mut oversize, 1201, 1).write_header()?.write_image_data(&vec![0; 1201])?;
        assert!(super::decode_cover("image/png", &oversize).is_err());
        Ok(())
    }
}
