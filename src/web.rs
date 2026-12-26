//! The player page and its socket.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{Query, State, WebSocketUpgrade};
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use serde::Deserialize;
use serde_json::{Value, json};
use serenity::all::{ChannelId, GuildId, UserId};
use tokio::sync::{OnceCell, mpsc};
use tracing::warn;

use crate::music::{self, Page, Song};
use crate::room::{Person, Room};
use crate::{App, Result, lyrics, youtube};

#[derive(Deserialize)]
struct Access {
  instance: String,
}

/// Someone with the player open.
struct Viewer {
  app: Arc<App>,
  guild: GuildId,
  instance: String,
  person: OnceCell<(UserId, Person)>,
}

impl Viewer {
  async fn users(&self) -> Result<Vec<UserId>> {
    Ok(instance(&self.app, &self.instance).await?.users)
  }

  /// Discord tells who has the player open but not whose page this is, so it belongs to the one
  /// person without a matched page.
  async fn person(&self) -> Option<&(UserId, Person)> {
    let found = self.person.get_or_try_init(async || {
      let users = self.users().await?;
      let user = {
        let mut viewers = self.app.viewers.lock().unwrap();
        let mut new = users.iter().filter(|user| !viewers.contains(user));
        let user = match (new.next(), new.next()) {
          (Some(user), None) => *user,
          _ if users.len() == 1 => users[0],
          _ => return Err("cannot tell people apart yet".into()),
        };
        viewers.insert(user);
        user
      };
      let ctx = self.app.ctx.get().ok_or("still starting")?;
      let member = ctx.http.get_member(self.guild, user).await?;
      crate::Result::Ok((user, Person::from(&member)))
    });
    found
      .await
      .inspect_err(|e| warn!("unknown viewer: {e}"))
      .ok()
  }

  async fn voice_channel(&self) -> Option<ChannelId> {
    let channel = |user: UserId| self.app.voice_channel(self.guild, user);
    match self.person().await {
      Some((user, _)) => channel(*user),
      None => self.users().await.ok()?.into_iter().find_map(channel),
    }
  }
}

impl Drop for Viewer {
  fn drop(&mut self) {
    if let Some((user, _)) = self.person.get() {
      self.app.viewers.lock().unwrap().remove(user);
    }
  }
}

#[derive(Deserialize)]
struct Call {
  /// Returned with the reply, so the page knows which call it answers.
  id: u64,
  #[serde(flatten)]
  request: Request,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Request {
  Search {
    query: String,
    tab: String,
    next: Option<String>,
  },
  Suggest {
    query: String,
  },
  Album {
    album: String,
  },
  Artist {
    artist: String,
  },
  Playlist {
    playlist: String,
    next: Option<String>,
  },
  Lyrics {
    song: Song,
  },
  Add {
    songs: Vec<Song>,
    next: bool,
  },
  Toggle,
  Skip,
  Previous,
  Seek {
    seconds: f64,
  },
  Remove {
    entries: Vec<u64>,
  },
  Restore {
    entries: Vec<u64>,
  },
  Move {
    entry: u64,
    before: Option<u64>,
  },
  Jump {
    entry: u64,
  },
  Reconnect,
  Stop,
}

pub fn router(app: Arc<App>) -> Router {
  const STYLE: &str = include_str!("../web/style.css");
  const SCRIPT: &str = include_str!("../web/app.js");
  let file = |kind: &'static str, body: &'static str| {
    get(move || async move { ([(CONTENT_TYPE, kind)], body) })
  };
  // Discord has browsers keep files for hours, so their addresses change with their contents.
  let mut hasher = DefaultHasher::new();
  (STYLE, SCRIPT).hash(&mut hasher);
  let version = format!("{:x}", hasher.finish());
  let page = include_str!("../web/index.html").replace("VERSION", &version);
  Router::new()
    .route("/", get(move || async move { Html(page) }))
    .route("/style.css", file("text/css", STYLE))
    .route("/app.js", file("text/javascript", SCRIPT))
    .route("/ws", get(socket))
    .with_state(app)
}

async fn socket(
  State(app): State<Arc<App>>,
  Query(access): Query<Access>,
  upgrade: WebSocketUpgrade,
) -> Response {
  let found = instance(&app, &access.instance).await;
  let place = found.and_then(|i| {
    let guild = i.location.guild_id.ok_or("opened outside a server")?;
    Ok((guild, i.location.channel_id))
  });
  match place {
    Ok((guild, channel)) => upgrade
      .max_message_size(1024 * 1024)
      .on_upgrade(move |socket| run(app, guild, channel, access.instance, socket)),
    Err(e) => {
      warn!("refused a player: {e}");
      StatusCode::FORBIDDEN.into_response()
    }
  }
}

/// A running player, which people in the same channel share.
#[derive(Deserialize)]
struct Instance {
  location: Location,
  users: Vec<UserId>,
}

#[derive(Deserialize)]
struct Location {
  guild_id: Option<GuildId>,
  channel_id: Option<ChannelId>,
}

/// The page cannot be trusted about where it runs, so Discord is asked instead.
async fn instance(app: &App, id: &str) -> Result<Instance> {
  if !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
    return Err("malformed instance".into());
  }
  let ctx = app.ctx.get().ok_or("still starting")?;
  let application = ctx.http.application_id().ok_or("still starting")?;
  let url =
    format!("https://discord.com/api/v10/applications/{application}/activity-instances/{id}");
  let request = app
    .http
    .get(url)
    .header("Authorization", ctx.http.token())
    .header("User-Agent", "DiscordBot (eddy, 0.1)");
  Ok(request.send().await?.error_for_status()?.json().await?)
}

async fn run(
  app: Arc<App>,
  guild: GuildId,
  opened: Option<ChannelId>,
  instance: String,
  mut socket: WebSocket,
) {
  let viewer = Arc::new(Viewer {
    app: app.clone(),
    guild,
    instance,
    person: OnceCell::new(),
  });
  let early = viewer.clone();
  tokio::spawn(async move {
    let _ = early.person().await;
  });
  let room = app.room(guild);
  let mut changes = room.watch();
  changes.mark_changed();
  let mut listed = None;
  let (replies, mut inbox) = mpsc::channel::<Value>(16);
  // Keeps proxies from closing a quiet socket and notices closed tabs.
  let mut ping = tokio::time::interval(Duration::from_secs(20));
  loop {
    let sent = tokio::select! {
      message = socket.recv() => {
        let Some(Ok(message)) = message else { return };
        let Message::Text(text) = message else { continue };
        let Ok(call) = serde_json::from_str::<Call>(&text) else { continue };
        let (viewer, room, replies) = (viewer.clone(), room.clone(), replies.clone());
        tokio::spawn(async move {
          let reply = match handle(&viewer, &room, call.request).await {
            Ok(result) => json!({"id": call.id, "result": result}),
            Err(e) => json!({"id": call.id, "error": e.to_string()}),
          };
          let _ = replies.send(reply).await;
        });
        continue;
      }
      Some(reply) = inbox.recv() => socket.send(Message::text(reply.to_string())).await,
      Ok(()) = changes.changed() => {
        let first = listed.is_none();
        let mut state = room.snapshot(&mut listed);
        if first && let Some(ctx) = app.ctx.get() {
          state["face"] = json!(ctx.cache.current_user().face());
        }
        // Until the music starts, the call is the one the player was opened in.
        let channel = room.channel().or(opened);
        let people = channel.map(|c| app.people(guild, c)).unwrap_or_default();
        let named = channel.filter(|_| room.channel().is_some() || !people.is_empty());
        state["channel"] = json!(named.and_then(|c| app.channel_name(guild, c)));
        state["people"] = json!(people);
        socket.send(Message::text(state.to_string())).await
      },
      _ = ping.tick() => socket.send(Message::Ping(Default::default())).await,
    };
    if sent.is_err() {
      return;
    }
  }
}

async fn handle(viewer: &Viewer, room: &Arc<Room>, request: Request) -> Result<Value> {
  let person = async || viewer.person().await.map(|(_, person)| person.clone());
  let http = &viewer.app.http;
  match request {
    Request::Search { query, tab, next } => {
      let next = next.as_deref();
      let page = if query.starts_with("https://") {
        link(http, &query, next).await?
      } else {
        music::search(http, &query, &tab, next).await?
      };
      return Ok(json!(page));
    }
    Request::Suggest { query } => return Ok(json!(music::suggest(http, &query).await?)),
    Request::Album { album } => return Ok(json!(music::album(http, &album).await?)),
    Request::Artist { artist } => return Ok(json!(music::artist(http, &artist).await?)),
    Request::Playlist { playlist, next } => {
      return Ok(json!(
        music::playlist(http, &playlist, next.as_deref()).await?
      ));
    }
    Request::Lyrics { song } => return Ok(json!(lyrics::lyrics(http, &song).await)),
    Request::Add { songs, next } => {
      return room
        .add(songs, next, viewer.voice_channel().await, person().await)
        .await;
    }
    Request::Toggle => room.toggle(viewer.voice_channel().await).await?,
    Request::Skip => room.skip(),
    Request::Previous => room.previous()?,
    Request::Seek { seconds } => room.seek(seconds)?,
    Request::Remove { entries } => room.remove(&entries),
    Request::Restore { entries } => room.restore(&entries),
    Request::Move { entry, before } => room.reorder(entry, before, person().await),
    Request::Jump { entry } => {
      room.jump(entry, person().await);
      if room.channel().is_none() {
        room.toggle(viewer.voice_channel().await).await?;
      }
    }
    Request::Reconnect => room.reconnect().await?,
    Request::Stop => room.stop().await,
  }
  Ok(Value::Null)
}

/// Opens a pasted song or playlist link.
async fn link(http: &reqwest::Client, query: &str, next: Option<&str>) -> Result<Page> {
  let list = query.split_once("list=").map(|(_, list)| {
    let id = list.split(['&', '#']).next().unwrap_or_default();
    format!("VL{id}")
  });
  let Some(video) = youtube::video_id(query) else {
    let list = list.ok_or("That link isn't a YouTube song or playlist")?;
    let page = music::playlist(http, &list, next).await;
    let page = page.ok().filter(|page| !page.songs.is_empty());
    return page.ok_or("That playlist is private, empty or can't be opened".into());
  };
  // A song opened from a playlist links to both.
  let playlist = async {
    music::playlist(http, list.as_deref()?, None)
      .await
      .ok()?
      .heading
  };
  let (song, playlist) = tokio::join!(music::lookup(http, video), playlist);
  Ok(Page {
    songs: vec![song?],
    tiles: playlist.into_iter().collect(),
    ..Page::default()
  })
}
