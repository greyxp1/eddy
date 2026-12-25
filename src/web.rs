//! The player page and its socket.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{Query, State, WebSocketUpgrade};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use ed25519_dalek::Signature;
use serde::Deserialize;
use serde_json::{Value, json};
use serenity::all::{GuildId, UserId};
use tokio::sync::mpsc;
use tracing::warn;

use crate::music::{self, Page, Song};
use crate::room::{Person, Room};
use crate::{App, Result, lyrics, youtube};

#[derive(Deserialize)]
struct Access {
  session: String,
}

/// What Discord vouches for about a request.
#[derive(Deserialize)]
struct Vouched {
  user_id: UserId,
  guild_id: Option<GuildId>,
  expires_at: u64,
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
    entry: u64,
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
  let file = |kind: &'static str, body: &'static str| {
    get(move || async move { ([(CONTENT_TYPE, kind), (CACHE_CONTROL, "no-cache")], body) })
  };
  Router::new()
    .route(
      "/",
      file(
        "text/html; charset=utf-8",
        include_str!("../web/index.html"),
      ),
    )
    .route(
      "/style.css",
      file("text/css", include_str!("../web/style.css")),
    )
    .route(
      "/app.js",
      file("text/javascript", include_str!("../web/app.js")),
    )
    .route(
      "/icon.svg",
      file("image/svg+xml", include_str!("../web/icon.svg")),
    )
    .route("/session", get(session))
    .route("/ws", get(socket))
    .with_state(app)
}

/// Exchanges Discord's signature, which only requests from inside Discord carry, for a session.
async fn session(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
  match vouched(&app, &headers) {
    Ok(secret) => secret.into_response(),
    Err(e) => {
      warn!("refused a player: {e}");
      StatusCode::FORBIDDEN.into_response()
    }
  }
}

fn vouched(app: &App, headers: &HeaderMap) -> Result<String> {
  let header = |name| {
    let value = headers.get(name).ok_or("not signed by Discord")?;
    Ok::<_, crate::Error>(BASE64_STANDARD.decode(value)?)
  };
  let payload = header("x-discord-proxy-payload")?;
  let signature = Signature::from_slice(&header("x-signature-ed25519")?)?;
  let key = app.key.get().ok_or("still starting")?;
  key.verify_strict(&payload, &signature)?;
  let vouched: Vouched = serde_json::from_slice(&payload)?;
  if SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() > vouched.expires_at {
    return Err("the signature has expired".into());
  }
  let guild = vouched.guild_id.ok_or("opened outside a server")?;
  app.new_session(guild, vouched.user_id)
}

async fn socket(
  State(app): State<Arc<App>>,
  Query(access): Query<Access>,
  upgrade: WebSocketUpgrade,
) -> Response {
  let Some((guild, user)) = app.take_session(&access.session) else {
    return StatusCode::FORBIDDEN.into_response();
  };
  upgrade
    .max_message_size(1024 * 1024)
    .on_upgrade(move |socket| run(app, guild, user, socket))
}

async fn person(app: &App, guild: GuildId, user: UserId) -> Option<Person> {
  let member = app.ctx.get()?.http.get_member(guild, user).await;
  let member = member.inspect_err(|e| warn!("cannot look up a member: {e}"));
  let member = member.ok()?;
  Some(Person {
    name: member.display_name().into(),
    avatar: member.face(),
  })
}

async fn run(app: Arc<App>, guild: GuildId, user: UserId, mut socket: WebSocket) {
  let person = person(&app, guild, user).await;
  let room = app.room(guild);
  let mut changes = room.watch();
  changes.mark_changed();
  let (replies, mut inbox) = mpsc::channel::<Value>(16);
  // Keeps proxies from closing a quiet socket and notices closed tabs.
  let mut ping = tokio::time::interval(Duration::from_secs(20));
  loop {
    let sent = tokio::select! {
      message = socket.recv() => {
        let Some(Ok(message)) = message else { return };
        let Message::Text(text) = message else { continue };
        let Ok(call) = serde_json::from_str::<Call>(&text) else { continue };
        let (app, room, replies) = (app.clone(), room.clone(), replies.clone());
        let person = person.clone();
        tokio::spawn(async move {
          let reply = match handle(&app, &room, user, person, call.request).await {
            Ok(result) => json!({"id": call.id, "result": result}),
            Err(e) => json!({"id": call.id, "error": e.to_string()}),
          };
          let _ = replies.send(reply).await;
        });
        continue;
      }
      Some(reply) = inbox.recv() => socket.send(Message::text(reply.to_string())).await,
      Ok(()) = changes.changed() => {
        let mut state = room.snapshot();
        state["channel"] = json!(room.channel().and_then(|c| app.channel_name(guild, c)));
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
  app: &App,
  room: &Arc<Room>,
  user: UserId,
  person: Option<Person>,
  request: Request,
) -> Result<Value> {
  let channel = || app.voice_channel(room.guild, user);
  let http = &app.http;
  match request {
    Request::Search { query, tab, next } => {
      let page = match link(http, &query).await? {
        Some(songs) => Page {
          songs,
          ..Page::default()
        },
        None => music::search(http, &query, &tab, next.as_deref()).await?,
      };
      return Ok(json!(page));
    }
    Request::Suggest { query } => return Ok(json!(music::suggest(http, &query).await?)),
    Request::Album { album } => return Ok(json!(music::album(http, &album).await?)),
    Request::Artist { artist } => return Ok(json!(music::artist(http, &artist).await?)),
    Request::Lyrics { song } => return Ok(json!(lyrics::lyrics(http, &song).await)),
    Request::Add { songs, next } => return room.add(songs, next, channel(), person).await,
    Request::Toggle => room.toggle(channel()).await?,
    Request::Skip => room.skip(),
    Request::Previous => room.previous()?,
    Request::Seek { seconds } => room.seek(seconds)?,
    Request::Remove { entries } => room.remove(&entries),
    Request::Restore { entry } => room.restore(entry),
    Request::Move { entry, before } => room.reorder(entry, before, person),
    Request::Jump { entry } => room.jump(entry, person),
    Request::Reconnect => room.reconnect().await?,
    Request::Stop => room.stop().await,
  }
  Ok(Value::Null)
}

/// Reads a pasted song or playlist link.
async fn link(http: &reqwest::Client, query: &str) -> Result<Option<Vec<Song>>> {
  if !query.starts_with("https://") {
    return Ok(None);
  }
  if let Some(id) = youtube::video_id(query) {
    return Ok(Some(vec![music::lookup(http, id).await?]));
  }
  let Some((_, list)) = query.split_once("list=") else {
    return Err("That link isn't a YouTube song or playlist".into());
  };
  let list = list.split('&').next().unwrap_or_default();
  Ok(Some(music::playlist(http, list).await?))
}
