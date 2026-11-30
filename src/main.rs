mod bot;
mod card;
mod chart;
mod crypto;
mod db;
mod draw;
mod featured;
mod fun;
mod graph;
mod hist;
mod iceberg;
mod history;
mod ingest;
mod lb;
mod meta;
mod stats;
mod suggest;
mod tz;

use std::{env, sync::Arc};

use anyhow::{Context, Result};
use twilight_gateway::{ConfigBuilder, EventTypeFlags, Intents, Shard, ShardId, StreamExt as _};
use tracing_subscriber::EnvFilter;
use twilight_model::gateway::{
    payload::outgoing::{UpdatePresence, update_presence::UpdatePresencePayload},
    presence::{Activity, ActivityType, Status},
};

fn var(name: &str) -> Result<String> {
    env::var(name).with_context(|| format!("{name} is not set"))
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt().with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into())).init();
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let token = var("DISCORD_TOKEN")?;
    let crypto = Arc::new(crypto::Crypto::from_base64(&var("TOKEN_KEY")?)?);
    let fonts = tokio::task::spawn_blocking(draw::fonts);
    let db = db::connect(&var("DATABASE_URL")?, crypto).await?;
    let lb = lb::Lb::new(var("LB_TOKEN")?);
    // Card images need a valid token for LB's metadata endpoints; fail at startup rather than on every card.
    // An LB outage shouldn't keep the bot down: WhoKnows works from the database.
    match lb.validate_token(&var("LB_TOKEN")?).await {
        Ok(Some(_)) => {}
        Ok(None) => anyhow::bail!("LB_TOKEN is not a valid ListenBrainz token"),
        Err(e) => tracing::warn!(error = ?e, "couldn't check LB_TOKEN, ListenBrainz may be down"),
    }
    let ingest = ingest::Ingest::new(db.clone(), lb);
    // Resume any pending history imports using their saved export IDs.
    for id in db.unindexed_users().await? {
        ingest.spawn_index(id);
    }

    // Replies echo what users type and show text displays, which ping like message text: no mention pings anyone.
    let none = twilight_model::channel::message::AllowedMentions::default();
    let http = Arc::new(twilight_http::Client::builder().token(token.clone()).default_allowed_mentions(none).build());
    let app = http.current_user_application().await?.model().await?;
    let app_id = app.id;
    // For a team app, `owner` is a placeholder user; the team owner is the real one.
    let owner = app.team.map(|t| t.owner_user_id).or(app.owner.map(|u| u.id)).map(|id| id.get() as i64);
    let user_install = app.integration_types_config.as_ref().is_some_and(|c| c.user.is_some());
    http.interaction(app_id).set_global_commands(&bot::slash_commands(user_install)).await?;
    // Kept in the code so every deployment shows the same profile text; edits in the Developer Portal are overwritten.
    if let Err(e) = http.update_current_user_application().description(DESCRIPTION).await {
        tracing::warn!(error = ?e, "couldn't set the app description");
    }

    let featured = Arc::new(featured::Featured::default());
    tokio::spawn(featured::run(featured.clone(), http.clone(), ingest.clone()));
    tokio::spawn(ingest::refresh_loop(ingest.clone()));

    let bot = Arc::new(bot::Bot {
        http: http.clone(),
        app_id,
        ingest,
        prefixes: Default::default(),
        guild_names: Default::default(),
        art_cache: Default::default(),
        popularity_cache: Default::default(),
        featured,
        owner,
        chart_uses: Default::default(),
        suggest_cache: Default::default(),
        members: Default::default(),
        chart_cache: Default::default(),
        chart_slots: tokio::sync::Semaphore::new(2),
        roster_gate: Default::default(),
        index_notifications: Default::default(),
    });

    let intents = gateway_intents();
    let total = http.gateway().authed().await?.model().await?.shards;
    // Also given at login, so a shard that reconnects shows a status before the next count.
    let presence = UpdatePresencePayload::new(vec![status("/np · lbbot".into())], false, None, Status::Online)?;
    let config = ConfigBuilder::new(token, intents).presence(presence).build();
    fonts.await.context("loading chart fonts")?;
    let shards: Vec<Shard> = (0..total).map(|i| Shard::with_config(ShardId::new(i, total), config.clone())).collect();
    tokio::spawn(presence_loop(shards.iter().map(Shard::sender).collect(), bot.clone()));
    let mut tasks = tokio::task::JoinSet::new();
    for shard in shards {
        tasks.spawn(run_shard(shard, bot.clone()));
    }
    tracing::info!(shards = tasks.len(), "running");
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    #[cfg(not(unix))]
    let terminate = std::future::pending::<Option<()>>();
    tokio::select! {
        signal = tokio::signal::ctrl_c() => signal.map_err(Into::into),
        _ = async {
            #[cfg(unix)]
            { terminate.recv().await; }
            #[cfg(not(unix))]
            let _ = terminate.await;
        } => Ok(()),
        task = tasks.join_next() => {
            task.context("no Discord gateway shards")???;
            anyhow::bail!("Discord gateway shard stopped");
        }
    }
}

fn gateway_intents() -> Intents {
    Intents::GUILDS | Intents::GUILD_MEMBERS | Intents::GUILD_MESSAGES | Intents::DIRECT_MESSAGES | Intents::MESSAGE_CONTENT
}

const DESCRIPTION: &str = "Shows what you're listening to and who in your server listens to the same artist, album or track, from your ListenBrainz history. Start with /login.\n\nOpen source: https://github.com/zoltrons/lbbot";

/// fmbot-style status: "/np · lbbot · N servers", refreshed every 10 minutes on every shard.
async fn presence_loop(senders: Vec<twilight_gateway::MessageSender>, bot: Arc<bot::Bot>) {
    // Let the shards connect and the GUILD_CREATE events arrive before the first count.
    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    loop {
        let servers = bot.guild_names.read().unwrap().len();
        match UpdatePresence::new(vec![status(format!("/np · lbbot · {servers} servers"))], false, None, Status::Online) {
            Ok(presence) => senders.iter().for_each(|s| {
                let _ = s.command(&presence);
            }),
            Err(e) => tracing::warn!(error = ?e, "bad presence"),
        }
        bot.prune_suggestions();
        bot.prune_member_refreshes();
        tokio::time::sleep(std::time::Duration::from_secs(600)).await;
    }
}

fn status(text: String) -> Activity {
    Activity {
        application_id: None,
        assets: None,
        buttons: Vec::new(),
        created_at: None,
        details: None,
        details_url: None,
        emoji: None,
        flags: None,
        id: None,
        instance: None,
        kind: ActivityType::Custom,
        name: "Custom Status".into(),
        party: None,
        secrets: None,
        state: Some(text),
        state_url: None,
        timestamps: None,
        url: None,
        status_display_type: None,
    }
}

const ROSTER_WORKERS: usize = 4;
const ROSTER_QUEUE: usize = 128;
type RosterEvent = (twilight_gateway::Event, std::time::Instant, i64, tokio::sync::OwnedSemaphorePermit);

fn send_roster_event(
    bot: &bot::Bot, queues: &tokio::sync::mpsc::Sender<RosterEvent>, capacity: &Arc<tokio::sync::Semaphore>,
    event: twilight_gateway::Event, received: std::time::Instant, guild: i64,
) -> Result<()> {
    let mut gate = bot.roster_gate.lock().unwrap();
    if gate.coalescing(guild) {
        gate.recover_event(guild, &event, received);
        return Ok(());
    }
    let Ok(permit) = capacity.clone().try_acquire_owned() else {
        gate.recover_event(guild, &event, received);
        return Ok(());
    };
    let invalidate = matches!(event, twilight_gateway::Event::GuildCreate(_) | twilight_gateway::Event::GuildDelete(_));
    queues.try_send((event, received, guild, permit)).context("Discord membership dispatcher stopped")?;
    gate.enqueue(guild, invalidate);
    Ok(())
}

async fn run_roster(
    bot: Arc<bot::Bot>, shard_id: ShardId, sender: twilight_gateway::MessageSender,
    mut events: tokio::sync::mpsc::Receiver<RosterEvent>,
) -> Result<()> {
    use std::collections::{HashSet, VecDeque};
    let mut waiting = VecDeque::<RosterEvent>::new();
    let mut active = HashSet::new();
    let mut jobs = tokio::task::JoinSet::new();
    let mut repairs = tokio::time::interval(std::time::Duration::from_secs(1));
    repairs.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut closed = false;
    let mut repair_due = false;
    loop {
        if !closed && repair_due && active.len() < ROSTER_WORKERS {
            repair_due = false;
            let repair = bot.roster_gate.lock().unwrap()
                .next_repair(shard_id.number(), shard_id.total(), &active);
            if let Some((guild, repair, cleanup)) = repair {
                active.insert(guild);
                let bot = bot.clone();
                let sender = sender.clone();
                jobs.spawn(async move {
                    bot.repair_roster(guild, repair, cleanup, &sender).await;
                    guild
                });
            }
        }
        // Run the oldest event whose guild has no event or repair in flight.
        while active.len() < ROSTER_WORKERS {
            let Some(index) = waiting.iter().position(|(_, _, guild, _)| !active.contains(guild)) else { break };
            let (event, received, guild, permit) = waiting.remove(index).unwrap();
            drop(permit);
            active.insert(guild);
            let bot = bot.clone();
            let sender = sender.clone();
            jobs.spawn(async move {
                bot.clone().handle(event, sender, received, None).await;
                bot.roster_gate.lock().unwrap().complete(guild);
                guild
            });
        }
        if closed && jobs.is_empty() {
            return Ok(());
        }
        tokio::select! {
            event = events.recv(), if !closed => match event {
                Some(event) => waiting.push_back(event),
                None => closed = true,
            },
            job = jobs.join_next(), if !jobs.is_empty() => {
                let guild = job.expect("nonempty roster jobs").context("guild event worker failed")?;
                active.remove(&guild);
            }
            _ = repairs.tick(), if !closed && !repair_due => repair_due = true,
        }
    }
}

async fn run_shard(mut shard: Shard, bot: Arc<bot::Bot>) -> Result<()> {
    let wanted = EventTypeFlags::READY
        | EventTypeFlags::GUILD_CREATE
        | EventTypeFlags::GUILD_DELETE
        | EventTypeFlags::GUILD_UPDATE
        | EventTypeFlags::MEMBER_CHUNK
        | EventTypeFlags::MEMBER_ADD
        | EventTypeFlags::MEMBER_REMOVE
        | EventTypeFlags::MEMBER_UPDATE
        | EventTypeFlags::MESSAGE_CREATE
        | EventTypeFlags::INTERACTION_CREATE;
    let (guild_events, ordered) = tokio::sync::mpsc::channel(ROSTER_QUEUE);
    let capacity = Arc::new(tokio::sync::Semaphore::new(ROSTER_QUEUE));
    let roster = run_roster(bot.clone(), shard.id(), shard.sender(), ordered);
    tokio::pin!(roster);
    loop {
        let item = tokio::select! {
            item = shard.next_event(wanted) => item,
            result = &mut roster => return result,
        };
        let Some(item) = item else { break };
        let received = std::time::Instant::now();
        match item {
            Ok(twilight_gateway::Event::Ready(ready)) => {
                let live_guilds: std::collections::HashSet<i64> = ready.guilds.iter().map(|g| g.id.get() as i64).collect();
                let bot = bot.clone();
                let (shard_number, shard_total) = (shard.id().number(), shard.id().total());
                tokio::spawn(async move {
                    bot.reconcile_ready(shard_number, shard_total, &live_guilds).await;
                });
            }
            Ok(event @ (twilight_gateway::Event::MessageCreate(_) | twilight_gateway::Event::InteractionCreate(_))) => {
                let login_guard = bot.reserve_login(&event);
                tokio::spawn(bot.clone().handle(event, shard.sender(), received, login_guard));
            }
            Ok(event) => {
                let member_id = match &event {
                    twilight_gateway::Event::MemberAdd(m) => Some(m.member.user.id.get() as i64),
                    twilight_gateway::Event::MemberUpdate(m) => Some(m.user.id.get() as i64),
                    twilight_gateway::Event::MemberRemove(m) => Some(m.user.id.get() as i64),
                    _ => None,
                };
                if let Some(user_id) = member_id
                    && !bot.db().is_registered(user_id)
                {
                    continue;
                }
                let Some(guild) = event.guild_id().map(|id| id.get() as i64) else { continue };
                send_roster_event(&bot, &guild_events, &capacity, event, received, guild)?;
            }
            Err(e) => tracing::warn!(error = ?e, "gateway error"),
        }
    }
    drop(guild_events);
    roster.await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use twilight_model::{gateway::payload::incoming::GuildDelete, id::Id};

    #[tokio::test]
    async fn slow_roster_write_does_not_hold_another_guild() -> Result<()> {
        let Ok(url) = env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let db = db::connect(&url, Arc::new(crypto::test_crypto())).await?;
        let bot = Arc::new(meta::tests::bot(db.clone(), lb::Lb::new(String::new())));
        let slow = 356;
        let fast = 357;
        for id in [slow, fast] {
            db.set_prefix(id, "!").await?;
            bot.guild_names.write().unwrap().insert(id, "Test guild".into());
        }

        let mut lock = db.0.begin().await?;
        sqlx::query("SELECT guild_hash FROM guilds WHERE guild_hash = $1 FOR UPDATE")
            .bind(db.1.id(slow)).execute(&mut *lock).await?;
        let shard = Shard::with_config(ShardId::new(0, 1), ConfigBuilder::new("test".into(), Intents::GUILDS).build());
        let (queue, ordered) = tokio::sync::mpsc::channel(ROSTER_QUEUE);
        let capacity = Arc::new(tokio::sync::Semaphore::new(ROSTER_QUEUE));
        let worker = tokio::spawn(run_roster(bot.clone(), shard.id(), shard.sender(), ordered));
        let send = |guild| {
            let event = twilight_gateway::Event::GuildDelete(GuildDelete { id: Id::new(guild as u64), unavailable: None });
            send_roster_event(&bot, &queue, &capacity, event, Instant::now(), guild)
        };
        send(slow)?;
        tokio::time::timeout(Duration::from_secs(2), async {
            while bot.guild_names.read().unwrap().contains_key(&slow) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await?;
        for _ in 0..33 {
            send(slow)?;
        }
        assert!(!bot.roster_gate.lock().unwrap().coalescing(slow));
        send(fast)?;
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let waiting = bot.guild_names.read().unwrap().contains_key(&slow);
                if !waiting && db.prefix(fast).await?.is_none() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            anyhow::Ok(())
        }).await??;
        assert!(db.prefix(slow).await?.is_some(), "first worker is still blocked by the row lock");
        lock.commit().await?;
        drop(queue);
        worker.await??;
        assert!(db.prefix(slow).await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn pending_repair_claims_the_next_free_worker() -> Result<()> {
        let Ok(url) = env::var("TEST_DATABASE_URL") else { return Ok(()) };
        let db = db::connect(&url, Arc::new(crypto::test_crypto())).await?;
        let bot = Arc::new(meta::tests::bot(db.clone(), lb::Lb::new(String::new())));
        let running = [370, 371, 372, 373];
        let queued = 374;
        let repair = 375;
        for guild in running.into_iter().chain([queued, repair]) {
            db.set_prefix(guild, "!").await?;
            bot.guild_names.write().unwrap().insert(guild, "Test guild".into());
        }
        let mut first = db.0.begin().await?;
        sqlx::query("SELECT guild_hash FROM guilds WHERE guild_hash = $1 FOR UPDATE")
            .bind(db.1.id(running[0])).execute(&mut *first).await?;
        let mut blocked = db.0.begin().await?;
        let ids: Vec<_> = running[1..].iter().copied().chain([queued]).map(|guild| db.1.id(guild)).collect();
        sqlx::query("SELECT guild_hash FROM guilds WHERE guild_hash = ANY($1) FOR UPDATE")
            .bind(ids).execute(&mut *blocked).await?;

        let shard = Shard::with_config(ShardId::new(0, 1), ConfigBuilder::new("test".into(), Intents::GUILDS).build());
        let (queue, ordered) = tokio::sync::mpsc::channel(ROSTER_QUEUE);
        let capacity = Arc::new(tokio::sync::Semaphore::new(ROSTER_QUEUE));
        let worker = tokio::spawn(run_roster(bot.clone(), shard.id(), shard.sender(), ordered));
        let leave = |guild| twilight_gateway::Event::GuildDelete(GuildDelete { id: Id::new(guild as u64), unavailable: None });
        for guild in running {
            send_roster_event(&bot, &queue, &capacity, leave(guild), Instant::now(), guild)?;
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            while running.iter().any(|guild| bot.guild_names.read().unwrap().contains_key(guild)) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await?;
        send_roster_event(&bot, &queue, &capacity, leave(queued), Instant::now(), queued)?;
        bot.roster_gate.lock().unwrap().recover_event(repair, &leave(repair), Instant::now());
        // The repair tick arrives while all four slots are occupied.
        tokio::time::sleep(Duration::from_millis(1100)).await;
        first.commit().await?;
        tokio::time::timeout(Duration::from_secs(2), async {
            while db.prefix(repair).await?.is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            anyhow::Ok(())
        }).await??;
        assert!(db.prefix(queued).await?.is_some(), "queued event's database row is still locked");
        blocked.commit().await?;
        drop(queue);
        worker.await??;
        Ok(())
    }

    #[test]
    fn gateway_intents_include_direct_messages() {
        let intents = gateway_intents();
        assert!(intents.contains(Intents::DIRECT_MESSAGES));
        assert!(intents.contains(Intents::GUILD_MESSAGES));
        assert!(intents.contains(Intents::MESSAGE_CONTENT));
    }
}
