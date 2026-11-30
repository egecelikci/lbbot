//! Discord side: prefix and slash commands are parsed into the same `Cmd` and run by `run`.

use std::{collections::{HashMap, HashSet}, sync::{Arc, RwLock, atomic::{AtomicU64, Ordering}}, time::{Duration, Instant}};

use anyhow::Result;
use serde_json::Value;
use twilight_gateway::{Event, MessageSender};
use twilight_http::Client;
use twilight_model::{
    application::{
        command::{Command, CommandType},
        interaction::{
            Interaction, InteractionContextType, InteractionData, InteractionType,
            application_command::{CommandData, CommandOptionValue},
            modal::ModalInteractionComponent,
        },
    },
    channel::{
        Message,
        message::{
            Component, Embed, MessageFlags,
            component::{ActionRow, Button, ButtonStyle, Label, TextDisplay, TextInput, TextInputStyle},
        },
    },
    gateway::payload::outgoing::RequestGuildMembers,
    guild::Permissions,
    http::interaction::{InteractionResponse, InteractionResponseData, InteractionResponseType},
    id::{AnonymizableId, Id, marker::{ApplicationMarker, GuildMarker}},
    oauth::ApplicationIntegrationType,
    user::User,
};
use twilight_util::builder::{
    interaction_response::{ChannelMessageBuilder, ModalBuilder},
    command::{BooleanBuilder, CommandBuilder, IntegerBuilder, StringBuilder, UserBuilder},
    embed::{EmbedAuthorBuilder, EmbedBuilder, EmbedFooterBuilder, ImageSource},
};

use crate::{card::{V2, card}, db::{Db, IdentityMatch, Kind}, ingest::Ingest};

const DEFAULT_PREFIX: &str = ",";
const SETTINGS: &str = "[listenbrainz.org/settings](https://listenbrainz.org/settings/)";
pub(crate) const COLOR: u32 = 0x353070;

pub struct Bot {
    pub http: Arc<Client>,
    pub app_id: Id<ApplicationMarker>,
    pub ingest: Arc<Ingest>,
    pub prefixes: RwLock<HashMap<i64, String>>,
    /// For the WhoKnows title; filled by GUILD_CREATE.
    pub guild_names: RwLock<HashMap<i64, String>>,
    /// Card image/tag cache, so popular artists don't fill the MusicBrainz queue.
    pub art_cache: std::sync::Mutex<HashMap<ArtKey, (std::time::Instant, Art)>>,
    /// LB popularity by (entity, mbid): `None` = LB has no stats for it yet (see `meta`).
    pub popularity_cache: std::sync::Mutex<PopularityCache>,
    pub featured: Arc<crate::featured::Featured>,
    /// Discord id of the application owner, for owner-only commands.
    pub owner: Option<i64>,
    /// Charts per Discord id in the current window (see `chart::allow`).
    pub chart_uses: std::sync::Mutex<HashMap<i64, (std::time::Instant, u8)>>,
    /// Autocomplete lists per Discord id (see `suggest`).
    pub suggest_cache: crate::suggest::Cache,
    pub members: std::sync::Mutex<HashMap<i64, Arc<tokio::sync::Mutex<MemberState>>>>,
    pub chart_cache: crate::chart::ChartCache,
    pub chart_slots: tokio::sync::Semaphore,
    pub roster_gate: std::sync::Mutex<RosterGate>,
    pub index_notifications: Arc<std::sync::Mutex<HashSet<i64>>>,
}

struct IndexNotification {
    pending: Arc<std::sync::Mutex<HashSet<i64>>>,
    discord_hash: i64,
}

impl Drop for IndexNotification {
    fn drop(&mut self) {
        self.pending.lock().unwrap().remove(&self.discord_hash);
    }
}

/// (artist, album or track name, (playing track name, its mapping))
pub(crate) type Subject = (String, Option<String>, (Option<String>, Value));

pub type PopularityCache = HashMap<(&'static str, String), (std::time::Instant, CachedPopularity)>;

#[derive(Clone, Copy)]
pub struct CachedPopularity {
    pub counts: Option<(i64, i64)>,
    pub checked_below_minimum: bool,
}

const COMMAND_MEMBERSHIP_TTL: Duration = Duration::from_secs(15 * 60);

#[derive(Default)]
pub(crate) struct MemberState {
    refresh: Option<MemberRefresh>,
    departures: HashMap<i64, Instant>,
    refreshed: Option<Instant>,
    known: HashMap<i64, String>,
}

impl MemberState {
    fn accepts_command(&self, user: i64, received: Instant) -> bool {
        received.elapsed() < COMMAND_MEMBERSHIP_TTL
            && self.refreshed.is_none_or(|completed| completed < received)
            && self.departures.get(&user).is_none_or(|left| *left < received)
    }
}

#[derive(Default)]
pub(crate) struct RosterGate {
    pending: HashMap<i64, usize>,
    ready: HashMap<i64, u64>,
    revision: u64,
    repairs: HashMap<i64, (Instant, Repair)>,
    cleanup: HashSet<i64>,
    recovery_lifecycle: HashMap<i64, Instant>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Repair {
    Refresh,
    Overflow,
    Join(String),
    Unavailable,
    Leave,
}

impl Repair {
    fn coalesces(&self) -> bool {
        *self != Self::Refresh
    }
}

impl RosterGate {
    pub(crate) fn enqueue(&mut self, guild: i64, invalidate: bool) {
        *self.pending.entry(guild).or_default() += 1;
        self.revision += 1;
        if invalidate {
            self.ready.remove(&guild);
        } else if let Some(revision) = self.ready.get_mut(&guild) {
            *revision = self.revision;
        }
    }

    pub(crate) fn complete(&mut self, guild: i64) {
        if let Some(n) = self.pending.get_mut(&guild) {
            *n -= 1;
            if *n == 0 {
                self.pending.remove(&guild);
            }
        }
    }

    pub(crate) fn recover_event(&mut self, guild: i64, event: &Event, received: Instant) {
        use twilight_model::gateway::payload::incoming::GuildCreate;
        let repair = match event {
            Event::GuildCreate(g) => match &**g {
                GuildCreate::Available(g) => Repair::Join(g.name.clone()),
                GuildCreate::Unavailable(_) => Repair::Unavailable,
            },
            Event::GuildDelete(g) if g.unavailable.unwrap_or(false) => Repair::Unavailable,
            Event::GuildDelete(_) => Repair::Leave,
            _ if self.coalescing(guild) => return,
            _ => Repair::Overflow,
        };
        self.schedule_recovery(guild, repair, received);
    }

    fn schedule_recovery(&mut self, guild: i64, repair: Repair, received: Instant) {
        if repair == Repair::Leave {
            self.cleanup.insert(guild);
        }
        self.ready.remove(&guild);
        if repair != Repair::Overflow {
            if self.recovery_lifecycle.get(&guild).is_some_and(|&latest| latest > received) {
                return;
            }
            self.recovery_lifecycle.insert(guild, received);
        }
        self.repairs.insert(guild, (Instant::now(), repair));
    }

    pub(crate) fn coalescing(&self, guild: i64) -> bool {
        self.cleanup.contains(&guild) || self.repairs.get(&guild).is_some_and(|(_, repair)| repair.coalesces())
    }

    fn retry(&mut self, guild: i64, repair: Repair, cleanup: bool) {
        if cleanup || repair == Repair::Leave {
            self.cleanup.insert(guild);
        }
        self.ready.remove(&guild);
        let due = Instant::now() + Duration::from_secs(5);
        match self.repairs.entry(guild) {
            std::collections::hash_map::Entry::Occupied(mut entry)
                if !entry.get().1.coalesces() || (cleanup && entry.get().1 == Repair::Overflow) =>
            {
                let deadline = entry.get().0.min(due);
                entry.insert((deadline, repair));
            }
            std::collections::hash_map::Entry::Vacant(entry) => { entry.insert((due, repair)); }
            _ => {}
        }
    }

    pub(crate) fn next_repair(&mut self, shard: u32, total: u32, active: &HashSet<i64>) -> Option<(i64, Repair, bool)> {
        let (&guild, _) = self.repairs.iter().filter(|(guild, (due, _))| {
            (**guild as u64 >> 22) % u64::from(total) == u64::from(shard)
                && !active.contains(guild)
                && *due <= Instant::now()
                && !self.pending.contains_key(guild)
        }).min_by_key(|(_, (due, _))| *due)?;
        let (_, repair) = self.repairs.remove(&guild)?;
        self.recovery_lifecycle.remove(&guild);
        Some((guild, repair, self.cleanup.remove(&guild)))
    }

    fn mark_ready(&mut self, guild: i64) {
        if self.coalescing(guild) { return; }
        self.repairs.remove(&guild);
        self.revision += 1;
        self.ready.insert(guild, self.revision);
    }

    fn ticket(&self, guild: i64) -> Option<u64> {
        if self.pending.contains_key(&guild) {
            return None;
        }
        self.ready.get(&guild).copied()
    }
}

struct MemberRefresh {
    nonce: String,
    started: Instant,
    chunks: HashSet<u32>,
    members: HashMap<i64, String>,
    changes: HashMap<i64, Option<String>>,
}

impl MemberRefresh {
    fn complete(&mut self, index: u32, count: u32, members: impl IntoIterator<Item = (i64, String)>) -> bool {
        if index >= count || !self.chunks.insert(index) {
            return false;
        }
        self.members.extend(members);
        if self.chunks.len() != count as usize {
            return false;
        }
        for (id, name) in self.changes.drain() {
            if let Some(name) = name {
                self.members.insert(id, name);
            } else {
                self.members.remove(&id);
            }
        }
        true
    }
}

/// (kind, lowercase artist, lowercase album/track)
pub type ArtKey = (Kind, String, String);
/// Card extras: cover, tags and the entity's ListenBrainz page.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Art {
    pub cover: Option<String>,
    pub tags: Option<String>,
    pub url: Option<String>,
}
/// For each in-memory cache: card images and tags, popularity.
pub(crate) const ART_TTL: std::time::Duration = std::time::Duration::from_secs(24 * 3600);
const ART_CACHE_MAX: usize = 10_000;

#[derive(Debug, PartialEq)]
enum Cmd {
    Login,
    Update,
    Np,
    Wk { kind: Kind, global: bool, query: Option<String> },
    Prefix(Option<String>),
    Privacy,
    Remove { confirm: bool },
    Help,
    RefreshMembers,
    /// Show (`None`) or set the time zone the history commands use.
    Timezone(Option<String>),
    /// Owner only, text only: ban the current avatar's album and pick another one.
    FeaturedBlock,
    /// Commands computed from the stored history; `arg` is the rest of the text, parsed by each command.
    Hist { cmd: Hc, kind: Kind, arg: String },
    /// An image chart; `artist` is a name still to look up, `private` the slash option.
    Chart { chart: crate::chart::Chart, artist: Option<String>, private: bool },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Hc {
    Overview,
    Streak,
    Streaks,
    Gaps,
    Discoveries,
    DiscoveryDate,
    LastListened,
    Pace,
    ArtistPace,
    Milestone,
    Year,
    Recap,
    Taste,
    Affinity,
    Iceberg,
    Receipt,
    Overdue,
    Comebacks,
    OnThisDay,
    Movers,
    Growth,
    Obsessions,
    Hidden,
    Obscurity,
    ServerIceberg,
    Decades,
    ListeningTime,
    Clock,
    Unlinked,
}

pub(crate) struct Ctx {
    received: Instant,
    pub discord_id: i64,
    pub guild: Option<i64>,
    pub name: String,
}

/// A reply: one embed, plus buttons and files for the commands that have them.
pub(crate) struct Out {
    pub embed: Embed,
    pub components: Vec<Component>,
    pub files: Vec<twilight_model::http::attachment::Attachment>,
}

impl From<Embed> for Out {
    fn from(embed: Embed) -> Self {
        Self { embed, components: Vec::new(), files: Vec::new() }
    }
}

impl Out {
    pub(crate) fn card(&self) -> Vec<Component> {
        card(&self.embed, &self.components)
    }
}

fn failed(e: anyhow::Error) -> Out {
    error_reply(e).into()
}

/// fmbot's "Connect Last.fm account": the button opens the same token form as `/login`.
pub(crate) fn login_first() -> Out {
    let embed = reply(format!("Connect your ListenBrainz account first. You'll need your **User token** from {SETTINGS}."));
    let button = Component::Button(Button {
        custom_id: Some(LOGIN_BUTTON.into()),
        disabled: false,
        emoji: None,
        id: None,
        label: Some("Connect ListenBrainz account".into()),
        sku_id: None,
        style: ButtonStyle::Primary,
        url: None,
    });
    Out { embed, components: vec![Component::ActionRow(ActionRow { components: vec![button], id: None })], files: Vec::new() }
}

const LOGIN_BUTTON: &str = "login";

pub(crate) fn reply(text: impl Into<String>) -> Embed {
    EmbedBuilder::new().color(COLOR).description(text).build()
}

/// fmbot's text aliases.
fn parse_text(word: &str, rest: &str) -> Option<Cmd> {
    let query = (!rest.is_empty()).then(|| rest.to_owned());
    let wk = |kind, global| Some(Cmd::Wk { kind, global, query: query.clone() });
    let hist = |cmd, kind| Some(Cmd::Hist { cmd, kind, arg: rest.to_owned() });
    let chart = |kind, arg: &str| {
        let (chart, artist) = crate::chart::parse(kind, arg);
        Some(Cmd::Chart { chart, artist, private: false })
    };
    match word {
        "chart" | "c" | "topster" | "topsters" => chart(Kind::Album, rest),
        "aoty" | "albumsoftheyear" | "albumoftheyear" => chart(Kind::Album, &format!("aoty {rest}")),
        "aotd" | "albumsofthedecade" | "albumofthedecade" => chart(Kind::Album, &format!("aotd {rest}")),
        "artistchart" | "ac" | "top" | "ca" | "chartartist" | "chartartists" | "artistcharts" => chart(Kind::Artist, rest),
        "trackchart" | "tc" | "charttrack" | "charttracks" | "trackcharts" => chart(Kind::Track, rest),
        "overview" | "o" | "ov" => hist(Hc::Overview, Kind::Artist),
        "streak" | "str" | "combo" | "cb" => hist(Hc::Streak, Kind::Artist),
        "streaks" | "combos" | "streakhistory" => hist(Hc::Streaks, Kind::Artist),
        "gaps" | "gap" => hist(Hc::Gaps, Kind::Artist),
        "discoveries" | "discovered" | "discovery" => hist(Hc::Discoveries, Kind::Artist),
        "discoverydate" | "dd" | "firstlistened" => hist(Hc::DiscoveryDate, Kind::Artist),
        "albumdiscoverydate" | "dda" => hist(Hc::DiscoveryDate, Kind::Album),
        "trackdiscoverydate" | "ddt" => hist(Hc::DiscoveryDate, Kind::Track),
        "lastlistened" | "ll" | "lastplayed" => hist(Hc::LastListened, Kind::Artist),
        "albumlastlistened" | "lla" => hist(Hc::LastListened, Kind::Album),
        "tracklastlistened" | "llt" => hist(Hc::LastListened, Kind::Track),
        "pace" | "pc" => hist(Hc::Pace, Kind::Artist),
        "artistpace" | "apc" | "apace" => hist(Hc::ArtistPace, Kind::Artist),
        "milestone" | "ms" | "mls" => hist(Hc::Milestone, Kind::Artist),
        "year" | "yr" | "yearoverview" => hist(Hc::Year, Kind::Artist),
        "recap" | "rc" => hist(Hc::Recap, Kind::Artist),
        "taste" | "t" | "tst" => hist(Hc::Taste, Kind::Artist),
        "affinity" | "aff" | "neighbors" | "n" => hist(Hc::Affinity, Kind::Artist),
        "iceberg" | "ice" | "icebergify" | "berg" => hist(Hc::Iceberg, Kind::Artist),
        "receipt" | "rcpt" | "receiptify" => hist(Hc::Receipt, Kind::Artist),
        "overdue" | "od" | "missed" => hist(Hc::Overdue, Kind::Track),
        "comebacks" | "comeback" | "returns" => hist(Hc::Comebacks, Kind::Artist),
        "onthisday" | "otd" | "today" => hist(Hc::OnThisDay, Kind::Artist),
        "movers" | "climbers" | "mv" => hist(Hc::Movers, Kind::Artist),
        "growth" | "gr" | "listenchart" => hist(Hc::Growth, Kind::Artist),
        "obsessions" | "obsession" | "binges" => hist(Hc::Obsessions, Kind::Track),
        "hidden" | "gems" | "underrated" => hist(Hc::Hidden, Kind::Track),
        "obscurity" | "underground" | "ug" => hist(Hc::Obscurity, Kind::Artist),
        "servericeberg" | "sice" | "serverberg" => hist(Hc::ServerIceberg, Kind::Artist),
        "decades" | "decade" | "eras" => hist(Hc::Decades, Kind::Track),
        "listeningtime" | "lt" | "playtime" => hist(Hc::ListeningTime, Kind::Artist),
        "clock" | "hours" | "when" => hist(Hc::Clock, Kind::Artist),
        "unlinked" | "unmapped" => hist(Hc::Unlinked, Kind::Track),
        "timezone" | "tz" | "settimezone" => Some(Cmd::Timezone(query.clone())),
        "login" | "set" | "setusername" | "connect" => Some(Cmd::Login),
        "update" | "u" => Some(Cmd::Update),
        "np" | "nowplaying" => Some(Cmd::Np),
        "whoknows" | "w" | "wk" | "thosewhoknow" => wk(Kind::Artist, false),
        "whoknowsalbum" | "wa" | "wka" | "wkab" | "wab" | "wkal" | "wkalbum" => wk(Kind::Album, false),
        "whoknowstrack" | "wt" | "wkt" | "wktr" | "wtr" | "wktrack" => wk(Kind::Track, false),
        "globalwhoknows" | "gw" | "gwk" | "globalwk" => wk(Kind::Artist, true),
        "globalwhoknowsalbum" | "gwa" | "gwka" | "gwab" | "gwkab" | "globalwka" | "globalwkalbum" => wk(Kind::Album, true),
        "globalwhoknowstrack" | "gwt" | "gwkt" | "gwtr" | "gwktr" | "globalwkt" | "globalwktrack" => wk(Kind::Track, true),
        "prefix" => Some(Cmd::Prefix(None)),
        "privacy" => Some(Cmd::Privacy),
        "remove" | "delete" | "removedata" | "deletedata" | "logout" => Some(Cmd::Remove { confirm: rest == "confirm" }),
        "help" => Some(Cmd::Help),
        "refreshmembers" => Some(Cmd::RefreshMembers),
        "featured" if rest == "block" => Some(Cmd::FeaturedBlock),
        _ => None,
    }
}

/// Slash commands that depend on a server's member list or custom prefix and are hidden in DMs.
const SERVER_ONLY_SLASH: [&str; 8] = [
    "wk", "wkalbum", "wktrack", "prefix", "refreshmembers", "taste", "affinity", "servericeberg",
];

pub fn slash_commands(user_install: bool) -> Vec<Command> {
    let cmd = |name: &str, desc: &str| CommandBuilder::new(name, desc, CommandType::ChatInput);
    let query = |desc: &str| StringBuilder::new("query", desc).required(false).autocomplete(true);
    let mut out = vec![
        cmd("login", "Connect your ListenBrainz account").build(),
        cmd("update", "Fetch your latest listens").build(),
        cmd("np", "Your current or last played track").build(),
        cmd("wk", "Who listens to an artist in this server").option(query("Artist")).build(),
        cmd("wkalbum", "Who listens to an album in this server").option(query("Artist - Album")).build(),
        cmd("wktrack", "Who listens to a track in this server").option(query("Artist - Track")).build(),
        cmd("gwk", "Who listens to an artist across the bot").option(query("Artist")).build(),
        cmd("gwkalbum", "Who listens to an album across the bot").option(query("Artist - Album")).build(),
        cmd("gwktrack", "Who listens to a track across the bot").option(query("Artist - Track")).build(),
        cmd("prefix", "Change the text command prefix for this server")
            .option(StringBuilder::new("prefix", "New prefix (up to 5 characters)").required(true))
            .default_member_permissions(Permissions::MANAGE_GUILD)
            .build(),
        cmd("privacy", "Show or hide yourself in global WhoKnows").build(),
        cmd("remove", "Delete your account and all your data")
            .option(BooleanBuilder::new("confirm", "Confirm the deletion").required(true))
            .build(),
        cmd("help", "List of commands").build(),
        cmd("refreshmembers", "Reload this server's member list from Discord")
            .default_member_permissions(Permissions::MANAGE_GUILD)
            .build(),
        cmd("timezone", "Set the time zone your days and hours are counted in")
            .option(StringBuilder::new("zone", "City or time zone, e.g. Istanbul").required(false).autocomplete(true))
            .build(),
    ];
    let period = || StringBuilder::new("time-period", "Time period").required(false).choices(PERIOD_CHOICES);
    let kind = || StringBuilder::new("type", "Artists, albums or tracks (default: artists)").required(false).choices(KIND_CHOICES);
    let this_year = crate::stats::civil(crate::hist::now().div_euclid(crate::stats::DAY)).0;
    let years = || (this_year - 24..=this_year).rev().map(|y| (y.to_string(), y));
    for (name, desc) in HIST_SLASH {
        let mut c = cmd(name, desc);
        match name {
            "streaks" | "gaps" | "overdue" => c = c.option(kind()),
            "discoveries" | "comebacks" | "movers" => c = c.option(period()).option(kind()),
            "discoverydate" | "lastlistened" => {
                c = c.option(kind()).option(StringBuilder::new("query", "Artist, or Artist - Name (default: what you're playing)").required(false).autocomplete(true))
            }
            "pace" => c = c.option(IntegerBuilder::new("goal", "Play count to reach (default: the next round number)").min_value(1).required(false).autocomplete(true)).option(period()),
            "artistpace" => {
                c = c
                    .option(StringBuilder::new("artist", "Artist (default: what you're playing)").required(false).autocomplete(true))
                    .option(IntegerBuilder::new("goal", "Play count to reach (default: the next round number)").min_value(1).required(false).autocomplete(true))
            }
            "milestone" => c = c.option(IntegerBuilder::new("number", "Listen number (default: your last round milestone)").min_value(1).required(false).autocomplete(true)),
            // Discord allows 25 choices; older years still work with the text command.
            "year" => c = c.option(IntegerBuilder::new("year", "Year (default: this year)").required(false).choices(years())),
            "taste" => c = c.option(UserBuilder::new("user", "Who to compare with").required(true)).option(period()),
            "recap" | "iceberg" | "receipt" | "hidden" | "obscurity" | "decades" | "listeningtime" | "clock" => c = c.option(period()),
            "growth" => {
                c = c
                    .option(IntegerBuilder::new("year", "Plays per month of this year (default: plays per year)").required(false).choices(years()))
                    .option(StringBuilder::new("artist", "Only this artist").required(false).autocomplete(true))
            }
            _ => {}
        }
        out.push(c.build());
    }
    out.push(crate::chart::slash_command());
    let dm_contexts = if user_install {
        vec![InteractionContextType::Guild, InteractionContextType::BotDm, InteractionContextType::PrivateChannel]
    } else {
        vec![InteractionContextType::Guild, InteractionContextType::BotDm]
    };
    let dm_integrations = if user_install {
        vec![ApplicationIntegrationType::GuildInstall, ApplicationIntegrationType::UserInstall]
    } else {
        vec![ApplicationIntegrationType::GuildInstall]
    };
    for command in &mut out {
        if SERVER_ONLY_SLASH.contains(&command.name.as_str()) {
            command.contexts = Some(vec![InteractionContextType::Guild]);
            command.integration_types = Some(vec![ApplicationIntegrationType::GuildInstall]);
        } else {
            command.contexts = Some(dm_contexts.clone());
            command.integration_types = Some(dm_integrations.clone());
        }
    }
    out
}

/// Slash values are words the text parser (`stats::period`) reads.
const PERIOD_CHOICES: [(&str, &str); 6] =
    [("Weekly", "week"), ("Monthly", "month"), ("Quarterly", "quarter"), ("Half-yearly", "half"), ("Yearly", "year"), ("All time", "all")];
const KIND_CHOICES: [(&str, &str); 3] = [("Artists", "artist"), ("Albums", "album"), ("Tracks", "track")];

/// Slash versions of the history commands: (name, description).
const HIST_SLASH: [(&str, &str); 29] = [
    ("overview", "Your last days: plays, genres and top artist, album and track per day"),
    ("streak", "Your current artist, album and track streak"),
    ("streaks", "Your longest streaks"),
    ("gaps", "What you came back to after the longest break"),
    ("discoveries", "Artists you discovered recently"),
    ("discoverydate", "When you first listened to something"),
    ("lastlistened", "When you last listened to something"),
    ("pace", "When you'll reach a play count"),
    ("artistpace", "When you'll reach a play count for an artist"),
    ("milestone", "Your nth listen"),
    ("year", "Your year in music"),
    ("recap", "Summary of a period"),
    ("taste", "Compare your taste with someone"),
    ("affinity", "Who in this server listens most like you"),
    ("iceberg", "Your artists by how known they are on ListenBrainz"),
    ("receipt", "Your top tracks as a receipt"),
    ("overdue", "What you used to play often and haven't lately"),
    ("comebacks", "What you came back to after a break"),
    ("onthisday", "This day in earlier years, and songs released on it"),
    ("movers", "What climbed your all-time top"),
    ("growth", "Your plays per year, or per month of a year, as a chart"),
    ("obsessions", "Your biggest days with one song, and one-song artists"),
    ("hidden", "Tracks you play that few others on ListenBrainz do"),
    ("obscurity", "How underground your artists are, and who here is most"),
    ("servericeberg", "This server's top artists by how known they are"),
    ("decades", "When the music you play came out, as a chart"),
    ("listeningtime", "How long you listened, by track lengths"),
    ("clock", "When you listen: weekday and hour, as a chart"),
    ("unlinked", "Your top tracks ListenBrainz can't match to MusicBrainz"),
];

fn parse_slash(data: &CommandData) -> Option<Cmd> {
    let string = |name: &str| {
        data.options.iter().find(|o| o.name == name).and_then(|o| match &o.value {
            CommandOptionValue::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
            _ => None,
        })
    };
    let wk = |kind, global| Some(Cmd::Wk { kind, global, query: string("query") });
    match data.name.as_str() {
        "login" => Some(Cmd::Login),
        "update" => Some(Cmd::Update),
        "np" => Some(Cmd::Np),
        "wk" => wk(Kind::Artist, false),
        "wkalbum" => wk(Kind::Album, false),
        "wktrack" => wk(Kind::Track, false),
        "gwk" => wk(Kind::Artist, true),
        "gwkalbum" => wk(Kind::Album, true),
        "gwktrack" => wk(Kind::Track, true),
        "prefix" => Some(Cmd::Prefix(string("prefix"))),
        "privacy" => Some(Cmd::Privacy),
        "remove" => Some(Cmd::Remove {
            confirm: data.options.iter().any(|o| o.name == "confirm" && o.value == CommandOptionValue::Boolean(true)),
        }),
        "help" => Some(Cmd::Help),
        "refreshmembers" => Some(Cmd::RefreshMembers),
        "timezone" => Some(Cmd::Timezone(string("zone"))),
        "chart" => {
            let sub = data.options.first()?;
            let CommandOptionValue::SubCommand(options) = &sub.value else { return None };
            let (chart, artist, private) = crate::chart::from_slash(&sub.name, options);
            Some(Cmd::Chart { chart, artist, private })
        }
        name if HIST_SLASH.iter().any(|(n, ..)| *n == name) => {
            let alias = match (name, string("type").as_deref()) {
                ("discoverydate", Some("album")) => "dda",
                ("discoverydate", Some("track")) => "ddt",
                ("lastlistened", Some("album")) => "lla",
                ("lastlistened", Some("track")) => "llt",
                _ => name,
            };
            if matches!(name, "artistpace" | "growth") {
                // Always "goal/year artist", untrimmed: 0 is "unset" (so "1975" / "50 Cent" stay the artist),
                // and an empty artist is what's playing.
                let key = if name == "growth" { "year" } else { "goal" };
                let num = data.options.iter().find_map(|o| match (o.name.as_str(), &o.value) {
                    (k, CommandOptionValue::Integer(n)) if k == key => Some(*n),
                    _ => None,
                });
                return parse_text(alias, &format!("{} {}", num.unwrap_or(0), string("artist").unwrap_or_default()));
            }
            // Rebuilt as the text command's words; taste reads a leading mention.
            let mut words: Vec<String> = Vec::new();
            for o in &data.options {
                match (o.name.as_str(), &o.value) {
                    ("user", CommandOptionValue::User(id)) => words.insert(0, format!("<@{id}>")),
                    ("type", _) if matches!(name, "discoverydate" | "lastlistened") => {}
                    (_, CommandOptionValue::Integer(n)) => words.push(n.to_string()),
                    (_, CommandOptionValue::String(s)) if !s.trim().is_empty() => words.push(s.trim().to_owned()),
                    _ => {}
                }
            }
            parse_text(alias, words.join(" ").trim())
        }
        _ => None,
    }
}

fn display_name(user: &User, nick: Option<&str>) -> String {
    nick.or(user.global_name.as_deref()).unwrap_or(&user.name).to_owned()
}

/// The server id only when the bot itself is installed there; a user-installed interaction in another server has no roster.
fn interaction_guild(i: &Interaction) -> Option<i64> {
    let guild = i.guild_id?;
    match i.authorizing_integration_owners.guild {
        Some(AnonymizableId::Id(owner)) if owner == guild => Some(guild.get() as i64),
        _ => None,
    }
}

impl Bot {
    pub(crate) fn db(&self) -> &Db {
        &self.ingest.db
    }

    fn reserve_index_notification(&self, discord_hash: i64) -> Option<IndexNotification> {
        self.index_notifications.lock().unwrap().insert(discord_hash).then(|| IndexNotification {
            pending: self.index_notifications.clone(), discord_hash,
        })
    }

    pub(crate) fn reserve_login(&self, event: &Event) -> Option<crate::ingest::BusyGuard> {
        let Event::InteractionCreate(interaction) = event else { return None };
        let Some(InteractionData::ModalSubmit(data)) = &interaction.data else { return None };
        if data.custom_id != "login" {
            return None;
        }
        self.ingest.claim(self.db().1.id(interaction.author_id()?.get() as i64))
    }

    pub async fn handle(self: Arc<Self>, event: Event, sender: MessageSender, received: Instant, login_guard: Option<crate::ingest::BusyGuard>) {
        if matches!(&event, Event::GuildCreate(_) | Event::GuildDelete(_))
            && let Some(guild) = event.guild_id().map(|id| id.get() as i64)
        {
            let mut gate = self.roster_gate.lock().unwrap();
            if gate.coalescing(guild) {
                gate.recover_event(guild, &event, received);
                return;
            }
        }
        let roster = match &event {
            Event::GuildCreate(_) | Event::GuildDelete(_) | Event::MemberChunk(_) | Event::MemberAdd(_) | Event::MemberRemove(_) => event.guild_id(),
            _ => None,
        };
        let leaves = matches!(&event, Event::GuildDelete(g) if !g.unavailable.unwrap_or(false));
        if let Err(e) = self.handle_event(event, &sender, received, login_guard).await {
            if let Some(guild) = roster {
                self.roster_gate.lock().unwrap().retry(guild.get() as i64, if leaves { Repair::Leave } else { Repair::Refresh }, leaves);
            }
            tracing::error!(error = ?e, "event handler failed");
        }
    }

    async fn handle_event(&self, event: Event, sender: &MessageSender, received: Instant, login_guard: Option<crate::ingest::BusyGuard>) -> Result<()> {
        match event {
            Event::MessageCreate(msg) => self.on_message(&msg, received).await,
            Event::InteractionCreate(i) => self.on_interaction(&i, sender, received, login_guard).await,
            Event::GuildCreate(g) => {
                let id = g.id();
                self.roster_gate.lock().unwrap().ready.remove(&(id.get() as i64));
                self.member_state(id.get() as i64).lock_owned().await.refresh = None;
                let twilight_model::gateway::payload::incoming::GuildCreate::Available(g) = &*g else {
                    let mut gate = self.roster_gate.lock().unwrap();
                    if !gate.coalescing(id.get() as i64) { gate.repairs.remove(&(id.get() as i64)); }
                    return Ok(());
                };
                self.guild_names.write().unwrap().insert(id.get() as i64, g.name.clone());
                self.refresh_guild(id, sender).await
            }
            // `unavailable` means an outage; otherwise the bot was removed and keeps nothing about the server.
            Event::GuildDelete(g) => {
                let id = g.id.get() as i64;
                {
                    let mut gate = self.roster_gate.lock().unwrap();
                    gate.ready.remove(&id);
                    if !gate.coalescing(id) { gate.repairs.remove(&id); }
                }
                if g.unavailable.unwrap_or(false) {
                    self.member_state(id).lock_owned().await.refresh = None;
                    return Ok(());
                }
                self.forget_guild(id).await
            }
            Event::GuildUpdate(g) => {
                self.guild_names.write().unwrap().insert(g.id.get() as i64, g.name.clone());
                Ok(())
            }
            Event::MemberChunk(c) => {
                let guild = c.guild_id.get() as i64;
                let mut state = self.member_state(guild).lock_owned().await;
                if let Some(refresh) = state.refresh.as_mut()
                    && c.nonce.as_deref() == Some(refresh.nonce.as_str())
                    && refresh.complete(c.chunk_index, c.chunk_count, c.members.iter().map(|m| {
                        (m.user.id.get() as i64, display_name(&m.user, m.nick.as_deref()))
                    }))
                {
                    let refresh = state.refresh.take().expect("refresh just completed");
                    self.db().replace_members(guild, refresh.members.into_iter().collect()).await?;
                    state.known.clear();
                    state.refreshed = Some(Instant::now());
                    self.roster_gate.lock().unwrap().mark_ready(guild);
                }
                Ok(())
            }
            Event::MemberAdd(m) => {
                let name = display_name(&m.member.user, m.member.nick.as_deref());
                self.member_change(m.guild_id.get() as i64, m.member.user.id.get() as i64, Some(name)).await
            }
            Event::MemberUpdate(m) => {
                let name = display_name(&m.user, m.nick.as_deref());
                self.member_change(m.guild_id.get() as i64, m.user.id.get() as i64, Some(name)).await
            }
            Event::MemberRemove(m) => self.member_change(m.guild_id.get() as i64, m.user.id.get() as i64, None).await,
            _ => Ok(()),
        }
    }

    async fn refresh_guild(&self, id: Id<GuildMarker>, sender: &MessageSender) -> Result<()> {
        if let Some(prefix) = self.db().prefix(id.get() as i64).await? {
            self.prefixes.write().unwrap().insert(id.get() as i64, prefix);
        }
        self.request_members(id, sender).await
    }

    pub(crate) async fn repair_roster(&self, guild: i64, repair: Repair, cleanup: bool, sender: &MessageSender) {
        if repair.coalesces() || cleanup {
            self.member_state(guild).lock_owned().await.refresh = None;
        }
        if cleanup && let Err(error) = self.forget_guild(guild).await {
            tracing::warn!(guild = %self.db().1.log_id(guild), ?error, "couldn't discard previous server installation");
            self.roster_gate.lock().unwrap().retry(guild, repair, true);
            return;
        }
        let id = Id::new(guild as u64);
        let result = match &repair {
            Repair::Leave | Repair::Unavailable => Ok(()),
            Repair::Join(name) => {
                self.guild_names.write().unwrap().insert(guild, name.clone());
                self.refresh_guild(id, sender).await
            }
            Repair::Refresh | Repair::Overflow => self.refresh_guild(id, sender).await,
        };
        if let Err(error) = result {
            tracing::warn!(guild = %self.db().1.log_id(guild), ?error, "couldn't repair server roster");
            self.roster_gate.lock().unwrap().retry(guild, Repair::Refresh, false);
        }
    }

    pub(crate) async fn reconcile_ready(&self, shard_number: u32, shard_total: u32, live_guilds: &HashSet<i64>) {
        let stale: Vec<i64> = {
            let names = self.guild_names.read().unwrap();
            names.keys()
                .copied()
                .filter(|&g| ((g as u64 >> 22) % u64::from(shard_total)) as u32 == shard_number && !live_guilds.contains(&g))
                .collect()
        };
        for guild in stale {
            {
                let mut gate = self.roster_gate.lock().unwrap();
                gate.ready.remove(&guild);
                if !gate.coalescing(guild) {
                    gate.repairs.remove(&guild);
                }
            }
            if let Err(error) = self.forget_guild(guild).await {
                tracing::warn!(guild = %self.db().1.log_id(guild), ?error, "couldn't discard stale server after READY");
            }
        }
    }

    async fn forget_guild(&self, guild: i64) -> Result<()> {
        self.guild_names.write().unwrap().remove(&guild);
        self.prefixes.write().unwrap().remove(&guild);
        let mut state = self.member_state(guild).lock_owned().await;
        state.refresh = None;
        state.known.clear();
        state.refreshed = Some(Instant::now());
        self.db().forget_guild(guild).await
    }

    async fn request_members(&self, guild: Id<GuildMarker>, sender: &MessageSender) -> Result<()> {
        static NEXT_NONCE: AtomicU64 = AtomicU64::new(0);
        let key = guild.get() as i64;
        let mut state = self.member_state(key).lock_owned().await;
        let timeout = Duration::from_secs(120);
        if let Some(refresh) = &state.refresh
            && refresh.started.elapsed() < timeout
        {
            self.roster_gate.lock().unwrap().repairs.entry(key).or_insert((refresh.started + timeout, Repair::Refresh));
            return Ok(());
        }
        let nonce = NEXT_NONCE.fetch_add(1, Ordering::Relaxed).to_string();
        sender.command(&RequestGuildMembers::builder(guild).nonce(&nonce).query("", None))?;
        let started = Instant::now();
        self.roster_gate.lock().unwrap().repairs.entry(key).or_insert((started + timeout, Repair::Refresh));
        state.refresh = Some(MemberRefresh {
            nonce, started, chunks: HashSet::new(), members: HashMap::new(), changes: HashMap::new(),
        });
        Ok(())
    }

    pub(crate) fn prune_member_refreshes(&self) {
        self.members.lock().unwrap().retain(|_, cell| {
            if Arc::strong_count(cell) > 1 {
                return true;
            }
            let mut state = cell.try_lock().expect("membership lock has no other owners");
            if state.refresh.as_ref().is_some_and(|r| r.started.elapsed() >= Duration::from_secs(120)) {
                state.refresh = None;
            }
            state.departures.retain(|_, t| t.elapsed() < COMMAND_MEMBERSHIP_TTL);
            if state.refreshed.is_some_and(|t| t.elapsed() >= COMMAND_MEMBERSHIP_TTL) {
                state.refreshed = None;
            }
            !(state.refresh.is_none() && state.departures.is_empty() && state.refreshed.is_none() && state.known.is_empty())
        });
    }

    async fn member_change(&self, guild: i64, discord_id: i64, name: Option<String>) -> Result<()> {
        let mut state = self.member_state(guild).lock_owned().await;
        if let Some(refresh) = state.refresh.as_mut() {
            refresh.changes.insert(discord_id, name.clone());
        }
        match name {
            Some(name) => {
                self.db().add_members(guild, &[(discord_id, name.clone())]).await?;
                state.known.insert(discord_id, name);
                Ok(())
            }
            None => {
                state.known.remove(&discord_id);
                state.departures.insert(discord_id, Instant::now());
                self.db().remove_member(guild, discord_id).await
            }
        }
    }

    async fn forget_member_cache(&self, discord_id: i64) {
        let cells: Vec<_> = self.members.lock().unwrap().values().cloned().collect();
        for cell in cells {
            cell.lock().await.known.remove(&discord_id);
        }
    }

    pub(crate) fn roster_ticket(&self, guild: i64) -> Option<u64> {
        self.roster_gate.lock().unwrap().ticket(guild)
    }

    pub(crate) async fn roster_read<T>(
        &self,
        guild: Option<i64>,
        query: impl std::future::Future<Output = Result<T>>,
    ) -> Result<Option<T>> {
        let Some(guild) = guild else { return query.await.map(Some) };
        let Some(ticket) = self.roster_ticket(guild) else { return Ok(None) };
        let value = query.await?;
        Ok((self.roster_ticket(guild) == Some(ticket)).then_some(value))
    }

    pub(crate) async fn current_member(&self, guild: i64, user: i32) -> Result<Option<bool>> {
        self.roster_read(Some(guild), self.db().is_member(guild, user)).await
    }

    fn member_state(&self, guild: i64) -> Arc<tokio::sync::Mutex<MemberState>> {
        self.members.lock().unwrap().entry(guild).or_default().clone()
    }

    async fn remember_member(&self, ctx: &Ctx, guild: i64) -> Result<()> {
        let mut state = self.member_state(guild).lock_owned().await;
        if self.guild_names.read().unwrap().contains_key(&guild)
            && state.accepts_command(ctx.discord_id, ctx.received)
            && state.known.get(&ctx.discord_id) != Some(&ctx.name)
        {
            self.db().add_members(guild, &[(ctx.discord_id, ctx.name.clone())]).await?;
            state.known.insert(ctx.discord_id, ctx.name.clone());
        }
        Ok(())
    }

    fn prefix(&self, guild: Option<i64>) -> String {
        guild
            .and_then(|g| self.prefixes.read().unwrap().get(&g).cloned())
            .unwrap_or_else(|| DEFAULT_PREFIX.to_owned())
    }

    async fn on_message(&self, msg: &Message, received: Instant) -> Result<()> {
        if msg.author.bot {
            return Ok(());
        }
        let guild = msg.guild_id.map(|g| g.get() as i64);
        let prefix = self.prefix(guild);
        let Some(body) = msg.content.strip_prefix(prefix.as_str()) else { return Ok(()) };
        let (word, rest) = body.split_once(char::is_whitespace).unwrap_or((body, ""));
        let Some(cmd) = parse_text(&word.to_lowercase(), rest.trim()) else { return Ok(()) };
        // No command text or ids in logs: the command name and a keyed hash are enough to follow a problem.
        let name = match &cmd {
            Cmd::Hist { cmd, .. } => format!("{cmd:?}"),
            cmd => format!("{cmd:?}"),
        };
        let name = name.split([' ', '(', '{']).next().unwrap_or_default();
        tracing::info!(user = %self.db().1.log_id(msg.author.id.get() as i64), cmd = name, "text command");

        let ctx = Ctx {
            received,
            discord_id: msg.author.id.get() as i64,
            guild,
            name: display_name(&msg.author, msg.member.as_ref().and_then(|m| m.nick.as_deref())),
        };
        let typing = self.http.create_typing_trigger(msg.channel_id);
        let response = self.run_text(&ctx, &prefix, cmd);
        tokio::pin!(response);
        let out: Out = tokio::select! {
            out = &mut response => out,
            _ = typing => response.await,
        };
        let sending = Instant::now();
        self.http
            .create_message(msg.channel_id)
            .flags(V2)
            .components(&out.card())
            .attachments(&out.files)
            .reply(msg.id)
            .await?;
        tracing::debug!(cmd = name, elapsed_ms = received.elapsed().as_millis(), discord_ms = sending.elapsed().as_millis(), "text reply delivered");
        Ok(())
    }

    async fn run_text(&self, ctx: &Ctx, prefix: &str, cmd: Cmd) -> Out {
        match cmd {
            Cmd::Login => reply("Use `/login` so your token stays private.").into(),
            Cmd::Prefix(_) if ctx.guild.is_none() => reply(format!("Prefix: `{prefix}`. Custom prefixes only work in servers.")).into(),
            Cmd::Prefix(_) => reply(format!("Prefix: `{prefix}`. Use `/prefix` to change it (needs Manage Server).")).into(),
            Cmd::RefreshMembers if ctx.guild.is_none() => reply("This command only works in servers.").into(),
            Cmd::RefreshMembers => reply("Use `/refreshmembers` to reload the member list (needs Manage Server).").into(),
            Cmd::FeaturedBlock => self.featured_block(ctx).await.unwrap_or_else(error_reply).into(),
            cmd => self.run(ctx, cmd).await.unwrap_or_else(failed),
        }
    }

    async fn on_interaction(&self, i: &Interaction, sender: &MessageSender, received: Instant, login_guard: Option<crate::ingest::BusyGuard>) -> Result<()> {
        let Some(user) = i.author() else { return Ok(()) };
        let ctx = Ctx {
            received,
            discord_id: user.id.get() as i64,
            guild: interaction_guild(i),
            name: display_name(user, i.member.as_ref().and_then(|m| m.nick.as_deref())),
        };
        let client = self.http.interaction(self.app_id);
        match &i.data {
            Some(InteractionData::ApplicationCommand(data)) if i.kind == InteractionType::ApplicationCommandAutocomplete => {
                return self.autocomplete(i, data, received).await;
            }
            Some(InteractionData::ApplicationCommand(data)) => {
                let Some(cmd) = parse_slash(data) else { return Ok(()) };
                if cmd == Cmd::RefreshMembers {
                    // Acknowledge before waiting for any roster write already in progress.
                    self.defer(i, true).await?;
                    let text = match ctx.guild.map(|g| Id::new(g as u64)) {
                        Some(g) => match self.request_members(g, sender).await {
                            Ok(()) => "Reloading the member list. WhoKnows will reflect it once the list is complete.",
                            Err(e) => {
                                tracing::warn!(error = ?e, "couldn't request server membership");
                                "Couldn't request the member list. Please try again."
                            }
                        },
                        None => "This command only works in servers.",
                    };
                    client.update_response(&i.token).flags(V2).components(Some(&card(&reply(text), &[]))).await?;
                    return Ok(());
                }
                if cmd == Cmd::Login {
                    client.create_response(i.id, &i.token, &login_modal()).await?;
                    return Ok(());
                }
                let ephemeral = matches!(cmd, Cmd::Privacy | Cmd::Remove { .. } | Cmd::Prefix(_) | Cmd::Chart { private: true, .. });
                self.defer(i, ephemeral).await?;
                let out = self.run(&ctx, cmd).await.unwrap_or_else(failed);
                let sending = Instant::now();
                client.update_response(&i.token).flags(V2).components(Some(&out.card())).attachments(&out.files).await?;
                tracing::debug!(cmd = %data.name, elapsed_ms = received.elapsed().as_millis(), discord_ms = sending.elapsed().as_millis(), "slash reply delivered");
            }
            Some(InteractionData::MessageComponent(data)) => {
                if let Some((owner, chart)) = crate::chart::from_button(&data.custom_id) {
                    if owner != ctx.discord_id {
                        return self.ephemeral(i, "Only the person who ran the command can edit this chart.").await;
                    }
                    client.create_response(i.id, &i.token, &crate::chart::modal(owner, &chart)).await?;
                    return Ok(());
                }
                if data.custom_id == LOGIN_BUTTON {
                    client.create_response(i.id, &i.token, &login_modal()).await?;
                    return Ok(());
                }
                let Some((owner, today, page)) = crate::hist::overview_button(&data.custom_id) else { return Ok(()) };
                if owner != ctx.discord_id {
                    return self.ephemeral(i, "Only the person who ran the command can turn its pages.").await;
                }
                let resp = InteractionResponse { kind: InteractionResponseType::DeferredUpdateMessage, data: None };
                client.create_response(i.id, &i.token, &resp).await?;
                let out = self.overview_turn(&ctx, today, page).await.unwrap_or_else(failed);
                // `embeds: []` clears the embed of a page sent before the cards.
                client.update_response(&i.token).flags(V2).embeds(Some(&[])).components(Some(&out.card())).await?;
            }
            Some(InteractionData::ModalSubmit(data)) if data.custom_id.starts_with("chm:") => {
                let value = |id: &str| data.components.iter().find_map(|c| modal_values(c, id)).unwrap_or_default();
                let Some((owner, chart)) = crate::chart::from_modal(&data.custom_id, value) else { return Ok(()) };
                if owner != ctx.discord_id {
                    return self.ephemeral(i, "Only the person who ran the command can edit this chart.").await;
                }
                let resp = InteractionResponse { kind: InteractionResponseType::DeferredUpdateMessage, data: None };
                client.create_response(i.id, &i.token, &resp).await?;
                // An error keeps the Edit button, so a hiccup doesn't end the chart.
                let out = self.chart(&ctx, &chart).await.unwrap_or_else(|e| Out { components: vec![crate::chart::edit_button(owner, &chart)], ..failed(e) });
                // Keeping no old attachments drops the previous picture, also when the new reply has none.
                let card = out.card();
                let update = client.update_response(&i.token).flags(V2).embeds(Some(&[])).components(Some(&card));
                let sending = Instant::now();
                update.keep_attachment_ids(&[]).attachments(&out.files).await?;
                tracing::debug!(elapsed_ms = received.elapsed().as_millis(), discord_ms = sending.elapsed().as_millis(), "chart edit delivered");
            }
            Some(InteractionData::ModalSubmit(data)) if data.custom_id == "login" => {
                let guard = Self::acknowledge_login(login_guard, self.defer(i, true)).await?;
                let out = if let Some(guard) = guard {
                    let token = data.components.iter().find_map(|c| modal_values(c, "token")).and_then(|v| v.into_iter().next()).unwrap_or_default();
                    self.login(&ctx, token.trim(), &i.token, guard).await.unwrap_or_else(error_reply)
                } else {
                    reply("Your account is already being linked or updated. Try again shortly.")
                };
                client.update_response(&i.token).flags(V2).components(Some(&card(&out, &[]))).await?;
            }
            _ => {}
        }
        Ok(())
    }

    /// A reply only the person who pressed or typed sees.
    async fn ephemeral(&self, i: &Interaction, text: &str) -> Result<()> {
        let resp = ChannelMessageBuilder::new().components(card(&reply(text), &[])).flags(MessageFlags::EPHEMERAL | V2).build();
        self.http.interaction(self.app_id).create_response(i.id, &i.token, &resp).await?;
        Ok(())
    }

    async fn defer(&self, i: &Interaction, ephemeral: bool) -> Result<()> {
        let data = ephemeral.then(|| InteractionResponseData { flags: Some(MessageFlags::EPHEMERAL), ..Default::default() });
        let resp = InteractionResponse { kind: InteractionResponseType::DeferredChannelMessageWithSource, data };
        self.http.interaction(self.app_id).create_response(i.id, &i.token, &resp).await?;
        Ok(())
    }

    async fn acknowledge_login(
        guard: Option<crate::ingest::BusyGuard>,
        acknowledge: impl std::future::Future<Output = Result<()>>,
    ) -> Result<Option<crate::ingest::BusyGuard>> {
        acknowledge.await?;
        Ok(guard)
    }

    async fn login(&self, ctx: &Ctx, token: &str, interaction_token: &str, guard: crate::ingest::BusyGuard) -> Result<Embed> {
        if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Ok(reply(format!("Invalid token. Paste the **User token** from {SETTINGS}.")));
        }
        let Some(notification) = self.reserve_index_notification(self.db().1.id(ctx.discord_id)) else {
            return Ok(reply("Your previous import notification is still pending. Try `/login` again shortly."));
        };
        let Some(lb_name) = self.ingest.lb.validate_token(token).await? else {
            return Ok(reply(format!("Invalid token. Paste the **User token** from {SETTINGS}.")));
        };
        let user_id = self.db().upsert_user(ctx.discord_id, &lb_name, token).await?;
        self.forget_suggestions(user_id);
        self.forget_member_cache(ctx.discord_id).await;
        if let Some(g) = ctx.guild
            && let Err(e) = self.remember_member(ctx, g).await
        {
            tracing::warn!(error = ?e, "couldn't register server membership during login");
        }
        // Each /login downloads the full history once; the token is deleted when that finishes.
        self.notify_when_indexed(user_id, ctx.discord_id, Some(interaction_token.to_owned()), ctx.received, Some(guard), notification);
        let mut text = format!(
            "Connected as **{}**. Your full history is downloading as a ListenBrainz export. Large accounts can take a few minutes. You'll get a message when it's done and your token has been deleted.",
            escape(&lb_name),
        );
        if ctx.guild.is_none() {
            // Users who connect in a DM join server lists with their first command there, or via /refreshmembers.
            text.push_str(" To show up in a server's WhoKnows, use any command in that server.");
        }
        Ok(reply(text))
    }

    /// Indexes in the background and tells the user when it's done: as a reply to their /login while Discord
    /// still accepts one (15 minutes), else in a DM. Updates without an interaction token also use a DM.
    /// The raw Discord id lives only in this task, never in the database.
    fn notify_when_indexed(
        &self, user_id: i32, discord_id: i64, interaction_token: Option<String>, received: Instant,
        guard: Option<crate::ingest::BusyGuard>, notification: IndexNotification,
    ) {
        let (ingest, http, app_id) = (self.ingest.clone(), self.http.clone(), self.app_id);
        tokio::spawn(async move {
            let _notification = notification;
            let result = match guard {
                Some(guard) => ingest.index_now(user_id, guard).await,
                None => ingest.wait_for_index(user_id).await,
            };
            let text = match result {
                Ok(Some(n)) => format!(
                    "Your history is downloaded: **{n}** listens. Your ListenBrainz token has been deleted from the bot; from now on it only reads your public listens."
                ),
                Ok(None) => return,
                Err(_) => "Your history import could not be verified or completed. Use `,update` to retry. Your encrypted token is still stored for the retry. Use `/remove` to delete your account data.".to_owned(),
            };
            let card = card(&reply(text), &[]);
            let sent = if let Some(token) = interaction_token.filter(|_| received.elapsed() < std::time::Duration::from_secs(14 * 60)) {
                match http.interaction(app_id).create_followup(&token).flags(MessageFlags::EPHEMERAL | V2).components(&card).await {
                    Ok(_) => Ok(()),
                    Err(error) => {
                        tracing::warn!(user_id, ?error, "login followup failed, falling back to DM");
                        dm_card(&http, discord_id, &card).await
                    }
                }
            } else {
                dm_card(&http, discord_id, &card).await
            };
            if let Err(e) = sent {
                tracing::warn!(user_id, error = ?e, "couldn't tell the user their index finished");
            }
        });
    }

    async fn featured_block(&self, ctx: &Ctx) -> Result<Embed> {
        if self.owner != Some(ctx.discord_id) {
            return Ok(reply("Only the bot owner can do this."));
        }
        Ok(reply(escape(&self.featured.block(&self.http, &self.ingest).await?)))
    }

    async fn run(&self, ctx: &Ctx, cmd: Cmd) -> Result<Out> {
        match cmd {
            Cmd::Hist { cmd, kind, arg } => match self.registered(ctx).await? {
                Some(user) => self.hist(ctx, &user, cmd, kind, &arg).await,
                None => Ok(login_first()),
            },
            Cmd::Chart { mut chart, artist, .. } => {
                if let Some(name) = artist {
                    match self.db().find(Kind::Artist, &name, None).await? {
                        Some((id, _)) => chart.artist = Some(id),
                        None => return Ok(reply(format!("No one on the bot has listened to **{}**.", escape(&name))).into()),
                    }
                }
                self.chart(ctx, &chart).await
            }
            Cmd::Help => Ok(reply(HELP).into()),
            Cmd::Prefix(p) => Ok(self.set_prefix(ctx, p.as_deref().unwrap_or_default()).await?.into()),
            Cmd::Remove { confirm: true } => match self.db().user_by_discord(ctx.discord_id).await? {
                Some(user) => Ok(self.run_embed(ctx, user, Cmd::Remove { confirm: true }).await?.into()),
                None => Ok(login_first()),
            },
            cmd => match self.registered(ctx).await? {
                Some(user) => Ok(self.run_embed(ctx, user, cmd).await?.into()),
                None => Ok(login_first()),
            },
        }
    }

    /// The caller's account, after adding them to this server's member list. `None` = not logged in.
    pub(crate) async fn registered(&self, ctx: &Ctx) -> Result<Option<crate::db::User>> {
        let user = self.db().user_by_discord(ctx.discord_id).await?;
        if let (Some(_), Some(g)) = (&user, ctx.guild) {
            self.remember_member(ctx, g).await?;
        }
        Ok(user)
    }

    async fn set_prefix(&self, ctx: &Ctx, p: &str) -> Result<Embed> {
        let Some(g) = ctx.guild else { return Ok(reply("This command only works in servers.")) };
        if p.is_empty() || p.chars().count() > 5 || p.contains('`') {
            return Ok(reply("The prefix must be 1 to 5 characters and can't contain `."));
        }
        self.db().set_prefix(g, p).await?;
        self.prefixes.write().unwrap().insert(g, p.to_owned());
        Ok(reply(format!("The prefix is now `{p}`.")))
    }

    async fn run_embed(&self, ctx: &Ctx, user: crate::db::User, cmd: Cmd) -> Result<Embed> {
        let indexing_note = (!user.indexed).then_some("Your history is still downloading, so counts may be incomplete.");

        match cmd {
            Cmd::Timezone(None) => {
                let current = crate::tz::Tz::new(user.tz.as_deref());
                let text = if current.is_set() {
                    format!("Your days and hours are counted in **{}**. Change it with `/timezone`.", crate::tz::label(current.name()))
                } else {
                    "Your days and hours are counted in **UTC**. Set your time zone with `/timezone`, which suggests yours, or `,timezone Istanbul`.".to_owned()
                };
                Ok(reply(text))
            }
            Cmd::Timezone(Some(query)) => match crate::tz::find(&query) {
                Some(zone) => {
                    // UTC is the default, so it is stored as nothing.
                    self.db().set_tz(user.id, (zone != "UTC").then_some(zone.as_str())).await?;
                    Ok(reply(format!("Your time zone is now **{}**.", crate::tz::label(&zone))))
                }
                None => {
                    let close: Vec<String> = crate::tz::suggest(&query, &[]).into_iter().take(5).map(|z| format!("`{z}`")).collect();
                    let hint = if close.is_empty() { "Try a city, e.g. `Istanbul` or `New York`.".to_owned() } else { format!("Did you mean {}?", close.join(", ")) };
                    Ok(reply(format!("I don't know that time zone. {hint}")))
                }
            },
            Cmd::Update => {
                if !user.indexed {
                    // The previous index stopped on an error; its token is kept until an index finishes.
                    if user.lb_token.is_none() {
                        return Ok(reply("Run `/login` again to download your history."));
                    }
                    let Some(notification) = self.reserve_index_notification(user.discord_hash) else {
                        return Ok(reply("A completion notification for your history import is already scheduled."));
                    };
                    let guard = self.ingest.claim(user.discord_hash);
                    let restarted = guard.is_some();
                    self.notify_when_indexed(user.id, ctx.discord_id, None, ctx.received, guard, notification);
                    return Ok(reply(if restarted {
                        "Restarted the download of your history. You'll get a DM when it finishes."
                    } else {
                        "Your history is downloading now. You'll get a DM when it finishes."
                    }));
                }
                if self.ingest.is_busy(user.discord_hash) {
                    return Ok(reply("Your history is downloading now. It will be up to date when it finishes."));
                }
                Ok(match self.ingest.sync(&user).await? {
                    (n, crate::ingest::SyncStatus::DifferentCount) => reply(format!(
                        "Updated: {n} new listens. The total on ListenBrainz differs from the stored total. A backdated import, deletion or incomplete sync may explain the difference. Run `/login` again to download it fresh."
                    )),
                    (n, crate::ingest::SyncStatus::NeedsExport) => reply(format!(
                        "Updated: {n} new listens. A single second filled a ListenBrainz page. Run `/login` to import the missing history."
                    )),
                    (n, crate::ingest::SyncStatus::Current) => reply(format!("Updated: {n} new listens. Total matches ListenBrainz.")),
                    (n, crate::ingest::SyncStatus::Unverified) => reply(format!(
                        "Updated: {n} new listens. The total could not be verified. Run the update again to check."
                    )),
                })
            }
            Cmd::Np => {
                let (now, updated) = tokio::join!(self.ingest.lb.now_or_last(&user.lb_name), self.ingest.refresh_for_command(&user));
                if let Err(e) = updated {
                    tracing::warn!(error = ?e, "update during np failed");
                }
                let Some((t, playing, mapping)) = now? else { return Ok(reply("No listens yet.")) };
                let plays = async {
                    Ok::<_, anyhow::Error>(match self.db().find_mapped(Kind::Artist, &t.artist_name, None, &mapping).await? {
                        IdentityMatch::Found(id, _) => Some(self.db().plays(Kind::Artist, id, user.id, false).await?),
                        IdentityMatch::Missing | IdentityMatch::Unresolved => None,
                    })
                };
                let art = self.art(Kind::Track, &t.artist_name, Some(&t.track_name), t.release_name.as_deref(), mapping.clone());
                let (artist_plays, art) = tokio::join!(plays, art);
                let artist_plays = artist_plays?;
                let track = match &art.url {
                    Some(url) => format!("[{}]({url})", link_text(&t.track_name)),
                    None => escape(&t.track_name),
                };
                let mut desc = format!("**{track}**\n**{}**", escape(&t.artist_name));
                if let Some(album) = t.release_name.as_deref().filter(|a| !a.is_empty()) {
                    desc.push_str(&format!(" • *{}*", escape(album)));
                }
                let author = format!("{} - {}", if playing { "Now playing" } else { "Last played" }, ctx.name);
                let embed = EmbedBuilder::new()
                    .color(COLOR)
                    .author(EmbedAuthorBuilder::new(author).url(crate::lb::profile_url(&user.lb_name)))
                    .description(desc)
                    .footer(EmbedFooterBuilder::new(artist_plays.map_or_else(|| "Artist plays unavailable: no unambiguous identity".into(), |plays| format!("{plays} artist plays"))));
                Ok(with_art(embed, art))
            }
            Cmd::Wk { kind, global, query } => {
                let guild = if global { None } else { ctx.guild };
                if !global && guild.is_none() {
                    return Ok(reply("Server WhoKnows only works in servers. Use `gw` for global."));
                }
                if guild.is_some_and(|guild| self.roster_ticket(guild).is_none()) {
                    return Ok(crate::hist::roster_pending());
                }
                let (artist, name, now) = match self.subject(&user, kind, query).await? {
                    Ok(s) => s,
                    Err(e) => return Ok(e),
                };
                if let Err(e) = self.ingest.refresh_for_command(&user).await {
                    tracing::warn!(error = ?e, "update during wk failed");
                }
                let (id, title) = match self.db().find_mapped(kind, &artist, name.as_deref(), &now.1).await? {
                    IdentityMatch::Found(id, title) => (id, title),
                    IdentityMatch::Unresolved => return Ok(crate::hist::identity_unresolved()),
                    IdentityMatch::Missing => {
                        let mut text = format!("No one on the bot has listened to **{}**.", escape(&name.unwrap_or(artist)));
                        if let Some(note) = indexing_note {
                            text = format!("{text} {note}");
                        }
                        return Ok(reply(text));
                    }
                };
                let (track, album) = match kind {
                    Kind::Artist => (now.0, None),
                    Kind::Album => (now.0, name.as_deref()),
                    Kind::Track => (name.clone(), None),
                };
                if guild.is_some_and(|guild| self.roster_ticket(guild).is_none()) {
                    return Ok(crate::hist::roster_pending());
                }
                let mut art = self.art(kind, &artist, track.as_deref(), album, now.1).await;
                let counts = async {
                    tokio::try_join!(self.db().who_knows(kind, id, guild), self.db().plays(kind, id, user.id, global))
                };
                let Some((rows, own)) = self.roster_read(guild, counts).await? else {
                    return Ok(crate::hist::roster_pending());
                };
                let tags = art.tags.take();
                let embed = self.who_knows_embed(&user, kind, own, global, ctx, &title, &rows, tags, indexing_note);
                Ok(with_art(embed, art))
            }
            Cmd::Privacy => {
                let hidden = self.db().toggle_private(user.id).await?;
                Ok(reply(if hidden {
                    "You are now hidden from global WhoKnows."
                } else {
                    "You are now visible in global WhoKnows."
                }))
            }
            Cmd::Remove { confirm: false } => {
                Ok(reply("All your data will be deleted. To confirm, run `/remove confirm:True` or `,remove confirm`."))
            }
            Cmd::Remove { confirm: true } => {
                let Some(_guard) = self.ingest.claim(user.discord_hash) else {
                    return Ok(reply("Your data can't be deleted while your account is being linked or updated. Try again shortly."));
                };
                self.db().delete_user(user.id).await?;
                self.forget_suggestions(user.id);
                self.forget_member_cache(ctx.discord_id).await;
                Ok(reply("Your account and all your data were deleted."))
            }
            Cmd::Login | Cmd::Help | Cmd::Prefix(_) | Cmd::RefreshMembers | Cmd::FeaturedBlock | Cmd::Hist { .. } | Cmd::Chart { .. } => {
                unreachable!("handled above")
            }
        }
    }

    /// What a command is about: the typed `Artist` or `Artist - Name`, else the playing track's artist, album or track.
    /// Also the playing track's name and mapping, for the cover (empty for a typed query). `Err` is a reply for the user.
    pub(crate) async fn subject(&self, user: &crate::db::User, kind: Kind, query: Option<String>) -> Result<Result<Subject, Embed>> {
        let typed = query.is_some();
        let subject = match query {
            Some(q) => match kind {
                Kind::Artist => (q, None, (None, Value::Null)),
                _ => match q.split_once(" - ") {
                    Some((a, n)) => (a.trim().to_owned(), Some(n.trim().to_owned()), (None, Value::Null)),
                    None => return Ok(Err(reply("Format: `Artist - Name`"))),
                },
            },
            None => {
                let Some((t, _, mapping)) = self.ingest.lb.now_or_last(&user.lb_name).await? else {
                    return Ok(Err(reply("No listens yet.")));
                };
                let name = match kind {
                    Kind::Artist => None,
                    Kind::Album => match t.release_name.filter(|a| !a.is_empty()) {
                        Some(a) => Some(a),
                        None => return Ok(Err(reply("The playing track has no album."))),
                    },
                    Kind::Track => Some(t.track_name.clone()),
                };
                (t.artist_name, name, (Some(t.track_name), mapping))
            }
        };
        if let Some((id, _)) = self.db().find(kind, &subject.0, subject.1.as_deref()).await?
            && self.db().ambiguous_name(kind, id).await?
        {
            if typed {
                return Ok(Err(reply("That name matches multiple MusicBrainz identities. Run the command without a name while playing the one you mean.")));
            }
            if !matches!(self.db().find_mapped(kind, &subject.0, subject.1.as_deref(), &subject.2.1).await?, IdentityMatch::Found(..)) {
                return Ok(Err(reply("ListenBrainz has not identified which of the matching artists or recordings this listen belongs to. Try again with a linked listen.")));
            }
        }
        Ok(Ok(subject))
    }

    #[allow(clippy::too_many_arguments)]
    fn who_knows_embed(
        &self,
        user: &crate::db::User,
        kind: Kind,
        own: i32,
        global: bool,
        ctx: &Ctx,
        title: &str,
        rows: &[crate::db::WkRow],
        tags: Option<String>,
        note: Option<&str>,
    ) -> EmbedBuilder {
        let row = |rank: String, name: &str, lb_name: &str, plays: i32, me: bool| {
            let link = format!("[{}]({})", link_text(name), crate::lb::profile_url(lb_name));
            if me { format!("**{rank} {link}** - **{plays}** plays") } else { format!("{rank} {link} - **{plays}** plays") }
        };
        let crown = has_crown(kind, global, &rows.iter().map(|r| r.plays).collect::<Vec<_>>());
        let mut lines: Vec<String> = rows
            .iter()
            .enumerate()
            .map(|(n, r)| {
                // `1.` at the start of a line is a Markdown list item, which Discord draws as its own block.
                let rank = if n == 0 && crown { "👑".to_owned() } else { format!("{}\\.", n + 1) };
                row(rank, &r.name, &r.lb_name, r.plays, r.discord_hash == user.discord_hash)
            })
            .collect();
        if own > 0 && !rows.iter().any(|r| r.discord_hash == user.discord_hash) {
            // Rows use the server nickname in a server and the LB name globally.
            let name = if global { &user.lb_name } else { &ctx.name };
            lines.push(row("…".into(), name, &user.lb_name, own, true));
        }
        if lines.is_empty() {
            lines.push("No one has listened yet.".into());
        }
        let (listeners, total) = rows.first().map_or((0, 0), |r| (r.listeners, r.total));
        let kind_name = match kind { Kind::Artist => "Artist", Kind::Album => "Album", Kind::Track => "Track" };
        let mut footer = format!("{kind_name} - {listeners} listeners - {total} plays - {} avg", total / listeners.max(1));
        if let Some(t) = tags {
            footer = format!("{t}\n{footer}");
        }
        if let Some(n) = note {
            footer = format!("{footer}\n{n}");
        }
        let heading = match ctx.guild.filter(|_| !global) {
            Some(g) => match self.guild_names.read().unwrap().get(&g) {
                Some(server) => format!("{title} in {server}"),
                None => format!("{title} in this server"),
            },
            None => format!("{title} globally"),
        };
        EmbedBuilder::new()
            .color(COLOR)
            // Discord allows at most 256 characters in an embed title; longer ones stop the message from sending.
            .title(heading.chars().take(256).collect::<String>())
            .description(lines.join("\n"))
            .footer(EmbedFooterBuilder::new(footer))
    }

    /// Card image and tags, from the cache or `fetch_art`. An error doesn't break the card and isn't cached.
    pub(crate) async fn art(&self, kind: Kind, artist: &str, track: Option<&str>, album: Option<&str>, mapping: Value) -> Art {
        let name = match kind {
            Kind::Artist => "",
            Kind::Album => album.unwrap_or_default(),
            Kind::Track => track.unwrap_or_default(),
        };
        let (key, name_key) = art_keys(kind, artist, name, &mapping);
        let cached = cache_get(&self.art_cache.lock().unwrap(), &key);
        let mut art = match cached {
            Some(art) => art,
            None => {
                let (page, mbid, cover) = match kind {
                    Kind::Artist => ("artist", &mapping["artist_mbids"][0], None),
                    Kind::Album => ("album", &mapping["release_group_mbid"], crate::lb::cover_url(&mapping)),
                    Kind::Track => ("track", &mapping["recording_mbid"], crate::lb::cover_url(&mapping)),
                };
                let fallback = Art { cover, tags: None, url: mbid.as_str().map(|id| crate::lb::page_url(page, id)) };
                tokio::time::timeout(
                    Duration::from_secs(2),
                    self.fetch_art_cached(kind, artist, track, album, mapping, key, name_key),
                ).await.unwrap_or(fallback)
            }
        };
        // Without an id the title still links somewhere: a ListenBrainz search.
        if art.url.is_none() {
            let (search_type, term) = match kind {
                Kind::Artist => ("artist", artist),
                Kind::Album => ("album", name),
                Kind::Track => ("track", name),
            };
            art.url = Some(crate::lb::search_url(search_type, term));
        }
        art
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch_art_cached(
        &self,
        kind: Kind,
        artist: &str,
        track: Option<&str>,
        album: Option<&str>,
        mapping: Value,
        key: ArtKey,
        name_key: ArtKey,
    ) -> Art {
        match self.fetch_art(kind, artist, track, album, mapping).await {
            Ok((art, complete)) => {
                if complete {
                    let mut cache = self.art_cache.lock().unwrap();
                    let now = std::time::Instant::now();
                    if key != name_key {
                        // Also overwrite the (possibly wrong) result of the name search with the right one.
                        cache_put(&mut cache, name_key, art.clone(), now);
                    }
                    cache_put(&mut cache, key, art.clone(), now);
                }
                art
            }
            Err(e) => {
                tracing::warn!(error = ?e, "art lookup failed");
                Art::default()
            }
        }
    }

    /// Artist/album from MusicBrainz (artist image: the Apple Music photo, else the cover of their most popular album), track from the LB mapping.
    /// When the playing track's mapping has the right artist/album id, it is used before a name search.
    async fn fetch_art(
        &self,
        kind: Kind,
        artist: &str,
        track: Option<&str>,
        album: Option<&str>,
        mut mapping: Value,
    ) -> Result<(Art, bool)> {
        let lb = &self.ingest.lb;
        Ok(match kind {
            Kind::Artist => {
                mapping = self.card_artist_mapping(artist, track, album, mapping).await;
                // A search can pick the wrong one of two artists with the same name; the playing track's id is certain. Tags only come from the same artist.
                let known = mapping["artist_mbids"].get(0).and_then(Value::as_str);
                let (searched, photo) = match known {
                    // With a known id, read the record directly: tags and the right Apple Music page (a name search can pick a namesake).
                    Some(mbid) => {
                        let info = lb.mb_artist(mbid).await;
                        let pages = info.as_ref().map(crate::lb::photo_pages).unwrap_or_default();
                        // Apple, else Tidal; if one fails, try the next.
                        let mut photo = Ok(None);
                        for page in &pages {
                            photo = lb.page_photo(page).await;
                            if matches!(photo, Ok(Some(_))) {
                                break;
                            }
                        }
                        (info.map(Some), photo)
                    }
                    None => {
                        let q = format!("artist:{}", crate::lb::phrase(artist));
                        let (mut searched, mut photo) = tokio::join!(lb.mb_search("artist", &q), lb.itunes_artist_image(artist));
                        // If "A & B" or "A feat. B" isn't found, try the main artist; names like "Simon & Garfunkel" are searched in full first.
                        // If the full name exists on MusicBrainz it is one artist ("Florence and the Machine") and isn't split; otherwise
                        // iTunes' different spelling ("+") could return someone else's photo, such as "Florence".
                        let main = crate::lb::main_artist(artist);
                        if main != artist && matches!(searched, Ok(None)) {
                            let q = format!("artist:{}", crate::lb::phrase(main));
                            let retry_photo = async { if matches!(photo, Ok(None)) { Some(lb.itunes_artist_image(main).await) } else { None } };
                            let (s2, p2) = tokio::join!(lb.mb_search("artist", &q), retry_photo);
                            searched = s2;
                            photo = p2.unwrap_or(photo);
                        }
                        (searched, photo)
                    }
                };
                // Without a photo, or when Apple/Tidal fail, fall back to the album cover. This error doesn't block caching:
                // retrying on every command while blocked makes the block last longer; the photo arrives the next day.
                let photo = photo.inspect_err(|e| tracing::warn!(error = ?e, "artist photo failed")).ok().flatten();
                // If MusicBrainz is down, carry on with what we have (known id, iTunes photo); an incomplete result isn't cached.
                let mut complete = searched.is_ok();
                let a = searched.inspect_err(|e| tracing::warn!(error = ?e, "musicbrainz artist failed")).ok().flatten();
                let a = a.filter(|a| known.is_none_or(|k| a["id"].as_str() == Some(k)));
                let mbid = known.or(a.as_ref().and_then(|a| a["id"].as_str()));
                let cover = match (photo, mbid) {
                    (Some(photo), _) => Some(photo),
                    (None, Some(mbid)) => lb.artist_cover(mbid).await.unwrap_or_else(|e| {
                        tracing::warn!(error = ?e, "artist cover failed");
                        complete = false;
                        None
                    }),
                    (None, None) => None,
                };
                let url = mbid.map(|m| crate::lb::page_url("artist", m));
                (Art { cover, tags: a.as_ref().and_then(crate::lb::tags), url }, complete)
            }
            Kind::Album => {
                let q = format!("releasegroup:{} AND artist:{}", crate::lb::phrase(album.unwrap_or_default()), crate::lb::phrase(artist));
                // If the name is spelled differently (Deluxe etc.) the search is empty; the playing track's cover is still this album's.
                // Without a playing track (typed query) don't cache an empty result, or it blocks the listener's cover all day.
                let searched = lb.mb_search("release-group", &q).await;
                let cover = crate::lb::cover_url(&mapping);
                // If MusicBrainz is down, carry on with the playing track's cover; an incomplete result isn't cached.
                let complete = searched.is_ok() && cover.is_some();
                let Some(rg) = searched.inspect_err(|e| tracing::warn!(error = ?e, "musicbrainz album failed")).ok().flatten() else {
                    let url = mapping["release_group_mbid"].as_str().map(|m| crate::lb::page_url("album", m));
                    return Ok((Art { cover, tags: None, url }, complete));
                };
                // If the playing track is from this album its mapping's cover surely exists; otherwise the release-group front cover.
                let same = rg["id"].as_str().is_some_and(|id| mapping["release_group_mbid"].as_str() == Some(id));
                let cover = same.then_some(cover).flatten().or_else(|| {
                    rg["id"].as_str().map(|id| format!("https://coverartarchive.org/release-group/{id}/front-1200"))
                });
                let url = rg["id"].as_str().map(|m| crate::lb::page_url("album", m));
                (Art { cover, tags: crate::lb::tags(&rg), url }, true)
            }
            Kind::Track => {
                if mapping["recording_mbid"].as_str().is_none() {
                    let Some(t) = track else { return Ok((Art::default(), true)) };
                    mapping = match self.stored_track_mbid(artist, t).await {
                        Some(m) => serde_json::json!({ "recording_mbid": m }),
                        None => lb.lookup(artist, t, album).await?,
                    };
                }
                let Some(rec) = mapping["recording_mbid"].as_str() else { return Ok((Art::default(), true)) };
                let url = Some(crate::lb::page_url("track", rec));
                // The cover comes from the same release as the track page; if that request fails, use the mapping's and don't cache.
                match lb.recording_release(rec).await {
                    // For a merged (old) id the service returns nothing while the page redirects: use the mapping's cover then.
                    Ok(release) => (Art { cover: crate::lb::cover_url(&release).or_else(|| crate::lb::cover_url(&mapping)), tags: None, url }, true),
                    Err(e) => {
                        tracing::warn!(error = ?e, "recording release failed");
                        (Art { cover: crate::lb::cover_url(&mapping), tags: None, url }, false)
                    }
                }
            }
        })
    }
}

/// fmbot's crown rule: server artist WhoKnows only, the leader needs at least 30 plays (fmbot's default
/// `DefaultPlaysForCrown`). fmbot also gives it to a single listener; with no one to compete a crown means nothing, so at least 2 listeners.
const CROWN_MIN_PLAYS: i32 = 30;

fn has_crown(kind: Kind, global: bool, plays: &[i32]) -> bool {
    kind == Kind::Artist && !global && plays.len() >= 2 && plays[0] >= CROWN_MIN_PLAYS
}

/// (read key, name key). The mapping's artist id is more certain than the name: when present it is the read key
/// (third field "mbid" so it can't collide with a name key); otherwise both are the same.
pub(crate) fn art_keys(kind: Kind, artist: &str, name: &str, mapping: &Value) -> (ArtKey, ArtKey) {
    let name_key = (kind, artist.to_lowercase(), name.to_lowercase());
    let mbid = (kind == Kind::Artist).then(|| mapping["artist_mbids"].get(0).and_then(Value::as_str)).flatten();
    (mbid.map_or_else(|| name_key.clone(), |m| (kind, m.to_owned(), "mbid".into())), name_key)
}

pub(crate) fn cache_get<K: Eq + std::hash::Hash, V: Clone>(cache: &HashMap<K, (std::time::Instant, V)>, key: &K) -> Option<V> {
    cache.get(key).filter(|(at, _)| at.elapsed() < ART_TTL).map(|(_, art)| art.clone())
}

pub(crate) fn cache_put<K: Eq + std::hash::Hash + Clone, V>(
    cache: &mut HashMap<K, (std::time::Instant, V)>, key: K, art: V, at: std::time::Instant,
) {
    if !cache.contains_key(&key) && cache.len() >= ART_CACHE_MAX {
        cache.retain(|_, (at, _)| at.elapsed() < ART_TTL);
        if cache.len() >= ART_CACHE_MAX {
            let mut oldest: Vec<_> = cache.iter().map(|(k, (at, _))| (*at, k.clone())).collect();
            oldest.sort_unstable_by_key(|(at, _)| *at);
            for (_, k) in oldest.into_iter().take((ART_CACHE_MAX / 4).max(1)) {
                cache.remove(&k);
            }
        }
    }
    cache.insert(key, (at, art));
}

async fn dm_card(http: &Client, discord_id: i64, components: &[Component]) -> Result<()> {
    let channel = http.create_private_channel(Id::new(discord_id as u64)).await?.model().await?;
    http.create_message(channel.id).flags(V2).components(components).await?;
    Ok(())
}

/// Uses the cover as the thumbnail and the page link as the title link (a card without a title shows no link).
fn with_art(mut embed: EmbedBuilder, art: Art) -> Embed {
    if let Some(img) = art.cover.and_then(|u| ImageSource::url(u).ok()) {
        embed = embed.thumbnail(img);
    }
    if let Some(url) = art.url {
        embed = embed.url(url);
    }
    embed.build()
}

/// `/login`'s form, also opened by the login card's button.
fn login_modal() -> InteractionResponse {
    #[allow(deprecated)] // `label` now lives on the Label component
    let input = TextInput {
        custom_id: "token".into(),
        id: None,
        label: None,
        max_length: Some(100),
        min_length: Some(10),
        placeholder: Some("User token from listenbrainz.org/settings".into()),
        required: Some(true),
        style: TextInputStyle::Short,
        value: None,
    };
    let help = TextDisplay {
        content: format!(
            "Copy your **User token** from {SETTINGS}. It's stored encrypted, used once to download your history, and deleted when that's done."
        ),
        id: None,
    };
    let label = Label {
        component: Box::new(Component::TextInput(input)),
        description: None,
        id: None,
        label: "ListenBrainz token".into(),
    };
    ModalBuilder::new("login", "Connect to ListenBrainz", [Component::TextDisplay(help), Component::Label(label)]).build()
}

/// The answer of the form field `id`: a text, or the picked options.
fn modal_values(c: &ModalInteractionComponent, id: &str) -> Option<Vec<String>> {
    match c {
        ModalInteractionComponent::TextInput(t) if t.custom_id == id => Some(vec![t.value.clone()]),
        ModalInteractionComponent::StringSelect(s) if s.custom_id == id => Some(s.values.clone()),
        ModalInteractionComponent::CheckboxGroup(g) if g.custom_id == id => Some(g.values.clone()),
        ModalInteractionComponent::Label(l) => modal_values(&l.component, id),
        ModalInteractionComponent::ActionRow(r) => r.components.iter().find_map(|c| modal_values(c, id)),
        _ => None,
    }
}

/// Text of a `[text](url)` link. Discord shows backslash escapes there as they are ("Vignette \(Live\)"),
/// so nothing is escaped; square brackets, which would end the link early, become round ones.
pub(crate) fn link_text(s: &str) -> String {
    s.replace('[', "(").replace(']', ")")
}

pub(crate) fn escape(s: &str) -> String {
    s.chars().fold(String::with_capacity(s.len()), |mut out, c| {
        if "*_`~|>[]()\\".contains(c) {
            out.push('\\');
        }
        out.push(c);
        out
    })
}

fn error_reply(e: anyhow::Error) -> Embed {
    tracing::error!(error = ?e, "command failed");
    reply("Something went wrong. Try again in a bit.")
}

const HELP: &str = "**Commands** (default prefix `,`; each one also exists as a slash command)
`/login`: connect your ListenBrainz account (slash only, so the token stays private)
`,np`: your current track
`,w` `,wa` `,wt`: who listens to an artist / album / track in this server (`Artist - Name`)
`,gw` `,gwa` `,gwt`: the same across the bot
`,o`: last days · `,streak` `,streaks` · `,gaps` · `,discoveries` · `,dd` `,ll`: first / last listen
`,pace` `,apc`: when you'll hit a play count · `,ms`: your nth listen
`,year` `,recap` `,receipt` `,iceberg` · `,taste @user` · `,aff`: who listens like you here
`,od`: overdue favorites · `,comebacks` · `,movers` · `,otd`: on this day · `,obsessions`
`,growth` `,decades` `,clock`: charts · `,lt`: listening time · `,hidden` · `,ug`: how underground · `,sice` · `,unlinked`
`,timezone`: the time zone your days are counted in
`,c` `,ac` `,tc`: album / artist / track chart, e.g. `,c 4x4 month nt pc s`, with an Edit button
`,update`: fetch your latest listens
`,privacy`: show or hide yourself in global lists
`,remove`: delete your account and data
`/prefix`: change the server prefix
`/refreshmembers`: reload the server member list";

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn update_during_login_keeps_the_original_notification() -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let db = crate::db::connect(&url, Arc::new(crate::crypto::test_crypto())).await?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?.to_string();
        let lb = crate::lb::Lb::with_base(&format!("http://{address}"), String::new());
        let mut bot = crate::meta::tests::bot(db.clone(), lb);
        bot.http = Arc::new(Client::builder().proxy(address, true).ratelimiter(None).build());
        let (release, mut released) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            for (path, status, body) in [
                ("GET /1/validate-token ", "200 OK", r#"{"valid":true,"user_name":"login-notification"}"#),
                ("GET /1/export/list ", "401 Unauthorized", r#"{"error":"export unavailable"}"#),
                ("POST /api/v10/webhooks/1/login-token?with_components=true ", "200 OK", "{}"),
            ] {
                if path.contains("export/list") { (&mut released).await?; }
                let (mut socket, _) = listener.accept().await?;
                let mut request = [0; 4096];
                let n = socket.read(&mut request).await?;
                assert!(request[..n].starts_with(path.as_bytes()), "unexpected request: {}", String::from_utf8_lossy(&request[..n]));
                let response = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nX-RateLimit-Remaining: 20\r\nConnection: close\r\n\r\n{body}", body.len());
                socket.write_all(response.as_bytes()).await?;
            }
            assert!(tokio::time::timeout(Duration::from_millis(100), listener.accept()).await.is_err(), "duplicate notification request");
            anyhow::Ok(())
        });
        let ctx = Ctx { received: Instant::now(), discord_id: 9142, guild: None, name: "Login caller".into() };
        let guard = bot.ingest.claim(db.1.id(ctx.discord_id)).unwrap();
        let out = bot.login(&ctx, "token", "login-token", guard).await?;
        assert!(out.description.unwrap().contains("Connected as"));
        let user = db.user_by_discord(ctx.discord_id).await?.unwrap();
        for _ in 0..3 {
            let out = bot.run_embed(&ctx, user.clone(), Cmd::Update).await?;
            assert!(out.description.unwrap().contains("already scheduled"));
        }
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), server).await???;
        assert!(bot.index_notifications.lock().unwrap().is_empty());
        db.delete_user(user.id).await?;
        Ok(())
    }

    #[tokio::test]
    async fn update_import_notifies_the_caller_on_success_and_failure() -> Result<()> {
        use std::io::Write;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let db = crate::db::connect(&url, Arc::new(crate::crypto::test_crypto())).await?;
        for (success, already_running, delivery_allowed) in [(true, false, true), (false, false, true), (true, true, true), (false, true, true), (true, false, false)] {
            let id = db.upsert_user(9140, "update-notification", "token").await?;
            db.set_export_id(id, Some(42)).await?;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?.to_string();
            let lb = crate::lb::Lb::with_base(&format!("http://{address}"), String::new());
            let mut bot = crate::meta::tests::bot(db.clone(), lb);
            bot.http = Arc::new(Client::builder().proxy(address, true).ratelimiter(None).build());
            let (release, released) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                released.await?;
                let status = if success { "completed" } else { "failed" };
                let mut replies = vec![("GET /1/export/42 ", "application/json",
                    format!(r#"{{"export_id":42,"status":"{status}"}}"#).into_bytes())];
                if success {
                    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
                    zip.start_file("listens/2024/1.jsonl", zip::write::SimpleFileOptions::default())?;
                    writeln!(zip, r#"{{"listened_at":100,"track_metadata":{{"artist_name":"A","track_name":"T"}}}}"#)?;
                    replies.extend([
                        ("GET /1/export/42/download ", "application/zip", zip.finish()?.into_inner()),
                        ("GET /1/user/update-notification/listen-count ", "application/json", br#"{"payload":{"count":1}}"#.to_vec()),
                        ("GET /1/user/update-notification/listens?count=1000&min_ts=99 ", "application/json", br#"{"payload":{"listens":[]}}"#.to_vec()),
                        ("GET /1/user/update-notification/listen-count ", "application/json", br#"{"payload":{"count":1}}"#.to_vec()),
                    ]);
                }
                replies.extend([
                    ("POST /api/v10/users/@me/channels ", "application/json", br#"{"id":"9141","type":1}"#.to_vec()),
                    ("POST /api/v10/channels/9141/messages ", "application/json", b"{}".to_vec()),
                ]);
                for (path, mime, body) in replies {
                    let (mut socket, _) = listener.accept().await?;
                    let mut request = Vec::new();
                    loop {
                        let mut buffer = [0; 4096];
                        let n = socket.read(&mut buffer).await?;
                        anyhow::ensure!(n > 0, "request closed early");
                        request.extend_from_slice(&buffer[..n]);
                        if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                            let headers = String::from_utf8_lossy(&request[..end]);
                            let length = headers.lines().find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap())).unwrap_or(0);
                            if request.len() >= end + 4 + length { break; }
                        }
                    }
                    let request = String::from_utf8_lossy(&request);
                    assert!(request.starts_with(path), "unexpected request: {request}");
                    if path.contains("users/@me") {
                        assert!(request.contains(r#""recipient_id":"9140""#));
                    } else if path.contains("/messages") {
                        assert!(request.contains(if success { "Your history is downloaded" } else { "could not be verified or completed" }));
                    }
                    let status = if !delivery_allowed && path.contains("/messages") { "403 Forbidden" } else { "200 OK" };
                    let header = format!("HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nX-RateLimit-Remaining: 20\r\nConnection: close\r\n\r\n", body.len());
                    socket.write_all(header.as_bytes()).await?;
                    socket.write_all(&body).await?;
                }
                assert!(tokio::time::timeout(Duration::from_millis(100), listener.accept()).await.is_err(), "duplicate notification request");
                anyhow::Ok(())
            });
            let ctx = Ctx { received: Instant::now(), discord_id: 9140, guild: None, name: "Update caller".into() };
            let user = db.user(id).await?;
            let existing = already_running.then(|| bot.ingest.claim(user.discord_hash).unwrap());
            let out = bot.run_embed(&ctx, user, Cmd::Update).await?;
            assert!(out.description.unwrap().contains("You'll get a DM"));
            for _ in 0..3 {
                let out = bot.run_embed(&ctx, db.user(id).await?, Cmd::Update).await?;
                assert!(out.description.unwrap().contains("already scheduled"));
            }
            release.send(()).unwrap();
            let running = existing.map(|guard| {
                let ingest = bot.ingest.clone();
                tokio::spawn(async move { ingest.index_now(id, guard).await })
            });
            tokio::time::timeout(std::time::Duration::from_secs(5), server).await???;
            if let Some(running) = running {
                assert_eq!(running.await?.is_ok(), success);
            }
            let user = db.user(id).await?;
            assert_eq!(user.indexed, success);
            assert_eq!(user.lb_token.is_none(), success);
            assert!(bot.index_notifications.lock().unwrap().is_empty());
            db.delete_user(id).await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn mapped_current_listen_does_not_hide_unresolved_legacy_counts() -> Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let db = crate::db::connect(&url, Arc::new(crate::crypto::test_crypto())).await?;
        let id = db.upsert_user(9012, "legacy-counts-regression", "token").await?;
        let entry = db.intern(&[crate::lb::Listen { listened_at: 100.0, recording_msid: None,
            track_metadata: crate::lb::TrackMetadata { artist_name: "Legacy Count Artist".into(),
                track_name: "Legacy song".into(), ..Default::default() } }]).await?[0];
        db.store(id, vec![entry; 10], true).await?;
        let artist = db.find(Kind::Artist, "Legacy Count Artist", None).await?.unwrap().0;
        assert_eq!(db.plays(Kind::Artist, artist, id, false).await?, 10);
        assert_eq!(db.find_mapped(Kind::Artist, "No Such Legacy Artist", None, &Value::Null).await?, IdentityMatch::Missing);
        const NOW: &str = r#"{"payload":{"listens":[{"track_metadata":{
            "artist_name":"Legacy Count Artist","track_name":"Legacy song",
            "mbid_mapping":{"artist_mbids":["5da64f24-f9a1-4800-aaee-000000000112"]}
        }}]}}"#;
        let (addr, server) = crate::lb::tests::fake_lb(&[(200, 10, NOW)]).await;
        let bot = crate::meta::tests::bot(db.clone(), crate::lb::Lb::with_base(&format!("http://{addr}"), String::new()));
        let user = db.user(id).await?;
        let ctx = Ctx { received: Instant::now(), discord_id: 9012, guild: None, name: "Legacy".into() };
        let out = bot.run_embed(&ctx, user, Cmd::Wk { kind: Kind::Artist, global: true, query: None }).await?;
        let text = out.description.unwrap();
        assert!(text.contains("cannot be verified"), "{text}");
        assert!(!text.contains("No one"), "{text}");
        assert_eq!(server.await?.len(), 1);
        db.delete_user(id).await?;
        Ok(())
    }

    #[tokio::test]
    async fn artistpace_prefers_the_complete_numeric_artist_name() -> Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let db = crate::db::connect(&url, std::sync::Arc::new(crate::crypto::test_crypto())).await?;
        let id = db.upsert_user(409, "numeric-artist-pace", "token").await?;
        let listens = [crate::lb::Listen { listened_at: (crate::hist::now() - 100) as f64, recording_msid: None,
            track_metadata: crate::lb::TrackMetadata { artist_name: "50 Cent".into(), track_name: "Pace probe".into(), ..Default::default() } }];
        db.store(id, db.intern(&listens).await?, true).await?;
        let user = db.user(id).await?;
        let bot = crate::meta::tests::bot(db.clone(), crate::lb::Lb::new(String::new()));
        let ctx = Ctx { received: std::time::Instant::now(), discord_id: 409, guild: None, name: "Test".into() };
        for arg in ["50 Cent", "0 50 Cent", "1000 50 Cent"] {
            let out = bot.hist(&ctx, &user, Hc::ArtistPace, Kind::Artist, arg).await?;
            assert_eq!(out.embed.title.as_deref(), Some("Your pace for 50 Cent"));
        }
        db.delete_user(id).await?;
        Ok(())
    }

    #[tokio::test]
    async fn art_timeout_uses_the_known_cover_and_track_link() -> Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let db = crate::db::connect(&url, Arc::new(crate::crypto::test_crypto())).await?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let lb = crate::lb::Lb::with_base(&format!("http://{}", listener.local_addr()?), String::new());
        let bot = crate::meta::tests::bot(db, lb);
        let (seen, received) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(reply_after(listener, async {
            let _ = seen.send(());
            std::future::pending::<Result<()>>().await
        }, "{}"));
        let track_id = "e97f805a-ab48-4c52-855e-07049142113d";
        let mapping = serde_json::json!({
            "recording_mbid": track_id, "caa_release_mbid": "e97f805a-ab48-4c52-855e-07049142113e", "caa_id": 42
        });
        let cover = crate::lb::cover_url(&mapping).unwrap();
        let art = bot.art(Kind::Track, "Artist", Some("Track"), Some("Album"), mapping).await;
        server.abort();
        received.await?;
        assert_eq!(art.cover, Some(cover));
        assert_eq!(art.url, Some(crate::lb::page_url("track", track_id)));
        assert!(bot.art_cache.lock().unwrap().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn small_filtered_chart_does_not_fetch_a_second_metadata_batch() -> Result<()> {
        use crate::lb::{Listen, TrackMetadata};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let db = crate::db::connect(&url, Arc::new(crate::crypto::test_crypto())).await?;
        let ctx = Ctx { received: Instant::now(), discord_id: 376, guild: None, name: "Filtered chart".into() };
        let id = db.upsert_user(ctx.discord_id, "filtered-chart-test", "token").await?;
        let listens: Vec<_> = (0..60).map(|i| Listen {
            listened_at: 100.0 + f64::from(i), recording_msid: None,
            track_metadata: TrackMetadata {
                artist_name: "Filtered Chart Test".into(), track_name: format!("Track {i}"),
                release_name: Some(format!("Album {i}")), ..Default::default()
            },
        }).collect();
        db.store(id, db.intern(&listens).await?, true).await?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let lb = crate::lb::Lb::with_base(&format!("http://{}", listener.local_addr()?), String::new());
        let server = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await?;
            let mut request = [0; 1024];
            let n = first.read(&mut request).await?;
            assert!(request[..n].starts_with(b"POST /1/metadata/lookup/ "));
            let extra = tokio::time::timeout(Duration::from_millis(250), listener.accept()).await.is_ok();
            let body = serde_json::json!((0..50).map(|index| serde_json::json!({"index": index})).collect::<Vec<_>>()).to_string();
            first.write_all(format!("HTTP/1.1 200 OK\r\nX-RateLimit-Remaining: 20\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await?;
            anyhow::Ok(extra)
        });
        let bot = crate::meta::tests::bot(db.clone(), lb);
        let (chart, _) = crate::chart::parse(Kind::Album, "3x3 alltime ns");
        let out = bot.chart(&ctx, &chart).await;
        db.delete_user(id).await?;
        assert_eq!(out?.files.len(), 1);
        assert!(!tokio::time::timeout(Duration::from_secs(1), server).await???, "an extra batch was sent before the first returned");
        Ok(())
    }

    #[tokio::test]
    async fn empty_weekly_chart_waits_for_the_current_refresh() -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let db = crate::db::connect(&url, Arc::new(crate::crypto::test_crypto())).await?;
        let ctx = Ctx { received: Instant::now(), discord_id: 397, guild: None, name: "Weekly chart".into() };
        let id = db.upsert_user(ctx.discord_id, "weekly-chart", "token").await?;
        db.finish_index(id).await?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let lb = crate::lb::Lb::with_base(&format!("http://{}", listener.local_addr()?), String::new());
        let listens = serde_json::json!({"payload":{"listens":[{
            "listened_at": crate::hist::now() - 60,
            "track_metadata": {"artist_name":"Weekly Chart Test","track_name":"Fresh Track"}
        }]}}).to_string();
        let server = tokio::spawn(async move {
            for (path, body) in [("GET /1/user/weekly-chart/listens?", listens.as_str()), ("POST /1/metadata/lookup/ ", r#"[{"index":0}]"#)] {
                let (mut socket, _) = listener.accept().await?;
                let mut request = [0; 4096];
                let size = socket.read(&mut request).await?;
                assert!(request[..size].starts_with(path.as_bytes()));
                if path.starts_with("GET") {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
                let response = format!("HTTP/1.1 200 OK\r\nX-RateLimit-Remaining: 20\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                socket.write_all(response.as_bytes()).await?;
            }
            anyhow::Ok(())
        });
        let bot = crate::meta::tests::bot(db.clone(), lb);
        let (chart, _) = crate::chart::parse(Kind::Track, "2x2 weekly");
        let out = tokio::time::timeout(Duration::from_secs(5), bot.chart(&ctx, &chart)).await;
        db.delete_user(id).await?;
        let out = out??;
        assert_eq!(out.files.len(), 1);
        assert!(out.embed.footer.unwrap().text.contains("showing 1 of 4"));
        tokio::time::timeout(Duration::from_secs(1), server).await???;
        Ok(())
    }

    #[tokio::test]
    async fn chart_labels_saved_history_when_refresh_is_pending() -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use crate::lb::{Listen, TrackMetadata};

        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let db = crate::db::connect(&url, Arc::new(crate::crypto::test_crypto())).await?;
        let ctx = Ctx { received: Instant::now(), discord_id: 407, guild: None, name: "Saved chart".into() };
        let id = db.upsert_user(ctx.discord_id, "saved-chart", "token").await?;
        let entries = db.intern(&[Listen {
            listened_at: 100.0,
            recording_msid: None,
            track_metadata: TrackMetadata { artist_name: "Saved".into(), track_name: "Track".into(), ..Default::default() },
        }]).await?;
        db.store(id, entries, true).await?;
        db.finish_index(id).await?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let lb = crate::lb::Lb::with_base(&format!("http://{}", listener.local_addr()?), String::new());
        let (unblock, wait) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let mut refresh = None;
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await?;
                let mut request = [0; 2048];
                let n = socket.read(&mut request).await?;
                if request[..n].starts_with(b"GET /1/user/saved-chart/listens?") {
                    refresh = Some(socket);
                } else {
                    assert!(request[..n].starts_with(b"POST /1/metadata/lookup/ "));
                    socket.write_all(b"HTTP/1.1 200 OK\r\nX-RateLimit-Remaining: 20\r\nContent-Length: 13\r\nConnection: close\r\n\r\n[{\"index\":0}]").await?;
                }
            }
            wait.await?;
            let body = r#"{"payload":{"listens":[]}}"#;
            let header = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            refresh.unwrap().write_all(header.as_bytes()).await?;
            anyhow::Ok(())
        });
        let bot = crate::meta::tests::bot(db.clone(), lb);
        let (chart, _) = crate::chart::parse(Kind::Track, "1x1 alltime");
        let out = tokio::time::timeout(Duration::from_secs(5), bot.chart(&ctx, &chart)).await??;
        assert_eq!(out.files.len(), 1);
        assert!(out.embed.footer.unwrap().text.contains("Using saved history"));
        unblock.send(()).unwrap();
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn a_short_chart_renders_even_when_recording_metadata_times_out() -> Result<()> {
        use anyhow::Context as _;
        use crate::lb::{Listen, TrackMetadata};

        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let db = crate::db::connect(&url, Arc::new(crate::crypto::test_crypto())).await?;
        let ctx = Ctx { received: Instant::now(), discord_id: 396, guild: None, name: "Short chart".into() };
        let id = db.upsert_user(ctx.discord_id, "short-chart", "token").await?;
        let listens: Vec<_> = (0..49).map(|i| Listen {
            listened_at: 100.0 + f64::from(i),
            recording_msid: None,
            track_metadata: TrackMetadata {
                artist_name: "Short Chart Test".into(), track_name: format!("Track {i}"),
                recording_mbid: Some(format!("e97f805a-ab48-4c52-855e-{i:012x}")), ..Default::default()
            },
        }).collect();
        db.store(id, db.intern(&listens).await?, true).await?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let lb = crate::lb::Lb::with_base(&format!("http://{}", listener.local_addr()?), String::new());
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut socket, _) = listener.accept().await?;
            let mut request = [0; 4096];
            let n = socket.read(&mut request).await?;
            assert!(request[..n].starts_with(b"GET /1/metadata/recording/"));
            socket.write_all(b"HTTP/1.1 200 OK\r\nX-RateLimit-Remaining: 20\r\nContent-Length: 2\r\nConnection: close\r\n\r\n").await?;
            let (mut fallback, _) = listener.accept().await?;
            let n = fallback.read(&mut request).await?;
            assert!(request[..n].starts_with(b"POST /1/metadata/lookup/ "));
            fallback.write_all(b"HTTP/1.1 200 OK\r\nX-RateLimit-Remaining: 20\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]").await?;
            anyhow::Ok(())
        });
        let bot = crate::meta::tests::bot(db.clone(), lb);
        let (chart, _) = crate::chart::parse(Kind::Track, "10x10 alltime");
        let out = tokio::time::timeout(Duration::from_secs(12), bot.chart(&ctx, &chart)).await.context("chart did not render")??;
        tokio::time::timeout(Duration::from_secs(1), server).await.context("fallback lookup did not reach the mock server")???;
        db.delete_user(id).await?;
        let footer = out.embed.footer.unwrap().text;
        assert!(footer.contains("showing 49 of 100"));
        assert!(footer.contains("some chart data could not be loaded"));
        let image = crate::draw::decode_png(&out.files[0].file, 4096)?;
        assert_eq!(image.width() / image.height(), 2);
        Ok(())
    }

    async fn reply_after(
        listener: tokio::net::TcpListener,
        action: impl std::future::Future<Output = Result<()>>,
        body: &str,
    ) -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (mut socket, _) = listener.accept().await?;
        let mut request = [0; 1024];
        assert_ne!(socket.read(&mut request).await?, 0);
        action.await?;
        let response = format!(
            "HTTP/1.1 200 OK\r\nx-ratelimit-remaining: 10\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len(),
        );
        socket.write_all(response.as_bytes()).await?;
        Ok(())
    }

    #[tokio::test]
    async fn removal_cannot_succeed_after_gateway_reserves_login() -> Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let db = crate::db::connect(&url, Arc::new(crate::crypto::test_crypto())).await?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let lb = crate::lb::Lb::with_base(&format!("http://{}", listener.local_addr()?), String::new());
        let bot = crate::meta::tests::bot(db.clone(), lb);
        let ctx = Ctx { received: Instant::now(), discord_id: 103, guild: None, name: "Login test".into() };
        let id = db.upsert_user(ctx.discord_id, "login-test", "token").await?;
        let user = db.user(id).await?;
        let removal = || async {
            let response = bot.run_embed(&ctx, user.clone(), Cmd::Remove { confirm: true }).await?;
            assert!(response.description.unwrap().contains("can't be deleted"));
            assert!(db.user_by_discord(ctx.discord_id).await?.is_some());
            Ok(())
        };
        let interaction: Interaction = serde_json::from_value(serde_json::json!({
            "id": "1", "application_id": "2", "type": 5, "token": "fixture",
            "attachment_size_limit": 0, "authorizing_integration_owners": {}, "entitlements": [],
            "data": {"custom_id": "login", "components": []},
            "user": {"id": ctx.discord_id.to_string(), "username": "tester", "discriminator": "0"},
        }))?;
        let event = Event::InteractionCreate(Box::new(twilight_model::gateway::payload::incoming::InteractionCreate(interaction)));
        let failed = bot.reserve_login(&event).expect("login owns the account before dispatch");
        assert!(Bot::acknowledge_login(Some(failed), async { anyhow::bail!("Discord acknowledgement failed") }).await.is_err());
        let guard = bot.reserve_login(&event).expect("failed acknowledgement released the account");
        removal().await?;
        let guard = Bot::acknowledge_login(Some(guard), removal()).await?.expect("login owns the account");
        let (login, fake) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(bot.login(&ctx, "invalid", "", guard), reply_after(listener, removal(), r#"{"valid":false}"#))
        }).await?;
        fake?;
        assert!(login?.description.unwrap().contains("Invalid token"));
        assert!(bot.index_notifications.lock().unwrap().is_empty());
        bot.run_embed(&ctx, user, Cmd::Remove { confirm: true }).await?;
        assert!(db.user_by_discord(ctx.discord_id).await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn server_ranking_reads_members_after_artwork() -> Result<()> {
        use crate::lb::{Listen, TrackMetadata};

        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let db = crate::db::connect(&url, Arc::new(crate::crypto::test_crypto())).await?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let lb = crate::lb::Lb::with_base(&format!("http://{}", listener.local_addr()?), String::new());
        let bot = crate::meta::tests::bot(db.clone(), lb);
        let guild = 104;
        let ctx = Ctx { received: Instant::now(), discord_id: 104, guild: Some(guild), name: "Ranking Caller".into() };
        let caller = db.upsert_user(ctx.discord_id, "ranking-caller", "token").await?;
        let departed = db.upsert_user(105, "ranking-departed", "token").await?;
        let history = db.intern(&[Listen {
            listened_at: 100.0,
            recording_msid: None,
            track_metadata: TrackMetadata {
                artist_name: "Ranking Test Artist".into(),
                track_name: "Ranking Test Track".into(),
                recording_mbid: Some("e97f805a-ab48-4c52-855e-07049142113d".into()),
                ..Default::default()
            },
        }]).await?;
        db.store(caller, history.clone(), true).await?;
        db.store(departed, history, true).await?;
        db.add_members(guild, &[(104, ctx.name.clone()), (105, "Departed Listener".into())]).await?;
        let command = || Cmd::Wk {
            kind: Kind::Track, global: false, query: Some("Ranking Test Artist - Ranking Test Track".into()),
        };
        let user = db.user(caller).await?;
        let stale = tokio::select! {
            response = bot.run_embed(&ctx, user.clone(), command()) => response?,
            _ = listener.accept() => panic!("WhoKnows tried to fetch artwork with a stale roster"),
        };
        assert_eq!(stale.description, crate::hist::roster_pending().description);

        bot.roster_gate.lock().unwrap().mark_ready(guild);
        let departure = async {
            bot.roster_gate.lock().unwrap().enqueue(guild, false);
            db.remove_member(guild, 105).await?;
            bot.roster_gate.lock().unwrap().complete(guild);
            Ok(())
        };
        let (ranking, fake) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(bot.run_embed(&ctx, user, command()), reply_after(listener, departure, "{}"))
        }).await?;
        fake?;
        let description = ranking?.description.unwrap();
        assert!(description.contains("Ranking Caller"));
        assert!(!description.contains("Departed Listener"));
        db.delete_user(departed).await?;
        db.delete_user(caller).await?;
        Ok(())
    }

    #[test]
    fn overflow_coalesces_events_and_waits_for_queued_work() {
        use twilight_model::gateway::payload::incoming::GuildDelete;

        let mut gate = RosterGate::default();
        gate.mark_ready(42);
        gate.mark_ready(24);
        gate.enqueue(42, false);
        let unavailable = Event::GuildDelete(GuildDelete { id: Id::new(42), unavailable: Some(true) });
        gate.recover_event(42, &unavailable, Instant::now());
        let leave = Event::GuildDelete(GuildDelete { id: Id::new(42), unavailable: None });
        gate.recover_event(42, &leave, Instant::now());
        gate.mark_ready(42);
        assert_eq!(gate.ticket(42), None);
        assert!(gate.ticket(24).is_some());
        assert!(gate.next_repair(0, 1, &HashSet::new()).is_none());
        gate.complete(42);
        assert!(gate.next_repair(0, 1, &HashSet::from([42])).is_none());
        assert_eq!(gate.next_repair(0, 1, &HashSet::new()), Some((42, Repair::Leave, true)));
        assert_eq!(gate.ticket(42), None);
    }

    #[test]
    fn recovery_cleans_up_a_departed_installation_before_rejoining() {
        let mut gate = RosterGate::default();
        let now = Instant::now();
        gate.enqueue(42, true);
        gate.schedule_recovery(42, Repair::Leave, now - Duration::from_secs(1));
        gate.schedule_recovery(42, Repair::Join("New server".into()), now);
        // An older removal can still be in the worker queue.
        gate.schedule_recovery(42, Repair::Leave, now - Duration::from_secs(1));
        assert!(gate.next_repair(0, 1, &HashSet::new()).is_none());
        gate.complete(42);
        let expected = Repair::Join("New server".into());
        assert_eq!(gate.next_repair(0, 1, &HashSet::new()), Some((42, expected, true)));

        gate.retry(42, Repair::Join("New server".into()), true);
        gate.mark_ready(42);
        assert_eq!(gate.ticket(42), None);
        gate.repairs.get_mut(&42).unwrap().0 = now;
        assert_eq!(gate.next_repair(0, 1, &HashSet::new()), Some((42, Repair::Join("New server".into()), true)));
    }

    #[test]
    fn transient_failure_advances_the_repair_deadline() {
        let mut gate = RosterGate::default();
        gate.mark_ready(42);
        let original_deadline = Instant::now() + Duration::from_secs(120);
        gate.repairs.insert(42, (original_deadline, Repair::Refresh));
        gate.retry(42, Repair::Refresh, false);
        let (due, _) = gate.repairs.get_mut(&42).unwrap();
        assert!(*due < original_deadline);
        *due = Instant::now();
        assert_eq!(gate.ticket(42), None);
        assert_eq!(gate.next_repair(0, 1, &HashSet::new()), Some((42, Repair::Refresh, false)));
        gate.mark_ready(42);
        assert!(gate.ticket(42).is_some());
    }

    #[test]
    fn pending_roster_changes_block_reads_and_invalidate_old_tickets() {
        let mut gate = RosterGate::default();
        assert_eq!(gate.ticket(42), None);
        gate.mark_ready(42);
        gate.mark_ready(24);
        let old = gate.ticket(42).unwrap();
        gate.enqueue(42, false);
        assert_eq!(gate.ticket(42), None);
        assert!(gate.ticket(24).is_some());
        gate.complete(42);
        assert_ne!(gate.ticket(42).unwrap(), old);
        gate.enqueue(42, true);
        gate.complete(42);
        assert_eq!(gate.ticket(42), None);
    }

    #[test]
    fn refreshed_roster_rejects_delayed_membership_writes() {
        let mut state = MemberState::default();
        let received = Instant::now() - Duration::from_secs(1);
        state.refreshed = Some(Instant::now() - Duration::from_millis(500));
        assert!(!state.accepts_command(1, received));
        assert!(state.accepts_command(1, Instant::now()));
        let mut departed = MemberState::default();
        departed.departures.insert(1, Instant::now() - Duration::from_millis(500));
        assert!(!departed.accepts_command(1, received));
        assert!(departed.accepts_command(2, received));
    }

    #[test]
    fn roster_refresh_applies_changes_after_all_unique_chunks() {
        let mut refresh = MemberRefresh {
            nonce: "test".into(), started: Instant::now(), chunks: Default::default(),
            members: Default::default(), changes: Default::default(),
        };
        assert!(!refresh.complete(1, 2, [(10, "Departing".into())]));
        refresh.changes.insert(10, None);
        refresh.changes.insert(11, Some("Renamed".into()));
        assert!(!refresh.complete(1, 2, [(12, "Duplicate chunk".into())]));
        assert!(refresh.complete(0, 2, [(11, "Old name".into()), (13, "Present".into())]));
        assert_eq!(refresh.members, HashMap::from([(11, "Renamed".into()), (13, "Present".into())]));
    }

    #[test]
    fn text_aliases() {
        assert!(matches!(parse_text("wa", ""), Some(Cmd::Wk { kind: Kind::Album, global: false, query: None })));
        assert!(matches!(parse_text("gwt", "a - b"), Some(Cmd::Wk { kind: Kind::Track, global: true, query: Some(q) }) if q == "a - b"));
        assert_eq!(parse_text("remove", "confirm"), Some(Cmd::Remove { confirm: true }));
        assert_eq!(parse_text("remove", ""), Some(Cmd::Remove { confirm: false }));
        assert_eq!(parse_text("hello", ""), None);
        assert_eq!(parse_text("featured", "block"), Some(Cmd::FeaturedBlock));
        assert_eq!(parse_text("featured", ""), None);
        assert_eq!(parse_text("fm", ""), None, "renamed to np");
        assert_eq!(parse_text("np", ""), Some(Cmd::Np));
        assert_eq!(parse_text("dda", "a - b"), Some(Cmd::Hist { cmd: Hc::DiscoveryDate, kind: Kind::Album, arg: "a - b".into() }));
        assert!(matches!(parse_text("o", "3"), Some(Cmd::Hist { cmd: Hc::Overview, .. })));
        assert_eq!(parse_text("tz", "New York"), Some(Cmd::Timezone(Some("New York".into()))));
        assert_eq!(parse_text("timezone", ""), Some(Cmd::Timezone(None)));
        assert!(matches!(parse_text("od", ""), Some(Cmd::Hist { cmd: Hc::Overdue, kind: Kind::Track, .. })));
        assert!(matches!(parse_text("sice", ""), Some(Cmd::Hist { cmd: Hc::ServerIceberg, .. })));
        assert!(matches!(parse_text("c", "4x4 Radiohead"), Some(Cmd::Chart { chart, artist: Some(a), private: false }) if chart.cols == 4 && a == "Radiohead"));
        assert!(matches!(parse_text("ac", ""), Some(Cmd::Chart { chart, artist: None, .. }) if chart.kind == Kind::Artist));
        assert!(matches!(parse_text("tc", ""), Some(Cmd::Chart { chart, .. }) if chart.kind == Kind::Track));
        assert!(matches!(parse_text("aoty", "2020"), Some(Cmd::Chart { chart, artist: None, .. }) if chart.year == Some(2020)));
    }

    #[test]
    fn slash_options_become_text_words() {
        use twilight_model::application::interaction::application_command::CommandDataOption;
        let data = |name: &str, options: Vec<(&str, CommandOptionValue)>| CommandData {
            guild_id: None,
            id: Id::new(1),
            name: name.into(),
            kind: CommandType::ChatInput,
            options: options.into_iter().map(|(n, value)| CommandDataOption { name: n.into(), value }).collect(),
            resolved: None,
            target_id: None,
        };
        let hist = |d| match parse_slash(&d) { Some(Cmd::Hist { arg, .. }) => arg, c => panic!("{c:?}") };
        let s = |v: &str| CommandOptionValue::String(v.into());
        assert_eq!(hist(data("artistpace", vec![("artist", s("Radiohead")), ("goal", CommandOptionValue::Integer(1000))])), "1000 Radiohead");
        assert_eq!(hist(data("artistpace", vec![("artist", s("50 Cent"))])), "0 50 Cent");
        assert_eq!(hist(data("artistpace", vec![("goal", CommandOptionValue::Integer(500))])), "500 ");
        assert_eq!(hist(data("growth", vec![("artist", s("Radiohead")), ("year", CommandOptionValue::Integer(2025))])), "2025 Radiohead");
        assert_eq!(hist(data("growth", vec![("artist", s("1975"))])), "0 1975");
        assert_eq!(hist(data("growth", vec![("artist", s("2020 Vision"))])), "0 2020 Vision");
        assert_eq!(hist(data("growth", vec![("artist", s("2002"))])), "0 2002");
        assert_eq!(parse_slash(&data("prefix", vec![("prefix", s("   "))])), Some(Cmd::Prefix(None)));
        assert_eq!(hist(data("discoveries", vec![("time-period", s("year")), ("type", s("album"))])), "year album");
        assert_eq!(hist(data("taste", vec![("user", CommandOptionValue::User(Id::new(5))), ("time-period", s("all"))])), "<@5> all");
        assert_eq!(parse_slash(&data("lastlistened", vec![("type", s("artist")), ("query", s("Björk"))])),
            Some(Cmd::Hist { cmd: Hc::LastListened, kind: Kind::Artist, arg: "Björk".into() }));
        assert_eq!(parse_slash(&data("discoverydate", vec![("type", s("track")), ("query", s("a - b"))])),
            Some(Cmd::Hist { cmd: Hc::DiscoveryDate, kind: Kind::Track, arg: "a - b".into() }));
        for c in PERIOD_CHOICES {
            assert!(crate::stats::period(c.1).is_some(), "{c:?}");
        }
        assert!(slash_commands(false).len() > HIST_SLASH.len());
    }

    #[test]
    fn crown_rules() {
        assert!(has_crown(Kind::Artist, false, &[30, 5]));
        assert!(!has_crown(Kind::Artist, false, &[425]), "single listener");
        assert!(!has_crown(Kind::Artist, false, &[29, 5]), "under 30 plays");
        assert!(!has_crown(Kind::Artist, true, &[425, 5]), "global");
        assert!(!has_crown(Kind::Album, false, &[425, 5]), "album");
        assert!(!has_crown(Kind::Artist, false, &[]));
    }

    #[test]
    fn art_keys_prefer_mbid_for_artists() {
        let mapped = serde_json::json!({"artist_mbids": ["m1"]});
        let (key, name) = art_keys(Kind::Artist, "Eden", "", &mapped);
        assert_eq!(key, (Kind::Artist, "m1".into(), "mbid".into()));
        assert_eq!(name, (Kind::Artist, "eden".into(), String::new()));
        let (key, name) = art_keys(Kind::Artist, "Eden", "", &Value::Null);
        assert_eq!(key, name);
        // Albums and tracks don't use the id key.
        let (key, name) = art_keys(Kind::Album, "Eden", "Vertigo", &mapped);
        assert_eq!(key, name);
    }

    #[test]
    fn art_cache_ttl_and_cap() {
        let now = std::time::Instant::now();
        let old = now - ART_TTL - std::time::Duration::from_secs(1);
        let key = |i: usize| (Kind::Artist, format!("a{i}"), String::new());
        let art = Art { cover: Some("u".into()), ..Art::default() };
        let mut c = HashMap::new();
        cache_put(&mut c, key(0), art.clone(), old);
        assert_eq!(cache_get(&c, &key(0)), None, "expired entry is not served");
        cache_put(&mut c, key(1), art.clone(), now);
        assert_eq!(cache_get(&c, &key(1)), Some(art.clone()));
        // When full, expired entries go first and fresh ones stay.
        for i in 2..ART_CACHE_MAX {
            cache_put(&mut c, key(i), art.clone(), now);
        }
        cache_put(&mut c, key(ART_CACHE_MAX), art.clone(), now);
        assert_eq!(c.len(), ART_CACHE_MAX);
        assert!(!c.contains_key(&key(0)) && c.contains_key(&key(1)));
        // When full of fresh entries, it evicts the oldest quarter rather than wiping the cache.
        let newer = now + std::time::Duration::from_secs(1);
        cache_put(&mut c, key(ART_CACHE_MAX - 1), art.clone(), newer);
        cache_put(&mut c, key(ART_CACHE_MAX + 1), art.clone(), newer);
        assert!(c.len() <= ART_CACHE_MAX && c.len() >= ART_CACHE_MAX * 3 / 4);
        assert!(c.contains_key(&key(ART_CACHE_MAX - 1)));
        assert!(c.contains_key(&key(ART_CACHE_MAX + 1)));
    }

    #[test]
    fn slash_list_and_escape() {
        assert_eq!(slash_commands(false).len(), 45);
        assert_eq!(escape("a*b_c"), "a\\*b\\_c");
        assert_eq!(link_text("Vignette (Live In Mexico City)"), "Vignette (Live In Mexico City)");
        assert_eq!(link_text("Song [Remix]"), "Song (Remix)");
    }

    #[test]
    fn slash_command_contexts_and_integrations() {
        for user_install in [false, true] {
            let commands = slash_commands(user_install);
            assert_eq!(commands.len(), 45);
            let expected_dm_contexts = if user_install {
                vec![InteractionContextType::Guild, InteractionContextType::BotDm, InteractionContextType::PrivateChannel]
            } else {
                vec![InteractionContextType::Guild, InteractionContextType::BotDm]
            };
            let expected_dm_integrations = if user_install {
                vec![ApplicationIntegrationType::GuildInstall, ApplicationIntegrationType::UserInstall]
            } else {
                vec![ApplicationIntegrationType::GuildInstall]
            };
            for command in &commands {
                twilight_validate::command::command(command).unwrap_or_else(|e| panic!("{}: {e}", command.name));
                if SERVER_ONLY_SLASH.contains(&command.name.as_str()) {
                    assert_eq!(command.contexts.as_deref(), Some(&[InteractionContextType::Guild][..]), "{}", command.name);
                    assert_eq!(command.integration_types.as_deref(), Some(&[ApplicationIntegrationType::GuildInstall][..]), "{}", command.name);
                } else {
                    assert_eq!(command.contexts.as_deref(), Some(expected_dm_contexts.as_slice()), "{}", command.name);
                    assert_eq!(command.integration_types.as_deref(), Some(expected_dm_integrations.as_slice()), "{}", command.name);
                }
            }
            for name in SERVER_ONLY_SLASH {
                assert!(commands.iter().any(|c| c.name == name), "missing server-only command {name}");
            }
        }
    }

    #[test]
    fn interaction_guild_requires_guild_installation() -> Result<()> {
        let make = |guild_id: Option<&str>, owners: serde_json::Value| -> Result<Interaction> {
            let mut value = serde_json::json!({
                "id": "1", "application_id": "2", "type": 2, "token": "fixture",
                "attachment_size_limit": 0, "authorizing_integration_owners": owners, "entitlements": [],
                "data": {"id": "3", "name": "np", "type": 1},
                "user": {"id": "4", "username": "tester", "discriminator": "0"},
            });
            if let Some(id) = guild_id {
                value["guild_id"] = serde_json::json!(id);
            }
            Ok(serde_json::from_value(value)?)
        };
        assert_eq!(interaction_guild(&make(Some("42"), serde_json::json!({"0": "42"}))?), Some(42));
        assert_eq!(interaction_guild(&make(Some("42"), serde_json::json!({"1": "4"}))?), None);
        assert_eq!(interaction_guild(&make(None, serde_json::json!({"0": "0"}))?), None);
        assert_eq!(interaction_guild(&make(None, serde_json::json!({"1": "4"}))?), None);
        Ok(())
    }

    #[tokio::test]
    async fn dm_text_commands_reply_appropriately() -> Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let db = crate::db::connect(&url, Arc::new(crate::crypto::test_crypto())).await?;
        let bot = crate::meta::tests::bot(db, crate::lb::Lb::new(String::new()));
        let dm = Ctx { received: Instant::now(), discord_id: 410, guild: None, name: "DM user".into() };
        let server = Ctx { received: Instant::now(), discord_id: 410, guild: Some(411), name: "Server user".into() };
        assert_eq!(bot.prefix(None), DEFAULT_PREFIX);
        assert!(bot.run_text(&dm, DEFAULT_PREFIX, Cmd::Help).await.embed.description.unwrap().contains("**Commands**"));
        assert!(bot.run_text(&dm, DEFAULT_PREFIX, Cmd::Prefix(None)).await.embed.description.unwrap().contains("only work in servers"));
        assert!(bot.run_text(&server, DEFAULT_PREFIX, Cmd::Prefix(None)).await.embed.description.unwrap().contains("Use `/prefix`"));
        assert!(bot.run_text(&dm, DEFAULT_PREFIX, Cmd::RefreshMembers).await.embed.description.unwrap().contains("only works in servers"));
        assert!(bot.run_text(&server, DEFAULT_PREFIX, Cmd::RefreshMembers).await.embed.description.unwrap().contains("Use `/refreshmembers`"));

        let empty_prefix = bot.run(&server, Cmd::Prefix(None)).await.unwrap().embed.description.unwrap();
        assert!(empty_prefix.contains("1 to 5"));
        let bad_login = bot.login(&dm, "not\nvalid", "tok", bot.ingest.claim(999).unwrap()).await.unwrap().description.unwrap();
        assert!(bad_login.contains("Invalid token"));

        let registered_dm = Ctx { received: Instant::now(), discord_id: 912, guild: None, name: "DM user".into() };
        let u = bot.db().upsert_user(registered_dm.discord_id, "dm-rejection-user", "tok").await?;
        for cmd in [
            Cmd::Wk { kind: Kind::Artist, global: false, query: None },
            Cmd::Hist { cmd: Hc::Taste, kind: Kind::Artist, arg: String::new() },
            Cmd::Hist { cmd: Hc::Affinity, kind: Kind::Artist, arg: String::new() },
            Cmd::Hist { cmd: Hc::ServerIceberg, kind: Kind::Artist, arg: String::new() },
        ] {
            let reply = bot.run_text(&registered_dm, DEFAULT_PREFIX, cmd).await.embed.description.unwrap();
            assert!(reply.contains("only work") || reply.contains("only compares") || reply.contains("only lists"), "{reply}");
        }
        bot.db().delete_user(u).await?;
        Ok(())
    }
}
