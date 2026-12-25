mod music;
mod panel;
mod room;
mod youtube;

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use panel::Search;
use room::Room;
use serenity::all::{
  ActionRowComponent, AutocompleteChoice, ChannelId, Command, CommandInteraction,
  CommandOptionType, ComponentInteraction, ComponentInteractionDataKind, Context, CreateActionRow,
  CreateAutocompleteResponse, CreateCommand, CreateCommandOption, CreateEmbed,
  CreateInteractionResponse, CreateInteractionResponseFollowup, CreateInteractionResponseMessage,
  CreateMessage, EditInteractionResponse, EditMessage, EventHandler, GatewayIntents, GuildId, Http,
  HttpError, InstallationContext, Interaction, InteractionContext, MessageFlags, MessageId,
  ModalInteraction, Ready, UserId, VoiceState,
};
use serenity::async_trait;
use songbird::{SerenityInit, Songbird};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
type Panels = HashMap<GuildId, (ChannelId, MessageId)>;

const SEARCHES: usize = 50;

struct App {
  http: reqwest::Client,
  voice: Arc<Songbird>,
  rooms: Mutex<HashMap<GuildId, Arc<Room>>>,
  /// The message holding each server's player.
  panels: tokio::sync::Mutex<Panels>,
  /// Recent searches, which their result buttons refer to by number.
  searches: Mutex<BTreeMap<u64, Search>>,
  state: PathBuf,
}

impl App {
  fn room(self: &Arc<Self>, ctx: &Context, guild: GuildId) -> Arc<Room> {
    let mut rooms = self.rooms.lock().unwrap();
    rooms
      .entry(guild)
      .or_insert_with(|| {
        let file = self.state.join(format!("{guild}.json"));
        let room = Room::new(guild, self.voice.clone(), self.http.clone(), file);
        tokio::spawn(self.clone().keep_panel(ctx.http.clone(), room.clone()));
        room
      })
      .clone()
  }

  /// Updates the player message whenever something in it changes.
  async fn keep_panel(self: Arc<Self>, http: Arc<Http>, room: Arc<Room>) {
    let mut changes = room.watch();
    changes.mark_changed();
    while changes.changed().await.is_ok() {
      // Changes come in bursts, and Discord limits how often a message can be edited.
      tokio::time::sleep(Duration::from_millis(700)).await;
      changes.mark_unchanged();
      let mut panels = self.panels.lock().await;
      let Some((channel, message)) = panels.get(&room.guild).copied() else {
        continue;
      };
      let (embed, rows) = panel::player(&room.view());
      let edit = EditMessage::new().embed(embed).components(rows);
      let code = match channel.edit_message(&http, message, edit).await {
        Ok(_) => continue,
        Err(serenity::Error::Http(HttpError::UnsuccessfulRequest(e))) => e.error.code,
        Err(e) => {
          warn!("cannot update the player: {e}");
          continue;
        }
      };
      match code {
        // Discord limits edits to messages older than an hour, so a new one takes over.
        30046 => {
          if let Err(e) = self.post(&http, &mut panels, &room, channel).await {
            warn!("cannot replace the player: {e}");
          }
        }
        // Someone deleted the message or its channel.
        10003 | 10008 => {
          panels.remove(&room.guild);
          self.save(&panels);
        }
        _ => warn!("cannot update the player: Discord error {code}"),
      }
    }
  }

  fn save(&self, panels: &Panels) {
    if let Err(e) = room::write(&self.state.join("panels.json"), panels) {
      error!("cannot save the player's place: {e}");
    }
  }

  /// Posts the player, removing the server's earlier one.
  async fn post(
    &self,
    http: &Http,
    panels: &mut Panels,
    room: &Room,
    channel: ChannelId,
  ) -> Result<()> {
    let (embed, rows) = panel::player(&room.view());
    let message = CreateMessage::new()
      .embed(embed)
      .components(rows)
      .flags(MessageFlags::SUPPRESS_NOTIFICATIONS);
    let message = channel.send_message(http, message).await.map_err(|e| {
      warn!("cannot post the player in {channel}: {e}");
      "I can't post here. Give me the View Channel, Send Messages and Embed Links permissions."
    })?;
    if let Some((channel, message)) = panels.insert(room.guild, (channel, message.id)) {
      let _ = channel.delete_message(http, message).await;
    }
    self.save(panels);
    Ok(())
  }

  fn remember(&self, search: Search) -> u64 {
    let mut searches = self.searches.lock().unwrap();
    let id = searches.last_key_value().map_or(0, |(id, _)| id + 1);
    searches.insert(id, search);
    if searches.len() > SEARCHES {
      searches.pop_first();
    }
    id
  }

  async fn command(self: &Arc<Self>, ctx: &Context, command: &CommandInteraction) -> Result<()> {
    command.defer_ephemeral(&ctx.http).await?;
    let guild = command.guild_id.ok_or("Use this in a server")?;
    let room = self.room(ctx, guild);
    let mut reply = "The player is in this channel now.".into();
    let mut move_here = true;
    if command.data.name == "play" {
      let song = command.data.options.first().and_then(|o| o.value.as_str());
      let song = song.unwrap_or_default();
      let songs = match song.strip_prefix("id:") {
        Some(id) => vec![music::lookup(&self.http, id).await?],
        None => music::link(&self.http, song)
          .await?
          .ok_or("Choose one of the suggested songs, or use Add song in the player")?,
      };
      reply = format!(
        "Added {}",
        songs.first().map_or("nothing", |s| s.title.as_str())
      );
      let channel = voice_channel(ctx, guild, command.user.id);
      room.add(songs, false, channel).await?;
      move_here = !self.panels.lock().await.contains_key(&guild);
    }
    if move_here {
      let mut panels = self.panels.lock().await;
      self
        .post(&ctx.http, &mut panels, &room, command.channel_id)
        .await?;
    }
    let reply = EditInteractionResponse::new().content(reply);
    command.edit_response(&ctx.http, reply).await?;
    Ok(())
  }

  async fn suggest(&self, ctx: &Context, command: &CommandInteraction) -> Result<()> {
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
        let value = format!("id:{}", song.id);
        choices.push(AutocompleteChoice::new(panel::clip(&label, 100), value));
      }
    }
    let reply = CreateAutocompleteResponse::new().set_choices(choices);
    let reply = CreateInteractionResponse::Autocomplete(reply);
    Ok(command.create_response(&ctx.http, reply).await?)
  }

  async fn searched(self: &Arc<Self>, ctx: &Context, modal: &ModalInteraction) -> Result<()> {
    // A search started from earlier results replaces them.
    if modal.data.custom_id == "again" {
      modal.defer(&ctx.http).await?;
    } else {
      modal.defer_ephemeral(&ctx.http).await?;
    }
    let guild = modal.guild_id.ok_or("Use this in a server")?;
    let rows = modal.data.components.iter().flat_map(|r| &r.components);
    let query = rows.filter_map(|c| match c {
      ActionRowComponent::InputText(input) => input.value.as_deref(),
      _ => None,
    });
    let query = query.map(str::trim).find(|q| !q.is_empty());
    let query = query.ok_or("Type something to search for")?;
    let search = Search::new(&self.http, query, "songs").await?;
    let id = self.remember(search.clone());
    let reply = results(&search, id, &self.room(ctx, guild));
    modal.edit_response(&ctx.http, reply).await?;
    Ok(())
  }

  async fn component(self: &Arc<Self>, ctx: &Context, used: &ComponentInteraction) -> Result<()> {
    let guild = used.guild_id.ok_or("Use this in a server")?;
    let room = self.room(ctx, guild);
    let mut parts = used.data.custom_id.split(':');
    let action = parts.next().unwrap_or_default();
    let id = parts.next().and_then(|p| p.parse::<u64>().ok());
    let id = id.unwrap_or_default();
    let channel = voice_channel(ctx, guild, used.user.id);
    match action {
      "search" | "again" => {
        let reply = CreateInteractionResponse::Modal(panel::search_box(action.into()));
        return Ok(used.create_response(&ctx.http, reply).await?);
      }
      "recent" => {
        let search = Search::recent(room.recent());
        let id = self.remember(search.clone());
        let (heading, embeds, rows) = search.show(id, &room);
        return whisper(ctx, used, heading, embeds, rows).await;
      }
      "song" => {
        let ComponentInteractionDataKind::StringSelect { values } = &used.data.kind else {
          return Ok(());
        };
        let entry = values.first().and_then(|v| room.find(v.parse().ok()?));
        let entry = entry.ok_or("That song is no longer in the queue")?;
        let (text, rows) = panel::choices(&entry);
        whisper(ctx, used, text, Vec::new(), rows).await?;
        // Redrawing the player clears the choice left in its menu.
        room.changed();
        return Ok(());
      }
      _ => used.defer(&ctx.http).await?,
    }
    match action {
      "previous" => room.previous(),
      "toggle" => room.toggle(channel).await?,
      "skip" => room.skip(),
      "stop" => room.stop().await,
      "reconnect" => room.reconnect().await?,
      "now" | "next" | "last" | "remove" => {
        let entry = room.find(id);
        let entry = entry.ok_or("That song is no longer in the queue")?;
        let done = match action {
          "now" => {
            room.jump(id);
            "Playing"
          }
          "next" => {
            room.reorder(id, true);
            "Playing next:"
          }
          "last" => {
            room.reorder(id, false);
            "Moved to the end:"
          }
          _ => {
            room.remove(id);
            "Removed"
          }
        };
        let reply = EditInteractionResponse::new()
          .content(format!("{done} {}", entry.song.title))
          .components(Vec::new());
        used.edit_response(&ctx.http, reply).await?;
      }
      _ => {
        let search = self.searches.lock().unwrap().get(&id).cloned();
        let mut search = search.ok_or("These results have expired. Search again.")?;
        match action {
          "add" => {
            let index = parts.next().and_then(|p| p.parse::<usize>().ok());
            let index = index.unwrap_or_default();
            let songs = match search.page.songs.get(index) {
              Some(song) => vec![song.clone()],
              None => {
                let album = search.page.albums.get(index).ok_or("Search again")?;
                music::album_songs(&self.http, &album.id).await?
              }
            };
            room.add(songs, false, channel).await?;
          }
          "more" => search.more(&self.http).await?,
          tab => search = Search::new(&self.http, &search.query, tab).await?,
        }
        self.searches.lock().unwrap().insert(id, search.clone());
        let reply = results(&search, id, &room);
        used.edit_response(&ctx.http, reply).await?;
      }
    }
    Ok(())
  }
}

fn results(search: &Search, id: u64, room: &Room) -> EditInteractionResponse {
  let (heading, embeds, rows) = search.show(id, room);
  EditInteractionResponse::new()
    .content(heading)
    .embeds(embeds)
    .components(rows)
}

/// Answers so that only the person who clicked sees it.
async fn whisper(
  ctx: &Context,
  used: &ComponentInteraction,
  text: String,
  embeds: Vec<CreateEmbed>,
  rows: Vec<CreateActionRow>,
) -> Result<()> {
  let reply = CreateInteractionResponseMessage::new()
    .content(text)
    .embeds(embeds)
    .components(rows)
    .ephemeral(true);
  let reply = CreateInteractionResponse::Message(reply);
  Ok(used.create_response(&ctx.http, reply).await?)
}

fn voice_channel(ctx: &Context, guild: GuildId, user: UserId) -> Option<ChannelId> {
  let guild = ctx.cache.guild(guild)?;
  guild.voice_states.get(&user)?.channel_id
}

struct Handler(Arc<App>);

#[async_trait]
impl EventHandler for Handler {
  async fn ready(&self, ctx: Context, ready: Ready) {
    info!("signed in as {}", ready.user.name);
    let command = |name, description| {
      CreateCommand::new(name)
        .description(description)
        .contexts(vec![InteractionContext::Guild])
        .integration_types(vec![InstallationContext::Guild])
    };
    let song = CreateCommandOption::new(CommandOptionType::String, "song", "Song name or link")
      .required(true)
      .set_autocomplete(true);
    let commands = vec![
      command("player", "Put the player in this channel"),
      command("play", "Add a song").add_option(song),
    ];
    if let Err(e) = Command::set_global_commands(&ctx.http, commands).await {
      error!("cannot register the commands: {e}");
    }
    let guilds: Vec<_> = self.0.panels.lock().await.keys().copied().collect();
    for guild in guilds {
      self.0.room(&ctx, guild);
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
      self.0.room(&ctx, guild).presence(channel, alone).await;
    }
  }

  async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
    let result = match &interaction {
      Interaction::Command(command) => self.0.command(&ctx, command).await,
      Interaction::Autocomplete(command) => self.0.suggest(&ctx, command).await,
      Interaction::Component(used) => self.0.component(&ctx, used).await,
      Interaction::Modal(modal) => self.0.searched(&ctx, modal).await,
      _ => return,
    };
    let Err(e) = result else { return };
    warn!("cannot answer: {e}");
    let reply = CreateInteractionResponseFollowup::new()
      .content(e.to_string())
      .ephemeral(true);
    let _ = match &interaction {
      Interaction::Command(command) => command.create_followup(&ctx.http, reply).await,
      Interaction::Component(used) => used.create_followup(&ctx.http, reply).await,
      Interaction::Modal(modal) => modal.create_followup(&ctx.http, reply).await,
      _ => return,
    };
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
    rooms: Mutex::default(),
    panels: tokio::sync::Mutex::new(room::read(&state.join("panels.json"))),
    searches: Mutex::default(),
    state,
  });
  let intents = GatewayIntents::GUILDS | GatewayIntents::GUILD_VOICE_STATES;
  let mut client = serenity::Client::builder(token.trim(), intents)
    .event_handler(Handler(app))
    .register_songbird_with(voice)
    .await?;
  Ok(client.start().await?)
}
