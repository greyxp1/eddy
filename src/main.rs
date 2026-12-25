mod music;
mod room;
mod web;
mod youtube;

use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use room::Room;
use serde_json::json;
use serenity::all::{
  ChannelId, Command, CommandInteraction, Context, CreateActionRow, CreateButton, CreateCommand,
  CreateInteractionResponse, CreateInteractionResponseMessage, EventHandler, GatewayIntents,
  GuildId, InstallationContext, Interaction, InteractionContext, Ready, VoiceState,
};
use serenity::async_trait;
use songbird::{SerenityInit, Songbird};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub struct App {
  http: reqwest::Client,
  voice: Arc<Songbird>,
  ctx: OnceLock<Context>,
  rooms: Mutex<HashMap<GuildId, Arc<Room>>>,
  /// The permanent player link of each server.
  links: Mutex<HashMap<String, GuildId>>,
  state: PathBuf,
  url: String,
}

impl App {
  fn room(&self, guild: GuildId) -> Arc<Room> {
    let mut rooms = self.rooms.lock().unwrap();
    rooms
      .entry(guild)
      .or_insert_with(|| {
        let file = self.state.join(format!("{guild}.json"));
        Room::new(guild, self.voice.clone(), self.http.clone(), file)
      })
      .clone()
  }

  /// The voice channel with the most people in it.
  fn voice_channel(&self, guild: GuildId) -> Option<ChannelId> {
    let guild = self.ctx.get()?.cache.guild(guild)?;
    let mut people = HashMap::<_, u32>::new();
    for channel in guild.voice_states.values().filter_map(|v| v.channel_id) {
      *people.entry(channel).or_default() += 1;
    }
    let (channel, _) = people.into_iter().max_by_key(|(_, count)| *count)?;
    Some(channel)
  }

  fn server(&self, key: &str) -> Option<GuildId> {
    self.links.lock().unwrap().get(key).copied()
  }

  fn link(&self, guild: GuildId) -> Result<String> {
    let mut links = self.links.lock().unwrap();
    let known = links.iter().find(|(_, server)| **server == guild);
    let key = if let Some((key, _)) = known {
      key.clone()
    } else {
      let mut bytes = [0; 16];
      std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
      let key = format!("{:032x}", u128::from_ne_bytes(bytes));
      links.insert(key.clone(), guild);
      room::write(&self.state.join("links.json"), &*links)?;
      key
    };
    Ok(format!("{}/#{key}", self.url))
  }

  async fn play(&self, ctx: &Context, command: &CommandInteraction) -> Result<()> {
    let guild = command.guild_id.ok_or("used outside a server")?;
    let buttons = vec![
      CreateButton::new("open").label("Open in Discord"),
      CreateButton::new_link(self.link(guild)?).label("Open in browser"),
    ];
    let reply = CreateInteractionResponseMessage::new()
      .content("Search and queue music here. Both open the same player.")
      .components(vec![CreateActionRow::Buttons(buttons)]);
    let reply = CreateInteractionResponse::Message(reply);
    Ok(command.create_response(&ctx.http, reply).await?)
  }
}

struct Handler(Arc<App>);

#[async_trait]
impl EventHandler for Handler {
  async fn ready(&self, ctx: Context, ready: Ready) {
    info!("signed in as {}", ready.user.name);
    let _ = self.0.ctx.set(ctx.clone());
    let play = CreateCommand::new("play")
      .description("Open the player")
      .contexts(vec![InteractionContext::Guild])
      .integration_types(vec![InstallationContext::Guild]);
    // Replacing the whole list fails, since Discord manages its own command for the player.
    if let Err(e) = Command::create_global_command(&ctx.http, play).await {
      error!("cannot register the command: {e}");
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
    let result = match interaction {
      Interaction::Command(command) => self.0.play(&ctx, &command).await,
      Interaction::Component(button) => {
        // Serenity has no name for the response that launches the player inside Discord.
        let launch = json!({"type": 12});
        let http = &ctx.http;
        http
          .create_interaction_response(button.id, &button.token, &launch, Vec::new())
          .await
          .map_err(Into::into)
      }
      _ => return,
    };
    if let Err(e) = result {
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
    links: Mutex::new(room::read(&state.join("links.json"))),
    state,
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
