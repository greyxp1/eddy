//! YouTube Music's catalogue, used signed out.

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use serenity::futures::future::join_all;
use tracing::warn;

use crate::Result;
use crate::youtube::string;

#[derive(Clone, Serialize, Deserialize)]
pub struct Link {
  pub id: String,
  pub name: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Song {
  pub id: String,
  pub title: String,
  pub artist: String,
  /// The artists with a page of their own.
  pub artists: Vec<Link>,
  pub album: String,
  pub album_id: String,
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

/// An album, artist or playlist.
#[derive(Serialize)]
pub struct Tile {
  id: String,
  title: String,
  subtitle: String,
  art: String,
  kind: &'static str,
}

#[derive(Default, Serialize)]
pub struct Page {
  pub heading: Option<Tile>,
  pub songs: Vec<Song>,
  pub tiles: Vec<Tile>,
  pub next: Option<String>,
}

async fn api(http: &Client, endpoint: &str, mut body: Value) -> Result<Value> {
  body["context"] = json!({"client": {
    "clientName": "WEB_REMIX", "clientVersion": "1.20261220.01.00", "hl": "en"
  }});
  let request = http
    .post(format!("https://music.youtube.com/youtubei/v1/{endpoint}"))
    .query(&[("prettyPrint", "false")])
    .header("Origin", "https://music.youtube.com")
    .json(&body);
  let load = async { request.send().await?.error_for_status()?.json().await };
  load.await.map_err(|e| {
    warn!("YouTube Music failed: {e}");
    "Couldn't reach YouTube Music".into()
  })
}

pub async fn search(http: &Client, query: &str, tab: &str, next: Option<&str>) -> Result<Page> {
  let body = match next {
    Some(token) => json!({"continuation": token}),
    None => json!({"query": query, "params": match tab {
      "videos" => "EgWKAQIQAWoKEAkQChAFEAMQBA==",
      "albums" => "EgWKAQIYAWoKEAkQChAFEAMQBA==",
      "artists" => "EgWKAQIgAWoKEAkQChAFEAMQBA==",
      "playlists" => "EgWKAQIoAWoKEAkQChAFEAMQBA==",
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
    match tab {
      "albums" | "artists" | "playlists" => page.tiles.extend(tile(row)),
      _ => page.songs.extend(song(row)),
    }
  }
  Ok(page)
}

pub async fn suggest(http: &Client, query: &str) -> Result<Vec<String>> {
  let reply = api(
    http,
    "music/get_search_suggestions",
    json!({"input": query}),
  )
  .await?;
  let mut rows = Vec::new();
  collect(&reply, "searchSuggestionRenderer", &mut rows);
  Ok(rows.iter().map(|r| text(&r["suggestion"])).collect())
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

/// A playlist's details and first hundred songs, or its next hundred.
pub async fn playlist(http: &Client, id: &str, next: Option<&str>) -> Result<Page> {
  let body = match next {
    Some(token) => json!({"continuation": token}),
    None => json!({"browseId": id}),
  };
  let reply = api(http, "browse", body).await?;
  let heading = find(&reply, "musicResponsiveHeaderRenderer").map(|header| {
    let author = string(&header["facepile"]["avatarStackViewModel"]["text"]["content"]);
    let size = text(&header["secondSubtitle"]);
    let parts = [author].into_iter().chain(size.split(" • "));
    let parts = parts.filter(|part| !part.is_empty() && !part.ends_with("views"));
    Tile {
      id: id.into(),
      title: text(&header["title"]),
      subtitle: parts.collect::<Vec<_>>().join(", "),
      art: art(header),
      kind: "playlist",
    }
  });
  let mut rows = Vec::new();
  collect(&reply, "musicResponsiveListItemRenderer", &mut rows);
  // Removed and blocked songs stay listed greyed out.
  rows.retain(|row| {
    let policy = &row["musicItemRendererDisplayPolicy"];
    policy != "MUSIC_ITEM_RENDERER_DISPLAY_POLICY_GREY_OUT"
  });
  Ok(Page {
    heading,
    songs: rows.into_iter().filter_map(song).collect(),
    next: find(&reply, "continuationItemRenderer")
      .and_then(|v| find(v, "continuationCommand")?["token"].as_str())
      .map(Into::into),
    ..Page::default()
  })
}

pub async fn album(http: &Client, id: &str) -> Result<Page> {
  let reply = api(http, "browse", json!({"browseId": id})).await?;
  // The album page lists music videos, while its playlist holds the album versions.
  let link = string(&reply["microformat"]["microformatDataRenderer"]["urlCanonical"]);
  let (_, list) = link
    .split_once("list=")
    .ok_or("That album has no playable songs")?;
  let heading = find(&reply, "musicResponsiveHeaderRenderer").map(|header| Tile {
    id: id.into(),
    title: text(&header["title"]),
    subtitle: [&header["straplineTextOne"], &header["subtitle"]]
      .map(|v| text(v).replace(" • ", ", "))
      .join(", "),
    art: art(header),
    kind: "album",
  });
  Ok(Page {
    heading,
    songs: playlist(http, &format!("VL{list}"), None).await?.songs,
    ..Page::default()
  })
}

/// An artist's top songs, albums and singles.
pub async fn artist(http: &Client, id: &str) -> Result<Page> {
  let reply = api(http, "browse", json!({"browseId": id})).await?;
  let header = reply["header"].as_object().and_then(|h| h.values().next());
  let heading = header.map(|header| Tile {
    id: id.into(),
    title: text(&header["title"]),
    subtitle: text(&header["monthlyListenerCount"]),
    art: art(header),
    kind: "artist",
  });
  let (songs, tiles) = tokio::join!(top_songs(http, &reply), releases(http, &reply));
  Ok(Page {
    heading,
    songs: songs?,
    tiles,
    next: None,
  })
}

async fn top_songs(http: &Client, reply: &Value) -> Result<Vec<Song>> {
  const TOP: usize = 10;
  let Some(shelf) = find(reply, "musicShelfRenderer") else {
    return Ok(Vec::new());
  };
  if let Some(list) = shelf["bottomEndpoint"]["browseEndpoint"]["browseId"]
    .as_str()
    .filter(|id| id.starts_with("VL"))
  {
    let mut songs = playlist(http, list, None).await?.songs;
    songs.truncate(TOP);
    return Ok(songs);
  }
  // The artist page leaves out song lengths, which playback relies on.
  let mut rows = Vec::new();
  collect(shelf, "playlistItemData", &mut rows);
  let songs = rows.iter().map(|row| lookup(http, string(&row["videoId"])));
  Ok(join_all(songs).await.into_iter().flatten().collect())
}

async fn releases(http: &Client, reply: &Value) -> Vec<Tile> {
  let mut shelves = Vec::new();
  collect(reply, "musicCarouselShelfRenderer", &mut shelves);
  let shelves = shelves.into_iter().map(async |shelf| {
    let mut rows = Vec::new();
    collect(&shelf["contents"], "musicTwoRowItemRenderer", &mut rows);
    let tiles: Vec<_> = rows.into_iter().filter_map(tile).collect();
    if !tiles.iter().any(|t| t.id.starts_with("MPRE")) {
      return Vec::new();
    }
    // The shelf holds only the newest releases.
    let more = find(&shelf["header"], "moreContentButton").and_then(|b| find(b, "browseEndpoint"));
    let Some(more) = more else { return tiles };
    let body = json!({"browseId": more["browseId"], "params": more["params"]});
    let Ok(reply) = api(http, "browse", body).await else {
      return tiles;
    };
    let mut rows = Vec::new();
    collect(&reply["contents"], "musicTwoRowItemRenderer", &mut rows);
    let all: Vec<_> = rows.into_iter().filter_map(tile).collect();
    if all.len() < tiles.len() { tiles } else { all }
  });
  join_all(shelves).await.into_iter().flatten().collect()
}

fn song(row: &Value) -> Option<Song> {
  let mut song = Song {
    id: row["playlistItemData"]["videoId"].as_str()?.into(),
    title: text(column(row, 0)),
    ..details(row)
  };
  byline(&mut song, column(row, 1));
  if song.length.is_empty() {
    // Playlists put the album and length in their own columns, sometimes after a play count.
    let albums = [2, 3].map(|i| column(row, i)).into_iter();
    let album = albums.filter_map(|c| Some((c, page_id(c, "MUSIC_PAGE_TYPE_ALBUM")?)));
    if let Some((column, id)) = album.into_iter().next() {
      song.album = text(column);
      song.album_id = id;
    }
    song.length =
      text(&row["fixedColumns"][0]["musicResponsiveListItemFixedColumnRenderer"]["text"]);
  }
  let plays = text(column(row, 2));
  if plays.ends_with("plays") {
    song.plays = plays;
  }
  Some(song)
}

fn tile(row: &Value) -> Option<Tile> {
  let id = row["navigationEndpoint"]["browseEndpoint"]["browseId"].as_str()?;
  let (title, subtitle) = match row.get("title") {
    Some(title) => (title, &row["subtitle"]),
    None => (column(row, 0), column(row, 1)),
  };
  let page = find(&row["navigationEndpoint"], "pageType").map(string);
  let subtitle = text(subtitle).replace(" • ", ", ");
  Some(Tile {
    id: id.into(),
    title: text(title),
    subtitle: subtitle.trim_start_matches("Artist, ").into(),
    art: art(row),
    kind: match page {
      Some("MUSIC_PAGE_TYPE_ARTIST") => "artist",
      Some("MUSIC_PAGE_TYPE_PLAYLIST") => "playlist",
      _ => "album",
    },
  })
}

/// The page something links to, if it is of the given type.
fn page_id(value: &Value, kind: &str) -> Option<String> {
  find(value, "pageType").filter(|v| *v == kind)?;
  Some(find(value, "browseId")?.as_str()?.into())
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
pub fn byline(song: &mut Song, value: &Value) {
  let mut groups = vec![Vec::new()];
  for run in value["runs"].as_array().into_iter().flatten() {
    if string(&run["text"]).trim() == "•" {
      groups.push(Vec::new());
    } else if let Some(group) = groups.last_mut() {
      group.push(run);
    }
  }
  let name = |group: &[&Value]| group.iter().map(|r| string(&r["text"])).collect::<String>();
  if groups.len() > 1 && matches!(name(&groups[0]).as_str(), "Song" | "Video") {
    groups.remove(0);
  }
  for (i, group) in groups.into_iter().enumerate() {
    let text = name(&group);
    if i == 0 {
      song.artist = text;
      let artists = group.iter().filter_map(|run| {
        Some(Link {
          id: page_id(run, "MUSIC_PAGE_TYPE_ARTIST")?,
          name: string(&run["text"]).into(),
        })
      });
      song.artists = artists.collect();
    } else if let Some(id) = group
      .iter()
      .find_map(|run| page_id(run, "MUSIC_PAGE_TYPE_ALBUM"))
    {
      song.album = text;
      song.album_id = id;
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
    .or_else(|| find(&row["thumbnailRenderer"], "thumbnails"))
    .and_then(|v| v.as_array()?.last()?["url"].as_str())
    .unwrap_or_default()
    .into()
}

pub fn find<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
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
