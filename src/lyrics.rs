//! Lyrics timed by word from Better Lyrics (https://betterlyrics.org), NetEase or Kugou, or by line
//! from LRCLIB or YouTube Music. Each source is sometimes timed to another recording, so they are
//! checked against each other.

use std::io::Read;
use std::time::Duration;

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use flate2::read::ZlibDecoder;
use reqwest::Client;
use serde::Serialize;
use serde_json::{Value, json};

use crate::Result;
use crate::music::{Song, find};
use crate::youtube::string;

/// How far apart two sources may be, in seconds, and still agree.
const CLOSE: f64 = 0.5;

#[derive(Clone, Serialize)]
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
    song,
    title: &title,
    artist: artist.trim(),
    length: song.seconds() as f64,
  };
  let (better, netease, kugou, lrclib, youtube) = tokio::join!(
    find.better(),
    find.netease(),
    find.kugou(),
    find.lrclib(),
    find.youtube()
  );
  // From the best timed to the least.
  let found = [better, netease, kugou, lrclib, youtube];
  choose(found.into_iter().filter_map(Result::ok).collect())
}

/// Takes the source most others agree with, preferring words over lines over untimed text.
fn choose(found: Vec<Vec<Line>>) -> Vec<Line> {
  let timed: Vec<_> = found
    .iter()
    .filter(|l| l.iter().any(|l| l.start.is_some()))
    .collect();
  let worded = |lines: &[Line]| lines.iter().any(|line| !line.words.is_empty());
  let any = timed.iter().any(|lines| worded(lines));
  let mut best: Option<(usize, &Vec<Line>)> = None;
  for lines in timed.iter().filter(|lines| worded(lines) == any) {
    let others = timed.iter().filter(|other| !std::ptr::eq(**other, *lines));
    let agree = others.filter(|other| ahead(lines, other).is_some_and(|by| by.abs() < CLOSE));
    let votes = agree.count();
    if best.is_none_or(|(most, _)| votes > most) {
      best = Some((votes, lines));
    }
  }
  if let Some((votes, lines)) = best {
    let mut lines = lines.clone();
    // The only word timing is moved to where the line timing has it.
    let other = timed.iter().filter(|other| any && !worded(other));
    let by = other.filter_map(|other| ahead(&lines, other)).next();
    if let Some(by) = by.filter(|by| votes == 0 && by.abs() < 10.) {
      lines.iter_mut().for_each(|line| line.shift(-by));
    }
    return lines;
  }
  found
    .into_iter()
    .find(|lines| !lines.is_empty())
    .unwrap_or_default()
}

/// The usual time between the lines two sources share, or nothing if they share too few.
fn ahead(lines: &[Line], other: &[Line]) -> Option<f64> {
  let read = |lines: &[Line]| -> Vec<_> {
    let lines = lines
      .iter()
      .filter_map(|l| Some((l.start?, plain(&l.text))));
    lines.filter(|(_, text)| text.chars().count() > 5).collect()
  };
  let (lines, other) = (read(lines), read(other));
  let mut apart = Vec::new();
  let mut from = 0;
  for (start, text) in &lines {
    // Choruses repeat, so only the next few lines can be the same one.
    let next = other.iter().enumerate().skip(from).take(6);
    let same = next
      .into_iter()
      .find(|(_, (_, t))| t.starts_with(text) || text.starts_with(t));
    if let Some((i, (at, _))) = same {
      apart.push(start - at);
      from = i + 1;
    }
  }
  apart.sort_by(f64::total_cmp);
  (apart.len() > 3).then(|| apart[apart.len() / 2])
}

impl Line {
  fn shift(&mut self, by: f64) {
    self.start = self.start.map(|start| start + by);
    for (start, end, _) in &mut self.words {
      *start += by;
      *end += by;
    }
  }
}

struct Find<'a> {
  http: &'a Client,
  song: &'a Song,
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

  /// Songs are found by the names and album YouTube Music uses, in one of a few spellings.
  async fn better(&self) -> Result<Vec<Line>> {
    let names: Vec<_> = self.song.artists.iter().map(|a| a.name.as_str()).collect();
    let names = names.join(", ");
    let length = self.length.to_string();
    let load = async |title: &str, artist: &str, album: Option<&str>| {
      let mut query = vec![("s", title), ("a", artist), ("d", length.as_str())];
      query.extend(album.map(|album| ("al", album)));
      let reply = self.get("https://api.betterlyrics.org/getLyrics", &query);
      marked(string(&reply.await?["ttml"]))
    };
    let album = Some(self.song.album.as_str());
    let (short, full, loose) = tokio::join!(
      load(self.title, self.artist, album),
      load(&self.song.title, &names, album),
      load(self.title, self.artist, None)
    );
    let mut found: Vec<_> = [short, full, loose]
      .into_iter()
      .filter_map(Result::ok)
      .collect();
    let worded = found
      .iter()
      .position(|l| l.iter().any(|l| !l.words.is_empty()));
    if found.is_empty() {
      return Err("no match".into());
    }
    Ok(found.swap_remove(worded.unwrap_or_default()))
  }

  /// Timed for this very recording, though loosely, and only told to the phone app.
  async fn youtube(&self) -> Result<Vec<Line>> {
    let load = async |endpoint: &str, client: Value, key: &str, id: &str| -> Result<Value> {
      let body = json!({"context": {"client": client}, key: id});
      let url = format!("https://music.youtube.com/youtubei/v1/{endpoint}?prettyPrint=false");
      let request = self
        .http
        .post(url)
        .json(&body)
        .timeout(Duration::from_secs(5));
      Ok(request.send().await?.error_for_status()?.json().await?)
    };
    let web = json!({"clientName": "WEB_REMIX", "clientVersion": "1.20261220.01.00", "hl": "en"});
    let phone = json!({"clientName": "ANDROID_MUSIC", "clientVersion": "7.21.50", "androidSdkVersion": 34, "hl": "en"});
    let page = load("next", web.clone(), "videoId", &self.song.id)
      .await?
      .to_string();
    let id = page
      .split('"')
      .find(|part| part.starts_with("MPLY"))
      .ok_or("no lyrics")?;
    let (timed, text) = tokio::join!(
      load("browse", phone, "browseId", id),
      load("browse", web, "browseId", id)
    );
    let timed = timed.unwrap_or_default();
    let lines = rows(find(&timed, "timedLyricsData").unwrap_or_default()).filter_map(|line| {
      let start: f64 = string(&line["cueRange"]["startTimeMilliseconds"])
        .parse()
        .ok()?;
      Some(Line {
        start: Some(start / 1000.),
        text: string(&line["lyricLine"]).replace('♪', "").trim().into(),
        words: Vec::new(),
      })
    });
    let lines: Vec<_> = lines.collect();
    if !lines.is_empty() {
      return Ok(lines);
    }
    let text = text?;
    let shelf = find(&text, "musicDescriptionShelfRenderer").ok_or("no lyrics")?;
    Ok(untimed(string(&shelf["description"]["runs"][0]["text"])))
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
    Ok(untimed(text))
  }
}

fn untimed(text: &str) -> Vec<Line> {
  let lines = text.lines().map(|text| Line {
    start: None,
    text: text.into(),
    words: Vec::new(),
  });
  lines.collect()
}

/// Reads lines and words from Apple's markup, without the backing vocals.
fn marked(sheet: &str) -> Result<Vec<Line>> {
  let sheet = roxmltree::Document::parse(sheet)?;
  let span = |node: roxmltree::Node| {
    let time = |name| {
      let parts = node.attribute(name)?.split(':');
      parts
        .map(|p| p.parse().ok())
        .try_fold(0., |sum, part: Option<f64>| Some(sum * 60. + part?))
    };
    Some((time("begin")?, time("end")?))
  };
  let mut lines = Vec::new();
  for line in sheet.descendants().filter(|n| n.tag_name().name() == "p") {
    let mut words = Vec::<(f64, f64, String)>::new();
    let mut text = String::new();
    for part in line.children() {
      if part.is_text() {
        let space = part.text().unwrap_or_default();
        text.push_str(space);
        if let Some(last) = words.last_mut() {
          last.2.push_str(space);
        }
      } else if let Some((start, end)) = span(part) {
        let word = part.text().unwrap_or_default();
        text.push_str(word);
        words.push((start, end, word.into()));
      }
    }
    if !text.trim().is_empty() {
      lines.push(Line {
        start: span(line).map(|(start, _)| start),
        text: text.trim().into(),
        words,
      });
    }
  }
  Ok(lines)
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
