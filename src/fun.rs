//! Stats commands inspired by Alistral (github.com/RustyNova016/Alistral): overdue, comebacks, all-time movers,
//! underrated tracks, plus charts and summaries in the same spirit. Math lives in `stats`, ids and facts in `meta`.

use std::collections::HashMap;

use anyhow::Result;
use twilight_util::builder::embed::{EmbedBuilder, EmbedFooterBuilder};

use crate::{
    bot::{Bot, Ctx, Out, escape, reply},
    db::{Kind, User},
    graph::Heading,
    hist::{Hist, Opts, ago, capitalized, date, day_label, days, embed, kind_word, now, numbered, picture, since},
    history::Entry,
    stats::{self, DAY},
};

/// Plays a key needs before it can be overdue: a song heard twice isn't a habit.
const OVERDUE_MIN_PLAYS: u32 = 10;
const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
const WEEKDAYS: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];

fn footer(e: EmbedBuilder, text: impl Into<String>) -> EmbedBuilder {
    e.footer(EmbedFooterBuilder::new(text))
}

/// `,growth`'s argument: a leading year (1970 to `this`), then the artist exactly as typed, so "The 1975", "311" and
/// "All Time Low" stay whole.
pub(crate) fn year_and_artist(arg: &str, this: i64) -> (Option<i64>, &str) {
    let arg = arg.trim();
    let (first, rest) = arg.split_once(' ').unwrap_or((arg, ""));
    match first.parse::<i64>().ok().filter(|y| *y == 0 || (1970..=this).contains(y)) {
        Some(y) => ((y != 0).then_some(y), rest.trim()),
        None => (None, arg),
    }
}

/// "every 5 hours", "every 3 days".
fn every(secs: i64) -> String {
    match secs {
        s if s < 2 * 3600 => "every hour or so".to_owned(),
        s if s < DAY => format!("every {} hours", s / 3600),
        s => format!("every {}", days(s)),
    }
}

/// "37h 12m", "4 days 2h".
fn duration(ms: i64) -> String {
    let m = ms / 60_000;
    match m {
        m if m < 60 => format!("{m}m"),
        m if m < 48 * 60 => format!("{}h {}m", m / 60, m % 60),
        m => format!("{} days {}h", m / (24 * 60), m / 60 % 24),
    }
}

fn percent(part: f64, whole: f64) -> f64 {
    if whole > 0.0 { part * 100.0 / whole } else { 0.0 }
}

impl Bot {
    /// Alistral's overdue radio as a list: what you played often and, at your usual pace, should have played again.
    pub(crate) async fn overdue(&self, h: &Hist, o: &Opts) -> Result<EmbedBuilder> {
        let kind = o.kind.unwrap_or(Kind::Track);
        let rows = stats::overdue(&h.entries, h.key(kind), now(), OVERDUE_MIN_PLAYS);
        let shown = &rows[..rows.len().min(10)];
        let names = self.names_of(kind, shown.iter().map(|r| r.0)).await?;
        let lines = shown.iter().map(|(k, factor, last, gap)| {
            format!("**{}**: last played {}, used to be {}, **{factor:.0}×** overdue", names[k], ago(*last), every(*gap))
        });
        let e = embed(format!("Overdue {}", kind_word(kind)), numbered(lines));
        Ok(footer(e, format!("At least {OVERDUE_MIN_PLAYS} plays · overdue = plays missed at your usual pace since the first one")))
    }

    pub(crate) async fn comebacks(&self, h: &Hist, o: &Opts) -> Result<EmbedBuilder> {
        let kind = o.kind.unwrap_or(Kind::Artist);
        let (from, label) = since(o, Some(30), "month");
        if from == i64::MIN {
            return Ok(embed(String::new(), "Pick a period to compare, e.g. `,comebacks month` or `,comebacks 90d`.".into()));
        }
        let rows = stats::comebacks(&h.entries, h.key(kind), from, now());
        let shown = &rows[..rows.len().min(15)];
        let names = self.names_of(kind, shown.iter().map(|r| r.0)).await?;
        let lines = shown.iter().map(|(k, n, last)| format!("**{}**: {n} plays, before that last played {}", names[k], date(*last)));
        let e = embed(format!("{} you came back to ({label})", capitalized(kind_word(kind))), numbered(lines));
        Ok(footer(e, format!("Not played in the {label} before this one, but earlier · {} in total", rows.len())))
    }

    /// This date in earlier years, and songs from your top 300 released on it.
    pub(crate) async fn on_this_day(&self, h: &Hist) -> Result<EmbedBuilder> {
        let today = h.today();
        let (this_year, month, day) = stats::civil(today);
        let first_year = h.entries.first().map_or(this_year, |e| stats::civil(h.tz.day(e.ts)).0);
        let first_artist = stats::first_plays(&h.entries, h.key(Kind::Artist));
        let mut days_data = Vec::new();
        let mut track_ids = Vec::new();
        let mut artist_ids = Vec::new();
        for (year, d) in stats::same_days(today, first_year) {
            let slice = h.day(d);
            let Some(&(track, plays)) = stats::top(slice, h.key(Kind::Track)).first() else { continue };
            let (start, end) = (h.tz.start(d), h.tz.start(d + 1));
            let new: Vec<i32> = stats::top(slice, h.key(Kind::Artist))
                .into_iter()
                .filter(|(a, _)| first_artist.get(a).is_some_and(|t| (start..end).contains(t)))
                .map(|r| r.0)
                .take(3)
                .collect();
            track_ids.push(track);
            artist_ids.extend_from_slice(&new);
            days_data.push((year, slice.len(), track, plays, new));
            if days_data.len() == 6 {
                break;
            }
        }
        let tracks = if track_ids.is_empty() { HashMap::new() } else { self.names_of(Kind::Track, track_ids).await? };
        let artists = if artist_ids.is_empty() { HashMap::new() } else { self.names_of(Kind::Artist, artist_ids).await? };
        let mut sections: Vec<String> = days_data
            .into_iter()
            .map(|(year, total, track, plays, new)| {
                let mut text = format!("**{year}** · {total} plays ({} years ago)\nTop: {} ({plays})", this_year - year, tracks[&track]);
                if !new.is_empty() {
                    text.push_str(&format!("\nFirst listen: {}", new.iter().map(|a| artists[a].as_str()).collect::<Vec<_>>().join(", ")));
                }
                text
            })
            .collect();
        let top: Vec<(i32, u32)> = stats::top(&h.entries, |e| Some(e.recording_key())).into_iter().take(300).collect();
        // Only the release section needs ListenBrainz; when it's down the years above still show.
        let facts = self.track_facts(&top.iter().map(|t| t.0).collect::<Vec<_>>(), crate::meta::TrackField::RecordingDetails).await.unwrap_or_else(|e| {
            tracing::warn!(error = ?e, "release dates for on this day failed");
            HashMap::new()
        });
        let md = (month * 100 + day) as i32;
        let born = pick_born_on_this_day(&top, &facts, md, this_year);
        if !born.is_empty() {
            let names = self.names_of(Kind::Track, born.iter().map(|b| b.0)).await?;
            let lines = born.iter().map(|(t, n, y)| format!("**{}**: out {} years ago today ({y}), {n} plays", names[t], this_year - i64::from(*y)));
            sections.push(format!("**Released on this day**\n{}", lines.collect::<Vec<_>>().join("\n")));
        }
        if sections.is_empty() {
            sections.push("Nothing on this day in earlier years yet.".into());
        }
        let e = embed(format!("On this day: {day} {}", MONTHS[month as usize - 1]), sections.join("\n\n"));
        Ok(footer(e, h.tz_note()))
    }

    /// Alistral's "all time changes": what climbed your all-time top during the period.
    pub(crate) async fn movers(&self, h: &Hist, o: &Opts) -> Result<EmbedBuilder> {
        let kind = o.kind.unwrap_or(Kind::Artist);
        let (from, label) = since(o, Some(30), "month");
        if from == i64::MIN {
            return Ok(embed(String::new(), "Pick a period to compare, e.g. `,movers month` or `,movers year`.".into()));
        }
        let rows = stats::movers(&h.entries, h.key(kind), from, 50);
        let shown = &rows[..rows.len().min(15)];
        let names = self.names_of(kind, shown.iter().map(|r| r.0)).await?;
        let lines = shown.iter().map(|(k, rank, old, n)| match old {
            Some(old) => format!("**{}**: #{old} → **#{rank}** (+{}), {n} new plays", names[k], old - rank),
            None => format!("**{}**: new at **#{rank}**, {n} plays", names[k]),
        });
        let e = embed(format!("Climbers in your all-time top {} ({label})", kind_word(kind)), numbered(lines));
        Ok(footer(e, format!("Your all-time top 50 now, against where they stood a {label} ago")))
    }

    /// Plays per year (all time) or per month of a year, optionally for one artist, as a bar chart.
    pub(crate) async fn growth(&self, ctx: &Ctx, user: &User, h: &Hist, arg: &str, note: Option<&str>) -> Result<Out> {
        let this = stats::civil(h.today()).0;
        let (year, artist_name) = year_and_artist(arg, this);
        let (name, artist) = if artist_name.is_empty() {
            (None, None)
        } else {
            match self.find_in(user, Kind::Artist, artist_name).await? {
                Ok((name, id)) => (Some(name), Some(id)),
                Err(e) => return Ok(e.into()),
            }
        };
        let key = h.key(Kind::Artist);
        let entries: std::borrow::Cow<'_, [Entry]> = match artist {
            Some(a) => std::borrow::Cow::Owned(h.entries.iter().filter(|e| key(e) == Some(a)).copied().collect()),
            None => std::borrow::Cow::Borrowed(&h.entries),
        };
        let civil = |t: i64| stats::civil(h.tz.day(t));
        let (kicker, bars) = match year {
            Some(y) => {
                let (from, to) = (h.tz.start(stats::days_from_civil(y, 1, 1)), h.tz.start(stats::days_from_civil(y + 1, 1, 1)));
                let per = stats::buckets(stats::range(&entries, from, to), |t| i64::from(civil(t).1));
                ("Plays per month", (1..=12).map(|m| (MONTHS[m as usize - 1][..3].to_owned(), u64::from(per.get(&m).copied().unwrap_or(0)))).collect::<Vec<_>>())
            }
            None => {
                let per = stats::buckets(&entries, |t| civil(t).0);
                let first = per.keys().next().copied().unwrap_or(this);
                ("Plays per year", (first..=this).map(|y| (y.to_string(), u64::from(per.get(&y).copied().unwrap_or(0)))).collect())
            }
        };
        let total: u64 = bars.iter().map(|b| b.1).sum();
        if total == 0 {
            return Ok(reply("No listens to draw.").into());
        }
        let mut label = vec![year.map_or("all time".to_owned(), |y| y.to_string())];
        label.extend(name);
        label.push(format!("{total} plays"));
        let (title, label) = (ctx.name.clone(), label.join(" · "));
        let png = tokio::task::spawn_blocking(move || crate::graph::bars(&Heading { kicker, title: &title, label: &label }, &bars)).await??;
        Ok(picture("growth.png", png, h.tz_note(), note))
    }

    /// The days you played one song the most, and artists you know for one song.
    pub(crate) async fn obsessions(&self, h: &Hist) -> Result<EmbedBuilder> {
        let days_ = stats::binges(&h.entries, h.key(Kind::Track), |t| h.tz.day(t));
        let days_: Vec<_> = days_.into_iter().filter(|r| r.2 >= 3).take(10).collect();
        let names = self.names_of(Kind::Track, days_.iter().map(|r| r.0)).await?;
        let lines = days_.iter().map(|(t, d, n)| format!("**{}**: {n} plays on {}", names[t], day_label(*d)));
        let mut desc = format!("**Biggest days with one song**\n{}", numbered(lines));
        let one = stats::one_track_artists(&h.entries, h.key(Kind::Artist), h.key(Kind::Track), 20, 0.8);
        let one = &one[..one.len().min(8)];
        if !one.is_empty() {
            let artists = self.names_of(Kind::Artist, one.iter().map(|r| r.0)).await?;
            let titles = self.db().name_parts(Kind::Track, &one.iter().map(|r| r.1).collect::<Vec<_>>()).await?;
            let lines = one.iter().map(|(a, t, n, total)| {
                let title = titles.get(t).map_or("?".to_owned(), |p| escape(&p.1));
                format!("**{}**: {:.0}% of {total} plays are *{title}*", artists[a], percent(f64::from(*n), f64::from(*total)))
            });
            desc.push_str(&format!("\n\n**One-song artists**\n{}", numbered(lines)));
        }
        Ok(footer(embed("Obsessions".into(), desc), format!("One-song artists: 20+ plays, 80%+ on one track\n{}", h.tz_note())))
    }

    /// Alistral's underrated radio as a list: your tracks scored by your rank and your share of all LB listens.
    pub(crate) async fn hidden(&self, h: &Hist, o: &Opts) -> Result<EmbedBuilder> {
        let (from, label) = since(o, None, "all time");
        let period = stats::top(stats::range(&h.entries, from, i64::MAX), |e| Some(e.recording_key()));
        let candidates: Vec<i32> = period.iter().map(|t| t.0).collect();
        let mut facts = self.db().track_facts(&candidates).await?;
        let unresolved: Vec<_> = rank_hidden_recordings(&period, &facts).into_iter()
            .filter_map(|(id, _, mbid)| (mbid.is_none() && facts.get(&id).is_some_and(|f| f.released.is_none())).then_some(id))
            .collect();
        let mut lookup_failed = false;
        if !unresolved.is_empty() {
            match self.track_facts(&unresolved, crate::meta::TrackField::Id).await {
                Ok(resolved) => facts.extend(resolved),
                Err(error) => {
                    lookup_failed = true;
                    tracing::warn!(?error, "some hidden gems lookups failed");
                    // Earlier batches may have completed before the error.
                    facts.extend(self.db().track_facts(&unresolved).await?);
                }
            }
        }
        let top = rank_hidden_recordings(&period, &facts);
        let mut mine_by_mbid = HashMap::<String, i64>::new();
        if from != i64::MIN {
            let all_time = stats::top(&h.entries, |e| Some(e.recording_key()));
            let missing_all: Vec<i32> = all_time.iter().map(|t| t.0).filter(|t| !facts.contains_key(t)).collect();
            let extra_facts = if missing_all.is_empty() {
                HashMap::new()
            } else {
                self.db().track_facts(&missing_all).await?
            };
            for (track, plays) in all_time {
                if let Some(mbid) = facts.get(&track).or_else(|| extra_facts.get(&track)).and_then(|f| f.mbid.as_ref()) {
                    *mine_by_mbid.entry(mbid.clone()).or_default() += i64::from(plays);
                }
            }
        }
        let mbids: Vec<_> = top.iter().filter_map(|(_, _, mbid)| *mbid).collect();
        let minimum: HashMap<_, _> = top.iter().filter_map(|&(_, plays, mbid)| {
            let mbid = mbid?;
            Some((mbid, mine_by_mbid.get(mbid).copied().unwrap_or(plays)))
        }).collect();
        let (pop, popularity_incomplete) = self.popularity_with_minimum("recording", &mbids, &minimum).await?;
        let mut scored: Vec<(f64, i32, i64, i64)> = Vec::new();
        let mut mismatched = 0;
        for (rank, &(track, _, mbid)) in top.iter().enumerate() {
            let Some(mbid) = mbid else { continue };
            let mine = minimum[mbid];
            let Some(&(_, listens)) = pop.get(mbid) else { continue };
            if listens < mine {
                mismatched += 1;
                continue;
            }
            scored.push((stats::underrated(rank, mine, listens), track, mine, listens));
        }
        let missing = top.len() - scored.len() - mismatched;
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        let shown = &scored[..scored.len().min(10)];
        let names = self.names_of(Kind::Track, shown.iter().map(|r| r.1)).await?;
        let lines = shown.iter().map(|(_, t, mine, all)| {
            format!("**{}**: {mine} of {all} ListenBrainz listens are yours ({:.0}%)", names[t], percent(*mine as f64, *all as f64))
        });
        let e = embed(format!("Hidden gems ({label})"), numbered(lines));
        let mut text = "Alistral's underrated score: your rank plus your share of everyone's listens".to_owned();
        if missing > 0 {
            text.push_str(&format!("\n{missing} of your top {} tracks have no usable ListenBrainz stats", top.len()));
        }
        if mismatched > 0 {
            text.push_str(&format!("\nListenBrainz totals are below your saved play counts for {mismatched} of these recordings."));
        }
        if popularity_incomplete {
            text.push_str("\nSome ListenBrainz totals could not be refreshed.");
        }
        if lookup_failed {
            text.push_str("\nSome recording lookups could not be completed.");
        }
        Ok(footer(e, text))
    }

    /// A 0-100 score of how little known your top 50 artists are, and the ranking among members who ran it.
    pub(crate) async fn obscurity(&self, ctx: &Ctx, user: &User, h: &Hist, o: &Opts) -> Result<EmbedBuilder> {
        let (from, label) = since(o, None, "all time");
        let plays = stats::top(stats::range(&h.entries, from, i64::MAX), |e| h.artist_identity(e)).into_iter()
            .map(|(id, count)| (id, i64::from(count))).collect();
        let (top, mbids) = self.ranked_artists(plays, 50).await?;
        let pop = self.popularity("artist", &mbids.values().map(String::as_str).collect::<Vec<_>>()).await?;
        let mut rows: Vec<(i32, u32, i64)> = top.iter().filter_map(|&(a, n)| Some((a, u32::try_from(n).ok()?, pop.get(mbids.get(&a)?)?.0))).collect();
        if rows.is_empty() {
            return Ok(embed(String::new(), format!("None of your artists ({label}) have ListenBrainz stats yet.")));
        }
        let score = stats::underground(&rows.iter().map(|r| (r.1, r.2)).collect::<Vec<_>>());
        // Only all-time scores are ranked, so everyone is compared over the same span.
        if from == i64::MIN && user.indexed {
            self.db().set_obscurity(user.id, &user.lb_name, score.round() as i16).await?;
        }
        rows.sort_by_key(|r| (r.2, r.0));
        // Up to 3 from each end; with few artists each one shows once (a single artist shows in both).
        let n = (rows.len() / 2).clamp(1, 3);
        let ends: Vec<i32> = rows.iter().take(n).chain(rows.iter().rev().take(n)).map(|r| r.0).collect();
        let names = self.names_of(Kind::Artist, ends).await?;
        let list = |it: &mut dyn Iterator<Item = &(i32, u32, i64)>| it.map(|r| format!("{} ({} listeners)", names[&r.0], r.2)).collect::<Vec<_>>().join(", ");
        let mut desc = format!(
            "**{score:.0}**/100 underground ({label})\n0 = everybody knows them, 100 = nobody does.\n\n**Deepest**: {}\n**Best known**: {}",
            list(&mut rows.iter().take(n)),
            list(&mut rows.iter().rev().take(n))
        );
        if let Some(g) = ctx.guild {
            let ranking = self.roster_read(Some(g), self.db().member_obscurity(g)).await?;
            if let Some(ranking) = ranking.as_ref().filter(|rows| rows.len() > 1) {
                let lines = ranking.iter().take(10).map(|(id, name, s)| {
                    if *id == user.id { format!("**{}: {s}**", escape(name)) } else { format!("{}: {s}", escape(name)) }
                });
                desc.push_str(&format!("\n\n**Most underground here**\n{}", numbered(lines)));
            } else if ranking.is_none() {
                desc.push_str("\n\nServer rankings are unavailable while the member list is being refreshed.");
            }
        }
        let e = embed("How underground you are".into(), desc);
        Ok(footer(e, "Your top 50 artists by ListenBrainz listeners, weighted by your plays · the server list uses all-time scores"))
    }

    pub(crate) async fn server_iceberg(&self, guild: i64, note: Option<&str>) -> Result<Out> {
        let Some(top) = self.roster_read(Some(guild), self.db().server_artist_counts(guild)).await? else {
            return Ok(crate::hist::roster_pending().into());
        };
        if top.is_empty() {
            return Ok(reply("No one in this server has listens yet.").into());
        }
        let name = self.guild_names.read().unwrap().get(&guild).cloned().unwrap_or_else(|| "This server".into());
        let (ranked, mbids) = self.ranked_artists(top, 50).await?;
        let artists: Vec<_> = ranked.into_iter().map(|(id, _)| id).collect();
        self.iceberg_picture(&name, "all time", &artists, &mbids, "The server's top 50 artists", note).await
    }

    /// Plays by the decade your most played tracks came out, as a bar chart.
    pub(crate) async fn decades(&self, ctx: &Ctx, h: &Hist, o: &Opts, note: Option<&str>) -> Result<Out> {
        let (from, label) = since(o, None, "all time");
        let slice = stats::range(&h.entries, from, i64::MAX);
        let top: Vec<(i32, u32)> = stats::top(slice, |e| Some(e.recording_key())).into_iter().take(500).collect();
        let facts = self.track_facts(&top.iter().map(|t| t.0).collect::<Vec<_>>(), crate::meta::TrackField::RecordingDetails).await?;
        let this_year = stats::civil(h.today()).0 as i32;
        let rows: Vec<(i32, u32)> = top.iter().filter_map(|&(t, n)| {
            facts.get(&t)?.released.filter(|r| *r > 0).map(|r| (r / 10_000, n)).filter(|&(y, _)| (1860..=this_year).contains(&y))
        }).collect();
        let (by_decade, Some(mean)) = stats::decades(&rows) else {
            return Ok(reply(format!("No release dates found for your tracks ({label}) yet.")).into());
        };
        let (first, last) = (*by_decade.keys().next().unwrap_or(&0), *by_decade.keys().last().unwrap_or(&0));
        let bars: Vec<(String, u64)> = (first..=last).step_by(10).map(|d| (format!("{d}s"), u64::from(by_decade.get(&d).copied().unwrap_or(0)))).collect();
        let covered: u32 = rows.iter().map(|r| r.1).sum();
        let (title, label_text) = (ctx.name.clone(), format!("{label} · average year {mean:.0}"));
        let png = tokio::task::spawn_blocking(move || {
            crate::graph::bars(&Heading { kicker: "When your music came out", title: &title, label: &label_text }, &bars)
        })
        .await??;
        let text = format!(
            "First releases of {} of your most played tracks, {:.0}% of your plays ({label})",
            rows.len(),
            percent(f64::from(covered), slice.len() as f64)
        );
        Ok(picture("decades.png", png, text, note))
    }

    pub(crate) async fn listening_time(&self, h: &Hist, o: &Opts) -> Result<EmbedBuilder> {
        let (from, label) = since(o, Some(30), "month");
        let slice = stats::range(&h.entries, from, i64::MAX);
        if slice.is_empty() {
            return Ok(embed(String::new(), format!("No listens ({label}).")));
        }
        let tracks: Vec<i32> = stats::top(slice, |e| Some(e.recording_key())).into_iter().map(|t| t.0).collect();
        let mut facts = self.track_facts(&tracks[..tracks.len().min(1000)], crate::meta::TrackField::RecordingDetails).await?;
        if tracks.len() > 1000 {
            facts.extend(self.db().track_facts(&tracks[1000..]).await?);
        }
        let len = |t: i32| facts.get(&t).and_then(|f| f.length_ms).filter(|l| *l > 0).map(i64::from);
        let Some((avg, known)) = stats::average_length(slice, len) else {
            return Ok(embed(String::new(), format!("No track lengths found for your listens ({label}) yet.")));
        };
        let play = |e: &Entry| len(e.recording_key()).unwrap_or(avg as i64);
        let total: i64 = slice.iter().map(play).sum();
        // Silent days of the period count too; only time before the first listen doesn't.
        let span = (now() - from.max(h.entries[0].ts)) as f64 / DAY as f64;
        let mut desc = format!("**{}** ({label}) · {} a day on average", duration(total), duration((total as f64 / span.max(1.0)) as i64));
        for (kind, title) in [(Kind::Artist, "Artists"), (Kind::Track, "Tracks")] {
            let by = stats::time_by(slice, h.key(kind), play);
            let shown = &by[..by.len().min(5)];
            let names = self.names_of(kind, shown.iter().map(|r| r.0)).await?;
            desc.push_str(&format!("\n\n**{title} by time**\n{}", numbered(shown.iter().map(|(k, ms)| format!("{}: {}", names[k], duration(*ms))))));
        }
        let secs = (avg / 1000.0) as i64;
        let text = format!("{:.0}% of plays have a known length; the rest count as your average, {}:{:02}", known * 100.0, secs / 60, secs % 60);
        Ok(footer(embed("Listening time".into(), desc), text))
    }

    /// Plays by weekday and hour in the user's time zone, as a heatmap.
    pub(crate) async fn clock(&self, ctx: &Ctx, h: &Hist, o: &Opts, note: Option<&str>) -> Result<Out> {
        let (from, label) = since(o, None, "all time");
        let slice = stats::range(&h.entries, from, i64::MAX);
        if slice.is_empty() {
            return Ok(reply(format!("No listens ({label}).")).into());
        }
        let grid = stats::clock(slice, |t| h.tz.local(t));
        let (day, hour) = (0..7).flat_map(|d| (0..24).map(move |hr| (d, hr))).max_by_key(|&(d, hr)| (grid[d][hr], std::cmp::Reverse((d, hr)))).unwrap_or((0, 0));
        let (title, label) = (ctx.name.clone(), format!("{label} · {} · busiest: {} {hour:02}:00", h.tz.name(), WEEKDAYS[day]));
        let png = tokio::task::spawn_blocking(move || crate::graph::heatmap(&Heading { kicker: "When you listen", title: &title, label: &label }, &grid)).await??;
        Ok(picture("clock.png", png, h.tz_note(), note))
    }

    /// Your most played tracks ListenBrainz can't link to a MusicBrainz recording, which the id-based stats miss.
    pub(crate) async fn unlinked(&self, h: &Hist) -> Result<EmbedBuilder> {
        let top: Vec<(i32, u32)> = stats::top(&h.entries, |e| Some(e.recording_key())).into_iter().take(100).collect();
        let facts = self.track_facts(&top.iter().map(|t| t.0).collect::<Vec<_>>(), crate::meta::TrackField::Id).await?;
        let missing: Vec<(i32, u32)> = top.iter().copied().filter(|(t, _)| facts.get(t).is_some_and(|f| f.mbid.is_none())).collect();
        if missing.is_empty() {
            return Ok(embed(String::new(), format!("All of your top {} tracks have a MusicBrainz recording ID.", top.len())));
        }
        let shown = &missing[..missing.len().min(15)];
        let names = self.names_of(Kind::Track, shown.iter().map(|r| r.0)).await?;
        let lines = shown.iter().map(|(t, n)| format!("**{}**: {n} plays", names[t]));
        let e = embed(format!("Unlinked tracks: {} of your top {}", missing.len(), top.len()), numbered(lines));
        Ok(footer(e, "The bot has no verified MusicBrainz recording ID for these tracks. Check their mappings at listenbrainz.org/settings/link-listens"))
    }
}

fn pick_born_on_this_day(
    top: &[(i32, u32)], facts: &HashMap<i32, crate::db::TrackFacts>, md: i32, this_year: i64,
) -> Vec<(i32, u32, i32)> {
    let mut merged: HashMap<&str, (i32, u32, i32)> = HashMap::new();
    let mut out = Vec::new();
    for &(t, n) in top {
        let Some(f) = facts.get(&t) else { continue };
        let Some(r) = f.released else { continue };
        if r % 10_000 == md && i64::from(r / 10_000) < this_year {
            let year = r / 10_000;
            if let Some(mbid) = f.mbid.as_deref() {
                merged.entry(mbid)
                    .and_modify(|(_, count, best_y)| {
                        *count += n;
                        *best_y = (*best_y).min(year);
                    })
                    .or_insert((t, n, year));
            } else {
                out.push((t, n, year));
            }
        }
    }
    out.extend(merged.into_values());
    out.sort_unstable_by_key(|&(t, n, _)| (std::cmp::Reverse(n), t));
    out.truncate(5);
    out
}

fn rank_hidden_recordings<'a>(
    period: &[(i32, u32)], facts: &'a HashMap<i32, crate::db::TrackFacts>,
) -> Vec<(i32, i64, Option<&'a str>)> {
    let mut merged = HashMap::<&str, (i32, i64)>::new();
    let mut ranked = Vec::new();
    for &(track, plays) in period {
        let plays = i64::from(plays);
        if let Some(mbid) = facts.get(&track).and_then(|f| f.mbid.as_deref()) {
            merged.entry(mbid).and_modify(|(_, count)| *count += plays).or_insert((track, plays));
        } else {
            ranked.push((track, plays, None));
        }
    }
    ranked.extend(merged.into_iter().map(|(mbid, (track, plays))| (track, plays, Some(mbid))));
    ranked.sort_unstable_by_key(|&(track, plays, _)| (std::cmp::Reverse(plays), track));
    ranked.truncate(200);
    ranked
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slash_growth_preserves_numeric_artist() {
        assert_eq!(year_and_artist("0 2002", 2026), (None, "2002"));
        assert_eq!(year_and_artist("2025 2002", 2026), (Some(2025), "2002"));
    }

    #[test]
    fn hidden_merges_aliases_before_ranking_and_the_cutoff() {
        let mut counts: Vec<_> = (1..=200).map(|id| (id, 40)).collect();
        counts.extend([(201, 30), (202, 25)]);
        let facts = [201, 202].into_iter().map(|id| (id, crate::db::TrackFacts {
            mbid: Some("same-recording".into()), length_ms: None, released: None,
        })).collect();
        let top = super::rank_hidden_recordings(&counts, &facts);
        assert_eq!(top.len(), 200);
        assert_eq!(top[0], (201, 55, Some("same-recording")));
        assert_eq!(top[1], (1, 40, None));
    }

    #[tokio::test]
    async fn hidden_skips_low_ranked_lookups_and_rechecks_stale_counts() -> Result<()> {
        use crate::lb::{Listen, TrackMetadata};

        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let db = crate::db::connect(&url, std::sync::Arc::new(crate::crypto::test_crypto())).await?;
        let name = format!("Hidden shortlist {}", std::process::id());
        let recording = |i| format!("927e9f07-6f65-4d83-9772-{i:012x}");
        let listens: Vec<_> = (0..=200).map(|i| Listen {
            listened_at: 100.0, recording_msid: None,
            track_metadata: TrackMetadata {
                artist_name: name.clone(), track_name: format!("Song {i}"),
                recording_mbid: (i < 200).then(|| recording(i)), ..Default::default()
            },
        }).collect();
        let rows = db.intern(&listens).await?;
        let entries: Vec<_> = rows.iter().copied().enumerate()
            .flat_map(|(i, entry)| std::iter::repeat_n(entry, if i < 200 { 2 } else { 1 }))
            .collect();
        let history = Hist { listens: entries.len() as i32, entries, artist: HashMap::new(), artist_keys: HashMap::new(), recording_keys: HashMap::new(), tz: crate::tz::Tz::new(None) };
        let response: &'static str = serde_json::json!((0..200).map(|i| serde_json::json!({
            "recording_mbid": recording(i), "total_listen_count": if i == 1 { 1 } else { 10 }, "total_user_count": 1
        })).collect::<Vec<_>>()).to_string().leak();
        let recovered: &'static str = serde_json::json!([{
            "recording_mbid": recording(1), "total_listen_count": 5, "total_user_count": 1
        }]).to_string().leak();
        let (addr, server) = crate::lb::tests::fake_lb(Box::leak(Box::new([
            (200, 20, response), (400, 19, r#"{"error":"fixture recheck failed"}"#),
            (400, 18, r#"{"error":"fixture first lookup failed"}"#),
            (200, 17, recovered),
        ]))).await;
        let bot = crate::meta::tests::bot(db, crate::lb::Lb::with_base(&format!("http://{addr}"), String::new()));
        for i in [0, 1] {
            crate::bot::cache_put(&mut bot.popularity_cache.lock().unwrap(), ("recording", recording(i)),
                crate::bot::CachedPopularity { counts: Some((1, 1)), checked_below_minimum: false },
                std::time::Instant::now());
        }
        let embed = tokio::time::timeout(std::time::Duration::from_secs(5), bot.hidden(&history, &Opts::default())).await??.build();
        assert!(embed.description.unwrap().contains("2 of 10 ListenBrainz listens"));
        assert!(embed.footer.unwrap().text.contains("below your saved play counts for 1 of these recordings"));
        assert_eq!(bot.popularity("recording", &[&recording(0)]).await?[&recording(0)], (1, 10));
        let repeated = tokio::time::timeout(std::time::Duration::from_secs(5), bot.hidden(&history, &Opts::default())).await??.build();
        assert!(repeated.footer.unwrap().text.contains("below your saved play counts for 1 of these recordings"));

        let key = ("recording", recording(1));
        bot.popularity_cache.lock().unwrap().get_mut(&key).unwrap().0 -= std::time::Duration::from_secs(61);
        let partial = tokio::time::timeout(std::time::Duration::from_secs(5), bot.hidden(&history, &Opts::default())).await??.build();
        assert!(partial.description.unwrap().contains("2 of 10 ListenBrainz listens"));
        assert!(partial.footer.unwrap().text.contains("Some ListenBrainz totals could not be refreshed."));
        bot.popularity_cache.lock().unwrap().remove(&key);
        let partial = tokio::time::timeout(std::time::Duration::from_secs(5), bot.hidden(&history, &Opts::default())).await??.build();
        assert!(partial.description.unwrap().contains("2 of 10 ListenBrainz listens"));
        assert!(partial.footer.unwrap().text.contains("Some ListenBrainz totals could not be refreshed."));

        crate::bot::cache_put(&mut bot.popularity_cache.lock().unwrap(), key.clone(),
            crate::bot::CachedPopularity { counts: None, checked_below_minimum: false }, std::time::Instant::now());
        let recent = bot.hidden(&history, &Opts::default()).await?.build();
        assert!(recent.footer.unwrap().text.contains("1 of your top 200 tracks have no usable ListenBrainz stats"));
        bot.popularity_cache.lock().unwrap().get_mut(&key).unwrap().0 -= std::time::Duration::from_secs(61);
        assert!(bot.popularity("recording", &[&recording(1)]).await?.is_empty());
        let recovered = bot.hidden(&history, &Opts::default()).await?.build();
        assert!(recovered.description.unwrap().contains("2 of 5 ListenBrainz listens"));
        let requests = server.await?;
        assert_eq!(requests.len(), 4);
        assert!(requests.iter().all(|request| request.1 == "/1/popularity/recording"));
        Ok(())
    }

    #[test]
    fn wording() {
        assert_eq!(every(3600), "every hour or so");
        assert_eq!(every(5 * 3600), "every 5 hours");
        assert_eq!(every(3 * DAY), "every 3 days");
        assert_eq!(duration(59 * 60_000), "59m");
        assert_eq!(duration((37 * 60 + 12) * 60_000), "37h 12m");
        assert_eq!(duration((4 * 24 + 2) * 3_600_000), "4 days 2h");
        assert_eq!(percent(1.0, 0.0), 0.0);
        assert_eq!(year_and_artist("The 1975", 2026), (None, "The 1975"));
        assert_eq!(year_and_artist("311", 2026), (None, "311"));
        assert_eq!(year_and_artist("All Time Low", 2026), (None, "All Time Low"));
        assert_eq!(year_and_artist(" 2025  Radiohead ", 2026), (Some(2025), "Radiohead"));
        assert_eq!(year_and_artist("2025", 2026), (Some(2025), ""));
        assert_eq!(year_and_artist("2030 Radiohead", 2026), (None, "2030 Radiohead"), "a future year is part of the name");
        assert_eq!(year_and_artist("0 1975", 2026), (None, "1975"));
        assert_eq!(year_and_artist("0 2020 Vision", 2026), (None, "2020 Vision"));
        assert_eq!(year_and_artist("0 2002", 2026), (None, "2002"));
        assert_eq!(year_and_artist("2025 2002", 2026), (Some(2025), "2002"));
        assert_eq!(year_and_artist("", 2026), (None, ""));

        let h = Hist {
            listens: 2,
            entries: vec![
                Entry { ts: 10, track: 1, album: 0, recording: 100, artist: 1000, source: 0 },
                Entry { ts: 20, track: 1, album: 0, recording: 0, artist: 0, source: 0 },
            ],
            artist: HashMap::from([(1, 10)]),
            artist_keys: HashMap::from([(1000, 10)]),
            recording_keys: HashMap::from([(100, 1)]),
            tz: crate::tz::Tz::new(None),
        };
        assert_eq!(stats::time_by(&h.entries, h.key(Kind::Artist), |_| 100_000), [(10, 200_000)]);
        assert_eq!(stats::time_by(&h.entries, h.key(Kind::Track), |_| 100_000), [(1, 200_000)]);

        let facts = HashMap::from([
            (1, crate::db::TrackFacts { mbid: Some("mb-same".into()), length_ms: None, released: Some(1999_0510) }),
            (100, crate::db::TrackFacts { mbid: Some("mb-same".into()), length_ms: None, released: Some(1999_0510) }),
        ]);
        assert_eq!(pick_born_on_this_day(&[(1, 3), (100, 4)], &facts, 510, 2026), [(1, 7, 1999)]);
    }
}
