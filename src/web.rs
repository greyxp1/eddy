//! The player page and its socket.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{Query, State, WebSocketUpgrade};
use axum::http::StatusCode;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::Deserialize;
use serde_json::{Value, json};
use serenity::all::{GuildId, UserId};
use tokio::sync::mpsc;
use tracing::warn;

use crate::music::{self, Page, Song};
use crate::room::Room;
use crate::{App, Result, youtube};

/// A player's credentials: a Discord activity instance or a private browser link.
#[derive(Deserialize)]
struct Access {
  instance: Option<String>,
  key: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Request {
  Search {
    query: String,
    tab: String,
    next: Option<String>,
    id: u64,
  },
  Suggest {
    query: String,
    id: u64,
  },
  Album {
    album: String,
    id: u64,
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
    entry: u64,
  },
  Move {
    entry: u64,
    before: Option<u64>,
  },
  Jump {
    entry: u64,
  },
  Matched {
    on: bool,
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
    .route("/ws", get(socket))
    .with_state(app)
}

async fn socket(
  State(app): State<Arc<App>>,
  Query(access): Query<Access>,
  upgrade: WebSocketUpgrade,
) -> Response {
  match authorize(&app, access).await {
    Ok((guild, users)) => upgrade
      .max_message_size(1024 * 1024)
      .on_upgrade(move |socket| run(app, guild, users, socket)),
    Err(e) => {
      warn!("refused a player: {e}");
      StatusCode::FORBIDDEN.into_response()
    }
  }
}

async fn authorize(app: &App, access: Access) -> Result<(GuildId, Vec<UserId>)> {
  if let Some(key) = access.key {
    let (guild, user) = app.link(&key).ok_or("expired link")?;
    return Ok((guild, vec![user]));
  }
  let instance = access.instance.ok_or("no credentials")?;
  if !instance
    .bytes()
    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
  {
    return Err("malformed instance".into());
  }
  // The page cannot be trusted to name its server, so Discord confirms the instance.
  let ctx = app.ctx.get().ok_or("still starting")?;
  let application = ctx.http.application_id().ok_or("still starting")?;
  let reply: Value = app
    .http
    .get(format!(
      "https://discord.com/api/v10/applications/{application}/activity-instances/{instance}"
    ))
    .header("Authorization", ctx.http.token())
    .header("User-Agent", "DiscordBot (jukebox, 0.1)")
    .send()
    .await?
    .error_for_status()?
    .json()
    .await?;
  let guild = reply["location"]["guild_id"]
    .as_str()
    .ok_or("not in a server")?
    .parse()?;
  let users = reply["users"].as_array().into_iter().flatten();
  let users = users.filter_map(|u| u.as_str()?.parse().ok()).collect();
  Ok((guild, users))
}

async fn run(app: Arc<App>, guild: GuildId, users: Vec<UserId>, mut socket: WebSocket) {
  let room = app.room(guild);
  let mut changes = room.watch();
  changes.mark_changed();
  let (replies, mut inbox) = mpsc::channel::<Value>(16);
  // Discord's proxy closes quiet sockets.
  let mut ping = tokio::time::interval(Duration::from_secs(20));
  loop {
    let sent = tokio::select! {
      message = socket.recv() => {
        let Some(Ok(message)) = message else { return };
        let Message::Text(text) = message else { continue };
        let Ok(request) = serde_json::from_str::<Request>(&text) else { continue };
        let (app, room, users, replies) = (app.clone(), room.clone(), users.clone(), replies.clone());
        tokio::spawn(async move {
          let reply = match handle(&app, &room, &users, request).await {
            Ok(Some(reply)) => reply,
            Ok(None) => return,
            Err(e) => json!({"type": "error", "message": e.to_string()}),
          };
          let _ = replies.send(reply).await;
        });
        continue;
      }
      Some(reply) = inbox.recv() => socket.send(Message::text(reply.to_string())).await,
      Ok(()) = changes.changed() => socket.send(Message::text(room.snapshot().to_string())).await,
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
  users: &[UserId],
  request: Request,
) -> Result<Option<Value>> {
  let channel = || {
    users
      .iter()
      .find_map(|user| app.voice_channel(room.guild, *user))
  };
  let results = |id: u64, page: Page| Ok(Some(json!({"type": "results", "id": id, "page": page})));
  match request {
    Request::Search {
      query,
      tab,
      next,
      id,
    } => {
      let page = match link(&app.http, &query).await? {
        Some(songs) => Page {
          songs,
          ..Page::default()
        },
        None => music::search(&app.http, &query, &tab, next.as_deref()).await?,
      };
      return results(id, page);
    }
    Request::Suggest { query, id } => {
      let suggestions = music::suggest(&app.http, &query).await?;
      return Ok(Some(
        json!({"type": "suggestions", "id": id, "suggestions": suggestions}),
      ));
    }
    Request::Album { album, id } => {
      let songs = music::album_songs(&app.http, &album).await?;
      return results(
        id,
        Page {
          songs,
          ..Page::default()
        },
      );
    }
    Request::Add { songs, next } => room.add(songs, next, channel()).await?,
    Request::Toggle => room.toggle(channel()).await?,
    Request::Skip => room.skip(),
    Request::Previous => room.previous()?,
    Request::Seek { seconds } => room.seek(seconds)?,
    Request::Remove { entry } => room.remove(entry),
    Request::Move { entry, before } => room.reorder(entry, before),
    Request::Jump { entry } => room.jump(entry),
    Request::Matched { on } => room.set_matched(on),
    Request::Reconnect => room.reconnect().await?,
    Request::Stop => room.stop().await,
  }
  Ok(None)
}

/// Reads a pasted song or playlist link.
pub async fn link(http: &reqwest::Client, query: &str) -> Result<Option<Vec<Song>>> {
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
