//! Lyrics timed by word from Kugou or NetEase, or by line from LRCLIB.

use std::io::Read;
use std::time::Duration;

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use flate2::read::ZlibDecoder;
use reqwest::Client;
use serde::Serialize;
use serde_json::Value;

use crate::Result;
use crate::music::Song;
use crate::youtube::string;

#[derive(Serialize)]
pub struct Line {
  start: Option<f64>,
  text: String,
  /// The start, end and text of each word, where known.
  words: Vec<(f64, f64, String)>,
}

pub async fn lyrics(http: &Client, song: &Song) -> Vec<Line> {
  let title = clean(&song.title);
  let artist = match song.artists.first() {
    Some(artist) => artist.name.as_str(),
    None => song.artist.split([',', '&']).next().unwrap_or_default(),
  };
  let find = Find {
    http,
    title: &title,
    artist: artist.trim(),
    length: song.seconds() as f64,
  };
  let (kugou, netease, lrclib) = tokio::join!(find.kugou(), find.netease(), find.lrclib());
  let found = [kugou, netease, lrclib].into_iter().filter_map(Result::ok);
  found
    .into_iter()
    .find(|lines| !lines.is_empty())
    .unwrap_or_default()
}

struct Find<'a> {
  http: &'a Client,
  title: &'a str,
  artist: &'a str,
  length: f64,
}

impl Find<'_> {
  async fn get(&self, url: &str, query: &[(&str, &str)]) -> Result<Value> {
    let request = self.http.get(url).query(query);
    let request = request.timeout(Duration::from_secs(5));
    // NetEase only answers requests that seem to come from its own page.
    let request = request.header("Referer", "https://music.163.com");
    Ok(request.send().await?.error_for_status()?.json().await?)
  }

  /// Another recording's lyrics would drift, so its title and length must match.
  fn matches(&self, title: &Value, seconds: f64) -> bool {
    plain(&clean(string(title))) == plain(self.title) && (seconds - self.length).abs() <= 3.
  }

  async fn kugou(&self) -> Result<Vec<Line>> {
    let keyword = format!("{} - {}", self.artist, self.title);
    let length = (self.length * 1000.).to_string();
    let query = [
      ("man", "yes"),
      ("keyword", &keyword),
      ("duration", &length),
      ("ver", "1"),
      ("client", "pc"),
    ];
    let reply = self.get("https://lyrics.kugou.com/search", &query).await?;
    let song = rows(&reply["candidates"]).find(|song| {
      let length = song["duration"].as_f64().unwrap_or_default() / 1000.;
      song["krctype"] == 2 && self.matches(&song["song"], length)
    });
    let song = song.ok_or("no match")?;
    let id = song["id"].to_string();
    let query = [
      ("id", id.trim_matches('"')),
      ("accesskey", string(&song["accesskey"])),
      ("fmt", "krc"),
      ("charset", "utf8"),
      ("ver", "1"),
      ("client", "pc"),
    ];
    let reply = self
      .get("https://lyrics.kugou.com/download", &query)
      .await?;
    let mut packed = BASE64_STANDARD.decode(string(&reply["content"]))?;
    let packed = packed.get_mut(4..).ok_or("empty lyrics")?;
    let key = b"@Gaw^2tGQ61-\xce\xd2ni".iter().cycle();
    packed.iter_mut().zip(key).for_each(|(b, mask)| *b ^= mask);
    let mut sheet = String::new();
    ZlibDecoder::new(&*packed)
      .take(1_000_000)
      .read_to_string(&mut sheet)?;
    Ok(worded(&sheet, ['<', '>'], true))
  }

  async fn netease(&self) -> Result<Vec<Line>> {
    let search = format!("{} {}", self.title, self.artist);
    let query = [("s", search.as_str()), ("type", "1"), ("limit", "5")];
    let reply = self
      .get("https://music.163.com/api/search/get", &query)
      .await?;
    let song = rows(&reply["result"]["songs"]).find(|song| {
      let length = song["duration"].as_f64().unwrap_or_default() / 1000.;
      let mut artists = rows(&song["artists"]).map(|a| plain(string(&a["name"])));
      self.matches(&song["name"], length) && artists.any(|a| a == plain(self.artist))
    });
    let id = song.ok_or("no match")?["id"].to_string();
    let query = [
      ("id", id.as_str()),
      ("cp", "false"),
      ("lv", "0"),
      ("tv", "0"),
      ("rv", "0"),
      ("kv", "0"),
      ("yv", "0"),
      ("ytv", "0"),
      ("yrv", "0"),
    ];
    let reply = self
      .get("https://music.163.com/api/song/lyric/v1", &query)
      .await?;
    Ok(worded(string(&reply["yrc"]["lyric"]), ['(', ')'], false))
  }

  async fn lrclib(&self) -> Result<Vec<Line>> {
    let query = [("track_name", self.title), ("artist_name", self.artist)];
    let reply = self.get("https://lrclib.net/api/search", &query).await?;
    let songs = rows(&reply).filter(|song| {
      self.matches(
        &song["trackName"],
        song["duration"].as_f64().unwrap_or_default(),
      )
    });
    let songs: Vec<_> = songs.collect();
    let mut timed = songs
      .iter()
      .map(|song| timed(string(&song["syncedLyrics"])));
    if let Some(lines) = timed.find(|lines| !lines.is_empty()) {
      return Ok(lines);
    }
    let mut text = songs.iter().map(|song| string(&song["plainLyrics"]).trim());
    let text = text.find(|t| !t.is_empty()).unwrap_or_default();
    let lines = text.lines().map(|text| Line {
      start: None,
      text: text.into(),
      words: Vec::new(),
    });
    Ok(lines.collect())
  }
}

fn rows(value: &Value) -> impl Iterator<Item = &Value> {
  value.as_array().into_iter().flatten()
}

/// Reads lines such as `[start,length]<start,length,0>word`, whose word times can be relative.
fn worded(sheet: &str, [open, close]: [char; 2], relative: bool) -> Vec<Line> {
  let times = |stamp: &str| {
    let mut parts = stamp.split(',').map(|p| p.parse::<f64>().ok());
    let start = parts.next()?? / 1000.;
    Some((start, start + parts.next()?? / 1000.))
  };
  let mut lines = Vec::new();
  for line in sheet.lines() {
    let Some((stamp, body)) = line.strip_prefix('[').and_then(|l| l.split_once(']')) else {
      continue;
    };
    let Some((start, _)) = times(stamp) else {
      continue;
    };
    let offset = if relative { start } else { 0. };
    let mut words = Vec::<(f64, f64, String)>::new();
    for piece in body.split(open).skip(1) {
      let word = piece
        .split_once(close)
        .and_then(|(stamp, text)| Some((times(stamp)?, text)));
      match (word, words.last_mut()) {
        (Some(((from, to), text)), _) => words.push((from + offset, to + offset, text.into())),
        // The words can contain the same bracket.
        (None, Some(last)) => {
          last.2.push(open);
          last.2.push_str(piece);
        }
        _ => {}
      }
    }
    let text: String = words.iter().map(|w| w.2.as_str()).collect();
    // The first lines name the song and its writers.
    let heading = lines.is_empty() && text.contains(" - ");
    if !text.trim().is_empty() && !text.contains('：') && !heading {
      lines.push(Line {
        start: Some(start),
        text,
        words,
      });
    }
  }
  lines
}

fn timed(sheet: &str) -> Vec<Line> {
  sheet
    .lines()
    .filter_map(|line| {
      let (time, text) = line.strip_prefix('[')?.split_once(']')?;
      let (minutes, seconds) = time.split_once(':')?;
      Some(Line {
        start: Some(minutes.parse::<f64>().ok()? * 60. + seconds.parse::<f64>().ok()?),
        text: text.trim().into(),
        words: Vec::new(),
      })
    })
    .collect()
}
/// Drops credits such as "(feat. Someone)" that lyric titles often leave out.
fn clean(title: &str) -> String {
  let mut rest = title;
  let mut out = String::new();
  while let Some(open) = rest.find(['(', '[']) {
    let Some(length) = rest[open..].find([')', ']']) else {
      break;
    };
    let inside = rest[open + 1..open + length].to_lowercase();
    let credit = ["feat", "ft.", "ft ", "official", "lyric", "from the vault"]
      .iter()
      .any(|word| inside.starts_with(word));
    let end = if credit { open } else { open + length + 1 };
    out.push_str(&rest[..end]);
    rest = &rest[open + length + 1..];
  }
  out.push_str(rest);
  out.trim().into()
}

fn plain(title: &str) -> String {
  let letters = title.chars().filter(|c| c.is_alphanumeric());
  letters.flat_map(char::to_lowercase).collect()
}
