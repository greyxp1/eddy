mod music;
mod room;
mod web;
mod youtube;

use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use room::Room;
use serde_json::json;
use serenity::all::{
  AutocompleteChoice, ButtonStyle, ChannelId, Command, CommandInteraction, CommandOptionType,
  ComponentInteraction, Context, CreateActionRow, CreateAutocompleteResponse, CreateButton,
  CreateCommand, CreateCommandOption, CreateEmbed, CreateInteractionResponse,
  CreateInteractionResponseFollowup, CreateInteractionResponseMessage, CreateMessage, EditMessage,
  EventHandler, GatewayIntents, GuildId, InstallationContext, Interaction, InteractionContext,
  InteractionId, MessageId, Ready, UserId, VoiceState,
};
use serenity::async_trait;
use songbird::{SerenityInit, Songbird};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

const LINK_LIFE: Duration = Duration::from_secs(12 * 60 * 60);

#[derive(Default)]
struct Card {
  channel: Option<ChannelId>,
  message: Option<MessageId>,
}

pub struct App {
  http: reqwest::Client,
  voice: Arc<Songbird>,
  ctx: OnceLock<Context>,
  rooms: Mutex<HashMap<GuildId, Arc<Room>>>,
  cards: Mutex<HashMap<GuildId, Card>>,
  links: Mutex<HashMap<String, (GuildId, UserId, Instant)>>,
  state: PathBuf,
  url: String,
}

impl App {
  fn room(self: &Arc<Self>, guild: GuildId) -> Arc<Room> {
    let mut rooms = self.rooms.lock().unwrap();
    rooms
      .entry(guild)
      .or_insert_with(|| {
        let file = self.state.join(format!("{guild}.json"));
        let room = Room::new(guild, self.voice.clone(), self.http.clone(), file);
        tokio::spawn(self.clone().keep_card(room.clone()));
        room
      })
      .clone()
  }

  fn voice_channel(&self, guild: GuildId, user: UserId) -> Option<ChannelId> {
    let guild = self.ctx.get()?.cache.guild(guild)?;
    guild.voice_states.get(&user)?.channel_id
  }

  fn link(&self, key: &str) -> Option<(GuildId, UserId)> {
    let mut links = self.links.lock().unwrap();
    links.retain(|_, (_, _, made)| made.elapsed() < LINK_LIFE);
    links.get(key).map(|(guild, user, _)| (*guild, *user))
  }

  fn new_link(&self, guild: GuildId, user: UserId) -> Result<String> {
    let mut bytes = [0; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let key = format!("{:032x}", u128::from_ne_bytes(bytes));
    let url = format!("{}/#{key}", self.url);
    let mut links = self.links.lock().unwrap();
    links.insert(key, (guild, user, Instant::now()));
    Ok(url)
  }

  /// Keeps one message showing the current song in the channel the bot was last used from.
  async fn keep_card(self: Arc<Self>, room: Arc<Room>) {
    let mut changes = room.watch();
    let mut shown = None;
    while changes.changed().await.is_ok() {
      let Some(ctx) = self.ctx.get() else { continue };
      let current = room.current();
      let state = current
        .as_ref()
        .map(|(song, paused)| (song.id.clone(), *paused));
      let (channel, message) = {
        let cards = self.cards.lock().unwrap();
        let card = cards.get(&room.guild);
        (card.and_then(|c| c.channel), card.and_then(|c| c.message))
      };
      let Some(channel) = channel else { continue };
      if state == shown && message.is_some() {
        continue;
      }
      let Some((song, paused)) = current else {
        if let Some(message) = message {
          let _ = channel.delete_message(&ctx.http, message).await;
          self.set_card(room.guild, None);
        }
        shown = None;
        continue;
      };
      let embed = CreateEmbed::new()
        .title(&song.title)
        .description(&song.artist)
        .thumbnail(&song.art);
      let button = |id, label| {
        CreateButton::new(id)
          .label(label)
          .style(ButtonStyle::Secondary)
      };
      let buttons = vec![CreateActionRow::Buttons(vec![
        button("open", "Open player").style(ButtonStyle::Primary),
        button("toggle", if paused { "Play" } else { "Pause" }),
        button("skip", "Skip"),
        button("browser", "Use browser"),
      ])];
      if let Some(message) = message {
        let edit = EditMessage::new()
          .embed(embed.clone())
          .components(buttons.clone());
        if channel.edit_message(&ctx.http, message, edit).await.is_ok() {
          shown = state;
          continue;
        }
        // Discord limits edits to old messages, so a new one replaces it.
        let _ = channel.delete_message(&ctx.http, message).await;
      }
      let message = CreateMessage::new().embed(embed).components(buttons);
      match channel.send_message(&ctx.http, message).await {
        Ok(message) => {
          self.set_card(room.guild, Some(message.id));
          shown = state;
        }
        Err(e) => {
          warn!("cannot post the song card: {e}");
          self.cards.lock().unwrap().remove(&room.guild);
        }
      }
    }
  }

  fn set_card(&self, guild: GuildId, message: Option<MessageId>) {
    let mut cards = self.cards.lock().unwrap();
    cards.entry(guild).or_default().message = message;
  }

  /// Opens the player inside Discord, or offers a browser link where that is unavailable.
  async fn open(
    &self,
    ctx: &Context,
    id: InteractionId,
    token: &str,
    guild: GuildId,
    user: UserId,
  ) -> Result<()> {
    let launch = json!({"type": 12});
    let launched = ctx
      .http
      .create_interaction_response(id, token, &launch, Vec::new())
      .await;
    if let Err(e) = launched {
      warn!("cannot open the player in Discord: {e}");
      let reply = CreateInteractionResponse::Message(self.browser(guild, user)?);
      ctx
        .http
        .create_interaction_response(id, token, &reply, Vec::new())
        .await?;
    }
    Ok(())
  }

  fn browser(&self, guild: GuildId, user: UserId) -> Result<CreateInteractionResponseMessage> {
    let button = CreateButton::new_link(self.new_link(guild, user)?).label("Open player");
    Ok(
      CreateInteractionResponseMessage::new()
        .content("This link is yours for the next 12 hours.")
        .components(vec![CreateActionRow::Buttons(vec![button])])
        .ephemeral(true),
    )
  }

  async fn command(self: &Arc<Self>, ctx: &Context, command: &CommandInteraction) -> Result<()> {
    let guild = command.guild_id.ok_or("Use this in a server")?;
    let user = command.user.id;
    if command.data.name == "stop" {
      command.defer_ephemeral(&ctx.http).await?;
      self.room(guild).stop().await;
      return follow(ctx, command, "Stopped").await;
    }
    {
      let mut cards = self.cards.lock().unwrap();
      let card = cards.entry(guild).or_default();
      if card.channel != Some(command.channel_id) {
        *card = Card {
          channel: Some(command.channel_id),
          message: None,
        };
      }
    }
    let Some(song) = command.data.options.first().and_then(|o| o.value.as_str()) else {
      return self
        .open(ctx, command.id, &command.token, guild, user)
        .await;
    };
    command.defer_ephemeral(&ctx.http).await?;
    let songs = match song.strip_prefix("id:") {
      Some(id) => vec![music::lookup(&self.http, id).await?],
      None => web::link(&self.http, song)
        .await?
        .ok_or("Choose one of the suggested songs, or use /play to search in the player")?,
    };
    let title = songs.first().map(|s| s.title.clone()).unwrap_or_default();
    let channel = self.voice_channel(guild, user);
    self.room(guild).add(songs, false, channel).await?;
    follow(ctx, command, &format!("Added {title}")).await
  }

  async fn button(self: &Arc<Self>, ctx: &Context, button: &ComponentInteraction) -> Result<()> {
    let guild = button.guild_id.ok_or("Use this in a server")?;
    let user = button.user.id;
    match button.data.custom_id.as_str() {
      "open" => {
        return self.open(ctx, button.id, &button.token, guild, user).await;
      }
      "browser" => {
        let reply = CreateInteractionResponse::Message(self.browser(guild, user)?);
        return Ok(button.create_response(&ctx.http, reply).await?);
      }
      _ => {}
    }
    button.defer(&ctx.http).await?;
    let room = self.room(guild);
    if button.data.custom_id == "skip" {
      room.skip();
      return Ok(());
    }
    room.toggle(self.voice_channel(guild, user)).await
  }

  async fn autocomplete(&self, ctx: &Context, command: &CommandInteraction) -> Result<()> {
    let query = command.data.autocomplete().map_or("", |o| o.value);
    let mut choices = Vec::new();
    if !query.is_empty() && !query.starts_with("https://") {
      let page = music::search(&self.http, query, "songs", None).await?;
      for song in page.songs.into_iter().take(10) {
        let explicit = if song.explicit { " (explicit)" } else { "" };
        let label = format!(
          "{}{explicit}, {}, {}, {}",
          song.title, song.artist, song.album, song.length
        );
        let label: String = label.chars().take(100).collect();
        choices.push(AutocompleteChoice::new(label, format!("id:{}", song.id)));
      }
    }
    let reply = CreateInteractionResponse::Autocomplete(
      CreateAutocompleteResponse::new().set_choices(choices),
    );
    Ok(command.create_response(&ctx.http, reply).await?)
  }
}

async fn follow(ctx: &Context, command: &CommandInteraction, text: &str) -> Result<()> {
  let reply = CreateInteractionResponseFollowup::new()
    .content(text)
    .ephemeral(true);
  command.create_followup(&ctx.http, reply).await?;
  Ok(())
}

struct Handler(Arc<App>);

#[async_trait]
impl EventHandler for Handler {
  async fn ready(&self, ctx: Context, ready: Ready) {
    info!("signed in as {}", ready.user.name);
    let _ = self.0.ctx.set(ctx.clone());
    let command = |name, description| {
      CreateCommand::new(name)
        .description(description)
        .contexts(vec![InteractionContext::Guild])
        .integration_types(vec![InstallationContext::Guild])
    };
    let song = CreateCommandOption::new(CommandOptionType::String, "song", "Search for a song")
      .set_autocomplete(true)
      .required(true);
    // Replacing every command at once would drop the one Discord manages for the player.
    for command in [
      command("play", "Open the player"),
      command("add", "Add a song to the queue").add_option(song),
      command("stop", "Stop the music and leave"),
    ] {
      if let Err(e) = Command::create_global_command(&ctx.http, command).await {
        error!("cannot register a command: {e}");
      }
    }
  }

  async fn voice_state_update(&self, ctx: Context, _: Option<VoiceState>, new: VoiceState) {
    let Some(guild) = new.guild_id else { return };
    let me = ctx.cache.current_user().id;
    let (channel, alone) = {
      let Some(guild) = ctx.cache.guild(guild) else {
        return;
      };
      let channel = guild.voice_states.get(&me).and_then(|v| v.channel_id);
      let mut others = guild.voice_states.values().filter(|v| v.user_id != me);
      (channel, !others.any(|v| v.channel_id == channel))
    };
    // The bot's own events decide when it has left, since others can arrive before it joins.
    if channel.is_some() || new.user_id == me {
      self.0.room(guild).presence(channel, alone).await;
    }
  }

  async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
    match interaction {
      Interaction::Command(command) => {
        if let Err(e) = self.0.command(&ctx, &command).await {
          warn!("/{} failed: {e}", command.data.name);
          let _ = follow(&ctx, &command, &e.to_string()).await;
        }
      }
      Interaction::Component(button) => {
        if let Err(e) = self.0.button(&ctx, &button).await {
          warn!("{} failed: {e}", button.data.custom_id);
        }
      }
      Interaction::Autocomplete(command) => {
        if let Err(e) = self.0.autocomplete(&ctx, &command).await {
          warn!("song suggestions failed: {e}");
        }
      }
      _ => {}
    }
  }
}

fn setting(name: &str) -> Result<String> {
  std::env::var(name).map_err(|_| format!("{name} is not set").into())
}

#[tokio::main]
async fn main() -> Result<()> {
  tracing_subscriber::fmt()
    .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "jukebox=info".into()))
    .init();
  let token = std::fs::read_to_string(setting("JUKEBOX_TOKEN_FILE")?)?;
  let voice = Songbird::serenity();
  let app = Arc::new(App {
    http: youtube::http()?,
    voice: voice.clone(),
    ctx: OnceLock::new(),
    rooms: Mutex::default(),
    cards: Mutex::default(),
    links: Mutex::default(),
    state: setting("JUKEBOX_STATE")?.into(),
    url: setting("JUKEBOX_URL")?,
  });
  let listener = tokio::net::TcpListener::bind(setting("JUKEBOX_LISTEN")?).await?;
  let intents = GatewayIntents::GUILDS | GatewayIntents::GUILD_VOICE_STATES;
  let mut client = serenity::Client::builder(token.trim(), intents)
    .event_handler(Handler(app.clone()))
    .register_songbird_with(voice)
    .await?;
  tokio::select! {
    result = client.start() => result?,
    result = axum::serve(listener, web::router(app)) => result?,
  }
  Ok(())
}
