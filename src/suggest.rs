//! Slash-command autocomplete: the user's own artists, albums and tracks by plays, and round play counts.

use std::{collections::HashMap, sync::Arc, time::{Duration, Instant}};

use anyhow::Result;
use tokio::sync::OnceCell;
use twilight_model::{
    application::{
        command::{CommandOptionChoice, CommandOptionChoiceValue},
        interaction::{
            Interaction,
            application_command::{CommandData, CommandDataOption, CommandOptionValue},
        },
    },
    http::interaction::{InteractionResponse, InteractionResponseData, InteractionResponseType},
};

use crate::{bot::Bot, db::Kind, stats};

/// Names kept per kind; suggestions come from these, filtered by what is typed.
const KEEP: usize = 1000;
/// Long enough for one command's keystrokes, short enough to show a new favorite soon.
const TTL: Duration = Duration::from_secs(600);
/// Discord's limit.
const MAX: usize = 25;

type Suggestions = Vec<(String, u32)>;

/// One list per account and kind, shared across overlapping keystrokes.
pub(crate) type Cache = std::sync::Mutex<HashMap<(i32, String, Kind), (Instant, Arc<OnceCell<Arc<Suggestions>>>)>>;

/// The focused option and the others, from the command or its subcommand.
fn options(data: &CommandData) -> Vec<&CommandDataOption> {
    data.options
        .iter()
        .flat_map(|o| match &o.value {
            CommandOptionValue::SubCommand(sub) => sub.iter().collect(),
            _ => vec![o],
        })
        .collect()
}

/// What a `query` names: the `type` option, else the command (`wkalbum`, `gwktrack`…).
fn query_kind(command: &str, kind: Option<&str>) -> Kind {
    match kind {
        Some("album") => Kind::Album,
        Some("track") => Kind::Track,
        Some(_) => Kind::Artist,
        None if command.ends_with("album") => Kind::Album,
        None if command.ends_with("track") => Kind::Track,
        None => Kind::Artist,
    }
}

/// Names containing `typed`, case ignored, most played first.
fn names(list: &[(String, u32)], typed: &str) -> Vec<CommandOptionChoice> {
    let typed = typed.trim().to_lowercase();
    list.iter()
        .filter(|(n, _)| n.chars().count() <= 100 && n.to_lowercase().contains(&typed))
        .take(MAX)
        .map(|(n, plays)| {
            let label = format!(" · {plays} plays");
            let keep = 100 - label.chars().count();
            let shown: String = if n.chars().count() > keep { n.chars().take(keep - 1).chain(['…']).collect() } else { n.clone() };
            choice(format!("{shown}{label}"), CommandOptionChoiceValue::String(n.clone()))
        })
        .collect()
}

fn choice(name: String, value: CommandOptionChoiceValue) -> CommandOptionChoice {
    CommandOptionChoice { name, name_localizations: None, value }
}

/// What was typed if it is a number, then `numbers` that start with it.
fn numbers(numbers: impl IntoIterator<Item = i64>, typed: &str) -> Vec<CommandOptionChoice> {
    let typed = typed.trim().replace([',', '.'], "");
    let first: Option<i64> = typed.parse().ok().filter(|n| (1..=(1i64 << 53) - 1).contains(n));
    let rest = numbers.into_iter().filter(|n| n.to_string().starts_with(&typed) && Some(*n) != first);
    let out: Vec<i64> = first.into_iter().chain(rest).collect();
    out.into_iter().take(MAX).map(|n| choice(format!("{n}"), CommandOptionChoiceValue::Integer(n))).collect()
}

/// The next round play counts after `n`.
fn goals(n: i64, small: bool) -> Vec<i64> {
    std::iter::successors(Some(stats::next_goal(n, small)), |&g| Some(stats::next_goal(g, small))).take(10).collect()
}

/// Round listen numbers up to `total`, highest first: 1, 10, 100, 1000, 5000, then every 10,000.
fn milestones(total: i64) -> Vec<i64> {
    let mut v: Vec<i64> = [1, 10, 100, 1000, 5000].into_iter().chain((1..).map(|k| k * 10_000)).take_while(|&m| m <= total).collect();
    v.reverse();
    v
}

impl Bot {
    pub(crate) async fn autocomplete(&self, i: &Interaction, data: &CommandData, received: Instant) -> Result<()> {
        // Autocomplete cannot be deferred; leave time for Discord's HTTP response.
        let deadline = tokio::time::Instant::from_std(received + Duration::from_secs(2));
        let choices = match tokio::time::timeout_at(deadline, self.choices(i, data)).await {
            Ok(Ok(choices)) => choices,
            Ok(Err(e)) => {
                tracing::warn!(error = ?e, "autocomplete failed");
                Vec::new()
            }
            Err(_) => Vec::new(),
        };
        let resp = InteractionResponse {
            kind: InteractionResponseType::ApplicationCommandAutocompleteResult,
            data: Some(InteractionResponseData { choices: Some(choices), ..Default::default() }),
        };
        if let Err(e) = self.http.interaction(self.app_id).create_response(i.id, &i.token, &resp).await {
            tracing::debug!(error = ?e, "autocomplete answer not delivered");
        }
        Ok(())
    }

    async fn choices(&self, i: &Interaction, data: &CommandData) -> Result<Vec<CommandOptionChoice>> {
        let opts = options(data);
        let Some((field, typed)) = opts.iter().find_map(|o| match &o.value {
            CommandOptionValue::Focused(typed, _) => Some((o.name.as_str(), typed.as_str())),
            _ => None,
        }) else {
            return Ok(Vec::new());
        };
        let string = |name: &str| {
            opts.iter().find(|o| o.name == name).and_then(|o| match &o.value {
                CommandOptionValue::String(s) => Some(s.as_str()),
                _ => None,
            })
        };
        if data.name == "timezone" {
            // Matches of what was typed, else the zones of the user's language.
            let locales: Vec<&str> = [i.locale.as_deref(), i.guild_locale.as_deref()].into_iter().flatten().collect();
            return Ok(crate::tz::suggest(typed, &locales)
                .into_iter()
                .map(|zone| choice(crate::tz::label(&zone), CommandOptionChoiceValue::String(zone)))
                .collect());
        }
        let Some(discord) = i.author().map(|u| u.id.get() as i64) else { return Ok(Vec::new()) };
        let Some(user) = self.db().user_by_discord(discord).await? else { return Ok(Vec::new()) };
        let command = data.name.as_str();
        let stored = i64::from(user.listens);
        if field == "number" {
            return Ok(numbers(milestones(stored), typed));
        }
        if field == "goal" && command != "artistpace" {
            return Ok(numbers(goals(stored, false), typed));
        }
        let kind = match field {
            "query" => query_kind(command, string("type")),
            "artist" | "goal" => Kind::Artist,
            _ => return Ok(Vec::new()),
        };
        let s = self.suggestions(&user, kind).await?;
        Ok(match field {
            "query" | "artist" => names(&s, typed),
            "goal" => {
                let artist = string("artist").map(str::to_lowercase);
                let plays = s.iter().find(|(n, _)| Some(n.to_lowercase()) == artist).map_or(0, |(_, p)| i64::from(*p));
                numbers(goals(plays, true), typed)
            }
            _ => Vec::new(),
        })
    }

    /// Drops expired lists; also run by `presence_loop`, so they leave memory without new autocompletes.
    pub(crate) fn prune_suggestions(&self) {
        self.suggest_cache.lock().unwrap().retain(|_, (t, _)| t.elapsed() < TTL);
    }

    /// Drops a user's lists, for `/remove` and a new `/login`.
    pub(crate) fn forget_suggestions(&self, user_id: i32) {
        self.suggest_cache.lock().unwrap().retain(|(id, _, _), _| *id != user_id);
    }

    /// The registered user's suggestions, built at most once per `TTL` even while keystrokes overlap.
    async fn suggestions(&self, user: &crate::db::User, kind: Kind) -> Result<Arc<Suggestions>> {
        self.prune_suggestions();
        let cell = {
            let mut cache = self.suggest_cache.lock().unwrap();
            let key = (user.id, user.lb_name.to_lowercase(), kind);
            if !cache.contains_key(&key) && cache.len() >= 512
                && let Some(oldest) = cache.iter().min_by_key(|(_, (t, _))| *t).map(|(k, _)| k.clone())
            {
                cache.remove(&oldest);
            }
            cache.entry(key).or_insert_with(|| (Instant::now(), Arc::default())).1.clone()
        };
        let s = cell
            .get_or_try_init(|| async {
                anyhow::Ok(Arc::new(self.db().top_names(user, kind, KEEP as i64).await?))
            })
            .await?;
        Ok(s.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn autocomplete_answers_before_deadline_when_database_is_busy() -> Result<()> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let db = crate::db::connect(&url, Arc::new(crate::crypto::test_crypto())).await?;
        let mut held = Vec::new();
        for _ in 0..8 { held.push(db.0.acquire().await?); }
        let (addr, server) = crate::lb::tests::fake_lb(&[(204, 10, "")]).await;
        let mut bot = crate::meta::tests::bot(db, crate::lb::Lb::new(String::new()));
        bot.http = Arc::new(twilight_http::Client::builder().proxy(addr.to_string(), true).build());
        let interaction: Interaction = serde_json::from_value(serde_json::json!({
            "id": "1", "application_id": "1", "type": 4, "token": "fixture",
            "attachment_size_limit": 0, "authorizing_integration_owners": {}, "entitlements": [],
            "data": {"id": "3", "name": "wk", "type": 1,
                "options": [{"name": "query", "type": 3, "value": "test", "focused": true}]},
            "user": {"id": "4", "username": "tester", "discriminator": "0"}
        }))?;
        let Some(twilight_model::application::interaction::InteractionData::ApplicationCommand(data)) = &interaction.data else { panic!("command data") };
        // Most of the response budget has already elapsed before this handler starts.
        tokio::time::timeout(Duration::from_millis(900), bot.autocomplete(&interaction, data, Instant::now() - Duration::from_millis(1900))).await??;
        drop(held);
        assert!(server.await?[0].1.contains("interactions/1/fixture/callback"));
        Ok(())
    }

    #[test]
    fn suggestion_lists() {
        assert_eq!(milestones(25_000), [20_000, 10_000, 5000, 1000, 100, 10, 1]);
        assert_eq!(goals(1234, false)[..2], [2000, 3000]);
        let picked: Vec<_> = numbers([100, 1000, 2000], "1").into_iter().map(|c| c.value).collect();
        assert_eq!(picked, [1, 100, 1000].map(CommandOptionChoiceValue::Integer));
        assert!(numbers([], "9007199254740992").is_empty());
        assert_eq!(numbers([], "9007199254740991").len(), 1);
        let list = vec![("Radiohead".to_owned(), 50), ("Röyksopp".to_owned(), 9), ("x".repeat(120), 1)];
        let found = names(&list, "RÖY");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "Röyksopp · 9 plays");
        assert_eq!(names(&list, "").len(), 2, "names over 100 characters can't be values");
        assert_eq!(query_kind("lastlistened", Some("album")), Kind::Album);
        assert_eq!(query_kind("discoverydate", None), Kind::Artist);
        assert_eq!(query_kind("gwktrack", None), Kind::Track);
        assert_eq!(query_kind("wkalbum", None), Kind::Album);
    }
}
