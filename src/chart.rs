//! fmbot's image charts (`,c` albums, `,ac` artists, `,tc` tracks), ranked from the stored history. Covers come from
//! ListenBrainz's metadata and the Cover Art Archive; covers are composited onto the canvas and labels are rendered
//! from SVG to PNG. The Edit button under a chart opens fmbot's settings form and redraws the chart in place.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use resvg::tiny_skia::{Color, FilterQuality, IntRect, Pixmap, PixmapMut, PixmapPaint, Transform};
use futures_util::{Stream, StreamExt as _, stream};
use serde_json::Value;
use tokio::sync::OnceCell;
use twilight_model::{
    application::{
        command::{Command, CommandType},
        interaction::application_command::{CommandDataOption, CommandOptionValue},
    },
    channel::message::{
        Component, Embed,
        component::{
            ActionRow, Button, ButtonStyle, CheckboxGroup, CheckboxGroupOption, Label, SelectMenu, SelectMenuOption, SelectMenuType,
            TextInput, TextInputStyle,
        },
    },
    http::{attachment::Attachment, interaction::InteractionResponse},
};
use twilight_util::builder::{
    command::{BooleanBuilder, CommandBuilder, IntegerBuilder, StringBuilder, SubCommandBuilder, UserBuilder},
    embed::{EmbedBuilder, EmbedFooterBuilder, ImageSource},
    interaction_response::ModalBuilder,
};

use crate::{
    bot::{Bot, COLOR, Ctx, Out, art_keys, cache_get, escape, login_first, reply},
    db::Kind,
    draw::{FALLBACK, SANS, xml},
    hist::{capitalized, kind_word, mention, now, with_note},
    history::Entry,
    lb::{album_key, cover_url, thumb},
    stats::{self, DAY},
};

/// Slash sizes; the text command takes any up to 100 images.
const SIZES: [(&str, &str); 12] = [
    ("2x2 (4)", "2x2"), ("3x3 (9)", "3x3"), ("4x4 (16)", "4x4"), ("5x5 (25)", "5x5"), ("6x6 (36)", "6x6"), ("7x7 (49)", "7x7"),
    ("8x8 (64)", "8x8"), ("10x10 (100)", "10x10"), ("5x4 (20)", "5x4"), ("6x4 (24)", "6x4"), ("8x5 (40)", "8x5"), ("10x5 (50)", "10x5"),
];
/// fmbot's period choices; `None` = all time. Their values in forms and slash choices are the day count, 0 for all time.
const PERIODS: [(&str, Option<i64>); 6] =
    [("Weekly", Some(7)), ("Monthly", Some(30)), ("Quarterly", Some(90)), ("Half-yearly", Some(182)), ("Yearly", Some(365)), ("All time", None)];
/// How many of the top entries a chart looks through when filters or skipping can drop some. Each 50 costs 2–3 LB requests.
// shortcut: albums below the user's top 200 of the period are never reached; raise it if filtered charts come up short.
const SCAN: usize = 200;
/// MusicBrainz takes 1 request/s and the bot's queue turns away anything more than 2 s ahead, so a chart fetches at most
/// this many artist photos it hasn't cached; the rest show the artist's most played album until a later chart caches them.
const NEW_PHOTOS: usize = 3;
const COVER_BYTES: usize = 512 * 1024;
const COVER_CONCURRENCY: usize = 24;
const PHOTO_LOOKUP_LIMIT: Duration = Duration::from_secs(2);
const COVER_ATTEMPT_LIMIT: Duration = Duration::from_secs(1);
const COVER_TIMEOUT: Duration = Duration::from_secs(3);
const COVER_BUDGET: Duration = Duration::from_secs(20);
const METADATA_REQUEST_LIMIT: Duration = Duration::from_secs(4);
const COVER_CACHE_BYTES: usize = 16 << 20;
const METADATA_TTL: Duration = Duration::from_secs(15 * 60);
/// Four charts per user in 40 seconds. Metadata shares the ListenBrainz request queue.
const PER_WINDOW: u8 = 4;
const WINDOW: std::time::Duration = std::time::Duration::from_secs(40);

/// What to draw. Small enough to fit in the Edit button's id (see `button_id`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Chart {
    pub kind: Kind,
    pub cols: u32,
    pub rows: u32,
    /// `None` = all time.
    pub days: Option<i64>,
    pub titles: bool,
    pub plays: bool,
    pub skip: bool,
    pub rainbow: bool,
    /// Albums only, like `year` and `decade`.
    pub no_singles: bool,
    pub year: Option<i64>,
    pub decade: Option<i64>,
    /// Only this artist (an `artists` id).
    pub artist: Option<i32>,
    /// Discord id of the person whose chart it is; `None` = whoever ran it.
    pub target: Option<i64>,
}

impl Chart {
    fn new(kind: Kind) -> Self {
        Self {
            kind,
            cols: 3,
            rows: 3,
            days: Some(7),
            titles: true,
            plays: false,
            skip: false,
            rainbow: false,
            no_singles: false,
            year: None,
            decade: None,
            artist: None,
            target: None,
        }
    }

    /// fmbot's default period: all time when filtering on a release year or an artist, else a week.
    fn default_days(&self, artist: bool) -> Option<i64> {
        (self.year.is_none() && self.decade.is_none() && !artist).then_some(7)
    }

    /// Album filters that need each album's release group.
    fn filtered(&self) -> bool {
        self.kind == Kind::Album && (self.year.is_some() || self.decade.is_some() || self.no_singles)
    }

    /// Why this chart can't be drawn, as a reply.
    fn invalid(&self) -> Option<&'static str> {
        if !(1..=20).contains(&self.cols) || !(1..=20).contains(&self.rows) || self.cols * self.rows > 100 {
            return Some("The size must look like `3x3` or `5x4`: up to 20 on a side and 100 images in all.");
        }
        let years = 1900..=this_year();
        if self.year.is_some_and(|y| !years.contains(&y)) || self.decade.is_some_and(|d| !years.contains(&d)) {
            return Some("The release filter must be a year like `2023` or a decade like `90s`.");
        }
        None
    }
}

fn this_year() -> i64 {
    stats::civil(now().div_euclid(DAY)).0
}

/// `3x3`, `20x5`: fmbot's `WxH` with up to 3 digits a side; the size limits are checked by `Chart::invalid`.
fn size(word: &str) -> Option<(u32, u32)> {
    let (a, b) = word.split_once('x')?;
    let side = |s: &str| s.parse().ok().filter(|_| (1..=3).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()) && !s.starts_with('0'));
    Some((side(a)?, side(b)?))
}

fn year(word: &str) -> Option<i64> {
    word.parse().ok().filter(|y| (1900..=this_year()).contains(y))
}

/// fmbot's decades: `80s`, `1980`, `1980s`, `80` (below 30 means the 2000s).
fn decade(word: &str) -> Option<i64> {
    let digits = word.strip_suffix(['s', 'S']).unwrap_or(word);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: i64 = digits.parse().ok()?;
    let expanded = if n < 100 { n + if n < 30 { 2000 } else { 1900 } } else { n };
    (1900..=this_year()).contains(&expanded).then_some(expanded / 10 * 10)
}

/// fmbot's text options in any order; the words left over name an artist to filter on. `aoty`/`aotd` (which their
/// aliases put first) filter on a bare year/decade from the text, or this one.
pub(crate) fn parse(kind: Kind, arg: &str) -> (Chart, Option<String>) {
    let mut c = Chart::new(kind);
    let (mut days, mut rest, mut aoty, mut aotd) = (None, Vec::new(), false, false);
    for w in arg.split_whitespace() {
        let l = w.to_lowercase();
        match l.as_str() {
            "playcounts" | "plays" | "pc" => c.plays = true,
            "notitles" | "nt" => c.titles = false,
            "skipemptyimages" | "skipemptyalbums" | "skipalbums" | "skip" | "s" => c.skip = true,
            "rainbow" | "pride" => c.rainbow = true,
            "ns" | "nosingles" | "hidesingles" | "filtersingles" => c.no_singles = true,
            "aoty" => aoty = true,
            "aotd" => aotd = true,
            _ => {
                if let Some((cols, rows)) = size(&l) {
                    (c.cols, c.rows) = (cols, rows);
                } else if let Some(y) = l.strip_prefix("r:").or_else(|| l.strip_prefix("released:")).and_then(year) {
                    c.year = Some(y);
                } else if let Some(d) = l.strip_prefix("d:").or_else(|| l.strip_prefix("decade:")).and_then(decade) {
                    c.decade = Some(d);
                } else if let Some((id, "")) = mention(w) {
                    c.target = Some(id);
                } else if let Some(p) = days.is_none().then(|| stats::period(&l)).flatten() {
                    days = Some(p.0);
                } else {
                    rest.push(w);
                }
            }
        }
    }
    // A bare year counts only after aoty/aotd; elsewhere "1975" is an artist.
    let mut take = |f: fn(&str) -> Option<i64>| rest.iter().position(|w| f(w).is_some()).and_then(|i| f(rest.remove(i)));
    if aoty && c.year.is_none() {
        c.year = Some(take(year).unwrap_or_else(this_year));
    }
    if aotd && c.decade.is_none() {
        c.decade = Some(take(decade).unwrap_or(this_year() / 10 * 10));
    }
    let artist = (!rest.is_empty()).then(|| rest.join(" "));
    c.days = days.unwrap_or_else(|| c.default_days(artist.is_some()));
    (c, artist)
}

/// A `/chart` subcommand's options: (chart, artist to filter on, private).
pub(crate) fn from_slash(sub: &str, options: &[CommandDataOption]) -> (Chart, Option<String>, bool) {
    let kind = match sub {
        "artists" => Kind::Artist,
        "tracks" => Kind::Track,
        _ => Kind::Album,
    };
    let mut c = Chart::new(kind);
    let (mut days, mut artist, mut private) = (None, None, false);
    for o in options {
        match (o.name.as_str(), &o.value) {
            ("time-period", CommandOptionValue::String(p)) => days = nonzero(p),
            // An unreadable size becomes 0x0, which `invalid` explains.
            ("size", CommandOptionValue::String(s)) => (c.cols, c.rows) = size(&s.trim().to_lowercase()).unwrap_or((0, 0)),
            ("titles", CommandOptionValue::String(t)) => (c.titles, c.plays) = (t != "nt", t == "pc"),
            ("artist", CommandOptionValue::String(a)) if !a.trim().is_empty() => artist = Some(a.trim().to_owned()),
            ("released", CommandOptionValue::Integer(y)) => c.year = Some(*y),
            ("decade", CommandOptionValue::Integer(d)) => c.decade = Some(*d),
            ("skip", CommandOptionValue::Boolean(b)) => c.skip = *b,
            ("rainbow", CommandOptionValue::Boolean(b)) => c.rainbow = *b,
            ("hide-singles", CommandOptionValue::Boolean(b)) => c.no_singles = *b,
            ("private", CommandOptionValue::Boolean(b)) => private = *b,
            ("user", CommandOptionValue::User(id)) => c.target = Some(id.get() as i64),
            _ => {}
        }
    }
    c.days = days.unwrap_or_else(|| c.default_days(artist.is_some()));
    (c, artist, private)
}

pub(crate) fn slash_command() -> Command {
    let choices = PERIODS.map(|(label, d)| (label, d.unwrap_or(0).to_string()));
    let common = |sub: SubCommandBuilder, what: &str| {
        sub.option(StringBuilder::new("time-period", "Time period (default: weekly)").required(false).choices(choices.clone()))
            .option(StringBuilder::new("size", "Chart size (default: 3x3)").required(false).choices(SIZES))
            .option(StringBuilder::new("titles", "Title display setting").required(false).choices([
                ("Titles", "titles"),
                ("No titles", "nt"),
                ("Titles and playcounts", "pc"),
            ]))
            .option(BooleanBuilder::new("skip", format!("Skip {what} without an image")).required(false))
            .option(UserBuilder::new("user", "The user to show (default: you)").required(false))
            .option(BooleanBuilder::new("rainbow", "Sort by cover color").required(false))
            .option(BooleanBuilder::new("private", "Only show the response to you").required(false))
    };
    let artist = || StringBuilder::new("artist", "Only this artist").required(false).autocomplete(true);
    let decades = (195..=this_year() / 10).map(|d| (format!("{}s", d * 10), d * 10));
    let albums = SubCommandBuilder::new("albums", "Generates an album image chart")
        .option(artist())
        .option(IntegerBuilder::new("released", "Albums released in this year").min_value(1900).max_value(this_year()).required(false))
        .option(IntegerBuilder::new("decade", "Albums released in this decade").choices(decades).required(false))
        .option(BooleanBuilder::new("hide-singles", "Hide singles").required(false));
    CommandBuilder::new("chart", "Image charts of your top albums, artists or tracks", CommandType::ChatInput)
        .option(common(albums, "albums"))
        .option(common(SubCommandBuilder::new("artists", "Generates an artist image chart"), "artists"))
        .option(common(SubCommandBuilder::new("tracks", "Generates a track image chart").option(artist()), "tracks"))
        .build()
}

fn kind_code(kind: Kind) -> &'static str {
    match kind {
        Kind::Album => "a",
        Kind::Artist => "r",
        Kind::Track => "t",
    }
}

fn kind_of(code: &str) -> Option<Kind> {
    Some(match code {
        "a" => Kind::Album,
        "r" => Kind::Artist,
        "t" => Kind::Track,
        _ => return None,
    })
}

/// `ch:owner:target:kind:WxH:days:flags:year:decade:artist`, 0 for none: under 100 characters, Discord's limit.
fn button_id(owner: i64, c: &Chart) -> String {
    let flags: u8 = [c.titles, c.plays, c.skip, c.rainbow, c.no_singles].iter().enumerate().map(|(i, &on)| u8::from(on) << i).sum();
    format!(
        "ch:{owner}:{}:{}:{}x{}:{}:{flags}:{}:{}:{}",
        c.target.unwrap_or(0),
        kind_code(c.kind),
        c.cols,
        c.rows,
        c.days.unwrap_or(0),
        c.year.unwrap_or(0),
        c.decade.unwrap_or(0),
        c.artist.unwrap_or(0)
    )
}

/// A number in a button or form id, 0 = none (a period's 0 = all time).
fn nonzero(s: &str) -> Option<Option<i64>> {
    s.parse::<i64>().ok().map(|n| (n != 0).then_some(n))
}

/// (owner, chart) from an Edit button id.
pub(crate) fn from_button(id: &str) -> Option<(i64, Chart)> {
    let parts: Vec<&str> = id.strip_prefix("ch:")?.split(':').collect();
    let [owner, target, kind, size, days, flags, year, decade, artist] = parts[..] else { return None };
    let flags: u8 = flags.parse().ok()?;
    let on = |bit: u8| flags >> bit & 1 == 1;
    let (cols, rows) = size.split_once('x')?;
    let chart = Chart {
        kind: kind_of(kind)?,
        cols: cols.parse().ok()?,
        rows: rows.parse().ok()?,
        days: nonzero(days)?,
        titles: on(0),
        plays: on(1),
        skip: on(2),
        rainbow: on(3),
        no_singles: on(4),
        year: nonzero(year)?,
        decade: nonzero(decade)?,
        artist: nonzero(artist)?.map(|a| a as i32),
        target: nonzero(target)?,
    };
    Some((owner.parse().ok()?, chart))
}

pub(crate) fn edit_button(owner: i64, c: &Chart) -> Component {
    let button = Button {
        custom_id: Some(button_id(owner, c)),
        disabled: false,
        emoji: None,
        id: None,
        label: Some("Edit".to_owned()),
        sku_id: None,
        style: ButtonStyle::Secondary,
        url: None,
    };
    Component::ActionRow(ActionRow { components: vec![Component::Button(button)], id: None })
}

/// fmbot's "Edit chart settings" form, filled in with the chart's settings. Its id keeps what the form doesn't show.
pub(crate) fn modal(owner: i64, c: &Chart) -> InteractionResponse {
    let label = |text: &str, component| Component::Label(Label { component: Box::new(component), description: None, id: None, label: text.to_owned() });
    #[allow(deprecated)] // `label` now lives on the Label component
    let text = |id: &str, value: String, required: bool, placeholder: &str| {
        Component::TextInput(TextInput {
            custom_id: id.to_owned(),
            id: None,
            label: None,
            max_length: Some(10),
            min_length: None,
            placeholder: Some(placeholder.to_owned()),
            required: Some(required),
            style: TextInputStyle::Short,
            value: (!value.is_empty()).then_some(value),
        })
    };
    let mut periods: Vec<(String, Option<i64>)> = PERIODS.iter().map(|(l, d)| ((*l).to_owned(), *d)).collect();
    if !periods.iter().any(|p| p.1 == c.days) {
        periods.push((period_name(c.days), c.days));
    }
    let period = Component::SelectMenu(SelectMenu {
        channel_types: None,
        custom_id: "period".to_owned(),
        default_values: None,
        disabled: false,
        id: None,
        kind: SelectMenuType::Text,
        max_values: Some(1),
        min_values: Some(1),
        options: Some(
            periods
                .into_iter()
                .map(|(label, d)| SelectMenuOption { default: d == c.days, description: None, emoji: None, label, value: d.unwrap_or(0).to_string() })
                .collect(),
        ),
        placeholder: None,
        required: Some(true),
    });
    let skip = format!("Skip {} without image", kind_word(c.kind));
    let mut flags = vec![("titles", "Show titles", c.titles), ("plays", "Show playcounts", c.plays), ("skip", skip.as_str(), c.skip), ("rainbow", "Rainbow sort", c.rainbow)];
    if c.kind == Kind::Album {
        flags.push(("singles", "Hide singles", c.no_singles));
    }
    let options = Component::CheckboxGroup(CheckboxGroup {
        custom_id: "options".to_owned(),
        id: None,
        max_values: Some(flags.len() as u8),
        min_values: Some(0),
        options: flags
            .iter()
            .map(|(value, label, on)| CheckboxGroupOption { default: Some(*on), description: None, label: (*label).to_owned(), value: (*value).to_owned() })
            .collect(),
        required: Some(false),
    });
    let mut components = vec![
        label("Size (e.g. 3x3)", text("size", format!("{}x{}", c.cols, c.rows), true, "3x3")),
        label("Time period", period),
        label("Options", options),
    ];
    if c.kind == Kind::Album {
        let released = c.year.map(|y| y.to_string()).or(c.decade.map(|d| format!("{d}s"))).unwrap_or_default();
        components.push(label("Released in", text("released", released, false, "A year like 2023 or a decade like 90s")));
    }
    let id = format!("chm:{owner}:{}:{}:{}", c.target.unwrap_or(0), kind_code(c.kind), c.artist.unwrap_or(0));
    ModalBuilder::new(id, "Edit chart settings", components).build()
}

/// (owner, chart) from a submitted Edit form; `value` reads a field by id. Unreadable input becomes a value
/// `Chart::invalid` explains (size 0x0, year 0).
pub(crate) fn from_modal(id: &str, value: impl Fn(&str) -> Vec<String>) -> Option<(i64, Chart)> {
    let parts: Vec<&str> = id.strip_prefix("chm:")?.split(':').collect();
    let [owner, target, kind, artist] = parts[..] else { return None };
    let mut c = Chart::new(kind_of(kind)?);
    c.target = nonzero(target)?;
    c.artist = nonzero(artist)?.map(|a| a as i32);
    let first = |id: &str| value(id).into_iter().next().unwrap_or_default().trim().to_lowercase();
    (c.cols, c.rows) = size(&first("size")).unwrap_or((0, 0));
    c.days = nonzero(&first("period")).unwrap_or(Some(7));
    let checked = value("options");
    let on = |v: &str| checked.iter().any(|o| o == v);
    (c.titles, c.plays, c.skip, c.rainbow, c.no_singles) = (on("titles"), on("plays"), on("skip"), on("rainbow"), on("singles"));
    let released = first("released");
    if !released.is_empty() {
        match year(&released) {
            Some(y) => c.year = Some(y),
            None => c.decade = Some(decade(&released).unwrap_or(0)),
        }
    }
    Some((owner.parse().ok()?, c))
}

fn period_name(days: Option<i64>) -> String {
    match days {
        None => "all-time".to_owned(),
        Some(7) => "weekly".to_owned(),
        Some(30) => "monthly".to_owned(),
        Some(90) => "quarterly".to_owned(),
        Some(182) => "half-yearly".to_owned(),
        Some(365) => "yearly".to_owned(),
        Some(n) => format!("{n}-day"),
    }
}

/// One square: name lines (the artist, then the album or track), plays and the resized cover image.
pub(crate) struct Tile {
    pub lines: Vec<String>,
    pub plays: u32,
    image: Option<Arc<CoverImage>>,
}

/// Side of one square: 300px like fmbot, less for big charts so the PNG stays well under Discord's 10 MB.
fn cell(images: u32) -> u32 {
    (2_400_000.0 / f64::from(images.max(1))).sqrt().min(300.0) as u32
}

impl Bot {
    /// Draws a chart, or explains why it can't; both come with the Edit button.
    pub(crate) async fn chart(&self, ctx: &Ctx, c: &Chart) -> Result<Out> {
        let with_edit = |embed: Embed| Out { embed, components: vec![edit_button(ctx.discord_id, c)], files: Vec::new() };
        if let Some(why) = c.invalid() {
            return Ok(with_edit(reply(why)));
        }
        let Some(me) = self.registered(ctx).await? else { return Ok(login_first()) };
        if let Some(artist) = c.artist && self.db().ambiguous_name(Kind::Artist, artist).await? {
            return Ok(with_edit(reply("That name belongs to multiple MusicBrainz artists. Remove the artist filter to show them separately.")));
        }
        if !allow(&mut self.chart_uses.lock().unwrap(), ctx.discord_id, std::time::Instant::now()) {
            return Ok(with_edit(reply("That's a lot of charts at once. Try again in a bit.")));
        }
        let (user, name, target_guild) = match c.target.filter(|t| *t != ctx.discord_id) {
            None => (me, ctx.name.clone(), None),
            Some(id) => {
                // Like `,taste`: only members of this server, since hidden (`/privacy`) users show up only in their own servers.
                let Some(guild) = ctx.guild else { return Ok(reply("Other people's charts only work in servers.").into()) };
                if self.roster_ticket(guild).is_none() {
                    return Ok(with_edit(crate::hist::roster_pending()));
                }
                let Some(user) = self.db().user_by_discord(id).await? else {
                    return Ok(with_edit(crate::hist::member_missing()));
                };
                match self.current_member(guild, user.id).await? {
                    Some(true) => {
                        let name = user.lb_name.clone();
                        (user, name, Some(guild))
                    }
                    Some(false) => return Ok(with_edit(crate::hist::member_missing())),
                    None => return Ok(with_edit(crate::hist::roster_pending())),
                }
            }
        };
        let mut note = (!user.indexed).then_some("This history is still downloading, so counts may be incomplete.");
        // Stored history is immediately useful while a slow upstream refresh runs.
        let mut refresh = user.indexed.then(|| {
            let ingest = self.ingest.clone();
            let user = user.clone();
            tokio::spawn(async move { ingest.refresh_for_command(&user).await })
        });
        let from = c.days.map_or(i64::MIN, |d| now() - d * DAY);
        let needed = (c.cols * c.rows) as usize;
        let (h, ranked, best, track_names, album_names, artist_names, artist_mbids, facts) = loop {
            let h = if let Some(guild) = target_guild {
                match self.load_member(guild, &user, from).await? {
                    Ok(history) => history,
                    Err(response) => return Ok(with_edit(response)),
                }
            } else {
                let Some(history) = self.load_since(&user, from).await? else { return Ok(with_edit(crate::hist::account_changed())) };
                history
            };
            let slice: Vec<Entry> = stats::range(&h.entries, from, i64::MAX)
                .iter()
                .filter(|e| c.artist.is_none_or(|a| h.artist.get(&e.track) == Some(&a)))
                .copied()
                .collect();
            let mut ranked = stats::top(&slice, h.key(c.kind));
            ranked.truncate(if c.filtered() || c.skip || c.rainbow { SCAN.max(needed) } else { needed });

            // Each entry's most played (track, album): the names the lookup finds its cover by.
            let best = stats::top_pairs(&slice, h.key(c.kind));
            let tracks: Vec<i32> = ranked.iter().map(|(k, _)| best[k].0).collect();
            let albums: Vec<i32> = ranked.iter().map(|(k, _)| best[k].1).filter(|a| *a != 0).collect();
            let artist_ids: Vec<_> = ranked.iter().map(|r| r.0).collect();
            let names = async {
                if c.kind == Kind::Artist {
                    tokio::try_join!(self.db().names(Kind::Artist, &artist_ids), self.db().artist_mbids(&artist_ids))
                } else { Ok((HashMap::new(), HashMap::new())) }
            };
            let (track_names, album_names, (artist_names, artist_mbids), facts) = tokio::try_join!(
                self.db().name_parts(Kind::Track, &tracks), self.db().name_parts(Kind::Album, &albums), names,
                self.db().track_facts(&tracks),
            )?;
            if refresh.as_ref().is_some_and(|task| ranked.is_empty() || task.is_finished())
                && let Some(task) = refresh.take()
            {
                let refresh = task.await.ok().and_then(Result::ok).flatten();
                if refresh.is_none() {
                    note = Some("Using saved history. Recent listens may be missing.");
                }
                if ranked.is_empty() || refresh.is_some_and(|added| added > 0) {
                    continue;
                }
            }
            if refresh.is_some() {
                note = Some("Using saved history. Recent listens may be missing.");
            }
            break (h, ranked, best, track_names, album_names, artist_names, artist_mbids, facts);
        };
        let names = |k: &i32| {
            let (track, album) = best[k];
            let (artist, track) = track_names.get(&track).map_or(("", ""), |(a, t)| (a.as_str(), t.as_str()));
            (artist, track, album_names.get(&album).map(|(_, n)| n.as_str()))
        };
        let fetch_started = tokio::time::Instant::now();
        let deadline = fetch_started + COVER_BUDGET;
        let mut metadata_requests = Vec::new();
        for chunk in ranked.chunks(50) {
            let keys: Vec<_> = chunk.iter().map(|(k, _)| best[k]).collect();
            let items: Vec<_> = chunk.iter().map(|(k, _)| names(k)).collect();
            let known: Vec<_> = keys.iter().zip(chunk).map(|((track, _), (artist, _))| {
                (facts.get(track).and_then(|f| f.mbid.as_deref()), artist_mbids.get(artist).map(String::as_str))
            }).collect();
            metadata_requests.push(async move {
                let metadata = self.chart_metadata(c.kind, c.filtered(), keys, &items, &known, deadline).await;
                (chunk, metadata)
            });
        }
        let batches = stream::iter(metadata_requests).buffered(if needed > 50 { 2 } else { 1 });
        tokio::pin!(batches);

        let lb = &self.ingest.lb;
        let mut tiles = Vec::new();
        let mut photo_fetches = NEW_PHOTOS;
        let px = cell(needed as u32);
        let skip_missing = c.skip || c.rainbow;
        let mut unavailable = false;
        let mut make_candidates = |(chunk, metadata): (&[(i32, u32)], Arc<ChartMetadata>), remaining| {
            let mut candidates = Vec::new();
            let ChartMetadata { found, releases, groups, incomplete } = &*metadata;
            unavailable |= *incomplete;
            for (&(k, plays), mapping) in chunk.iter().zip(found) {
                let release = mapping["recording_mbid"].as_str().and_then(|r| releases.get(r)).unwrap_or(&Value::Null);
                let (artist, track, album) = names(&k);
                let (group_id, covers) = chart_covers(c.kind, album, mapping, release, groups);
                if c.filtered() && !keep(c, group_id.and_then(|id| groups.get(id)), *incomplete) {
                    continue;
                }
                let lines = match c.kind {
                    Kind::Artist => vec![artist_names.get(&k).cloned().unwrap_or_default()],
                    Kind::Album => album_names.get(&k).map(|(a, n)| vec![a.clone(), n.clone()]).unwrap_or_default(),
                    Kind::Track => track_names.get(&k).map(|(a, n)| vec![a.clone(), n.clone()]).unwrap_or_default(),
                };
                // A known recording must not send its artist back through a name search.
                let known_recording = facts.get(&best[&k].0).and_then(|f| f.mbid.as_ref());
                let artist_mapping = (c.kind == Kind::Artist && (artist_mbids.contains_key(&k) || known_recording.is_none())).then(|| {
                    chart_artist_mapping(mapping.clone(), artist_mbids.get(&k).map(String::as_str))
                });
                let fetch_photo = photo_fetches > 0 && artist_mapping.as_ref().is_some_and(|mapping| {
                    cache_get(&self.art_cache.lock().unwrap(), &art_keys(Kind::Artist, artist, "", mapping).0).is_none()
                });
                photo_fetches -= usize::from(fetch_photo);
                let photo = async move {
                    let mapping = artist_mapping?;
                    if !fetch_photo {
                        return cache_get(&self.art_cache.lock().unwrap(), &art_keys(Kind::Artist, artist, "", &mapping).0)
                            .and_then(|art| art.cover);
                    }
                    self.art(Kind::Artist, artist, Some(track), album, mapping).await.cover
                };
                candidates.push(CoverCandidate::new(Tile { lines, plays, image: None }, photo, covers, px));
                if !skip_missing && candidates.len() == remaining {
                    break;
                }
            }
            candidates
        };
        let mut covers_unavailable = false;
        while let Some(batch) = batches.next().await {
            let remaining = needed - tiles.len();
            let candidates = make_candidates(batch, remaining);
            let count = candidates.len();
            let next = async {
                if count < remaining && let Some(batch) = batches.next().await {
                    return make_candidates(batch, if skip_missing { remaining } else { remaining - count });
                }
                Vec::new()
            };
            let plan = CoverPlan { px, skip_missing, needed: remaining, deadline };
            let (group, failed) = finish_covers(lb, &self.chart_cache.covers, candidates, next, plan).await;
            tiles.extend(group);
            covers_unavailable |= failed;
            if tiles.len() == needed || tokio::time::Instant::now() >= deadline {
                break;
            }
        }
        unavailable |= covers_unavailable;
        if tiles.is_empty() {
            let text = if unavailable {
                "Chart data is temporarily unavailable. Try again shortly.".to_owned()
            } else {
                format!("No {} match these settings ({}).", kind_word(c.kind), period_name(c.days))
            };
            return Ok(with_edit(with_note(reply(text), note)));
        }
        let shown = tiles.len();
        let missing = tiles.iter().filter(|t| t.image.is_none()).count();
        let fetch_ms = fetch_started.elapsed().as_millis();
        let drawn = c.clone();
        let render_started = Instant::now();
        let Ok(_render_slot) = self.chart_slots.try_acquire() else {
            return Ok(with_edit(reply("The bot is drawing other charts. Try again in a bit.")));
        };
        let png = tokio::task::spawn_blocking(move || render(&drawn, tiles)).await??;
        tracing::debug!(fetch_ms, render_ms = render_started.elapsed().as_millis(), tiles = shown, missing, "chart completed");

        let mut settings = Vec::new();
        if let Some(a) = c.artist {
            let artist = self.db().names(Kind::Artist, &[a]).await?.remove(&a).unwrap_or_default();
            settings.push(format!("Only {}", escape(&artist)));
        }
        if c.kind == Kind::Album {
            settings.extend(c.year.map(|y| format!("Released in {y}")));
            settings.extend(c.decade.map(|d| format!("Released in the {d}s")));
            settings.extend(c.no_singles.then(|| "Singles hidden".to_owned()));
        }
        settings.extend(c.skip.then(|| format!("{} without an image skipped", capitalized(kind_word(c.kind)))));
        settings.extend(c.rainbow.then(|| "Rainbow sorted".to_owned()));
        let total = i64::from(h.listens);
        let mut footer = format!("{} has {total} listens", user.lb_name);
        if missing > 0 {
            footer.push_str(&format!(" · {missing} without a cover"));
        }
        if shown < needed {
            footer.push_str(&format!(" · showing {shown} of {needed}"));
        }
        if unavailable {
            footer.push_str(" · some chart data could not be loaded");
        }
        let kind = match c.kind {
            Kind::Album => "album",
            Kind::Artist => "artist",
            Kind::Track => "track",
        };
        let title = format!("{}x{} {} {kind} chart for {name}", c.cols, c.rows, period_name(c.days));
        let mut embed = EmbedBuilder::new()
            .color(COLOR)
            .title(title.chars().take(256).collect::<String>())
            .url(crate::lb::profile_url(&user.lb_name))
            .image(ImageSource::attachment("chart.png")?)
            .footer(EmbedFooterBuilder::new(footer));
        if !settings.is_empty() {
            embed = embed.description(settings.join("\n"));
        }
        let mut out = with_edit(with_note(embed.build(), note));
        out.files = vec![Attachment::from_bytes("chart.png".into(), png, 0)];
        Ok(out)
    }
}

fn chart_artist_mapping(mut mapping: Value, artist_mbid: Option<&str>) -> Value {
    if let Some(id) = artist_mbid {
        if !mapping.is_object() { mapping = serde_json::json!({}); }
        mapping["artist_mbids"] = serde_json::json!([id]);
    }
    mapping
}

type ChartMetadataKey = (Kind, bool, Vec<(i32, i32)>, Vec<(Option<String>, Option<String>)>);

#[derive(Default)]
pub(crate) struct ChartCache {
    covers: CoverCache,
    metadata: Mutex<HashMap<ChartMetadataKey, (Instant, Arc<ChartMetadata>)>>,
}

struct ChartMetadata {
    found: Vec<Value>,
    releases: HashMap<String, Value>,
    groups: HashMap<String, Value>,
    incomplete: bool,
}

impl Bot {
    async fn chart_metadata(
        &self, kind: Kind, filtered: bool, keys: Vec<(i32, i32)>, items: &[(&str, &str, Option<&str>)],
        known: &[(Option<&str>, Option<&str>)], deadline: tokio::time::Instant,
    ) -> Arc<ChartMetadata> {
        let key = (kind, filtered, keys, known.iter().map(|(recording, artist)| (recording.map(str::to_owned), artist.map(str::to_owned))).collect());
        if let Some((_, metadata)) = self.chart_cache.metadata.lock().unwrap().get(&key).filter(|(at, _)| at.elapsed() < METADATA_TTL) {
            return metadata.clone();
        }
        let lb = &self.ingest.lb;
        // For artists and tracks, a known recording is authoritative.
        // Album lookups still include the album name to distinguish compilations and editions.
        let lookup: Vec<_> = items.iter().zip(known).map(|(&item, &(id, _))| {
            if kind != Kind::Album && id.is_some() { ("", "", None) } else { item }
        }).collect();
        let (mut found, mut incomplete) = chart_request(deadline, lb.lookup_many(&lookup)).await;
        found.resize(items.len(), Value::Null);
        for (mapping, &(recording, artist)) in found.iter_mut().zip(known) {
            let wrong_recording = kind != Kind::Album && recording.is_some_and(|id| {
                mapping["recording_mbid"].as_str().is_some_and(|found| !found.eq_ignore_ascii_case(id))
            });
            if wrong_recording || !crate::meta::matches_artist(mapping, artist) {
                *mapping = Value::Null;
            }
        }
        if found.iter().any(|r| r["recording_mbid"].is_string() || r["artist_mbids"][0].is_string()) {
            let tracks: Vec<_> = key.2.iter().map(|&(track, _)| track).collect();
            let db = self.db().clone();
            let mappings = found.clone();
            let save_deadline = deadline.min(tokio::time::Instant::now() + METADATA_REQUEST_LIMIT);
            tokio::spawn(async move {
                if let Ok(Err(error)) = tokio::time::timeout_at(save_deadline, crate::meta::save_found(&db, &tracks, &mappings)).await {
                    tracing::warn!(?error, "storing a chart's lookups failed");
                }
            });
        }
        let mut recordings: Vec<_> = found.iter().zip(known)
            .filter_map(|(mapping, &(id, _))| mapping["recording_mbid"].as_str().or(id))
            .collect();
        recordings.sort_unstable();
        recordings.dedup();
        let (releases, failed) = chart_request(deadline, lb.recording_releases(&recordings)).await;
        incomplete |= failed;
        if kind == Kind::Track {
            let fallback: Vec<_> = items.iter().zip(known).map(|(&item, &(id, _))| {
                let missing = id.is_some_and(|id| {
                    let release = releases.get(id).unwrap_or(&Value::Null);
                    !has_cover_id(release)
                });
                if missing { item } else { ("", "", None) }
            }).collect();
            if fallback.iter().any(|(artist, _, _)| !artist.is_empty()) {
                let (fallback, failed) = chart_request(deadline, lb.lookup_many(&fallback)).await;
                incomplete |= failed;
                for ((mapping, candidate), &(id, artist)) in found.iter_mut().zip(fallback).zip(known) {
                    if crate::meta::matches_artist(&candidate, artist)
                        && candidate["recording_mbid"].as_str().is_some_and(|recording| Some(recording) == id)
                    {
                        *mapping = candidate;
                    }
                }
            }
        }
        for (mapping, &(id, _)) in found.iter_mut().zip(known) {
            if mapping["recording_mbid"].as_str().is_none() && let Some(id) = id {
                if mapping.is_null() {
                    *mapping = serde_json::json!({});
                }
                mapping["recording_mbid"] = id.into();
            }
        }
        let groups = if filtered {
            let mut ids: Vec<_> = found.iter().zip(items).filter_map(|(mapping, &(_, _, album))| {
                let release = mapping["recording_mbid"].as_str().and_then(|id| releases.get(id)).unwrap_or(&Value::Null);
                chart_album_group(kind, album, mapping, release).2
            }).collect();
            ids.sort_unstable();
            ids.dedup();
            let (groups, failed) = chart_request(deadline, lb.release_groups(&ids)).await;
            incomplete |= failed;
            groups
        } else {
            HashMap::new()
        };
        let metadata = Arc::new(ChartMetadata { found, releases, groups, incomplete });
        if incomplete {
            return metadata;
        }
        let mut cache = self.chart_cache.metadata.lock().unwrap();
        if cache.len() >= 64
            && let Some(oldest) = cache.iter().min_by_key(|(_, (at, _))| *at).map(|(key, _)| key.clone())
        {
            cache.remove(&oldest);
        }
        cache.insert(key, (Instant::now(), metadata.clone()));
        metadata
    }
}

async fn chart_request<T: Default>(deadline: tokio::time::Instant, request: impl Future<Output = Result<T>>) -> (T, bool) {
    let now = tokio::time::Instant::now();
    if now >= deadline {
        return (T::default(), true);
    }
    match tokio::time::timeout_at(deadline.min(now + METADATA_REQUEST_LIMIT), request).await {
        Ok(Ok(data)) => (data, false),
        Ok(Err(error)) => {
            tracing::debug!(?error, "chart metadata request failed");
            (T::default(), true)
        }
        Err(_) => (T::default(), true),
    }
}


struct CoverImage {
    pixels: Pixmap,
    opaque: bool,
    color: [f32; 3],
}

const COVER_PAINT: PixmapPaint = PixmapPaint {
    opacity: 1.0, blend_mode: resvg::tiny_skia::BlendMode::SourceOver, quality: FilterQuality::Bilinear,
};

impl CoverImage {
    fn new(image: Pixmap, max_edge: u32) -> Arc<Self> {
        let color = average(&image);
        let edge = image.width().min(image.height());
        let x = (image.width() - edge) / 2;
        let y = (image.height() - edge) / 2;
        let size = edge.min(max_edge);
        let pixels = if size == image.width() && size == image.height() {
            image
        } else if size == edge {
            let rect = IntRect::from_xywh(x as i32, y as i32, size, size).unwrap();
            image.clone_rect(rect).unwrap()
        } else {
            let mut pixels = Pixmap::new(size, size).expect("valid decoded cover dimensions");
            let scale = size as f32 / edge as f32;
            let transform = Transform::from_row(scale, 0., 0., scale, -(x as f32) * scale, -(y as f32) * scale);
            pixels.draw_pixmap(0, 0, image.as_ref(), &COVER_PAINT, transform, None);
            pixels
        };
        let opaque = pixels.pixels().iter().all(|pixel| pixel.alpha() == 255);
        Arc::new(Self { pixels, opaque, color })
    }
}

enum CoverResult<T = CoverImage> {
    Image(Arc<T>),
    Missing,
    Unavailable,
}

struct CoverSource {
    kind: String,
    bytes: Vec<u8>,
    // Keep the last prepared size for repeated charts without holding a bitmap for every grid size.
    tile: Mutex<(u32, Arc<CoverImage>)>,
    resize: Arc<tokio::sync::Mutex<()>>,
}

impl CoverSource {
    fn prepared_tile(&self, px: u32) -> Option<Arc<CoverImage>> {
        let (size, tile) = &*self.tile.lock().unwrap();
        (*size == px || (tile.pixels.width() < *size && tile.pixels.width() <= px)).then(|| tile.clone())
    }

    fn stored_bytes(&self) -> usize {
        self.bytes.len() + self.tile.lock().unwrap().1.pixels.data().len()
    }
}

#[derive(Default)]
struct CoverEntry {
    result: OnceCell<(Instant, CoverResult<CoverSource>)>,
    load: Arc<tokio::sync::Mutex<()>>,
}

type Cover = Arc<CoverEntry>;

#[derive(Clone)]
struct CoverCache(Arc<Mutex<HashMap<String, Cover>>>, Arc<tokio::sync::Semaphore>);

impl Default for CoverCache {
    fn default() -> Self {
        let decode_slots = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 4));
        Self(Default::default(), Arc::new(tokio::sync::Semaphore::new(decode_slots)))
    }
}

impl CoverCache {
    async fn get(&self, lb: &crate::lb::Lb, url: String, px: u32) -> CoverResult {
        let cell = {
            let mut cache = self.0.lock().unwrap();
            if cache.len() >= 256 {
                cache.retain(|_, cell| cell.result.get().is_some() || Arc::strong_count(cell) > 1);
            }
            let cell = cache.entry(url.clone()).or_default();
            if let Some((at, image)) = cell.result.get() {
                let ttl = match image {
                    CoverResult::Image(_) => Duration::from_secs(6 * 3600),
                    CoverResult::Missing => Duration::from_secs(30),
                    CoverResult::Unavailable => Duration::ZERO,
                };
                if at.elapsed() >= ttl {
                    *cell = Arc::default();
                }
            }
            cell.clone()
        };
        if cell.result.get().is_none() {
            let load = async {
                let guard = cell.load.clone().lock_owned().await;
                if cell.result.get().is_some() {
                    return;
                }
                match lb.image_bytes(&url, COVER_BYTES).await {
                    Ok((kind, bytes)) => {
                        if let Ok(permit) = self.1.clone().acquire_owned().await {
                            let cache = self.clone();
                            let entry = cell.clone();
                            let url = url.clone();
                            // Once downloaded, publish from the worker even if the chart stops waiting.
                            let _ = tokio::task::spawn_blocking(move || {
                                let (_guard, _permit) = (guard, permit);
                                let image = crate::lb::decode_cover(&kind, &bytes)
                                    .map(|image| Arc::new(CoverSource {
                                        kind, bytes, tile: Mutex::new((px, CoverImage::new(image, px))), resize: Default::default(),
                                    }))
                                    .map_err(crate::lb::ImageFetchError::Invalid);
                                cache.publish_cover(&url, &entry, image);
                            }).await;
                        }
                    }
                    Err(error) => self.publish_cover(&url, &cell, Err(error)),
                }
            };
            if tokio::time::timeout(COVER_TIMEOUT, load).await.is_err() {
                return CoverResult::Unavailable;
            }
        }
        let Some((_, image)) = cell.result.get() else { return CoverResult::Unavailable };
        let source = match image {
            CoverResult::Image(source) => source,
            CoverResult::Missing => return CoverResult::Missing,
            CoverResult::Unavailable => return CoverResult::Unavailable,
        };
        if let Some(tile) = source.prepared_tile(px) {
            return CoverResult::Image(tile);
        }
        let resize = async {
            let guard = source.resize.clone().lock_owned().await;
            if let Some(tile) = source.prepared_tile(px) {
                return Ok(tile);
            }
            let permit = self.1.clone().acquire_owned().await?;
            let source = source.clone();
            let cache = self.clone();
            tokio::task::spawn_blocking(move || -> Result<_> {
                // The resize and its result survive a caller timing out or canceling.
                let (_guard, _permit) = (guard, permit);
                let image = crate::lb::decode_cover(&source.kind, &source.bytes)?;
                let tile = CoverImage::new(image, px);
                let mut entries = cache.0.lock().unwrap();
                *source.tile.lock().unwrap() = (px, tile.clone());
                Self::prune(&mut entries);
                Ok(tile)
            }).await?
        };
        match tokio::time::timeout(COVER_TIMEOUT, resize).await {
            Ok(Ok(tile)) => CoverResult::Image(tile),
            _ => CoverResult::Unavailable,
        }
    }

    fn publish_cover(&self, url: &str, cell: &Cover, result: Result<Arc<CoverSource>, crate::lb::ImageFetchError>) {
        use crate::lb::ImageFetchError;
        let result = match result {
            Ok(source) => CoverResult::Image(source),
            Err(error) => {
                tracing::debug!(?error, "chart cover failed");
                match error {
                    ImageFetchError::Unavailable(_) => CoverResult::Unavailable,
                    ImageFetchError::Missing(_) | ImageFetchError::Invalid(_) => CoverResult::Missing,
                }
            }
        };
        let unavailable = matches!(result, CoverResult::Unavailable);
        let mut cache = self.0.lock().unwrap();
        let published = cell.result.set((Instant::now(), result));
        debug_assert!(published.is_ok());
        if unavailable && cache.get(url).is_some_and(|cached| Arc::ptr_eq(cached, cell)) {
            cache.remove(url);
        }
        Self::prune(&mut cache);
    }

    fn prune(cache: &mut HashMap<String, Cover>) {
        let mut bytes = cache.values().filter_map(|cell| match &cell.result.get()?.1 {
            CoverResult::Image(source) => Some(source.stored_bytes()),
            _ => None,
        }).sum::<usize>();
        while bytes > COVER_CACHE_BYTES || cache.len() > 256 {
            let Some(oldest) = cache.iter().filter_map(|(url, cell)| Some((cell.result.get()?.0, url)))
                .min_by_key(|(at, _)| *at).map(|(_, url)| url.clone()) else { break };
            if let Some(old) = cache.remove(&oldest)
                && let Some((_, CoverResult::Image(source))) = old.result.get()
            {
                bytes = bytes.saturating_sub(source.stored_bytes());
            }
        }
    }
}

struct CoverCandidate<F> {
    tile: Tile,
    photo: Option<F>,
    urls: VecDeque<(String, bool)>,
    failed: bool,
}

impl<F> CoverCandidate<F> {
    fn new<const N: usize>(tile: Tile, photo: F, covers: [Option<String>; N], px: u32) -> Self {
        let mut urls = VecDeque::new();
        for url in covers.into_iter().flatten().map(|url| thumb(&url, px)) {
            if !urls.iter().any(|(candidate, _)| candidate == &url) {
                urls.push_back((url, false));
            }
        }
        Self { tile, photo: Some(photo), urls, failed: false }
    }

    fn has_fallback(&self) -> bool {
        self.tile.image.is_none() && !self.urls.is_empty()
    }
}

#[derive(Clone, Copy)]
struct CoverPlan {
    px: u32,
    skip_missing: bool,
    needed: usize,
    deadline: tokio::time::Instant,
}

async fn cover_round<F: Future<Output = Option<String>>>(
    lb: &crate::lb::Lb, cache: &CoverCache, candidates: impl Stream<Item = CoverCandidate<F>>, plan: CoverPlan,
) -> Vec<CoverCandidate<F>> {
    let CoverPlan { px, skip_missing, needed, deadline } = plan;
    let downloads = candidates.enumerate().map(|(index, mut candidate)| async move {
        if candidate.tile.image.is_none() {
            if let Some(photo) = candidate.photo.take() {
                let photo_deadline = deadline.min(tokio::time::Instant::now() + PHOTO_LOOKUP_LIMIT);
                match tokio::time::timeout_at(photo_deadline, photo).await {
                    Ok(Some(source)) => {
                        let url = thumb(&source, px);
                        candidate.urls.retain(|(other, _)| other != &url);
                        candidate.urls.push_front((url, false));
                    }
                    Ok(None) => {}
                    Err(_) => candidate.failed = true,
                }
            }
            if let Some((url, retry)) = candidate.urls.pop_front() {
                let limit = if retry { COVER_TIMEOUT } else { COVER_ATTEMPT_LIMIT };
                let attempt_deadline = deadline.min(tokio::time::Instant::now() + limit);
                match tokio::time::timeout_at(attempt_deadline, cache.get(lb, url.clone(), px)).await {
                    Ok(CoverResult::Image(image)) => candidate.tile.image = Some(image),
                    Ok(CoverResult::Missing) => {}
                    Ok(CoverResult::Unavailable) => candidate.failed = true,
                    Err(_) => {
                        candidate.failed = true;
                        if !retry {
                            candidate.urls.push_back((url, true));
                        }
                    }
                }
            }
        }
        (index, candidate)
    }).buffer_unordered(COVER_CONCURRENCY);
    tokio::pin!(downloads);
    let mut ready = BTreeMap::new();
    let mut finished = Vec::new();
    let mut confirmed = 0;
    let mut pending = false;
    while let Some((index, candidate)) = downloads.next().await {
        ready.insert(index, candidate);
        while let Some(candidate) = ready.remove(&finished.len()) {
            pending |= candidate.has_fallback();
            if !pending && (!skip_missing || candidate.tile.image.is_some()) {
                confirmed += 1;
            }
            finished.push(candidate);
            if confirmed == needed {
                return finished;
            }
        }
    }
    finished
}

async fn finish_covers<F: Future<Output = Option<String>>>(
    lb: &crate::lb::Lb, cache: &CoverCache, candidates: Vec<CoverCandidate<F>>,
    next: impl Future<Output = Vec<CoverCandidate<F>>>, plan: CoverPlan,
) -> (Vec<Tile>, bool) {
    // Advance metadata even while every download slot is busy. Both batches share the same slots.
    let (send, receive) = tokio::sync::oneshot::channel();
    let next_batch = stream::once(async { receive.await.unwrap_or_default() }).flat_map(stream::iter);
    let queue = stream::iter(candidates).chain(next_batch);
    let (mut candidates, _) = tokio::join!(
        cover_round(lb, cache, queue, plan),
        async { let _ = send.send(next.await); },
    );
    while candidates.iter().any(CoverCandidate::has_fallback) && tokio::time::Instant::now() < plan.deadline {
        candidates = cover_round(lb, cache, stream::iter(candidates), plan).await;
    }
    let mut unavailable = false;
    let tiles = candidates.into_iter().filter_map(|candidate| {
        if candidate.tile.image.is_none() {
            unavailable |= candidate.failed || candidate.has_fallback();
        }
        (!plan.skip_missing || candidate.tile.image.is_some()).then_some(candidate.tile)
    }).take(plan.needed).collect();
    (tiles, unavailable)
}

fn chart_album_group<'a>(
    kind: Kind, album: Option<&str>, mapping: &'a Value, release: &'a Value,
) -> (bool, bool, Option<&'a str>) {
    let title = album.map(|title| album_key(title).to_lowercase());
    let matches_title = |name: &Value| {
        name.as_str().zip(title.as_ref()).is_some_and(|(name, title)| album_key(name).to_lowercase() == *title)
    };
    let lookup_title_matches = matches_title(&mapping["release_name"]);
    let page_title_matches = matches_title(&release["name"]);
    let lookup_is_album = kind != Kind::Album || lookup_title_matches
        || (page_title_matches && mapping["release_name"].is_null() && same_album(mapping, release));
    let conflicting_group = lookup_title_matches
        && mapping["release_group_mbid"].as_str().zip(release["release_group_mbid"].as_str())
            .is_some_and(|(matched, page)| !matched.eq_ignore_ascii_case(page));
    let page_is_album = kind != Kind::Album || (!conflicting_group && (page_title_matches
        || (lookup_title_matches && release["name"].is_null() && same_album(mapping, release))));
    let group_id = (if page_is_album { release["release_group_mbid"].as_str() } else { None })
        .or_else(|| if lookup_is_album { mapping["release_group_mbid"].as_str() } else { None });
    (page_is_album, lookup_is_album, group_id)
}

fn has_cover_id(metadata: &Value) -> bool {
    metadata["caa_id"].as_i64().is_some() && metadata["caa_release_mbid"].as_str().is_some()
}

fn chart_covers<'a>(
    kind: Kind, album: Option<&str>, mapping: &'a Value, release: &'a Value, groups: &HashMap<String, Value>,
) -> (Option<&'a str>, [Option<String>; 4]) {
    let (page_is_album, lookup_is_album, group_id) = chart_album_group(kind, album, mapping, release);
    let group_cover = group_id.and_then(|id| groups.get(id)).and_then(cover_url);
    let group_front = group_id.and_then(|id| crate::lb::uuid(&Value::String(id.to_owned())))
        .map(|id| format!("https://coverartarchive.org/release-group/{id}/front-1200"));
    let page_cover = if page_is_album {
        cover_url(release).or_else(|| crate::lb::uuid(&release["mbid"])
            .map(|id| format!("https://coverartarchive.org/release/{id}/front-1200")))
    } else {
        None
    };
    let lookup_cover = if lookup_is_album { cover_url(mapping) } else { None };
    let mut covers = [group_cover, page_cover, lookup_cover, group_front];
    if kind == Kind::Track && has_cover_id(mapping) && !has_cover_id(release) {
        covers.swap(1, 2);
    }
    (group_id, covers)
}

/// Whether the release on a track's page is the album the lookup matched. Both use MusicBrainz's spelling ("…And
/// Justice for All"), which the listener's app may not; a deluxe edition of the same album counts as the same.
fn same_album(lookup: &Value, page: &Value) -> bool {
    let name = |v: &Value| album_key(v.as_str().unwrap_or_default()).to_lowercase();
    lookup["release_mbid"].as_str().is_some_and(|m| page["mbid"].as_str() == Some(m))
        || (lookup["release_name"].is_string() && name(&lookup["release_name"]) == name(&page["name"]))
}

/// Counts a chart for `user` in its 40 s window; `false` when the window already has `PER_WINDOW`. Old windows are dropped.
fn allow(uses: &mut HashMap<i64, (std::time::Instant, u8)>, user: i64, now: std::time::Instant) -> bool {
    uses.retain(|_, (start, _)| now.duration_since(*start) < WINDOW);
    let (_, count) = uses.entry(user).or_insert((now, 0));
    if *count >= PER_WINDOW {
        return false;
    }
    *count += 1;
    true
}

/// Whether an album passes the release filters. A year filter needs a known date; only known singles are hidden.
fn keep(c: &Chart, group: Option<&Value>, incomplete: bool) -> bool {
    let year = group.and_then(|g| g["date"].as_str()).and_then(|d| d.get(..4)).and_then(|y| y.parse::<i64>().ok());
    let release_type = group.and_then(|g| g["type"].as_str());
    let excluded = c.no_singles && release_type.map_or(incomplete, |kind| kind == "Single");
    c.year.is_none_or(|y| year == Some(y)) && c.decade.is_none_or(|d| year.is_some_and(|y| y / 10 * 10 == d)) && !excluded
}

fn render(c: &Chart, mut tiles: Vec<Tile>) -> Result<Vec<u8>> {
    if c.rainbow {
        rainbow(&mut tiles);
    }
    let px = cell(c.cols * c.rows);
    let rows = (tiles.len() as u32).div_ceil(c.cols).max(1);
    let mut canvas = Pixmap::new(c.cols * px, rows * px).context("empty chart")?;
    canvas.fill(Color::from_rgba8(23, 21, 43, 255));
    let stride = canvas.width() as usize * 4;
    for (i, tile) in tiles.iter().enumerate() {
        let Some(cover) = &tile.image else { continue };
        let scale = px as f32 / cover.pixels.width() as f32;
        let x = i as u32 % c.cols * px;
        let y = i as u32 / c.cols * px;
        if cover.opaque && cover.pixels.width() == px {
            let row_bytes = px as usize * 4;
            let offset = y as usize * stride + x as usize * 4;
            let rows = canvas.data_mut()[offset..].chunks_mut(stride);
            for (source, dest) in cover.pixels.data().chunks_exact(row_bytes).zip(rows) {
                dest[..row_bytes].copy_from_slice(source);
            }
            continue;
        }
        let transform = Transform::from_row(scale, 0., 0., scale, x as f32, y as f32);
        canvas.draw_pixmap(0, 0, cover.pixels.as_ref(), &COVER_PAINT, transform, None);
    }
    paint_labels(c, &tiles, &mut canvas, px)?;
    crate::draw::encode_opaque_png(canvas)
}

fn paint_labels(c: &Chart, tiles: &[Tile], canvas: &mut Pixmap, px: u32) -> Result<()> {
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
    if workers == 1 || tiles.len() < 36 || c.rows == 1 {
        return crate::draw::paint(&svg(c, tiles), &mut canvas.as_mut());
    }
    let width = canvas.width();
    let band_rows = (c.rows as usize).div_ceil(workers);
    let band_tiles = band_rows * c.cols as usize;
    let stride = width as usize * 4;
    // Each strip owns whole rows of the canvas, so blending never writes across workers.
    std::thread::scope(|scope| -> Result<()> {
        let tasks: Vec<_> = canvas.data_mut().chunks_mut(band_rows * px as usize * stride)
            .zip(tiles.chunks(band_tiles))
            .map(|(pixels, tiles)| scope.spawn(move || {
                let height = (pixels.len() / stride) as u32;
                let mut strip = PixmapMut::from_bytes(pixels, width, height).context("invalid chart strip")?;
                crate::draw::paint(&svg(c, tiles), &mut strip)
            }))
            .collect();
        for task in tasks {
            task.join().map_err(|_| anyhow::anyhow!("chart label worker panicked"))??;
        }
        Ok(())
    })
}

fn svg(c: &Chart, tiles: &[Tile]) -> String {
    let px = cell(c.cols * c.rows);
    let (w, h, p) = (c.cols * px, (tiles.len() as u32).div_ceil(c.cols) * px, px as f32);
    let k = p / 300.0;
    let mut s = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" font-family="{SANS}, {FALLBACK}">
<defs><linearGradient id="fade" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#000000" stop-opacity="0"/><stop offset="1" stop-color="#000000" stop-opacity="0.78"/></linearGradient></defs>
"##
    );
    for (i, t) in tiles.iter().enumerate() {
        let (x, y) = ((i as u32 % c.cols * px) as f32, (i as u32 / c.cols * px) as f32);
        if t.image.is_none() {
            s.push_str(&format!(r##"<rect x="{x}" y="{y}" width="{p}" height="{p}" fill="#2a2647" stroke="#17152b"/>"##));
        }
        // A square without a cover always shows its name; it would be blank otherwise.
        let mut lines: Vec<(String, f32)> = match c.titles || t.image.is_none() {
            true => t.lines.iter().map(|l| (l.clone(), 16.0 * k)).collect(),
            false => Vec::new(),
        };
        if c.plays {
            lines.push((format!("{} plays", t.plays), 13.0 * k));
        }
        if lines.is_empty() {
            continue;
        }
        let height = lines.iter().map(|l| l.1 * 1.3).sum::<f32>() + 16.0 * k;
        s.push_str(&format!(r#"<rect x="{x}" y="{}" width="{p}" height="{height}" fill="url(#fade)"/>"#, y + p - height));
        let mut baseline = y + p - 9.0 * k;
        for (text, size) in lines.iter().rev() {
            s.push_str(&format!(
                r##"<text x="{}" y="{baseline}" text-anchor="middle" font-size="{size}" fill="#ffffff" stroke="#000000" stroke-opacity="0.5" stroke-width="{}" stroke-linejoin="round" paint-order="stroke">{}</text>"##,
                x + p / 2.0,
                size * 0.2,
                xml(&fit(text, p - 16.0 * k, *size))
            ));
            baseline -= size * 1.3;
        }
        s.push('\n');
    }
    s.push_str("</svg>");
    s
}

/// Cuts `s` to about `width` px at font size `size`. resvg can't measure text before drawing it, so this goes by
/// rough glyph widths: a full em for CJK, 0.6 em for the rest.
fn fit(s: &str, width: f32, size: f32) -> String {
    let w = |c: char| if c >= '\u{2E80}' { size } else { size * 0.6 };
    if s.chars().map(w).sum::<f32>() <= width {
        return s.to_owned();
    }
    let mut used = w('…');
    let mut out: String = s.chars().take_while(|&c| { used += w(c); used <= width }).collect();
    out.push('…');
    out
}

/// fmbot's rainbow order: colorful covers by hue, then grey ones from dark to light, then squares without a cover.
fn rainbow(tiles: &mut [Tile]) {
    tiles.sort_by_cached_key(|t| {
        let Some((hue, saturation, lightness)) = t.image.as_ref().map(|image| hsl(image.color)) else { return (2, 0, 0) };
        let (hue, lightness) = ((hue * 10.0) as i32, (lightness * 1000.0) as i32);
        if saturation < 0.15 { (1, lightness, 0) } else { (0, hue, lightness) }
    });
}

/// Keep the same small, uncropped color sample used by the rainbow sort.
fn average(image: &Pixmap) -> [f32; 3] {
    let mut sample = Pixmap::new(8, 8).unwrap();
    let transform = Transform::from_scale(8. / image.width() as f32, 8. / image.height() as f32);
    sample.draw_pixmap(0, 0, image.as_ref(), &COVER_PAINT, transform, None);
    let sum = sample.pixels().iter().fold([0.0; 3], |s, p| {
        [s[0] + f32::from(p.red()), s[1] + f32::from(p.green()), s[2] + f32::from(p.blue())]
    });
    sum.map(|v| v / (64. * 255.))
}

/// (hue in degrees, saturation, lightness) of an RGB color.
fn hsl([r, g, b]: [f32; 3]) -> (f32, f32, f32) {
    let (max, min) = (r.max(g).max(b), r.min(g).min(b));
    let (l, d) = ((max + min) / 2.0, max - min);
    if d == 0.0 {
        return (0.0, 0.0, l);
    }
    let hue = if max == r {
        ((g - b) / d).rem_euclid(6.0)
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    (hue * 60.0, d / (1.0 - (2.0 * l - 1.0).abs()), l)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn download_tiles<const N: usize>(
        lb: &crate::lb::Lb, cache: &CoverCache,
        candidates: Vec<(Tile, impl Future<Output = Option<String>>, [Option<String>; N])>,
        px: u32, skip_missing: bool, needed: usize, deadline: tokio::time::Instant,
    ) -> (Vec<Tile>, bool) {
        let candidates = candidates.into_iter().map(|(tile, photo, covers)| CoverCandidate::new(tile, photo, covers, px)).collect();
        finish_covers(lb, cache, candidates, std::future::ready(Vec::new()), CoverPlan { px, skip_missing, needed, deadline }).await
    }


    #[tokio::test]
    async fn known_artist_rejects_namesake_recordings_before_display_and_storage() -> Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let db = crate::db::connect(&url, Arc::new(crate::crypto::test_crypto())).await?;
        const ARTIST_A: &str = "5da64f24-f9a1-4800-aaee-000000000211";
        const ARTIST_B: &str = "5da64f24-f9a1-4800-aaee-000000000212";
        const RECORDING_A: &str = "5da64f24-f9a1-4800-aaee-000000000213";
        const RECORDING_B: &str = "5da64f24-f9a1-4800-aaee-000000000214";
        let entry = db.intern(&[crate::lb::Listen { listened_at: 100.0, recording_msid: None,
            track_metadata: crate::lb::TrackMetadata { artist_name: "Chart Artist Rejection".into(),
                track_name: "Shared Title".into(), artist_mbid: Some(ARTIST_B.into()), ..Default::default() } }]).await?[0];
        sqlx::query("UPDATE tracks SET mbid = NULL, released = NULL, facts_retry_after = NULL WHERE id = $1")
            .bind(entry.track).execute(&db.0).await?;
        let wrong = serde_json::json!({"index":0,"artist_credit_name":"Chart Artist Rejection",
            "artist_mbids":[ARTIST_A],"recording_mbid":RECORDING_A});
        let lookup = serde_json::json!([wrong]).to_string();
        let releases = serde_json::json!({RECORDING_A:{"release":{"name":"A's album",
            "caa_release_mbid":ARTIST_A,"caa_id":42}}}).to_string();
        let lookup: &'static str = Box::leak(lookup.into_boxed_str());
        let releases: &'static str = Box::leak(releases.into_boxed_str());
        let responses = Box::leak(vec![(200, 10, lookup), (200, 10, releases), (200, 10, lookup)].into_boxed_slice());
        let (addr, server) = crate::lb::tests::fake_lb(responses).await;
        let bot = crate::meta::tests::bot(db.clone(), crate::lb::Lb::with_base(&format!("http://{addr}"), String::new()));
        let items = [("Chart Artist Rejection", "Shared Title", None)];
        let deadline = tokio::time::Instant::now() + COVER_BUDGET;
        // A later known artist must not reuse an earlier unverified name match from the cache.
        let unverified = bot.chart_metadata(Kind::Artist, false, vec![(entry.track,0)], &items, &[(None,None)], deadline).await;
        assert_eq!(unverified.found[0]["recording_mbid"], RECORDING_A);
        let verified = bot.chart_metadata(Kind::Artist, false, vec![(entry.track,0)], &items, &[(None,Some(ARTIST_B))], deadline).await;
        assert!(!verified.incomplete);
        assert!(verified.found[0].is_null());
        assert!(verified.releases.is_empty());
        let (_, covers) = chart_covers(Kind::Artist, None, &verified.found[0], &Value::Null, &verified.groups);
        assert!(covers.iter().all(Option::is_none));
        let photo = chart_artist_mapping(verified.found[0].clone(), Some(ARTIST_B));
        assert_eq!(photo["artist_mbids"][0], ARTIST_B);
        assert!(photo["recording_mbid"].is_null());
        // Other metadata callers must also be unable to persist this conflicting result.
        crate::meta::save_found(&db, &[entry.track], &[wrong]).await?;
        assert!(db.track_facts(&[entry.track]).await?[&entry.track].mbid.is_none());
        let right = serde_json::json!({"recording_mbid":RECORDING_B,"artist_mbids":[ARTIST_B.to_ascii_uppercase()]});
        crate::meta::save_found(&db, &[entry.track], &[right]).await?;
        assert_eq!(db.track_facts(&[entry.track]).await?[&entry.track].mbid.as_deref(), Some(RECORDING_B));
        let seen = server.await?;
        assert_eq!(seen.len(), 3);
        assert!(seen[2].1.starts_with("/1/metadata/lookup/"), "new artist identity must invalidate the unverified cache entry");
        Ok(())
    }

    #[tokio::test]
    async fn artist_chart_keeps_known_recordings_and_artist_photo_ids() -> Result<()> {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let pool = sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
        let db = crate::db::Db(pool, Arc::new(crate::crypto::test_crypto()), Default::default());
        const A: &str = "5da64f24-f9a1-4800-aaee-000000000113";
        const B: &str = "5da64f24-f9a1-4800-aaee-000000000114";
        const RELEASES: &str = r#"{
            "5da64f24-f9a1-4800-aaee-000000000113":{"release":{"name":"A's album"}},
            "5da64f24-f9a1-4800-aaee-000000000114":{"release":{"name":"B's album"}}
        }"#;
        let (addr, server) = crate::lb::tests::fake_lb(&[(200, 10, RELEASES)]).await;
        let bot = crate::meta::tests::bot(db, crate::lb::Lb::with_base(&format!("http://{addr}"), String::new()));
        let metadata = bot.chart_metadata(Kind::Artist, false, vec![(1,0),(2,0)],
            &[("Same Artist","Same Song",None),("Same Artist","Same Song",None)],
            &[(Some(A), None),(Some(B), None)], tokio::time::Instant::now()+Duration::from_secs(3)).await;
        assert!(!metadata.incomplete);
        assert_eq!(metadata.found[0]["recording_mbid"], A);
        assert_eq!(metadata.found[1]["recording_mbid"], B);
        assert_eq!(metadata.releases[B]["name"], "B's album");
        let photo = chart_artist_mapping(serde_json::json!({"artist_mbids":[A]}), Some(B));
        assert_eq!(photo["artist_mbids"][0], B);
        let seen = server.await?;
        assert_eq!(seen.len(), 1, "known recordings must not trigger a name lookup");
        assert!(seen[0].1.starts_with("/1/metadata/recording/"));
        Ok(())
    }

    #[test]
    fn recording_release_ids_supply_cover_fallbacks_for_the_matching_album() {
        let album = "Album";
        let release = "e97f805a-ab48-4c52-855e-07049142113d";
        let group = "e97f805a-ab48-4c52-855e-07049142113e";
        let page = serde_json::json!({"mbid": release, "name": album, "release_group_mbid": group});
        let (_, covers) = chart_covers(Kind::Album, Some(album), &Value::Null, &page, &HashMap::new());
        let links: Vec<_> = covers.into_iter().flatten().map(|url| thumb(&url, 154)).collect();
        assert_eq!(links, [
            format!("https://coverartarchive.org/release/{release}/front-250"),
            format!("https://coverartarchive.org/release-group/{group}/front-250"),
        ]);
        let (_, covers) = chart_covers(Kind::Album, Some("Compilation"), &Value::Null, &page, &HashMap::new());
        assert!(covers.into_iter().all(|url| url.is_none()));
        let original = serde_json::json!({"release_name":album, "release_mbid":release, "release_group_mbid":group});
        let (matched_group, covers) = chart_covers(Kind::Album, Some("Compilation"), &original, &page, &HashMap::new());
        assert!(matched_group.is_none());
        assert!(covers.into_iter().all(|url| url.is_none()));
        let same_release = serde_json::json!({"release_mbid":release, "caa_release_mbid":release, "caa_id": 42});
        let (_, covers) = chart_covers(Kind::Album, Some(album), &same_release, &page, &HashMap::new());
        assert_eq!(covers[2], cover_url(&same_release));
    }

    #[tokio::test]
    async fn chart_metadata_returns_before_a_blocked_mapping_write() -> Result<()> {
        use std::time::{SystemTime, UNIX_EPOCH};

        use crate::lb::{Listen, TrackMetadata};

        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let db = crate::db::connect(&url, Arc::new(crate::crypto::test_crypto())).await?;
        let title = format!("Example Track {} {}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos());
        let track = db.intern(&[Listen {
            listened_at: 100.0, recording_msid: None,
            track_metadata: TrackMetadata {
                artist_name: "Chart Mapping Write Test".into(), track_name: title.clone(), ..Default::default()
            },
        }]).await?[0].track;
        assert!(db.track_facts(&[track]).await?[&track].mbid.is_none());
        let recording = "e97f805a-ab48-4c52-855e-070491421141";
        const HIT: &str = r#"[{"index":0,"recording_mbid":"e97f805a-ab48-4c52-855e-070491421141","artist_credit_name":"Chart Mapping Write Test"}]"#;
        let (addr, server) = crate::lb::tests::fake_lb(&[(200, 20, HIT), (200, 20, "{}")]).await;
        let bot = crate::meta::tests::bot(db.clone(), crate::lb::Lb::with_base(&format!("http://{addr}"), String::new()));
        let mut blocker = db.0.begin().await?;
        sqlx::query("SELECT id FROM tracks WHERE id = $1 FOR UPDATE").bind(track).fetch_one(&mut *blocker).await?;
        let metadata = tokio::time::timeout(Duration::from_secs(2), bot.chart_metadata(
            Kind::Track, false, vec![(track, 0)], &[("Chart Mapping Write Test", &title, None)], &[(None, None)],
            tokio::time::Instant::now() + COVER_BUDGET,
        )).await;
        blocker.rollback().await?;
        let metadata = metadata?;
        assert!(!metadata.incomplete);
        assert_eq!(metadata.found[0]["recording_mbid"], recording);
        tokio::time::timeout(Duration::from_secs(2), async {
            while db.track_facts(&[track]).await?[&track].mbid.as_deref() != Some(recording) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            anyhow::Ok(())
        }).await??;
        assert_eq!(server.await?.len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn track_without_release_art_recovers_a_cover_from_the_name_lookup() -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let lb = crate::lb::Lb::with_base(&format!("http://{}", listener.local_addr()?), String::new());
        let pool = sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
        let db = crate::db::Db(pool, Arc::new(crate::crypto::test_crypto()), Default::default());
        let bot = crate::meta::tests::bot(db, lb);
        let id = "e97f805a-ab48-4c52-855e-07049142113d";
        let cover_id = "e97f805a-ab48-4c52-855e-07049142113e";
        let release_id = "e97f805a-ab48-4c52-855e-07049142113f";
        let server = tokio::spawn(async move {
            let recording = serde_json::json!({id: {"release": {"mbid": release_id, "name": "Example Release"}}}).to_string();
            let hit = serde_json::json!([{
                "index":0, "artist_credit_name":"Example Artist", "recording_mbid":id, "caa_release_mbid":cover_id, "caa_id":42,
            }]).to_string();
            for (path, body) in [
                ("POST /1/metadata/lookup/ ", r#"[{"index":0}]"#),
                ("GET /1/metadata/recording/", recording.as_str()),
                ("POST /1/metadata/lookup/ ", hit.as_str()),
            ] {
                let (mut socket, _) = listener.accept().await?;
                let mut request = [0; 1024];
                let count = socket.read(&mut request).await?;
                assert!(request[..count].starts_with(path.as_bytes()));
                let reply = format!("HTTP/1.1 200 OK\r\nX-RateLimit-Remaining: 20\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                socket.write_all(reply.as_bytes()).await?;
            }
            anyhow::Ok(())
        });
        let cached_miss = bot.chart_metadata(
            Kind::Track, false, vec![(1, 0)], &[("Example Artist", "Example Track", None)], &[(None, None)],
            tokio::time::Instant::now() + COVER_BUDGET,
        ).await;
        assert!(!cached_miss.incomplete);
        assert!(cached_miss.found[0]["recording_mbid"].is_null());
        let metadata = bot.chart_metadata(
            Kind::Track, false, vec![(1, 0)], &[("Example Artist", "Example Track", None)], &[(Some(id), None)],
            tokio::time::Instant::now() + COVER_BUDGET,
        ).await;
        assert!(!metadata.incomplete);
        let (_, covers) = chart_covers(Kind::Track, None, &metadata.found[0], &metadata.releases[id], &metadata.groups);
        assert_eq!(covers.into_iter().flatten().collect::<Vec<_>>(), [
            format!("https://coverartarchive.org/release/{cover_id}/42-1200.jpg"),
            format!("https://coverartarchive.org/release/{release_id}/front-1200"),
        ]);
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn ready_metadata_group_downloads_while_an_earlier_cover_waits() -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let (requested, received) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let mut request = [0; 1024];
            let (mut first, _) = listener.accept().await?;
            let size = first.read(&mut request).await?;
            assert!(request[..size].starts_with(b"GET /first "));
            let _ = requested.send(());
            let (mut second, _) = listener.accept().await?;
            let size = second.read(&mut request).await?;
            assert!(request[..size].starts_with(b"GET /second "));
            let response = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            second.write_all(response).await?;
            first.write_all(response).await?;
            anyhow::Ok(())
        });
        let lb = crate::lb::Lb::with_base(&base, String::new());
        let cache = CoverCache::default();
        let candidate = |path, plays| CoverCandidate::new(
            Tile { lines: Vec::new(), plays, image: None }, std::future::ready(None), [Some(format!("{base}/{path}"))], 250,
        );
        let first = vec![candidate("first", 2)];
        let next = async {
            received.await.unwrap();
            vec![candidate("second", 1)]
        };
        let deadline = tokio::time::Instant::now() + COVER_BUDGET;
        let plan = CoverPlan { px: 250, skip_missing: false, needed: 2, deadline };
        let (tiles, unavailable) = tokio::time::timeout(Duration::from_millis(750),
            finish_covers(&lb, &cache, first, next, plan),
        ).await?;
        assert!(!unavailable);
        assert_eq!(tiles.into_iter().map(|tile| tile.plays).collect::<Vec<_>>(), [2, 1]);
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn artist_photo_lookup_can_take_longer_than_a_cover_download() {
        let url = "http://127.0.0.1:1/cover";
        let lb = crate::lb::Lb::with_base(url, String::new());
        let cache = CoverCache::default();
        let source = Arc::new(CoverSource {
            kind: "image/png".into(), bytes: Vec::new(),
            tile: Mutex::new((250, CoverImage::new(Pixmap::new(250, 250).unwrap(), 250))),
            resize: Default::default(),
        });
        cache.0.lock().unwrap().insert(url.into(), Arc::new(CoverEntry {
            result: OnceCell::new_with(Some((Instant::now(), CoverResult::Image(source)))),
            ..Default::default()
        }));
        let photo = async move {
            tokio::time::sleep(COVER_ATTEMPT_LIMIT + Duration::from_millis(150)).await;
            Some(url.into())
        };
        let candidates = vec![(Tile { lines: Vec::new(), plays: 1, image: None }, photo, [None::<String>; 0])];
        let (tiles, unavailable) = download_tiles(
            &lb, &cache, candidates, 250, false, 1, tokio::time::Instant::now() + COVER_BUDGET,
        ).await;
        assert!(tiles[0].image.is_some());
        assert!(!unavailable);
    }

    #[tokio::test]
    async fn finishes_once_the_ranked_prefix_is_ready() {
        let lb = crate::lb::Lb::with_base("http://127.0.0.1:1", String::new());
        let cache = CoverCache::default();
        let url = "http://127.0.0.1:1/cover";
        let source = Arc::new(CoverSource {
            kind: "image/png".into(), bytes: Vec::new(),
            tile: Mutex::new((250, CoverImage::new(Pixmap::new(250, 250).unwrap(), 250))),
            resize: Default::default(),
        });
        let entry = CoverEntry {
            result: OnceCell::new_with(Some((Instant::now(), CoverResult::Image(source)))),
            ..Default::default()
        };
        cache.0.lock().unwrap().insert(url.into(), Arc::new(entry));
        let candidates = (0..25).map(|index| {
            let photo = async move {
                if index != 0 {
                    std::future::pending::<()>().await;
                }
                Some(url.to_owned())
            };
            (Tile { lines: Vec::new(), plays: index, image: None }, photo, [None::<String>; 0])
        }).collect();
        let (tiles, failed) = tokio::time::timeout(Duration::from_millis(500),
            download_tiles(&lb, &cache, candidates, 250, true, 1, tokio::time::Instant::now() + COVER_BUDGET),
        ).await.expect("a ready first rank must not wait for unused candidates");
        assert_eq!(tiles.len(), 1);
        assert_eq!(tiles[0].plays, 0);
        assert!(!failed);
    }

    #[tokio::test]
    async fn retries_a_valid_cover_that_misses_the_first_round() -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/cover", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await?;
            let mut request = [0; 1024];
            assert!(first.read(&mut request).await? > 0);
            let (mut second, _) = listener.accept().await?;
            assert!(second.read(&mut request).await? > 0);
            tokio::time::sleep(COVER_ATTEMPT_LIMIT + Duration::from_millis(150)).await;
            let png = crate::draw::encode_opaque_png(Pixmap::new(250, 250).unwrap())?;
            let header = format!("HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", png.len());
            second.write_all(header.as_bytes()).await?;
            second.write_all(&png).await?;
            anyhow::Ok(())
        });
        let lb = crate::lb::Lb::with_base(&url, String::new());
        let cache = CoverCache::default();
        let candidates = vec![(Tile { lines: Vec::new(), plays: 1, image: None }, std::future::ready(None), [Some(url)])];
        let (tiles, failed) = download_tiles(&lb, &cache, candidates, 250, false, 1, tokio::time::Instant::now() + COVER_BUDGET).await;
        assert!(tiles[0].image.is_some());
        assert!(!failed);
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn a_full_wave_of_slow_covers_leaves_time_for_later_cached_art() {
        let lb = crate::lb::Lb::with_base("http://127.0.0.1:1", String::new());
        let cache = CoverCache::default();
        let url = "http://127.0.0.1:1/cover";
        let source = Arc::new(CoverSource {
            kind: "image/png".into(),
            bytes: Vec::new(),
            tile: Mutex::new((250, CoverImage::new(Pixmap::new(250, 250).unwrap(), 250))),
            resize: Default::default(),
        });
        let entry = CoverEntry {
            result: OnceCell::new_with(Some((Instant::now(), CoverResult::Image(source)))),
            ..Default::default()
        };
        cache.0.lock().unwrap().insert(url.into(), Arc::new(entry));
        let candidates = (0..=COVER_CONCURRENCY).map(|index| {
            let photo = async move {
                if index < COVER_CONCURRENCY {
                    std::future::pending::<()>().await;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
                Some(url.to_owned())
            };
            (Tile { lines: Vec::new(), plays: index as u32, image: None }, photo, [None::<String>; 0])
        }).collect();
        let deadline = tokio::time::Instant::now() + PHOTO_LOOKUP_LIMIT + Duration::from_millis(500);
        let (tiles, unavailable) = download_tiles(&lb, &cache, candidates, 250, true, 1, deadline).await;
        assert!(unavailable);
        assert_eq!(tiles.len(), 1);
        assert_eq!(tiles[0].plays as usize, COVER_CONCURRENCY);
    }

    #[test]
    fn the_first_decode_populates_the_cache_after_a_timeout() -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        tokio::runtime::Builder::new_current_thread().enable_all().max_blocking_threads(1).build()?.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let url = format!("http://{}/cover", listener.local_addr()?);
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await?;
                assert!(socket.read(&mut [0; 1024]).await? > 0);
                let png = crate::draw::encode_opaque_png(Pixmap::new(250, 250).unwrap())?;
                let headers = format!("HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", png.len());
                socket.write_all(headers.as_bytes()).await?;
                socket.write_all(&png).await?;
                anyhow::Ok(())
            });
            let lb = crate::lb::Lb::with_base(&url, String::new());
            let cache = CoverCache::default();
            let (started, ready) = tokio::sync::oneshot::channel();
            let (release, wait) = std::sync::mpsc::channel();
            let worker = tokio::task::spawn_blocking(move || {
                let _ = started.send(());
                let _ = wait.recv();
            });
            ready.await?;
            let first = cache.get(&lb, url.clone(), cell(49)).await;
            release.send(())?;
            worker.await?;
            server.await??;
            assert!(matches!(first, CoverResult::Unavailable));
            let CoverResult::Image(tile) = cache.get(&lb, url, cell(49)).await else {
                panic!("expected a cover without a second HTTP request")
            };
            assert_eq!(tile.pixels.width(), cell(49));
            Ok(())
        })
    }

    #[test]
    fn canceling_a_chart_does_not_release_its_pending_resize() -> Result<()> {
        tokio::runtime::Builder::new_current_thread().enable_all().max_blocking_threads(1).build()?.block_on(async {
            let pixmap = Pixmap::new(250, 250).unwrap();
            let source = Arc::new(CoverSource {
                kind: "image/png".into(), bytes: crate::draw::encode_opaque_png(pixmap.clone())?,
                tile: Mutex::new((cell(49), CoverImage::new(pixmap, cell(49)))), resize: Default::default(),
            });
            let url = "http://127.0.0.1:1/cover";
            let lb = crate::lb::Lb::with_base(url, String::new());
            let cache = CoverCache::default();
            let entry = CoverEntry {
                result: OnceCell::new_with(Some((Instant::now(), CoverResult::Image(source.clone())))),
                ..Default::default()
            };
            cache.0.lock().unwrap().insert(url.into(), Arc::new(entry));

            // Queue the resize behind a blocked worker so the first get can be canceled deterministically.
            let (started, ready) = tokio::sync::oneshot::channel();
            let (release, wait) = std::sync::mpsc::channel();
            let worker = tokio::task::spawn_blocking(move || {
                let _ = started.send(());
                let _ = wait.recv();
            });
            ready.await?;
            let mut first = Box::pin(cache.get(&lb, url.into(), cell(64)));
            let first_pending = futures_util::poll!(&mut first).is_pending();
            drop(first);
            let owned_by_worker = source.resize.try_lock().is_err();
            let mut second = Box::pin(cache.get(&lb, url.into(), cell(64)));
            let second_pending = futures_util::poll!(&mut second).is_pending();
            release.send(())?;
            worker.await?;

            assert!(first_pending && second_pending);
            assert!(owned_by_worker, "the resize must hold the lock after its caller is canceled");
            let CoverResult::Image(tile) = second.await else { panic!("expected the pending resize") };
            assert_eq!(tile.pixels.width(), cell(64));
            assert!(Arc::ptr_eq(&tile, &source.prepared_tile(cell(64)).unwrap()));
            Ok(())
        })
    }

    #[tokio::test]
    async fn resizing_reuses_the_downloaded_thumbnail() -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/cover", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            assert!(socket.read(&mut [0; 1024]).await? > 0);
            let png = crate::draw::encode_opaque_png(Pixmap::new(250, 250).unwrap())?;
            let headers = format!("HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", png.len());
            socket.write_all(headers.as_bytes()).await?;
            socket.write_all(&png).await?;
            anyhow::Ok(())
        });
        let lb = crate::lb::Lb::with_base(&url, String::new());
        let cache = CoverCache::default();
        let CoverResult::Image(first) = cache.get(&lb, url.clone(), cell(49)).await else { panic!("expected first cover") };
        server.await??;
        let (CoverResult::Image(second), CoverResult::Image(repeat)) = tokio::join!(
            cache.get(&lb, url.clone(), cell(64)),
            cache.get(&lb, url, cell(64)),
        ) else { panic!("expected both charts to have the resized cover") };
        assert_eq!((first.pixels.width(), second.pixels.width()), (cell(49), cell(64)));
        assert!(Arc::ptr_eq(&second, &repeat));
        Ok(())
    }

    #[tokio::test]
    async fn image_filter_backfills_failed_oversized_and_corrupt_covers() -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let png = crate::draw::encode_opaque_png(resvg::tiny_skia::Pixmap::new(1, 1).unwrap())?;
            for _ in 0..4 {
                let (mut socket, _) = listener.accept().await?;
                let mut request = [0; 1024];
                let n = socket.read(&mut request).await?;
                let path = std::str::from_utf8(&request[..n])?.split_whitespace().nth(1).unwrap();
                let response = match path {
                    "/missing" => "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_owned(),
                    "/oversized" => format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: image/png\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n{:x}\r\n",
                        super::COVER_BYTES + 1,
                    ),
                    "/corrupt" => "HTTP/1.1 200 OK\r\ncontent-type: image/png\r\ncontent-length: 3\r\nconnection: close\r\n\r\nabc".to_owned(),
                    _ => format!("HTTP/1.1 200 OK\r\ncontent-type: image/png\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", png.len()),
                };
                socket.write_all(response.as_bytes()).await?;
                if path == "/oversized" {
                    let _ = socket.write_all(&vec![0; super::COVER_BYTES + 1]).await;
                    let _ = socket.write_all(b"\r\n0\r\n\r\n").await;
                } else if path == "/ok" {
                    socket.write_all(&png).await?;
                }
            }
            anyhow::Ok(())
        });
        let lb = crate::lb::Lb::with_base(&base, String::new());
        let candidates = ["/missing", "/oversized", "/corrupt", "/ok", "/ok"].into_iter().enumerate().map(|(i, path)| {
            let backup = (i == 0).then(|| format!("{base}/ok"));
            (Tile { lines: vec![path.to_owned()], plays: 1, image: None }, std::future::ready(None), [
                Some(format!("{base}{path}")), backup, None,
            ])
        }).collect();
        let cache = CoverCache::default();
        let (tiles, unavailable) = download_tiles(&lb, &cache, candidates, 250, true, 2, tokio::time::Instant::now() + COVER_BUDGET).await;
        assert!(!unavailable);
        assert_eq!(tiles.len(), 2);
        assert_eq!(tiles[0].lines, ["/missing"]);
        assert_eq!(tiles[1].lines, ["/ok"]);
        let image = tiles[0].image.as_ref().unwrap();
        assert_eq!(image.pixels.width(), 1);
        assert!(Arc::ptr_eq(image, tiles[1].image.as_ref().unwrap()));
        server.await??;
        let CoverResult::Image(cached) = cache.get(&lb, format!("{base}/ok"), 250).await else { panic!("expected cached cover") };
        assert!(Arc::ptr_eq(image, &cached));
        assert!(matches!(cache.get(&lb, format!("{base}/missing"), 250).await, CoverResult::Missing));
        Ok(())
    }

    #[tokio::test]
    async fn temporary_cover_error_reaches_the_chart_and_is_retried() -> Result<()> {
        cover_retries_after(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
        cover_retries_after(b"HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await
    }

    async fn cover_retries_after(response: &'static [u8]) -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/cover", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await?;
            let mut request = [0; 1024];
            assert!(first.read(&mut request).await? > 0);
            first.write_all(response).await?;
            let (mut second, _) = listener.accept().await?;
            assert!(second.read(&mut request).await? > 0);
            let png = crate::draw::encode_opaque_png(swatch(1, 2, 3))?;
            let headers = format!("HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", png.len());
            second.write_all(headers.as_bytes()).await?;
            second.write_all(&png).await?;
            anyhow::Ok(())
        });
        let lb = crate::lb::Lb::with_base(&url, String::new());
        let cache = CoverCache::default();
        let candidate = || vec![(Tile { lines: Vec::new(), plays: 1, image: None }, std::future::ready(None), [Some(url.clone()), None, None])];
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let (tiles, unavailable) = download_tiles(&lb, &cache, candidate(), 250, true, 1, deadline).await;
        assert!(tiles.is_empty() && unavailable);
        let (tiles, unavailable) = download_tiles(&lb, &cache, candidate(), 250, true, 1, deadline).await;
        assert_eq!(tiles.len(), 1);
        assert!(!unavailable);
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn slow_cover_keeps_its_rank_without_stalling_other_downloads() {
        let lb = crate::lb::Lb::with_base("http://127.0.0.1:1", String::new());
        let progress = tokio::sync::Notify::new();
        let candidates = (0..=COVER_CONCURRENCY).map(|index| {
            let progress = &progress;
            let photo = async move {
                if index == 0 { progress.notified().await; }
                if index == COVER_CONCURRENCY { progress.notify_one(); }
                None
            };
            (Tile { lines: Vec::new(), plays: index as u32, image: None }, photo, [None, None, None])
        }).collect();
        let cache = CoverCache::default();
        let deadline = tokio::time::Instant::now() + COVER_BUDGET;
        let tiles = tokio::time::timeout(
            Duration::from_secs(1), download_tiles(&lb, &cache, candidates, 250, false, COVER_CONCURRENCY + 1, deadline),
        ).await.expect("a slow first cover must not stall later candidates");
        assert!(tiles.0.iter().map(|tile| tile.plays as usize).eq(0..=COVER_CONCURRENCY));
        assert!(!tiles.1);
    }

    #[test]
    fn text_options() {
        let (c, artist) = parse(Kind::Album, "q 8x8 nt s pc rainbow ns <@!42> Tame Impala");
        assert_eq!((c.cols, c.rows, c.days, c.titles, c.plays, c.skip, c.rainbow, c.no_singles), (8, 8, Some(90), false, true, true, true, true));
        assert_eq!((c.target, artist.as_deref()), (Some(42), Some("Tame Impala")));
        // Defaults: 3x3 weekly with titles; all time once a release year or an artist is given.
        assert_eq!(parse(Kind::Artist, ""), (Chart::new(Kind::Artist), None));
        assert_eq!(parse(Kind::Album, "r:2023").0.days, None);
        assert_eq!(parse(Kind::Album, "Radiohead").0.days, None);
        assert_eq!(parse(Kind::Album, "Radiohead month").0.days, Some(30));
        assert_eq!(parse(Kind::Album, "d:80s").0.decade, Some(1980));
        assert_eq!(parse(Kind::Album, "decade:2010").0.decade, Some(2010));
        // aoty/aotd take a bare year; elsewhere it's an artist.
        assert_eq!(parse(Kind::Album, "aoty 2019 4x4").0.year, Some(2019));
        assert_eq!(parse(Kind::Album, "aoty").0.year, Some(this_year()));
        assert_eq!(parse(Kind::Album, "aotd 90s").0.decade, Some(1990));
        assert_eq!(parse(Kind::Album, "1975").1.as_deref(), Some("1975"));
        assert_eq!(size("10x10"), Some((10, 10)));
        assert_eq!(size("0x5"), None);
        assert!(parse(Kind::Album, "11x10").0.invalid().is_some(), "over 100 images");
        assert!(parse(Kind::Album, "20x5").0.invalid().is_none());
        assert_eq!(decade("-50s"), None);
        assert_eq!(decade("-20"), None);
        assert_eq!(decade(&format!("{}s", this_year() + 3)), None);
        assert_eq!(decade("20ss"), None);
        assert_eq!(decade("20s"), Some(2020));
    }

    #[test]
    fn button_and_form_ids() {
        let (mut c, _) = parse(Kind::Album, "5x4 90d pc s ns r:2001 <@123456789012345678>");
        c.artist = Some(2_000_000_000);
        let id = button_id(876_543_210_987_654_321, &c);
        assert!(id.len() <= 100, "{} characters", id.len());
        assert_eq!(from_button(&id), Some((876_543_210_987_654_321, c.clone())));
        assert_eq!(from_button("ov:1:2:3"), None);
        // The form's answers rebuild the same chart; unreadable answers turn into what `invalid` explains.
        let form = |size: &'static str, released: &'static str| {
            move |id: &str| match id {
                "size" => vec![size.to_owned()],
                "period" => vec!["90".to_owned()],
                "options" => vec!["titles".to_owned(), "plays".to_owned(), "skip".to_owned(), "singles".to_owned()],
                "released" => vec![released.to_owned()],
                _ => Vec::new(),
            }
        };
        let modal_id = format!("chm:7:{}:a:{}", c.target.unwrap(), c.artist.unwrap());
        assert_eq!(from_modal(&modal_id, form("5x4", "2001")), Some((7, c.clone())));
        assert_eq!(from_modal(&modal_id, form("5x4", "90s")).unwrap().1.decade, Some(1990));
        assert!(from_modal(&modal_id, form("big", "")).unwrap().1.invalid().is_some());
        assert!(from_modal(&modal_id, form("3x3", "soon")).unwrap().1.invalid().is_some());
        assert!(from_modal(&modal_id, form("3x3", "-50s")).unwrap().1.invalid().is_some());
        let future = Box::leak(format!("{}s", this_year() + 3).into_boxed_str());
        assert!(from_modal(&modal_id, form("3x3", future)).unwrap().1.invalid().is_some());

        let m = modal(7, &c);
        assert_eq!(m.data.as_ref().and_then(|d| d.custom_id.as_deref()), Some(modal_id.as_str()));
        let (slashed, artist, private) = from_slash("albums", &[
            CommandDataOption { name: "size".into(), value: CommandOptionValue::String("5x4".into()) },
            CommandDataOption { name: "time-period".into(), value: CommandOptionValue::String("90".into()) },
            CommandDataOption { name: "titles".into(), value: CommandOptionValue::String("pc".into()) },
            CommandDataOption { name: "skip".into(), value: CommandOptionValue::Boolean(true) },
            CommandDataOption { name: "hide-singles".into(), value: CommandOptionValue::Boolean(true) },
            CommandDataOption { name: "released".into(), value: CommandOptionValue::Integer(2001) },
            CommandDataOption { name: "artist".into(), value: CommandOptionValue::String("Björk".into()) },
            CommandDataOption { name: "private".into(), value: CommandOptionValue::Boolean(true) },
        ]);
        assert!((slashed.cols, slashed.rows, slashed.days, slashed.plays, slashed.skip, slashed.no_singles, slashed.year)
            == (5, 4, Some(90), true, true, true, Some(2001)));
        assert_eq!((artist.as_deref(), private), (Some("Björk"), true));
    }

    #[test]
    fn release_filters() {
        let group = serde_json::json!({"date": "1994-08-22", "type": "Album"});
        let single = serde_json::json!({"date": "2024-01-05", "type": "Single"});
        let (aoty, _) = parse(Kind::Album, "r:1994");
        assert!(keep(&aoty, Some(&group), false));
        assert!(!keep(&aoty, Some(&single), false));
        assert!(!keep(&aoty, None, false), "unknown date");
        assert!(keep(&parse(Kind::Album, "d:90s").0, Some(&group), false));
        let (ns, _) = parse(Kind::Album, "ns");
        assert!(!keep(&ns, Some(&single), false) && keep(&ns, Some(&group), false) && keep(&ns, None, false));
        assert!(!keep(&ns, None, true) && keep(&ns, Some(&group), true));
        // A track heard on "Greatest Hits" whose page shows "A Night at the Opera" isn't that album.
        use serde_json::json;
        assert!(!same_album(&json!({"release_mbid": "g", "release_name": "Greatest Hits"}), &json!({"mbid": "o", "name": "A Night at the Opera"})));
        // The same release in MusicBrainz's spelling, or a deluxe edition of it, is.
        let justice = json!({"release_mbid": "j", "release_name": "…And Justice for All"});
        assert!(same_album(&justice, &json!({"mbid": "j", "name": "…And Justice for All"})));
        assert!(same_album(&justice, &json!({"mbid": "d", "name": "…And Justice for All (Deluxe Edition)"})));
        assert!(!same_album(&json!(null), &json!({"mbid": "j", "name": ""})), "no match at all");
    }

    #[test]
    fn album_cover_and_filter_use_the_matched_group_when_titles_collide() {
        let (r1, r2) = ("00000000-0000-0000-0000-000000000001", "00000000-0000-0000-0000-000000000002");
        let lookup = serde_json::json!({"release_name": "Same Title", "release_group_mbid": "original", "release_mbid": r1});
        let page = serde_json::json!({"name": "Same Title (Deluxe Edition)", "release_group_mbid": "remake", "release_mbid": r2});
        let groups = HashMap::from([
            ("original".into(), serde_json::json!({"date": "1999"})),
            ("remake".into(), serde_json::json!({"date": "2024"})),
        ]);
        let (group, covers) = chart_covers(Kind::Album, Some("Same Title"), &lookup, &page, &groups);
        assert_eq!(group, Some("original"));
        assert!(covers[1].is_none());
        assert!(covers[2].as_deref().unwrap().contains(&format!("/{r1}/")));
        assert!(keep(&parse(Kind::Album, "r:1999").0, group.and_then(|id| groups.get(id)), false));
        assert_eq!(chart_album_group(Kind::Track, Some("Same Title"), &lookup, &page).2, Some("remake"));
    }

    #[test]
    fn four_charts_per_window() {
        let (mut uses, start) = (HashMap::new(), std::time::Instant::now());
        assert!((0..4).all(|_| allow(&mut uses, 1, start)));
        assert!((0..300).all(|_| !allow(&mut uses, 1, start)), "refused from the fifth on, without overflowing");
        assert!(allow(&mut uses, 2, start), "others aren't limited");
        assert!(allow(&mut uses, 1, start + WINDOW), "a new window");
    }

    #[test]
    fn fits_and_colors() {
        assert_eq!(fit("Short", 200.0, 16.0), "Short");
        let cut = fit("A very long album title that cannot fit", 100.0, 16.0);
        assert!(cut.ends_with('…') && cut.chars().count() < 12, "{cut}");
        assert!(fit("鷺巣詩郎鷺巣詩郎", 50.0, 16.0).chars().count() <= 4);
        let (h, s, l) = hsl([1.0, 0.0, 0.0]);
        assert_eq!((h, s, l), (0.0, 1.0, 0.5));
        assert_eq!(hsl([0.0, 0.0, 1.0]).0, 240.0);
        assert_eq!(hsl([0.5, 0.5, 0.5]).1, 0.0);
        assert_eq!(cell(9), 300);
        assert_eq!(cell(100), 154);
    }

    fn swatch(r: u8, g: u8, b: u8) -> Pixmap {
        let mut p = Pixmap::new(40, 40).unwrap();
        p.fill(Color::from_rgba8(r, g, b, 255));
        p
    }

    #[test]
    fn renders_a_rainbow_chart() {
        let tile = |name: &str, image: Option<Pixmap>| Tile { lines: vec!["Artist & <Co>".into(), name.into()], plays: 12, image: image.map(|pixels| CoverImage::new(pixels, 300)) };
        let tiles = vec![
            tile("Blue", Some(swatch(20, 40, 230))),
            tile("No cover", None),
            tile("Grey", Some(swatch(128, 128, 128))),
            tile("Red", Some(swatch(230, 30, 20))),
        ];
        let (mut c, _) = parse(Kind::Album, "2x2 rainbow pc");
        let mut sorted = tiles.iter().map(|t| Tile { lines: t.lines.clone(), plays: t.plays, image: t.image.clone() }).collect::<Vec<_>>();
        rainbow(&mut sorted);
        let order: Vec<&str> = sorted.iter().map(|t| t.lines[1].as_str()).collect();
        assert_eq!(order, ["Red", "Blue", "Grey", "No cover"]);
        c.titles = true;
        let png = render(&c, tiles).unwrap();
        let pixmap = crate::draw::decode_png(&png, 4096).unwrap();
        assert_eq!(pixmap.pixel(75, 75).unwrap().red(), 230);
        assert_eq!(pixmap.pixel(375, 75).unwrap().blue(), 230);
        assert_eq!(pixmap.pixel(75, 375).unwrap().red(), 128);
        // For a look: CHART_OUT=/path/to.png cargo test chart
        if let Ok(path) = std::env::var("CHART_OUT") {
            std::fs::write(path, &png).unwrap();
        }
    }

    #[test]
    fn square_cover_stays_centered_and_is_scaled_once() {
        use resvg::tiny_skia::{Paint, Rect};
        let mut image = Pixmap::new(600, 400).unwrap();
        image.fill(Color::from_rgba8(200, 20, 10, 255));
        let paint = Paint { shader: resvg::tiny_skia::Shader::SolidColor(Color::from_rgba8(15, 20, 210, 255)), ..Paint::default() };
        image.fill_rect(Rect::from_xywh(150.0, 0.0, 300.0, 400.0).unwrap(), &paint, Transform::identity(), None);
        let cover = CoverImage::new(image, 160);
        assert_eq!((cover.pixels.width(), cover.pixels.height()), (160, 160));
        assert_eq!(cover.pixels.pixel(5, 80).unwrap().red(), 200);
        assert_eq!(cover.pixels.pixel(80, 80).unwrap().blue(), 210);
        assert_eq!(cover.pixels.pixel(155, 80).unwrap().red(), 200);
    }

    #[test]
    fn large_chart_keeps_cover_and_label_alignment() -> Result<()> {
        let (chart, _) = parse(Kind::Album, "10x10 pc");
        let px = cell(100);
        let covers = [35, 95].map(|red| {
            let mut pixels = Pixmap::new(px, px).unwrap();
            pixels.fill(Color::from_rgba8(red, 30, 180, 255));
            CoverImage::new(pixels, px)
        });
        let tiles = (0..100).map(|i| Tile {
            lines: vec!["Artist".into(), "Album".into()],
            plays: i as u32,
            image: Some(covers[(i / 10) % 2].clone()),
        }).collect();
        let png = render(&chart, tiles)?;
        assert!(png.len() < 9 << 20);
        let pixels = crate::draw::decode_png(&png, 4096)?;
        for row in 0..10 {
            let y = row * px;
            assert_eq!(pixels.pixel(px / 2, y + px / 2).unwrap().red(), [35, 95][row as usize % 2]);
            assert!((y + px - 40..y + px).any(|y| {
                (px / 4..px * 3 / 4).any(|x| pixels.pixel(x, y).unwrap().red() > 225)
            }), "missing label on row {row}");
        }
        Ok(())
    }

    /// Real APIs and covers: `cargo test -- --ignored live_chart --nocapture` (the lookup also needs `LB_TOKEN`).
    /// `CHART_OUT=/dir` writes the 3x3 and 10x10 PNGs there.
    #[tokio::test]
    #[ignore]
    async fn live_chart() {
        crate::draw::fonts();
        let lb = crate::lb::Lb::new(std::env::var("LB_TOKEN").unwrap_or_default());
        let roads = "ab6cc25d-f8a9-428b-805d-13bd84a76731";
        let release = lb.recording_releases(&[roads]).await.unwrap().remove(roads).unwrap();
        assert_eq!((release["year"].as_i64(), release["release_group_mbid"].as_str()), (Some(1994), Some("48140466-cff6-3222-bd55-63c27e43190d")));
        let group = lb.release_groups(&["48140466-cff6-3222-bd55-63c27e43190d"]).await.unwrap().remove("48140466-cff6-3222-bd55-63c27e43190d").unwrap();
        assert!(keep(&parse(Kind::Album, "r:1994 ns").0, Some(&group), false));
        if std::env::var("LB_TOKEN").is_ok_and(|t| !t.is_empty()) {
            let found = lb.lookup_many(&[("Portishead", "Roads", Some("Dummy")), ("Nobody Real", "", None), ("Portishead", "Glory Box", None)]).await.unwrap();
            assert!(found[0]["recording_mbid"].is_string() && found[1].is_null() && found[2]["recording_mbid"].is_string(), "{found:?}");
            // A compilation: the track's page shows the original album, so the cover comes from the matched release.
            let hits = lb.lookup_many(&[("Queen", "Bohemian Rhapsody", Some("Greatest Hits"))]).await.unwrap().remove(0);
            let rec = hits["recording_mbid"].as_str().unwrap();
            let page = lb.recording_releases(&[rec]).await.unwrap().remove(rec).unwrap();
            assert!(!same_album(&hits, &page), "{page}");
            let justice = lb.lookup_many(&[("Metallica", "One", Some("...And Justice for All"))]).await.unwrap().remove(0);
            let rec = justice["recording_mbid"].as_str().unwrap();
            assert!(same_album(&justice, &lb.recording_releases(&[rec]).await.unwrap()[rec]), "{justice}");
            assert_eq!(cover_url(&hits).unwrap(), format!("https://coverartarchive.org/release/{}/front-1200", hits["release_mbid"].as_str().unwrap()));
        }
        let albums = lb.featured_albums("rob", Some("all_time")).await.unwrap();
        for (side, name) in [(3u32, "3x3"), (10, "10x10")] {
            let px = cell(side * side);
            let covers: Vec<String> = albums.iter().cycle().take((side * side) as usize).map(|a| thumb(&a.cover, px)).collect();
            let started = std::time::Instant::now();
            let cache = CoverCache::default();
            let images: Vec<_> = stream::iter(covers).map(|url| async {
                match cache.get(&lb, url, px).await {
                    CoverResult::Image(image) => Some(image),
                    _ => None,
                }
            }).buffered(16).collect().await;
            let fetched = started.elapsed();
            let decoded = images.iter().filter(|image| image.is_some()).count();
            assert!(decoded > 0, "no cover downloaded and decoded");
            let tiles = albums.iter().cycle().zip(images).map(|(a, image)| Tile { lines: a.label.split(" - ").map(str::to_owned).collect(), plays: 42, image }).collect();
            let (c, _) = parse(Kind::Album, &format!("{name} pc rainbow"));
            let started = std::time::Instant::now();
            let png = render(&c, tiles).unwrap();
            println!("{name}: {decoded}/{} covers fetched in {fetched:?}, drawn in {:?}, {} KB", side * side, started.elapsed(), png.len() / 1024);
            assert!(png.len() < 9 << 20, "{name} is {} bytes; Discord takes 10 MB", png.len());
            if let Ok(dir) = std::env::var("CHART_OUT") {
                std::fs::write(format!("{dir}/live-{name}.png"), &png).unwrap();
            }
        }
    }
}
