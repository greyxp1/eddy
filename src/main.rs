mod lyrics;
mod music;
mod room;
mod web;
mod youtube;

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use lyrics::Line;
use music::Song;
use room::{Person, Room};
use serde_json::json;
use serenity::all::{
  ActivityData, ChannelId, Command, CommandType, Context, CreateButton, CreateCommand,
  CreateInteractionResponse, CreateInteractionResponseMessage, EntryPointHandlerType, EventHandler,
  GatewayIntents, GuildId, InstallationContext, Interaction, InteractionContext, Ready, UserId,
  VoiceState,
};
use serenity::async_trait;
use songbird::{SerenityInit, Songbird};
use tokio::sync::OnceCell;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Lyrics that may still be loading.
type Sheet = Arc<OnceCell<Vec<Line>>>;

pub struct App {
  http: reqwest::Client,
  voice: Arc<Songbird>,
  ctx: OnceLock<Context>,
  rooms: Mutex<HashMap<GuildId, Arc<Room>>>,
  /// People whose open player has been matched to them.
  viewers: Mutex<Vec<UserId>>,
  /// The lyrics of recent songs, which every open player asks for.
  lyrics: Mutex<VecDeque<(String, Sheet)>>,
  state: PathBuf,
}

impl App {
  fn room(self: &Arc<Self>, guild: GuildId) -> Arc<Room> {
    let mut rooms = self.rooms.lock().unwrap();
    rooms
      .entry(guild)
      .or_insert_with(|| {
        let file = self.state.join(format!("{guild}.json"));
        let room = Room::new(guild, self.voice.clone(), self.http.clone(), file);
        tokio::spawn(self.clone().follow(room.clone()));
        room
      })
      .clone()
  }

  fn voice_channel(&self, guild: GuildId, user: UserId) -> Option<ChannelId> {
    let guild = self.ctx.get()?.cache.guild(guild)?;
    guild.voice_states.get(&user)?.channel_id
  }

  fn channel_name(&self, guild: GuildId, channel: ChannelId) -> Option<String> {
    let guild = self.ctx.get()?.cache.guild(guild)?;
    Some(guild.channels.get(&channel)?.name.clone())
  }

  async fn lyrics(&self, song: &Song) -> Result<Vec<Line>> {
    let found = {
      let mut recent = self.lyrics.lock().unwrap();
      match recent.iter().find(|(id, _)| *id == song.id) {
        Some((_, found)) => found.clone(),
        None => {
          let found = Arc::new(OnceCell::new());
          recent.push_back((song.id.clone(), found.clone()));
          if recent.len() > 100 {
            recent.pop_front();
          }
          found
        }
      }
    };
    // Finding none may only mean that the sources could not be reached.
    let load = async || {
      let lines = lyrics::lyrics(&self.http, song).await.map_err(Some)?;
      if lines.is_empty() {
        Err(None)
      } else {
        Ok(lines)
      }
    };
    match found.get_or_try_init(load).await {
      Ok(lines) => Ok(lines.clone()),
      Err(None) => Ok(Vec::new()),
      Err(Some(error)) => Err(error),
    }
  }

  /// Forgets one of the pages someone has open.
  fn release(&self, user: UserId) {
    let mut viewers = self.viewers.lock().unwrap();
    if let Some(i) = viewers.iter().position(|viewer| *viewer == user) {
      viewers.swap_remove(i);
    }
  }

  /// Everyone in a voice channel, without the bots.
  fn people(&self, guild: GuildId, channel: ChannelId) -> Vec<Person> {
    let Some(guild) = self.ctx.get().and_then(|ctx| ctx.cache.guild(guild)) else {
      return Vec::new();
    };
    let states = guild.voice_states.values();
    let states = states.filter(|v| v.channel_id == Some(channel));
    let members = states.filter_map(|v| guild.members.get(&v.user_id));
    let mut people: Vec<_> = members.filter(|m| !m.user.bot).map(Person::from).collect();
    people.sort_by(|a, b| a.name.cmp(&b.name));
    people
  }

  /// Shows the current song beside the bot in the member list.
  async fn follow(self: Arc<Self>, room: Arc<Room>) {
    let mut changes = room.watch();
    let mut shown = None;
    while changes.changed().await.is_ok() {
      let song = room.current();
      if song != shown
        && let Some(ctx) = self.ctx.get()
      {
        ctx.set_activity(song.as_deref().map(ActivityData::listening));
        shown = song;
      }
    }
  }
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
    let commands = vec![
      command("play", "Open the player"),
      command("button", "Post a button that opens the player"),
      // Discord's app launcher uses this one. Answering it here avoids a message for every launch.
      command("launch", "Open the player")
        .kind(CommandType::PrimaryEntryPoint)
        .handler(EntryPointHandlerType::AppHandler),
    ];
    if let Err(e) = Command::set_global_commands(&ctx.http, commands).await {
      error!("cannot register the commands: {e}");
    }
  }

  async fn voice_state_update(&self, ctx: Context, old: Option<VoiceState>, new: VoiceState) {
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
    // Open players show who is in the call.
    if old.and_then(|v| v.channel_id) != new.channel_id
      && let Some(room) = self.0.rooms.lock().unwrap().get(&guild)
    {
      room.changed();
    }
  }

  async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
    let (id, token) = match &interaction {
      Interaction::Command(command) if command.data.name == "button" => {
        let button = CreateButton::new("open").label("Open player");
        let message = CreateInteractionResponseMessage::new().button(button);
        let reply = CreateInteractionResponse::Message(message);
        if let Err(e) = command.create_response(&ctx.http, reply).await {
          warn!("cannot post the button: {e}");
        }
        return;
      }
      Interaction::Command(command) => (command.id, &command.token),
      Interaction::Component(button) => (button.id, &button.token),
      _ => return,
    };
    // Serenity has no name for the response that opens the player.
    let open = json!({"type": 12});
    let reply = ctx
      .http
      .create_interaction_response(id, token, &open, Vec::new());
    if let Err(e) = reply.await {
      warn!("cannot open the player: {e}");
    }
  }
}

fn setting(name: &str) -> Result<String> {
  std::env::var(name).map_err(|_| format!("{name} is not set").into())
}

#[tokio::main]
async fn main() -> Result<()> {
  tracing_subscriber::fmt()
    .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "eddy=info".into()))
    .init();
  let token = std::fs::read_to_string(setting("EDDY_TOKEN_FILE")?)?;
  let state = PathBuf::from(setting("EDDY_STATE")?);
  let voice = Songbird::serenity();
  let app = Arc::new(App {
    http: youtube::http()?,
    voice: voice.clone(),
    ctx: OnceLock::new(),
    rooms: Mutex::default(),
    viewers: Mutex::default(),
    lyrics: Mutex::default(),
    state,
  });
  let listener = tokio::net::TcpListener::bind(setting("EDDY_LISTEN")?).await?;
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
