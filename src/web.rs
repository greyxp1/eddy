//! The player page and its socket.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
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

use crate::lyrics::Sheet;
use crate::music::{self, Page, Song};
use crate::room::{Notice, Person, Room};
use crate::{App, Result, youtube};

#[derive(Deserialize)]
struct Access {
  instance: String,
  /// Who the page was matched to before.
  known: Option<UserId>,
}

static PAGES: AtomicU64 = AtomicU64::new(0);

/// Someone with the player open.
struct Viewer {
  page: u64,
  known: Option<UserId>,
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
  /// person without a matched page. Pages remember the answer for when several return together.
  async fn person(&self) -> Option<&(UserId, Person)> {
    let found = self.person.get_or_try_init(async || {
      let users = self.users().await?;
      let user = {
        let mut viewers = self.app.viewers.lock().unwrap();
        let mut new = users.iter().filter(|user| !viewers.contains(user));
        let known = self.known.filter(|user| users.contains(user));
        let user = match (known, new.next(), new.next()) {
          (Some(user), ..) => user,
          (_, Some(user), None) => *user,
          _ if users.len() == 1 => users[0],
          _ => return Err("cannot tell people apart yet".into()),
        };
        viewers.push(user);
        user
      };
      let ctx = self.app.ctx.get().ok_or("still starting")?;
      let member = ctx.http.get_member(self.guild, user).await;
      let member = member.inspect_err(|_| self.app.release(user))?;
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
      self.app.release(*user);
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
  Toggle {
    /// Whether they want it paused, so that two people pausing together do not resume it.
    paused: Option<bool>,
  },
  Skip {
    entry: Option<u64>,
  },
  Previous,
  Back {
    entry: u64,
  },
  Seek {
    seconds: f64,
    entry: Option<u64>,
  },
  Remove {
    entries: Vec<u64>,
  },
  Filter {
    /// Chosen or no longer chosen, or nobody to play everyone's songs.
    person: Option<UserId>,
  },
  Shuffle {
    on: bool,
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
      .on_upgrade(move |socket| run(app, guild, channel, access, socket)),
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
  access: Access,
  mut socket: WebSocket,
) {
  let viewer = Arc::new(Viewer {
    page: PAGES.fetch_add(1, Ordering::Relaxed),
    app: app.clone(),
    guild,
    instance: access.instance,
    known: access.known,
    person: OnceCell::new(),
  });
  let room = app.room(guild);
  let mut changes = room.watch();
  changes.mark_changed();
  let mut notices = room.notices.subscribe();
  let mut listed = None;
  let (replies, mut inbox) = mpsc::channel::<Value>(16);
  let (early, shown) = (viewer.clone(), room.clone());
  tokio::spawn(async move {
    if early.person().await.is_some() {
      shown.changed();
    }
  });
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
          let reply = match handle(&viewer, &room, call.request, call.id, &replies).await {
            Ok(result) => json!({"id": call.id, "result": result}),
            Err(e) => json!({"id": call.id, "error": e.to_string()}),
          };
          let _ = replies.send(reply).await;
        });
        continue;
      }
      Some(reply) = inbox.recv() => socket.send(Message::text(reply.to_string())).await,
      Ok(notice) = notices.recv() => {
        if notice.page == viewer.page {
          continue;
        }
        let notice = json!({"type": "notice", "by": notice.by, "text": notice.text, "entries": notice.entries, "back": notice.back});
        socket.send(Message::text(notice.to_string())).await
      },
      Ok(()) = changes.changed() => {
        let first = listed.is_none();
        let mut state = room.snapshot(&mut listed);
        if first && let Some(ctx) = app.ctx.get() {
          state["face"] = json!(ctx.cache.current_user().face());
        }
        // Tells the bot who this is when several players reconnect at once.
        state["known"] = json!(viewer.person.get().map(|(user, _)| user));
        state["shuffle"] = json!(viewer.person.get().map(|(user, _)| room.shuffles(*user)));
        // Until the music starts, the call is the one the player was opened in.
        // It can also be opened from a text channel during a call.
        let caller = viewer.person.get().and_then(|(user, _)| app.voice_channel(guild, *user));
        let opened = opened.filter(|c| !app.people(guild, *c).is_empty());
        let channel = room.channel().or(caller).or(opened);
        let people = channel.map(|c| app.people(guild, c)).unwrap_or_default();
        state["channel"] = json!(channel.and_then(|c| app.channel_name(guild, c)));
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

async fn handle(
  viewer: &Viewer,
  room: &Arc<Room>,
  request: Request,
  id: u64,
  replies: &mpsc::Sender<Value>,
) -> Result<Value> {
  let person = async || viewer.person().await.map(|(_, person)| person.clone());
  let http = &viewer.app.http;
  let share = async |text: String, entries: Vec<u64>, back: Option<u64>| {
    let by = person().await;
    let _ = room.notices.send(Notice {
      page: viewer.page,
      by,
      text,
      entries,
      back,
    });
  };
  let tell = async |text: String, entries: Vec<u64>| share(text, entries, None).await;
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
    Request::Lyrics { song } => {
      let mut rx = viewer.app.lyrics(song)?;
      loop {
        let sheet = rx.borrow_and_update().clone();
        match sheet {
          Sheet::Loading => {}
          Sheet::Preview(lines) => replies.send(json!({"id": id, "preview": &*lines})).await?,
          Sheet::Ready(lines) => return Ok(json!(&*lines)),
          Sheet::Failed => return Err("Couldn't check all lyric sources".into()),
        }
        rx.changed().await?;
      }
    }
    Request::Add { songs, next } => {
      let first = songs.first().map(|song| song.title.clone());
      let added = room
        .add(songs, next, viewer.voice_channel().await, person().await)
        .await?;
      let count = added["entries"].as_array().map_or(0, Vec::len);
      let title = match first {
        Some(title) if count == 1 => title,
        _ => format!("{count} songs"),
      };
      if added["started"] == true {
        tell(format!("started {title}"), vec![]).await;
      } else if count > 1 {
        tell(format!("added {title}"), vec![]).await;
      } else if next {
        tell(format!("put {title} next"), vec![]).await;
      }
      return Ok(added);
    }
    Request::Toggle { paused } => {
      let title = room.title(None);
      let channel = viewer.voice_channel().await;
      if !room.toggle(paused, channel, person().await).await? {
        return Ok(Value::Null);
      }
      let done = match (title, room.paused()) {
        (None, _) => "started the music".into(),
        (Some(title), true) => format!("paused {title}"),
        (Some(title), false) => format!("resumed {title}"),
      };
      tell(done, vec![]).await;
    }
    Request::Skip { entry } => {
      let left = room.playing();
      let title = room.title(None);
      if room.skip(entry)
        && let Some(title) = title
      {
        share(format!("skipped {title}"), vec![], left).await;
      }
    }
    Request::Back { entry } => {
      room.back(entry, viewer.voice_channel().await).await?;
      if let Some(title) = room.title(None) {
        tell(format!("went back to {title}"), vec![]).await;
      }
    }
    Request::Previous => {
      let title = room.title(None);
      room.previous()?;
      if let (Some(old), Some(new)) = (title, room.title(None)) {
        let done = if old == new {
          "restarted"
        } else {
          "went back to"
        };
        tell(format!("{done} {new}"), vec![]).await;
      }
    }
    Request::Seek { seconds, entry } => {
      if !room.seek(seconds, entry)? {
        return Ok(Value::Null);
      }
      let seconds = seconds as u64;
      let place = format!("moved to {}:{:02}", seconds / 60, seconds % 60);
      tell(place, vec![]).await;
    }
    Request::Remove { entries } => {
      let mut titles = entries.iter().filter_map(|entry| room.title(Some(*entry)));
      let title = titles.next();
      let count = titles.count() + 1;
      room.remove(&entries);
      let done = match (title, count) {
        (None, _) => return Ok(Value::Null),
        (Some(title), 1) => format!("removed {title}"),
        (_, count) => format!("removed {count} songs"),
      };
      tell(done, entries).await;
    }
    Request::Filter { person: toggled } => {
      let Some(chosen) = room.filter(toggled) else {
        return Ok(Value::Null);
      };
      let by = person().await.map(|by| by.id);
      let done = match &chosen[..] {
        [] => "is playing everyone's songs".into(),
        [one] if Some(one.id) == by => "is playing only their own songs".into(),
        [rest @ .., last] => {
          let rest: Vec<_> = rest.iter().map(|p| p.name.as_str()).collect();
          let and = if rest.is_empty() { "" } else { " and " };
          format!(
            "is playing only songs from {}{and}{}",
            rest.join(", "),
            last.name
          )
        }
      };
      tell(done, vec![]).await;
    }
    Request::Shuffle { on } => {
      let person = person().await.ok_or("Couldn't tell who you are")?;
      if room.shuffle(person.id, on) {
        let done = if on {
          "shuffled their songs"
        } else {
          "put their songs back in order"
        };
        tell(done.into(), vec![]).await;
      }
    }
    Request::Restore { entries } => room.restore(&entries),
    Request::Move { entry, before } => {
      let title = room.title(Some(entry));
      room.reorder(entry, before, person().await);
      if let Some(title) = title {
        tell(format!("moved {title}"), vec![]).await;
      }
    }
    Request::Jump { entry } => {
      let left = room.playing();
      let title = room.title(Some(entry));
      room
        .jump(entry, viewer.voice_channel().await, person().await)
        .await?;
      if let Some(title) = title {
        share(format!("switched to {title}"), vec![], left).await;
      }
    }
    Request::Reconnect => {
      tell("is reconnecting the audio".into(), vec![]).await;
      room.reconnect().await?;
    }
    Request::Stop => {
      let left = room.playing();
      room.stop().await;
      if left.is_some() {
        share("stopped the music".into(), vec![], left).await;
      }
    }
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
