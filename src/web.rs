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
use serenity::all::GuildId;
use tokio::sync::mpsc;

use crate::music::{self, Page, Song};
use crate::room::Room;
use crate::{App, Result, youtube};

#[derive(Deserialize)]
struct Access {
  key: String,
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
      "/manifest.json",
      file(
        "application/manifest+json",
        include_str!("../web/manifest.json"),
      ),
    )
    .route(
      "/icon.svg",
      file("image/svg+xml", include_str!("../web/icon.svg")),
    )
    .route("/ws", get(socket))
    .with_state(app)
}

async fn socket(
  State(app): State<Arc<App>>,
  Query(access): Query<Access>,
  upgrade: WebSocketUpgrade,
) -> Response {
  let Some(guild) = app.server(&access.key) else {
    return StatusCode::FORBIDDEN.into_response();
  };
  upgrade
    .max_message_size(1024 * 1024)
    .on_upgrade(move |socket| run(app, guild, socket))
}

async fn run(app: Arc<App>, guild: GuildId, mut socket: WebSocket) {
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
        let Ok(request) = serde_json::from_str::<Request>(&text) else { continue };
        let (app, room, replies) = (app.clone(), room.clone(), replies.clone());
        tokio::spawn(async move {
          let reply = match handle(&app, &room, request).await {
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

async fn handle(app: &App, room: &Arc<Room>, request: Request) -> Result<Option<Value>> {
  let channel = || app.voice_channel(room.guild);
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
    Request::Reconnect => room.reconnect().await?,
    Request::Stop => room.stop().await,
  }
  Ok(None)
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
