//! Commands computed from the stored history (fmbot's time-based and summary commands). Math lives in `stats`.

use std::collections::HashMap;

use anyhow::Result;
use twilight_model::channel::message::Embed;
use twilight_util::builder::embed::{EmbedBuilder, EmbedFooterBuilder};

use twilight_model::{
    channel::message::{
        Component,
        component::{ActionRow, Button, ButtonStyle},
    },
    http::attachment::Attachment,
};
use twilight_util::builder::embed::ImageSource;

use crate::{
    bot::{Art, Bot, COLOR, Ctx, Hc, Out, cache_get, cache_put, escape, reply},
    db::{IdentityMatch, Kind, User},
    history::Entry,
    stats::{self, DAY},
    tz::Tz,
};

fn unique_tag_names<'a>(days: &[Option<&'a str>]) -> Vec<&'a str> {
    let mut names = Vec::new();
    for &name in days.iter().flatten() {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// A user's history with each track's artist, so any kind can be counted, and the time zone their days are in.
pub(crate) struct Hist {
    pub entries: Vec<Entry>,
    pub listens: i32,
    /// The artist of each track.
    pub artist: HashMap<i32, i32>,
    /// Counting keys may merge unambiguous legacy names; the entries retain their exact metadata IDs.
    pub artist_keys: HashMap<i32, i32>,
    pub recording_keys: HashMap<i32, i32>,
    pub tz: Tz,
}

impl Hist {
    pub(crate) fn key(&self, kind: Kind) -> impl Fn(&Entry) -> Option<i32> + '_ {
        move |e| match kind {
            Kind::Artist => self.artist_identity(e).map(|id| self.artist_keys.get(&id).copied().unwrap_or(id)),
            Kind::Album => (e.album != 0).then_some(e.album),
            Kind::Track => Some(self.recording_keys.get(&e.recording_key()).copied().unwrap_or(e.recording_key())),
        }
    }

    pub(crate) fn artist_identity(&self, entry: &Entry) -> Option<i32> {
        if entry.artist != 0 { Some(entry.artist) } else { self.artist.get(&entry.track).copied() }
    }

    /// Today's local day number.
    pub(crate) fn today(&self) -> i64 {
        self.tz.day(now())
    }

    /// The listens of local day `day`.
    pub(crate) fn day(&self, day: i64) -> &[Entry] {
        stats::range(&self.entries, self.tz.start(day), self.tz.start(day + 1))
    }

    /// Footer line for commands that count by day or hour.
    pub(crate) fn tz_note(&self) -> String {
        if self.tz.is_set() { format!("Days are {}", self.tz.name()) } else { "Days are UTC · set your time zone with /timezone".to_owned() }
    }
}

/// Words a command can take in any order: a period, a kind, a number.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Opts {
    pub period: Option<(Option<i64>, String)>,
    pub kind: Option<Kind>,
    pub number: Option<i64>,
}

pub(crate) fn opts(arg: &str) -> Opts {
    let mut o = Opts::default();
    for w in arg.split_whitespace() {
        let kind = match w.to_lowercase().as_str() {
            "artist" | "artists" => Some(Kind::Artist),
            "album" | "albums" => Some(Kind::Album),
            "track" | "tracks" => Some(Kind::Track),
            _ => None,
        };
        if o.kind.is_none() && kind.is_some() {
            o.kind = kind;
        } else if let Some(p) = o.period.is_none().then(|| stats::period(w)).flatten() {
            o.period = Some(p);
        } else if let Some(n) = o.number.is_none().then(|| w.replace([',', '.'], "").parse().ok()).flatten() {
            o.number = Some(n);
        }
    }
    o
}

/// The Discord id in a `<@id>` or `<@!id>` mention at the start of `arg`, and what follows it.
pub(crate) fn mention(arg: &str) -> Option<(i64, &str)> {
    let inner = arg.strip_prefix("<@")?;
    let (id, rest) = inner.split_once('>')?;
    Some((id.trim_start_matches('!').parse().ok()?, rest.trim()))
}

/// The overview covers this many days, `PER_PAGE` days with listens per page.
const OVERVIEW_DAYS: i64 = 28;
const PER_PAGE: usize = 4;

/// ⏮ ◀ ▶ ⏭. The id carries who may press, the day the overview was made (so pages don't shift at midnight)
/// and the target page; the last part keeps ids unique when two buttons go to the same page.
fn page_buttons(owner: i64, today: i64, page: usize, pages: usize) -> Component {
    let targets = [0, page.saturating_sub(1), (page + 1).min(pages - 1), pages - 1];
    let components = ["⏮", "◀", "▶", "⏭"]
        .into_iter()
        .zip(targets)
        .enumerate()
        .map(|(slot, (label, target))| {
            Component::Button(Button {
                custom_id: Some(format!("ov:{owner}:{today}:{target}:{slot}")),
                disabled: target == page,
                emoji: None,
                id: None,
                label: Some(label.to_owned()),
                sku_id: None,
                style: ButtonStyle::Secondary,
                url: None,
            })
        })
        .collect();
    Component::ActionRow(ActionRow { components, id: None })
}

/// (owner, day, page) from an overview button id.
pub(crate) fn overview_button(id: &str) -> Option<(i64, i64, usize)> {
    let mut parts = id.strip_prefix("ov:")?.split(':');
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

const ROSTER_PENDING: &str = "This server's member list is being refreshed. Try again shortly.";

pub(crate) fn roster_pending() -> Embed {
    reply(ROSTER_PENDING)
}

pub(crate) fn identity_unresolved() -> Embed {
    reply("This artist or recording cannot yet be matched to the stored history. Its counts cannot be verified yet. Try again after updating your history.")
}

pub(crate) fn member_missing() -> Embed {
    reply("They haven't connected a ListenBrainz account in this server.")
}

pub(crate) fn account_changed() -> Embed {
    reply("The linked ListenBrainz account changed. Run the command again.")
}

pub(crate) fn with_note(mut embed: Embed, note: Option<&str>) -> Embed {
    if let Some(n) = note {
        let footer = embed.footer.take().map_or(n.to_owned(), |f| format!("{}\n{n}", f.text));
        embed.footer = Some(EmbedFooterBuilder::new(footer).build());
    }
    embed
}

pub(crate) fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs() as i64
}

pub(crate) fn date(ts: i64) -> String {
    format!("<t:{ts}:D>")
}

pub(crate) fn ago(ts: i64) -> String {
    format!("<t:{ts}:R>")
}

pub(crate) fn days(secs: i64) -> String {
    match secs / DAY {
        0 => "less than a day".to_owned(),
        1 => "1 day".to_owned(),
        n => format!("{n} days"),
    }
}

/// "Mon 25 Nov 2026" for a day number; field names don't render Discord timestamps.
pub(crate) fn day_label(day: i64) -> String {
    const WEEK: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let (y, m, d) = stats::civil(day);
    format!("{} {d} {} {y}", WEEK[day.rem_euclid(7) as usize], MONTHS[m as usize - 1])
}

fn ordinal(n: i64) -> String {
    let suffix = match (n % 10, n % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

pub(crate) fn kind_word(kind: Kind) -> &'static str {
    match kind {
        Kind::Artist => "artists",
        Kind::Album => "albums",
        Kind::Track => "tracks",
    }
}

/// `1\.` so Discord doesn't turn the lines into a Markdown list.
pub(crate) fn numbered(lines: impl IntoIterator<Item = String>) -> String {
    let lines: Vec<String> = lines.into_iter().enumerate().map(|(i, l)| format!("{}\\. {l}", i + 1)).collect();
    if lines.is_empty() { "Nothing yet.".to_owned() } else { lines.join("\n") }
}

/// From the period words: (start, label); `default_days` when none was given, `None` = all time.
pub(crate) fn since(o: &Opts, default_days: Option<i64>, default_label: &str) -> (i64, String) {
    let (d, label) = o.period.clone().unwrap_or((default_days, default_label.to_owned()));
    (d.map_or(i64::MIN, |d| now() - d * DAY), label)
}

impl Bot {
    pub(crate) async fn hist(&self, ctx: &Ctx, user: &User, cmd: Hc, kind: Kind, arg: &str) -> Result<Out> {
        let note = (!user.indexed).then_some("Your history is still downloading, so counts may be incomplete.");
        // The server iceberg reads the members' counters, not this user's history.
        if cmd == Hc::ServerIceberg {
            return match ctx.guild {
                Some(g) => self.server_iceberg(g, note).await,
                None => Ok(reply("The server iceberg only works in servers.").into()),
            };
        }
        if cmd == Hc::Taste {
            let Some(guild) = ctx.guild else { return Ok(reply("Taste only works in servers.").into()) };
            if self.roster_ticket(guild).is_none() {
                return Ok(roster_pending().into());
            }
            let Some((id, rest)) = mention(arg) else { return Ok(reply("Mention someone to compare with: `,taste @user`").into()) };
            let Some(other) = self.db().user_by_discord(id).await? else { return Ok(member_missing().into()) };
            if other.id == user.id {
                return Ok(reply("That's you. Mention someone else.").into());
            }
            if let Err(e) = self.ingest.refresh_for_command(user).await {
                tracing::warn!(error = ?e, "update during history command failed");
            }
            let (from, label) = since(&opts(rest), None, "all time");
            let theirs = match self.load_member(guild, &other, from).await? {
                Ok(history) => history,
                Err(response) => return Ok(response.into()),
            };
            let Some(mine) = self.load_window(user, from, true).await? else { return Ok(account_changed().into()) };
            return Ok(with_note(self.taste(&mine, &theirs, &other, from, &label).await?, note).into());
        }
        if cmd == Hc::Affinity {
            let Some(guild) = ctx.guild else { return Ok(reply("Affinity only works in servers.").into()) };
            if self.roster_ticket(guild).is_none() {
                return Ok(roster_pending().into());
            }
        }
        if let Err(e) = self.ingest.refresh_for_command(user).await {
            tracing::warn!(error = ?e, "update during history command failed");
        }
        if cmd == Hc::Overview {
            let tz = Tz::new(user.tz.as_deref());
            return self.load_overview(ctx, user, tz.day(now()), 0, note).await;
        }
        let o = opts(arg);
        if cmd == Hc::Milestone {
            let Some((total, n, entry)) = self.db().milestone(user, o.number).await? else {
                return Ok(account_changed().into());
            };
            if total == 0 {
                return Ok(reply("No listens yet.").into());
            }
            let Some(entry) = entry else {
                return Ok(reply(format!("You have {total} stored listens; pick a number from 1 to {total}.")).into());
            };
            let names = self.names_of(Kind::Track, [entry.track]).await?;
            let out = embed(format!("Your {} listen", ordinal(n)), format!("**{}**\n{} ({})", names[&entry.track], date(entry.ts), ago(entry.ts)));
            return Ok(with_note(out.build(), note).into());
        }
        let (from, need_artists) = match cmd {
            Hc::Pace | Hc::Hidden | Hc::Unlinked => (i64::MIN, false),
            Hc::Receipt => (since(&o, Some(30), "month").0, false),
            Hc::Decades | Hc::Clock => (since(&o, None, "all time").0, false),
            Hc::Iceberg | Hc::Obscurity => (since(&o, None, "all time").0, true),
            Hc::Growth => {
                let tz = Tz::new(user.tz.as_deref());
                let this = stats::civil(tz.day(now())).0;
                let (year, artist) = crate::fun::year_and_artist(arg, this);
                (year.map_or(i64::MIN, |y| tz.start(stats::days_from_civil(y, 1, 1))), !artist.is_empty())
            }
            _ => (i64::MIN, true),
        };
        let Some(h) = self.load_window(user, from, need_artists).await? else { return Ok(account_changed().into()) };
        let out = match cmd {
            Hc::Overview | Hc::Taste | Hc::Milestone | Hc::ServerIceberg => unreachable!("handled above"),
            Hc::Streak => self.streak(&h).await?,
            Hc::Streaks => {
                let kind = o.kind.unwrap_or(Kind::Artist);
                let rows = stats::streaks(&h.entries, h.key(kind), 3);
                let names = self.names_of(kind, rows.iter().take(10).map(|r| r.0)).await?;
                let lines = rows.iter().take(10).map(|(k, n, t)| format!("**{}**: {n} plays in a row, {}", names[k], date(*t)));
                embed(format!("Longest {} streaks", kind_word(kind)), numbered(lines))
            }
            Hc::Gaps => {
                let kind = o.kind.unwrap_or(Kind::Artist);
                let rows = stats::gaps(&h.entries, h.key(kind));
                let names = self.names_of(kind, rows.iter().take(10).map(|r| r.0)).await?;
                let lines = rows.iter().take(10).map(|(k, g, t)| format!("**{}**: back after {}, {}", names[k], days(*g), date(*t)));
                embed(format!("{} you came back to", capitalized(kind_word(kind))), numbered(lines))
            }
            Hc::Discoveries => {
                let kind = o.kind.unwrap_or(Kind::Artist);
                let (from, label) = since(&o, Some(30), "month");
                let first = stats::first_plays(&h.entries, h.key(kind));
                let new: Vec<(i32, u32)> =
                    stats::top(stats::range(&h.entries, from, i64::MAX), h.key(kind)).into_iter().filter(|(k, _)| first[k] >= from).collect();
                let names = self.names_of(kind, new.iter().take(15).map(|r| r.0)).await?;
                let lines = new.iter().take(15).map(|(k, n)| format!("**{}**: {n} plays, first on {}", names[k], date(first[k])));
                embed(format!("New {} ({label}): {}", kind_word(kind), new.len()), numbered(lines))
            }
            Hc::DiscoveryDate | Hc::LastListened => match self.find_in(user, kind, arg).await? {
                Ok((name, id)) => {
                    let name = escape(&name);
                    let ts: Vec<i64> = h.entries.iter().filter(|e| h.key(kind)(e) == Some(id)).map(|e| e.ts).collect();
                    let (count, first, last) = (ts.len(), ts.first().copied(), ts.last().copied());
                    let text = match (cmd, first, last) {
                        (Hc::DiscoveryDate, Some(t), _) => format!("You first listened to **{name}** on {} ({}).", date(t), ago(t)),
                        (_, _, Some(t)) => format!("You last listened to **{name}** on {} ({}).", date(t), ago(t)),
                        _ => format!("You haven't listened to **{name}**."),
                    };
                    embed(String::new(), format!("{text}\n{count} plays in total."))
                }
                Err(e) => return Ok(e.into()),
            },
            Hc::Pace => {
                let total = h.entries.len() as i64;
                let goal = o.number.filter(|&g| g > 0).unwrap_or_else(|| stats::next_goal(total, false));
                pace_embed("Your pace", &o, total, goal, &h.entries, |_| true)
            }
            Hc::ArtistPace => {
                // A full artist name wins over the optional leading goal: "50 Cent".
                let full = if arg.trim().is_empty() { None } else { self.db().find(Kind::Artist, arg.trim(), None).await? };
                let (goal, artist) = if full.is_some() { (None, arg.trim()) } else { goal_and_name(arg) };
                match self.find_in(user, Kind::Artist, artist).await? {
                    Ok((name, id)) => {
                        let key = h.key(Kind::Artist);
                        let total = h.entries.iter().filter(|e| key(e) == Some(id)).count() as i64;
                        let goal = goal.filter(|&g| g > 0).unwrap_or_else(|| stats::next_goal(total, true));
                        pace_embed(&format!("Your pace for {name}"), &Opts::default(), total, goal, &h.entries, |e| key(e) == Some(id))
                    }
                    Err(e) => return Ok(e.into()),
                }
            }
            Hc::Year => {
                let this = stats::civil(h.today()).0;
                let year = o.number.filter(|y| (1970..=this).contains(y)).unwrap_or(this);
                let start = |y: i64| h.tz.start(stats::days_from_civil(y, 1, 1));
                let (from, to) = (start(year), start(year + 1));
                let before = stats::range(&h.entries, start(year - 1), from).len();
                let e = self.summary(&h, from, to, format!("{year} in music")).await?;
                let plays = stats::range(&h.entries, from, to).len();
                let mut footer = h.tz_note();
                if before > 0 {
                    footer = format!("{:+.0}% plays compared to {}\n{footer}", pct_delta(plays, before), year - 1);
                }
                e.footer(EmbedFooterBuilder::new(footer))
            }
            Hc::Recap => {
                let (from, label) = since(&o, Some(30), "month");
                let e = self.summary(&h, from, i64::MAX, format!("Your {label}")).await?;
                let mut footer = h.tz_note();
                // Alistral's reports compare each period with the one just before it, of the same length; all time has none.
                if let Some(days) = o.period.as_ref().map_or(Some(30), |p| p.0) {
                    let plays = stats::range(&h.entries, from, i64::MAX).len();
                    let before = stats::range(&h.entries, from - days * DAY, from).len();
                    if before > 0 {
                        footer = format!("{:+.0}% plays compared to the {label} before\n{footer}", pct_delta(plays, before));
                    }
                }
                e.footer(EmbedFooterBuilder::new(footer))
            }
            Hc::Affinity => match ctx.guild {
                Some(g) => self.affinity(user, &h, g).await?,
                None => unreachable!("checked above"),
            },
            Hc::Iceberg => {
                let (from, label) = since(&o, None, "all time");
                return self.iceberg(ctx, &h, from, &label, note).await;
            }
            Hc::Receipt => {
                let (from, label) = since(&o, Some(30), "month");
                self.receipt(&h, user, from, &label).await?
            }
            Hc::Overdue => self.overdue(&h, &o).await?,
            Hc::Comebacks => self.comebacks(&h, &o).await?,
            Hc::OnThisDay => self.on_this_day(&h).await?,
            Hc::Movers => self.movers(&h, &o).await?,
            Hc::Growth => return self.growth(ctx, user, &h, arg, note).await,
            Hc::Obsessions => self.obsessions(&h).await?,
            Hc::Hidden => self.hidden(&h, &o).await?,
            Hc::Obscurity => self.obscurity(ctx, user, &h, &o).await?,
            Hc::Decades => return self.decades(ctx, &h, &o, note).await,
            Hc::ListeningTime => self.listening_time(&h, &o).await?,
            Hc::Clock => return self.clock(ctx, &h, &o, note).await,
            Hc::Unlinked => self.unlinked(&h).await?,
        };
        Ok(with_note(out.build(), note).into())
    }

    /// A page turn on an overview: the same days as when it was sent, without fetching new listens.
    pub(crate) async fn overview_turn(&self, ctx: &Ctx, today: i64, page: usize) -> Result<Out> {
        let Some(user) = self.registered(ctx).await? else { return Ok(reply("Your account is gone.").into()) };
        self.load_overview(ctx, &user, today, page, None).await
    }

    async fn load_overview(&self, ctx: &Ctx, user: &User, today: i64, page: usize, note: Option<&str>) -> Result<Out> {
        let from = Tz::new(user.tz.as_deref()).start(today - OVERVIEW_DAYS + 1);
        let Some(h) = self.load_since(user, from).await? else { return Ok(account_changed().into()) };
        self.overview(ctx, &h, today, page, note).await
    }

    /// Genres of an artist from MusicBrainz tags: the card cache first, else one search, cached for a day under its own key.
    /// `None` when MusicBrainz is busy or has no tags; a busy answer isn't cached.
    async fn artist_tags(&self, artist: &str) -> Option<String> {
        let name = artist.to_lowercase();
        let (card, own) = ((Kind::Artist, name.clone(), String::new()), (Kind::Artist, name, "tags".to_owned()));
        if let Some(art) = [&card, &own].into_iter().find_map(|k| cache_get(&self.art_cache.lock().unwrap(), k)) {
            return art.tags;
        }
        // The stored id reads the right artist's record; a name search can pick a namesake.
        let found = match self.stored_artist_mbid(artist).await {
            Some(mbid) => self.ingest.lb.mb_artist(&mbid).await.map(Some),
            None => self.ingest.lb.mb_search("artist", &format!("artist:{}", crate::lb::phrase(artist))).await,
        };
        let found = found.inspect_err(|e| tracing::debug!(error = ?e, "genre lookup skipped")).ok()?;
        let tags = found.as_ref().and_then(crate::lb::tags);
        let art = Art { tags: tags.clone(), ..Art::default() };
        cache_put(&mut self.art_cache.lock().unwrap(), own, art, std::time::Instant::now());
        tags
    }

    #[cfg(test)]
    pub(crate) async fn load(&self, user: &User) -> Result<Option<Hist>> {
        self.load_window(user, i64::MIN, true).await
    }

    pub(crate) async fn load_since(&self, user: &User, from: i64) -> Result<Option<Hist>> {
        self.load_window(user, from, true).await
    }

    pub(crate) async fn load_window(&self, user: &User, from: i64, need_artists: bool) -> Result<Option<Hist>> {
        let Some((entries, listens)) = self.db().history_since(user, None, from).await? else { return Ok(None) };
        Ok(Some(self.history_stats(user, entries, listens, need_artists).await?))
    }

    pub(crate) async fn load_member(&self, guild: i64, user: &User, from: i64) -> Result<Result<Hist, Embed>> {
        let Some(entries) = self.roster_read(Some(guild), self.db().history_since(user, Some(guild), from)).await? else {
            return Ok(Err(roster_pending()));
        };
        let Some((entries, listens)) = entries else { return Ok(Err(member_missing())) };
        Ok(Ok(self.history_stats(user, entries, listens, true).await?))
    }

    async fn history_stats(&self, user: &User, entries: Vec<Entry>, listens: i32, need_artists: bool) -> Result<Hist> {
        let recordings: Vec<_> = entries.iter().filter_map(|e| (e.recording != 0).then_some(e.recording)).collect::<std::collections::HashSet<_>>().into_iter().collect();
        let (artist, artist_keys, recording_keys) = if need_artists {
            let mut tracks: Vec<i32> = entries.iter().map(|e| e.track).collect();
            tracks.sort_unstable();
            tracks.dedup();
            let artists: Vec<_> = entries.iter().filter_map(|e| (e.artist != 0).then_some(e.artist)).collect::<std::collections::HashSet<_>>().into_iter().collect();
            tokio::try_join!(
                self.db().track_artists(&tracks),
                self.db().history_identities(Kind::Artist, &artists),
                self.db().history_identities(Kind::Track, &recordings),
            )?
        } else {
            (HashMap::new(), HashMap::new(), self.db().history_identities(Kind::Track, &recordings).await?)
        };
        Ok(Hist { artist, artist_keys, recording_keys, entries, listens, tz: Tz::new(user.tz.as_deref()) })
    }

    /// Escaped display names; an id without one shows as "?".
    pub(crate) async fn names_of(&self, kind: Kind, ids: impl IntoIterator<Item = i32>) -> Result<HashMap<i32, String>> {
        let ids: Vec<i32> = ids.into_iter().collect();
        let mut names: HashMap<i32, String> = self.db().names(kind, &ids).await?.into_iter().map(|(k, v)| (k, escape(&v))).collect();
        for id in ids {
            names.entry(id).or_insert_with(|| "?".into());
        }
        Ok(names)
    }

    /// The id of the typed or playing artist/album/track, with its name, unescaped (it also goes into titles,
    /// where Discord shows backslashes as they are). `Err` is a reply for the user.
    pub(crate) async fn find_in(&self, user: &User, kind: Kind, query: &str) -> Result<Result<(String, i32), Embed>> {
        let query = (!query.trim().is_empty()).then(|| query.trim().to_owned());
        let (artist, name, (_, mapping)) = match self.subject(user, kind, query).await? {
            Ok(s) => s,
            Err(e) => return Ok(Err(e)),
        };
        Ok(match self.db().find_mapped(kind, &artist, name.as_deref(), &mapping).await? {
            IdentityMatch::Found(id, title) => Ok((title, id)),
            IdentityMatch::Unresolved => Err(identity_unresolved()),
            IdentityMatch::Missing => Err(reply(format!("You haven't listened to **{}**.", escape(&name.unwrap_or(artist))))),
        })
    }

    /// fmbot's overview: days with listens from the last four weeks, four per page, newest first.
    async fn overview(&self, ctx: &Ctx, h: &Hist, today: i64, page: usize, note: Option<&str>) -> Result<Out> {
        let days: Vec<i64> = (today - OVERVIEW_DAYS + 1..=today).rev().filter(|d| !h.day(*d).is_empty()).collect();
        if days.is_empty() {
            return Ok(reply("No listens in the last four weeks.").into());
        }
        let pages = days.len().div_ceil(PER_PAGE);
        let page = page.min(pages - 1);
        let shown = &days[page * PER_PAGE..((page + 1) * PER_PAGE).min(days.len())];
        let kinds = [Kind::Artist, Kind::Album, Kind::Track];
        let rows: Vec<_> = shown.iter().map(|&day| {
            let slice = h.day(day);
            (day, slice.len(), kinds.map(|kind| stats::top(slice, h.key(kind)).first().copied()))
        }).collect();
        let ids = |slot: usize| rows.iter().filter_map(move |(_, _, top)| top[slot].map(|r| r.0)).collect::<Vec<_>>();
        let (artists, albums, tracks) = (ids(0), ids(1), ids(2));
        let (artists, albums, tracks) = tokio::try_join!(
            self.db().names(Kind::Artist, &artists),
            self.db().names(Kind::Album, &albums),
            self.db().names(Kind::Track, &tracks),
        )?;
        let names = [&artists, &albums, &tracks];
        let artists_by_day: Vec<_> = rows.iter().map(|(_, _, top)| {
            let (slot, (id, _)) = top.iter().copied().enumerate().find_map(|(slot, row)| Some((slot, row?)))?;
            names[slot].get(&id).map(String::as_str)
        }).collect();
        let artists = unique_tag_names(&artists_by_day);
        let tags: HashMap<_, _> = futures_util::future::join_all(artists.into_iter().map(|name| async move {
            (name, tokio::time::timeout(std::time::Duration::from_millis(1200), self.artist_tags(name)).await.ok().flatten())
        })).await.into_iter().collect();
        let mut sections = Vec::new();
        for ((day, count, top), artist) in rows.into_iter().zip(artists_by_day) {
            let mut lines = vec![format!("**{}** · {count} plays", day_label(day))];
            if let Some(tags) = artist.and_then(|name| tags.get(name)).and_then(Option::as_deref) {
                lines.push(format!("*{}*", escape(tags)));
            }
            for (slot, (id, plays)) in top.into_iter().enumerate().filter_map(|(slot, row)| Some((slot, row?))) {
                let name = names[slot].get(&id).map_or("?", String::as_str);
                lines.push(format!("{} · *{plays} plays*", escape(name)));
            }
            sections.push(lines.join("\n"));
        }
        let slice = stats::range(&h.entries, h.tz.start(shown[shown.len() - 1]), h.tz.start(shown[0] + 1));
        let plays: usize = shown.iter().map(|d| h.day(*d).len()).sum();
        let tracks = stats::top(slice, h.key(Kind::Track)).len();
        let footer = format!(
            "{}/{pages} · {tracks} different tracks · {plays} plays · {:.1} avg\n{}",
            page + 1,
            plays as f64 / shown.len() as f64,
            h.tz_note()
        );
        let embed = EmbedBuilder::new()
            .color(COLOR)
            .title(format!("Daily overview for {}", ctx.name).chars().take(256).collect::<String>())
            .description(sections.join("\n\n").chars().take(4096).collect::<String>())
            .footer(EmbedFooterBuilder::new(footer))
            .build();
        let components = if pages > 1 { vec![page_buttons(ctx.discord_id, today, page, pages)] } else { Vec::new() };
        Ok(Out { embed: with_note(embed, note), components, files: Vec::new() })
    }

    async fn streak(&self, h: &Hist) -> Result<EmbedBuilder> {
        let mut lines = Vec::new();
        let mut started = None;
        for kind in [Kind::Artist, Kind::Album, Kind::Track] {
            if let Some((id, n, t)) = stats::streak(&h.entries, h.key(kind)).filter(|s| s.1 >= 2) {
                let name = &self.names_of(kind, [id]).await?[&id];
                lines.push(format!("{}: **{name}**, {n} plays in a row", capitalized(&kind_word(kind)[..kind_word(kind).len() - 1])));
                started = started.min(Some(t)).or(Some(t));
            }
        }
        Ok(match started {
            Some(t) => embed("Current streak".into(), format!("{}\nStarted {}", lines.join("\n"), ago(t))),
            None => embed("Current streak".into(), "No streak: your last two listens are by different artists.".into()),
        })
    }

    /// Plays, new artists, the busiest day and the top 5 of each kind in [from, to).
    async fn summary(&self, h: &Hist, from: i64, to: i64, title: String) -> Result<EmbedBuilder> {
        let slice = stats::range(&h.entries, from, to);
        if slice.is_empty() {
            return Ok(embed(title, "No listens in this period.".into()));
        }
        let first = stats::first_plays(&h.entries, h.key(Kind::Artist));
        let [artists, albums, tracks] = [Kind::Artist, Kind::Album, Kind::Track].map(|k| stats::top(slice, h.key(k)));
        let new = artists.iter().filter(|(k, _)| first[k] >= slice[0].ts).count();
        let busiest = stats::top(slice, |e| Some(h.tz.day(e.ts) as i32))[0];
        let mut desc = format!(
            "**{}** plays · **{}** artists ({new} new) · **{}** albums · **{}** tracks\nBusiest day: {} with {} plays",
            slice.len(),
            artists.len(),
            albums.len(),
            tracks.len(),
            day_label(i64::from(busiest.0)),
            busiest.1,
        );
        for (kind, all) in [(Kind::Artist, &artists), (Kind::Album, &albums), (Kind::Track, &tracks)] {
            let top = &all[..all.len().min(5)];
            let names = self.names_of(kind, top.iter().map(|t| t.0)).await?;
            desc.push_str(&format!("\n\n**Top {}**\n{}", kind_word(kind), numbered(top.iter().map(|(k, n)| format!("{} ({n})", names[k])))));
        }
        Ok(embed(title, desc))
    }

    /// Only with members of this server: a mention is just an id, and hidden (`/privacy`) users appear only in their own servers.
    async fn taste(&self, mine: &Hist, theirs: &Hist, other: &User, from: i64, label: &str) -> Result<Embed> {
        let count = |h: &Hist| -> (HashMap<i32, i64>, i64) {
            let slice = stats::range(&h.entries, from, i64::MAX);
            (stats::top(slice, h.key(Kind::Artist)).into_iter().map(|(k, n)| (k, i64::from(n))).collect(), slice.len() as i64)
        };
        let ((a, at), (b, bt)) = (count(mine), count(theirs));
        let score = stats::affinity(&a, at, &b, bt) * 100.0;
        let mut shared: Vec<(i32, i64, i64)> = a.iter().filter_map(|(k, pa)| b.get(k).map(|pb| (*k, *pa, *pb))).collect();
        shared.sort_unstable_by_key(|(k, pa, pb)| (std::cmp::Reverse((*pa * bt).min(*pb * at)), *k));
        let names = self.names_of(Kind::Artist, shared.iter().take(15).map(|s| s.0)).await?;
        let lines = shared.iter().take(15).map(|(k, pa, pb)| format!("**{}**: {pa} · {pb}", names[k]));
        let desc = format!("**{score:.0}%** match ({} shared artists)\nYour plays · their plays\n\n{}", shared.len(), numbered(lines));
        Ok(embed(format!("Taste: you vs {} ({label})", other.lb_name), desc).build())
    }

    /// Members ranked by how much of their listening overlaps with this user's top 50 artists.
    async fn affinity(&self, user: &User, h: &Hist, guild: i64) -> Result<EmbedBuilder> {
        let mine: HashMap<i32, i64> = stats::top(&h.entries, h.key(Kind::Artist)).into_iter().take(50).map(|(k, n)| (k, i64::from(n))).collect();
        let ids: Vec<i32> = mine.keys().copied().collect();
        let mut others: HashMap<i32, (String, i64, HashMap<i32, i64>)> = HashMap::new();
        let Some(rows) = self.roster_read(Some(guild), self.db().member_artist_plays(guild, &ids)).await? else {
            return Ok(embed(String::new(), ROSTER_PENDING.into()));
        };
        for (uid, name, total, artist, plays) in rows {
            if uid != user.id {
                others.entry(uid).or_insert_with(|| (name, total, HashMap::new())).2.insert(artist, plays);
            }
        }
        let mut ranked: Vec<(f64, String)> = others
            .into_values()
            .map(|(name, total, plays)| (stats::affinity(&mine, h.entries.len() as i64, &plays, total), name))
            .collect();
        ranked.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
        let lines = ranked.iter().take(15).map(|(s, name)| format!("**{}**: {:.0}%", escape(name), s * 100.0));
        Ok(embed("Who listens like you here".into(), numbered(lines)))
    }

    async fn iceberg(&self, ctx: &Ctx, h: &Hist, from: i64, label: &str, note: Option<&str>) -> Result<Out> {
        let slice = stats::range(&h.entries, from, i64::MAX);
        let plays = stats::top(slice, |e| h.artist_identity(e)).into_iter()
            .map(|(id, count)| (id, i64::from(count))).collect();
        let (ranked, mbids) = self.ranked_artists(plays, 50).await?;
        if ranked.is_empty() {
            return Ok(reply(format!("No listens ({label}).")).into());
        }
        let artists: Vec<_> = ranked.into_iter().map(|(id, _)| id).collect();
        self.iceberg_picture(&ctx.name, label, &artists, &mbids, "Top 50 artists", note).await
    }

    /// Draw ranked artists with their already resolved MusicBrainz IDs.
    pub(crate) async fn iceberg_picture(
        &self, title: &str, label: &str, artists: &[i32], mbids: &HashMap<i32, String>, what: &str, note: Option<&str>,
    ) -> Result<Out> {
        let counts = self.popularity("artist", &mbids.values().map(String::as_str).collect::<Vec<_>>()).await?;
        let names = self.db().names(Kind::Artist, artists).await?;
        let mut tiers: Vec<Vec<String>> = vec![Vec::new(); stats::TIERS.len()];
        let mut unknown = 0;
        for a in artists {
            match mbids.get(a).and_then(|m| counts.get(m)) {
                Some(&(listeners, _)) => tiers[stats::tier(listeners)].push(names.get(a).cloned().unwrap_or_else(|| "?".into())),
                None => unknown += 1,
            }
        }
        let shown: usize = tiers.iter().map(|names| names.len().min(crate::iceberg::PER_TIER)).sum();
        let (title, label) = (title.to_owned(), label.to_owned());
        let png = tokio::task::spawn_blocking(move || crate::iceberg::render(&title, &label, &tiers)).await??;
        let mut footer = format!("{what} · {shown} shown · deeper = fewer ListenBrainz listeners");
        if unknown > 0 {
            footer.push_str(&format!(" · {unknown} not found on ListenBrainz"));
        }
        Ok(picture("iceberg.png", png, footer, note))
    }

    async fn receipt(&self, h: &Hist, user: &User, from: i64, label: &str) -> Result<EmbedBuilder> {
        let slice = stats::range(&h.entries, from, i64::MAX);
        let all = stats::top(slice, h.key(Kind::Track));
        let top = &all[..all.len().min(12)];
        let names = self.db().names(Kind::Track, &top.iter().map(|t| t.0).collect::<Vec<_>>()).await?;
        let items: Vec<(u32, &str)> = top.iter().map(|(k, n)| (*n, names.get(k).map_or("?", String::as_str))).collect();
        Ok(embed(String::new(), format_receipt(&user.lb_name, label, &items, all.len(), slice.len())))
    }
}

fn clean_receipt_cell(s: &str) -> String {
    // Backticks would close the Discord code block and newlines would inject forged rows.
    s.chars().map(|c| match c { '`' => '\'', '\r' | '\n' => ' ', c => c }).collect()
}

fn format_receipt(lb_name: &str, label: &str, items: &[(u32, &str)], tracks: usize, total: usize) -> String {
    const WIDTH: usize = 34;
    let rule = "-".repeat(WIDTH);
    let header = format!("{} · {label}", clean_receipt_cell(lb_name));
    let mut text = format!("{:^WIDTH$}\n{:^WIDTH$}\n{rule}\nQTY  ITEM\n", "LISTENBRAINZ RECEIPT", header);
    for (n, raw) in items {
        let item: String = clean_receipt_cell(raw).chars().take(WIDTH - 5).collect();
        text.push_str(&format!("{n:>3}  {item}\n"));
    }
    text.push_str(&format!("{rule}\nTOTAL PLAYS{:>w$}\nTRACKS{:>v$}\n{rule}\n{:^WIDTH$}", total, tracks, "THANK YOU FOR LISTENING", w = WIDTH - 11, v = WIDTH - 6));
    format!("```\n{text}\n```")
}

fn pct_delta(plays: usize, before: usize) -> f64 {
    let p = ((plays as f64 / before as f64 - 1.0) * 100.0).round();
    if p == 0.0 { 0.0 } else { p }
}

/// A reply that is one picture, with a footer.
pub(crate) fn picture(file: &str, png: Vec<u8>, footer: String, note: Option<&str>) -> Out {
    let mut embed = EmbedBuilder::new().color(COLOR).footer(EmbedFooterBuilder::new(footer));
    if let Ok(img) = ImageSource::attachment(file) {
        embed = embed.image(img);
    }
    Out { embed: with_note(embed.build(), note), components: Vec::new(), files: vec![Attachment::from_bytes(file.into(), png, 0)] }
}

pub(crate) fn embed(title: String, desc: String) -> EmbedBuilder {
    let mut e = EmbedBuilder::new().color(COLOR).description(desc.chars().take(4096).collect::<String>());
    if !title.is_empty() {
        e = e.title(title.chars().take(256).collect::<String>());
    }
    e
}

pub(crate) fn capitalized(s: &str) -> String {
    let mut c = s.chars();
    c.next().map_or_else(String::new, |f| f.to_uppercase().chain(c).collect())
}

/// A leading goal, only when a name follows it: `,apc 1000 Radiohead`, but `,apc 311` is the artist 311.
fn goal_and_name(arg: &str) -> (Option<i64>, &str) {
    match arg.split_once(' ').map(|(n, a)| (n.replace(',', "").parse(), a)) {
        Some((Ok(n), a)) => (Some(n), a.trim()),
        _ => (None, arg),
    }
}

/// When `matching` listens reach `goal` at the rate of the period (default: the last month; all time: since the first play).
fn pace_embed(title: &str, o: &Opts, total: i64, goal: i64, entries: &[Entry], matching: impl Fn(&Entry) -> bool) -> EmbedBuilder {
    let (from, label) = match o.period.clone() {
        Some((Some(d), l)) => (now() - d * DAY, format!("last {l}")),
        Some((None, l)) => (entries.iter().find(|e| matching(e)).map_or(now(), |e| e.ts), l),
        None => (now() - 30 * DAY, "last month".to_owned()),
    };
    let recent = stats::range(entries, from, i64::MAX).iter().filter(|e| matching(e)).count() as f64;
    let per_day = recent / ((now() - from) as f64 / DAY as f64).max(1.0);
    embed(title.to_owned(), pace_text(total, goal, per_day, &label, now()))
}

fn pace_text(total: i64, goal: i64, per_day: f64, label: &str, current: i64) -> String {
    const MAX_DISCORD_TS: f64 = 253_402_300_799.0;
    if goal <= total {
        return format!("You're already past **{goal}**: you have **{total}** plays.");
    }
    if per_day <= 0.0 {
        return format!("No plays ({label}), so there's no pace to go by. You have **{total}** plays.");
    }
    let rate = if per_day < 0.05 { "<0.1".to_owned() } else { format!("{per_day:.1}") };
    let wait_secs = (goal - total) as f64 / per_day * DAY as f64;
    if !wait_secs.is_finite() || current as f64 + wait_secs > MAX_DISCORD_TS {
        let years = wait_secs / (365.25 * DAY as f64);
        if years.is_finite() && years <= 1_000_000.0 {
            return format!("At **{rate}** plays a day ({label}), you'll reach **{goal}** plays in about **{years:.0}** years.\nYou have **{total}** now.");
        }
        return format!("At **{rate}** plays a day ({label}), reaching **{goal}** plays is thousands of years away.\nYou have **{total}** now.");
    }
    let eta = current + wait_secs.round() as i64;
    format!("At **{rate}** plays a day ({label}), you'll reach **{goal}** plays on {} ({}).\nYou have **{total}** now.", date(eta), ago(eta))
}

#[cfg(test)]
mod tests {
    #[test]
    fn overview_shares_tag_lookups_for_repeated_artists() {
        assert_eq!(super::unique_tag_names(&[Some("A"), Some("B"), Some("A"), None]), ["A", "B"]);
    }

    use super::*;

    #[test]
    fn options_and_mentions() {
        let o = opts("tracks 2,000 week Radiohead live");
        assert_eq!((o.kind, o.number), (Some(Kind::Track), Some(2000)));
        assert_eq!(o.period.map(|p| p.0), Some(Some(7)));
        assert_eq!(opts(""), Opts::default());
        assert_eq!(mention("<@!123> month"), Some((123, "month")));
        assert_eq!(mention("<@45>"), Some((45, "")));
        assert_eq!(mention("someone"), None);
        assert_eq!(numbered(["a".into(), "b".into()]), "1\\. a\n2\\. b");
        assert_eq!(capitalized("albums"), "Albums");
        assert_eq!(goal_and_name("1,000 Radiohead"), (Some(1000), "Radiohead"));
        // Page buttons: unique ids (Discord rejects duplicates), the current page's way disabled, ids read back.
        let Component::ActionRow(row) = page_buttons(7, 20_000, 0, 3) else { panic!("not a row") };
        let buttons: Vec<&Button> = row.components.iter().map(|c| match c { Component::Button(b) => b, _ => panic!() }).collect();
        let ids: std::collections::HashSet<_> = buttons.iter().map(|b| b.custom_id.clone()).collect();
        assert_eq!(ids.len(), 4);
        assert_eq!(buttons.iter().map(|b| b.disabled).collect::<Vec<_>>(), [true, true, false, false]);
        assert_eq!(overview_button(buttons[3].custom_id.as_deref().unwrap()), Some((7, 20_000, 2)));
        assert_eq!(overview_button("other:1"), None);
        assert_eq!(goal_and_name("Radiohead"), (None, "Radiohead"));
        assert_eq!(goal_and_name("311"), (None, "311"), "a lone number is an artist");
        assert_eq!(goal_and_name("The 1975"), (None, "The 1975"));
        assert_eq!(goal_and_name("0 50 Cent"), (Some(0), "50 Cent"), "slash: goal 0 is the default goal");
        assert_eq!(goal_and_name("500 "), (Some(500), ""), "slash: no artist is what's playing");
    }

    #[test]
    fn pace_and_receipt_edge_cases() {
        let now_ts = 1_750_000_000;
        assert!(pace_text(100, 100, 1.0, "last month", now_ts).contains("already past"));
        assert!(pace_text(100, 200, 0.0, "last month", now_ts).contains("no pace to go by"));
        assert!(pace_text(10, 100, 0.01, "last month", now_ts).contains("**<0.1** plays a day"));
        assert!(pace_text(10, i64::MAX, 0.01, "last month", now_ts).contains("thousands of years away"));
        assert_eq!(format!("{:+.0}%", pct_delta(999, 1000)), "+0%");

        let rendered = format_receipt("user`\ninjected", "month", &[(3, "Song`\r\nfake line")], 1, 3);
        // Only the opening and closing fence may hold triple backticks.
        assert_eq!(rendered.matches("```").count(), 2);
        assert!(!rendered.contains("fake line\nTOTAL"));
    }
}
