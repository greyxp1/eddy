mod lyrics;
mod music;
mod room;
mod web;
mod youtube;

use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use ed25519_dalek::VerifyingKey;
use room::Room;
use serde_json::json;
use serenity::all::{
  ActivityData, ChannelId, Command, CommandType, Context, CreateButton, CreateCommand,
  CreateInteractionResponse, CreateInteractionResponseMessage, EntryPointHandlerType, EventHandler,
  GatewayIntents, GuildId, InstallationContext, Interaction, InteractionContext, Ready, UserId,
  VoiceState,
};
use serenity::async_trait;
use songbird::{SerenityInit, Songbird};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

type Error = Box<dyn std::error::Error + Send + Sync>;
type Result<T> = std::result::Result<T, Error>;

pub struct App {
  http: reqwest::Client,
  voice: Arc<Songbird>,
  ctx: OnceLock<Context>,
  rooms: Mutex<HashMap<GuildId, Arc<Room>>>,
  /// Checks what Discord says about who opened a player.
  key: OnceLock<VerifyingKey>,
  /// People about to connect, by the secret their player was given.
  sessions: Mutex<HashMap<String, (Instant, GuildId, UserId)>>,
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

  fn new_session(&self, guild: GuildId, user: UserId) -> Result<String> {
    let mut bytes = [0; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let secret = format!("{:032x}", u128::from_ne_bytes(bytes));
    let mut sessions = self.sessions.lock().unwrap();
    sessions.retain(|_, (made, ..)| made.elapsed() < Duration::from_secs(60));
    sessions.insert(secret.clone(), (Instant::now(), guild, user));
    Ok(secret)
  }

  fn take_session(&self, secret: &str) -> Option<(GuildId, UserId)> {
    let (_, guild, user) = self.sessions.lock().unwrap().remove(secret)?;
    Some((guild, user))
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

fn verifying_key(hex: &str) -> Result<VerifyingKey> {
  let bytes = (0..hex.len()).step_by(2);
  let bytes = bytes.map(|i| u8::from_str_radix(&hex[i..i + 2], 16));
  let bytes = bytes.collect::<std::result::Result<Vec<_>, _>>()?;
  Ok(VerifyingKey::try_from(bytes.as_slice())?)
}

struct Handler(Arc<App>);

#[async_trait]
impl EventHandler for Handler {
  async fn ready(&self, ctx: Context, ready: Ready) {
    info!("signed in as {}", ready.user.name);
    let _ = self.0.ctx.set(ctx.clone());
    match ctx.http.get_current_application_info().await {
      Ok(info) => match verifying_key(&info.verify_key) {
        Ok(key) => drop(self.0.key.set(key)),
        Err(e) => error!("cannot read the application's key: {e}"),
      },
      Err(e) => error!("cannot load the application: {e}"),
    }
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
    .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "jukebox=info".into()))
    .init();
  let token = std::fs::read_to_string(setting("JUKEBOX_TOKEN_FILE")?)?;
  let state = PathBuf::from(setting("JUKEBOX_STATE")?);
  let voice = Songbird::serenity();
  let app = Arc::new(App {
    http: youtube::http()?,
    voice: voice.clone(),
    ctx: OnceLock::new(),
    rooms: Mutex::default(),
    key: OnceLock::new(),
    sessions: Mutex::default(),
    state,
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
