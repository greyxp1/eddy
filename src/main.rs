mod youtube;

use std::sync::{Arc, Mutex};

use serenity::all::{
  Command, CommandInteraction, CommandOptionType, Context, CreateCommand, CreateCommandOption,
  EditInteractionResponse, EventHandler, GatewayIntents, GuildId, InstallationContext, Interaction,
  InteractionContext, Ready,
};
use serenity::async_trait;
use songbird::driver::Bitrate;
use songbird::input::Input;
use songbird::tracks::{Track, TrackHandle};
use songbird::{CoreEvent, Event, EventContext, SerenityInit, Songbird};
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct Playing {
  guild: GuildId,
  handle: TrackHandle,
  gain: f32,
}

struct Bot {
  http: reqwest::Client,
  voice: Arc<Songbird>,
  playing: Mutex<Option<Playing>>,
}

struct Connection;

#[async_trait]
impl songbird::EventHandler for Connection {
  async fn act(&self, event: &EventContext<'_>) -> Option<Event> {
    match event {
      EventContext::DriverConnect(_) => info!("voice connected"),
      EventContext::DriverReconnect(_) => info!("voice reconnected"),
      EventContext::DriverDisconnect(data) => {
        error!("voice disconnected: {:?} {:?}", data.kind, data.reason)
      }
      _ => {}
    }
    None
  }
}

#[async_trait]
impl EventHandler for Bot {
  async fn ready(&self, ctx: Context, ready: Ready) {
    info!("signed in as {}", ready.user.name);
    let command = |name, description| {
      CreateCommand::new(name)
        .description(description)
        .contexts(vec![InteractionContext::Guild])
        .integration_types(vec![InstallationContext::Guild])
    };
    let commands = vec![
      command("play", "Play a YouTube link in your voice channel").add_option(
        CreateCommandOption::new(
          CommandOptionType::String,
          "link",
          "YouTube or YouTube Music link",
        )
        .required(true),
      ),
      command("sound", "Switch how the current song is sent").add_option(
        CreateCommandOption::new(CommandOptionType::String, "mode", "Sound mode")
          .required(true)
          .add_string_choice("Untouched", "untouched")
          .add_string_choice("Volume matched", "matched"),
      ),
      command("rejoin", "Reconnect to your voice channel"),
      command("stop", "Stop and leave"),
    ];
    if let Err(e) = Command::set_global_commands(&ctx.http, commands).await {
      error!("cannot register commands: {e}");
    }
  }

  async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
    let Interaction::Command(command) = interaction else {
      return;
    };
    if let Err(e) = command.defer(&ctx.http).await {
      return error!("cannot answer /{}: {e}", command.data.name);
    }
    let reply = self.run(&ctx, &command).await.unwrap_or_else(|e| {
      error!("/{} failed: {e}", command.data.name);
      format!("That didn't work: {e}")
    });
    let reply = EditInteractionResponse::new().content(reply);
    if let Err(e) = command.edit_response(&ctx.http, reply).await {
      error!("cannot answer /{}: {e}", command.data.name);
    }
  }
}

impl Bot {
  async fn run(&self, ctx: &Context, command: &CommandInteraction) -> Result<String> {
    let guild = command.guild_id.ok_or("use this in a server")?;
    let option = command
      .data
      .options
      .first()
      .and_then(|o| o.value.as_str())
      .unwrap_or_default();
    match command.data.name.as_str() {
      "play" => {
        let id = youtube::video_id(option).ok_or("that isn't a YouTube song link")?;
        let track = youtube::download(&self.http, id).await?;
        self.join(ctx, command, guild).await?;
        let call = self.voice.get(guild).ok_or("not connected")?;
        let handle = call
          .lock()
          .await
          .play_only(Track::from(Input::from(track.audio)));
        *self.playing.lock().unwrap() = Some(Playing {
          guild,
          handle,
          gain: track.gain,
        });
        Ok(format!("Playing **{}** untouched", track.title))
      }
      "sound" => {
        let playing = self.playing.lock().unwrap();
        let playing = playing
          .as_ref()
          .filter(|p| p.guild == guild)
          .ok_or("nothing is playing")?;
        // Songbird forwards the original Opus packets only at a volume of exactly 1.
        let (volume, name) = if option == "matched" {
          (playing.gain, "volume matched")
        } else {
          (1., "untouched")
        };
        playing.handle.set_volume(volume)?;
        Ok(format!("Sound is now {name}"))
      }
      "rejoin" => {
        self.voice.leave(guild).await?;
        self.join(ctx, command, guild).await?;
        Ok("Reconnected".into())
      }
      _ => {
        self.voice.remove(guild).await?;
        Ok("Stopped".into())
      }
    }
  }

  async fn join(&self, ctx: &Context, command: &CommandInteraction, guild: GuildId) -> Result<()> {
    let channel = ctx
      .cache
      .guild(guild)
      .and_then(|g| g.voice_states.get(&command.user.id)?.channel_id)
      .ok_or("join a voice channel first")?;
    let new = self.voice.get(guild).is_none();
    let call = self.voice.join(guild, channel).await?;
    if new {
      let mut call = call.lock().await;
      call.set_bitrate(Bitrate::Bits(256_000));
      for event in [
        CoreEvent::DriverConnect,
        CoreEvent::DriverReconnect,
        CoreEvent::DriverDisconnect,
      ] {
        call.add_global_event(event.into(), Connection);
      }
    }
    Ok(())
  }
}

#[tokio::main]
async fn main() -> Result<()> {
  tracing_subscriber::fmt()
    .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "jukebox=info".into()))
    .init();
  let path = std::env::args().nth(1).ok_or("usage: jukebox TOKEN_FILE")?;
  let token = std::fs::read_to_string(path)?;
  let voice = Songbird::serenity();
  let intents = GatewayIntents::GUILDS | GatewayIntents::GUILD_VOICE_STATES;
  let mut client = serenity::Client::builder(token.trim(), intents)
    .event_handler(Bot {
      http: youtube::http()?,
      voice: voice.clone(),
      playing: Mutex::default(),
    })
    .register_songbird_with(voice)
    .await?;
  client.start().await?;
  Ok(())
}
