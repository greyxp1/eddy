//! YouTube Music's catalogue, used signed out.

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Result;
use crate::youtube::{string, video_id};

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Song {
  pub id: String,
  pub title: String,
  pub artist: String,
  pub album: String,
  pub length: String,
  pub art: String,
  pub explicit: bool,
  pub video: bool,
  /// Play or view count as YouTube words it.
  pub plays: String,
}

impl Song {
  /// Matches other versions of the same song, so autoplay does not repeat it as a remix or live cut.
  pub fn key(&self) -> String {
    let title = self.title.split(['(', '[']).next().unwrap_or_default();
    let title = title.split(" - ").next().unwrap_or_default();
    let artist = self.artist.split([',', '&']).next().unwrap_or_default();
    format!("{}|{}", title.trim(), artist.trim()).to_lowercase()
  }

  pub fn seconds(&self) -> u64 {
    seconds(&self.length).unwrap_or_default()
  }
}

#[derive(Clone)]
pub struct Album {
  pub id: String,
  pub title: String,
  pub subtitle: String,
  pub art: String,
}

#[derive(Clone, Default)]
pub struct Page {
  pub songs: Vec<Song>,
  pub albums: Vec<Album>,
  pub next: Option<String>,
}

async fn api(http: &Client, endpoint: &str, mut body: Value) -> Result<Value> {
  body["context"] = json!({"client": {
    "clientName": "WEB_REMIX", "clientVersion": "1.20261220.01.00", "hl": "en"
  }});
  Ok(
    http
      .post(format!("https://music.youtube.com/youtubei/v1/{endpoint}"))
      .query(&[("prettyPrint", "false")])
      .header("Origin", "https://music.youtube.com")
      .json(&body)
      .send()
      .await?
      .error_for_status()?
      .json()
      .await?,
  )
}

pub async fn search(http: &Client, query: &str, tab: &str, next: Option<&str>) -> Result<Page> {
  let body = match next {
    Some(token) => json!({"continuation": token}),
    None => json!({"query": query, "params": match tab {
      "videos" => "EgWKAQIQAWoKEAkQChAFEAMQBA==",
      "albums" => "EgWKAQIYAWoKEAkQChAFEAMQBA==",
      _ => "EgWKAQIIAWoKEAkQBRAKEAMQBA==",
    }}),
  };
  let reply = api(http, "search", body).await?;
  let mut rows = Vec::new();
  collect(&reply, "musicResponsiveListItemRenderer", &mut rows);
  let mut page = Page {
    next: find(&reply, "nextContinuationData")
      .and_then(|v| v["continuation"].as_str())
      .or_else(|| find(&reply, "continuationCommand")?["token"].as_str())
      .map(Into::into),
    ..Page::default()
  };
  for row in rows {
    if tab == "albums" {
      page.albums.extend(album(row));
    } else {
      page.songs.extend(song(row));
    }
  }
  Ok(page)
}

/// Songs related to this one, starting with the song itself.
pub async fn radio(http: &Client, id: &str) -> Result<Vec<Song>> {
  let body = json!({"videoId": id, "playlistId": format!("RDAMVM{id}"), "isAudioOnly": true});
  let reply = api(http, "next", body).await?;
  let mut rows = Vec::new();
  collect(&reply, "playlistPanelVideoRenderer", &mut rows);
  Ok(
    rows
      .into_iter()
      .filter_map(|row| {
        let mut song = Song {
          id: row["videoId"].as_str()?.into(),
          title: text(&row["title"]),
          length: text(&row["lengthText"]),
          ..details(row)
        };
        byline(&mut song, &row["longBylineText"]);
        Some(song)
      })
      .collect(),
  )
}

pub async fn lookup(http: &Client, id: &str) -> Result<Song> {
  let songs = radio(http, id).await?;
  songs
    .into_iter()
    .find(|s| s.id == id)
    .ok_or_else(|| "YouTube Music doesn't have that song".into())
}

pub async fn playlist(http: &Client, id: &str) -> Result<Vec<Song>> {
  let reply = api(http, "browse", json!({"browseId": format!("VL{id}")})).await?;
  let mut rows = Vec::new();
  collect(&reply, "musicResponsiveListItemRenderer", &mut rows);
  Ok(rows.into_iter().filter_map(song).collect())
}

/// Reads a pasted song or playlist link.
pub async fn link(http: &Client, query: &str) -> Result<Option<Vec<Song>>> {
  if !query.starts_with("https://") {
    return Ok(None);
  }
  if let Some(id) = video_id(query) {
    return Ok(Some(vec![lookup(http, id).await?]));
  }
  let Some((_, list)) = query.split_once("list=") else {
    return Err("That link isn't a YouTube song or playlist".into());
  };
  let list = list.split('&').next().unwrap_or_default();
  Ok(Some(playlist(http, list).await?))
}

pub async fn album_songs(http: &Client, id: &str) -> Result<Vec<Song>> {
  let reply = api(http, "browse", json!({"browseId": id})).await?;
  // The album page lists music videos, while its playlist holds the album versions.
  let link = string(&reply["microformat"]["microformatDataRenderer"]["urlCanonical"]);
  let (_, list) = link
    .split_once("list=")
    .ok_or("That album has no playable songs")?;
  playlist(http, list).await
}

fn song(row: &Value) -> Option<Song> {
  let mut song = Song {
    id: row["playlistItemData"]["videoId"].as_str()?.into(),
    title: text(column(row, 0)),
    ..details(row)
  };
  byline(&mut song, column(row, 1));
  if song.length.is_empty() {
    // Playlists put the album and length in their own columns.
    song.album = text(column(row, 2));
    song.length =
      text(&row["fixedColumns"][0]["musicResponsiveListItemFixedColumnRenderer"]["text"]);
  }
  let plays = text(column(row, 2));
  if plays.ends_with("plays") {
    song.plays = plays;
  }
  Some(song)
}

fn album(row: &Value) -> Option<Album> {
  Some(Album {
    id: row["navigationEndpoint"]["browseEndpoint"]["browseId"]
      .as_str()?
      .into(),
    title: text(column(row, 0)),
    subtitle: text(column(row, 1)).replace(" • ", ", "),
    art: art(row),
  })
}

fn details(row: &Value) -> Song {
  Song {
    art: art(row),
    explicit: find(&row["badges"], "iconType").is_some_and(|v| v == "MUSIC_EXPLICIT_BADGE"),
    video: find(row, "musicVideoType").is_some_and(|v| v != "MUSIC_VIDEO_TYPE_ATV"),
    ..Song::default()
  }
}

/// Reads "artist • album • length" for songs and "channel • views • length" for videos.
fn byline(song: &mut Song, value: &Value) {
  let mut groups = vec![(String::new(), false)];
  for run in value["runs"].as_array().into_iter().flatten() {
    let text = string(&run["text"]);
    if text.trim() == "•" {
      groups.push(Default::default());
    } else if let Some(group) = groups.last_mut() {
      group.0 += text;
      group.1 |= find(run, "pageType").is_some_and(|v| v == "MUSIC_PAGE_TYPE_ALBUM");
    }
  }
  if groups.len() > 1 && matches!(groups[0].0.as_str(), "Song" | "Video") {
    groups.remove(0);
  }
  for (i, (text, album)) in groups.into_iter().enumerate() {
    if i == 0 {
      song.artist = text;
    } else if album {
      song.album = text;
    } else if seconds(&text).is_some() {
      song.length = text;
    } else if text.ends_with("views") || text.ends_with("plays") {
      song.plays = text;
    }
  }
}

fn seconds(length: &str) -> Option<u64> {
  length
    .contains(':')
    .then(|| {
      length
        .split(':')
        .try_fold(0u64, |n, part| Some(n * 60 + part.parse::<u64>().ok()?))
    })
    .flatten()
}

fn column(row: &Value, index: usize) -> &Value {
  &row["flexColumns"][index]["musicResponsiveListItemFlexColumnRenderer"]["text"]
}

fn text(value: &Value) -> String {
  let runs = value["runs"].as_array().into_iter().flatten();
  runs.map(|r| string(&r["text"])).collect()
}

fn art(row: &Value) -> String {
  find(&row["thumbnail"], "thumbnails")
    .and_then(|v| v.as_array()?.last()?["url"].as_str())
    .unwrap_or_default()
    .into()
}

fn find<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
  match value {
    Value::Object(map) => map
      .get(key)
      .or_else(|| map.values().find_map(|v| find(v, key))),
    Value::Array(rows) => rows.iter().find_map(|v| find(v, key)),
    _ => None,
  }
}

fn collect<'a>(value: &'a Value, key: &str, out: &mut Vec<&'a Value>) {
  match value {
    Value::Object(map) => {
      for (name, value) in map {
        if name == key {
          out.push(value);
        } else {
          collect(value, key, out);
        }
      }
    }
    Value::Array(rows) => rows.iter().for_each(|v| collect(v, key, out)),
    _ => {}
  }
}
