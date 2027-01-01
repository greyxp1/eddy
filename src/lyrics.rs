//! Synced lyrics from several catalogs, cross-checked against the same recording.

use serenity::futures::future::{BoxFuture, join_all};
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use flate2::read::ZlibDecoder;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::warn;

use crate::Result;
use crate::music::{Song, find};
use crate::youtube::string;

/// How far apart two sources may be, in seconds, and still agree.
const CLOSE: f64 = 0.5;

#[derive(Clone, Serialize, Deserialize)]
pub struct Line {
  start: Option<f64>,
  text: String,
  /// The start, end and text of each word, where known.
  words: Vec<(f64, f64, String)>,
}

#[derive(Clone)]
pub enum Sheet {
  Loading,
  Preview(Arc<Vec<Line>>),
  Ready(Arc<Vec<Line>>),
  Failed,
}

fn cached(file: &Path) -> Option<Vec<Line>> {
  let age = file.metadata().ok()?.modified().ok()?.elapsed().ok()?;
  let lines: Vec<Line> = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
  let days = if lines.iter().any(|l| !l.words.is_empty()) {
    30
  } else {
    1
  };
  (age < Duration::from_secs(days * 86400)).then_some(lines)
}

fn save(file: &Path, lines: &[Line]) -> crate::Result<()> {
  let dir = file.parent().unwrap();
  std::fs::create_dir_all(dir)?;
  crate::room::write(file, &lines)?;
  let mut files: Vec<_> = std::fs::read_dir(dir)?
    .flatten()
    .filter(|f| f.path().extension().is_some_and(|ext| ext == "json"))
    .filter_map(|f| Some((f.metadata().ok()?.modified().ok()?, f.path())))
    .collect();
  if files.len() > 512 {
    files.sort_unstable();
    for (_, path) in files.iter().take(files.len() - 512) {
      let _ = std::fs::remove_file(path);
    }
  }
  Ok(())
}

pub async fn load(
  http: &Client,
  song: &Song,
  dir: &Path,
  tx: &watch::Sender<Sheet>,
) -> Result<Vec<Line>> {
  let file = dir.join("lyrics").join(format!("{}.json", song.id));
  let path = file.clone();
  if let Some(lines) = tokio::task::spawn_blocking(move || cached(&path)).await? {
    return Ok(lines);
  }
  let lines = lyrics(http, song, tx).await?;
  Ok(
    tokio::task::spawn_blocking(move || {
      if let Err(error) = save(&file, &lines) {
        warn!("cannot cache lyrics: {error}");
      }
      lines
    })
    .await?,
  )
}

async fn lyrics(http: &Client, song: &Song, tx: &watch::Sender<Sheet>) -> Result<Vec<Line>> {
  let first = lookup(http, song, true, tx).await;
  if first.as_ref().is_ok_and(|lines| !lines.is_empty()) {
    return first;
  }
  // A romanized title can be unrelated in spelling to its Arabic catalog entry.
  let page = youtube(http, web("ar"), "videoId", &song.id)
    .await
    .map_err(|error| {
      warn!(song = %song.id, "Arabic metadata lookup failed: {error}");
      "Couldn't check all lyric sources"
    })?;
  let Some(row) = find(&page, "playlistPanelVideoRenderer").filter(|r| r["videoId"] == song.id)
  else {
    return first;
  };
  let title = string(&row["title"]["runs"][0]["text"]);
  let mut localized = Song {
    title: title.into(),
    length: song.length.clone(),
    id: song.id.clone(),
    ..Song::default()
  };
  crate::music::byline(&mut localized, &row["longBylineText"]);
  if localized.album.is_empty() {
    localized.album.clone_from(&song.album);
  }
  let arabic = |s: &str| s.chars().any(|c| ('\u{0600}'..='\u{06ff}').contains(&c));
  if title.is_empty()
    || localized.artist.is_empty()
    || ![title, &localized.artist, &localized.album]
      .into_iter()
      .any(arabic)
    || (title == song.title && localized.artist == song.artist && localized.album == song.album)
  {
    return first;
  }
  let lines = lookup(http, &localized, false, tx).await?;
  if lines.is_empty() { first } else { Ok(lines) }
}

async fn lookup(
  http: &Client,
  song: &Song,
  original: bool,
  tx: &watch::Sender<Sheet>,
) -> Result<Vec<Line>> {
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
  // join_all preserves the preference order for ties regardless of response time.
  let mut sources: Vec<(&str, BoxFuture<'_, Result<Vec<Line>>>)> = vec![
    ("Better Lyrics", Box::pin(find.better())),
    ("lrc.red", Box::pin(find.red())),
    ("NetEase", Box::pin(find.netease())),
    ("QQ", Box::pin(find.qq())),
    ("Kugou", Box::pin(find.kugou())),
    ("LRCLIB", Box::pin(find.lrclib())),
  ];
  if original {
    sources.push(("YouTube Music", Box::pin(find.youtube())));
    sources.push(("Unison", Box::pin(find.unison())));
  }
  let results = join_all(sources.into_iter().map(|(source, fetch)| async move {
    let result = fetch.await;
    match &result {
      Ok(lines) if lines.iter().any(|line| line.start.is_some()) => {
        tx.send_if_modified(|sheet| {
          if !matches!(sheet, Sheet::Loading) {
            return false;
          }
          *sheet = Sheet::Preview(Arc::new(lines.clone()));
          true
        });
      }
      Err(error) => warn!(source, song = %song.id, "lyrics lookup failed: {error}"),
      _ => {}
    }
    result
  }))
  .await;
  let failed = results.iter().any(Result::is_err);
  let found: Vec<_> = results.into_iter().flatten().collect();
  let mut lines = choose(&found);
  for other in &found {
    uncensor(&mut lines, other);
  }
  if failed && lines.is_empty() {
    return Err("Couldn't check all lyric sources".into());
  }
  Ok(lines)
}

/// Takes the source most others agree with, preferring words over lines over untimed text.
fn choose(found: &[Vec<Line>]) -> Vec<Line> {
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
  let untimed = found.iter().find(|lines| !lines.is_empty());
  untimed.cloned().unwrap_or_default()
}

/// A word without the punctuation around it.
fn bare(word: &str) -> &str {
  word.trim_matches(|c: char| !c.is_alphanumeric() && c != '*')
}

/// The letters left at either end of a censored word such as "f**k".
fn censored(word: &str) -> Option<(String, String)> {
  let word = bare(word);
  let (start, end) = (word.find('*')?, word.rfind('*')?);
  // A single star within a word hides a letter, while others mark things like "*sighs*".
  let hidden = word.contains("**") || (start == end && start > 0 && end + 1 < word.len());
  hidden.then(|| (plain(&word[..start]), plain(&word[end + 1..])))
}

/// Fills in censored words from another source, wherever the words around them are the same.
fn uncensor(lines: &mut [Line], other: &[Line]) {
  let split = |lines: &[Line]| -> Vec<String> {
    let words = lines.iter().flat_map(|line| line.text.split_whitespace());
    words.map(String::from).collect()
  };
  let (words, other) = (split(lines), split(other));
  let hidden: Vec<_> = words.iter().map(|word| censored(word)).collect();
  if other.is_empty() || hidden.iter().all(Option::is_none) {
    return;
  }
  let read = |words: &[String]| -> Vec<_> { words.iter().map(|word| plain(word)).collect() };
  let (ours, theirs) = (read(&words), read(&other));
  // Exact words count for more, so that a censored one never takes their place.
  let same = |i: usize, j: usize| match &hidden[i] {
    Some((start, end)) => u32::from(
      censored(&other[j]).is_none()
        && theirs[j].len() > start.len() + end.len()
        && theirs[j].starts_with(start.as_str())
        && theirs[j].ends_with(end.as_str()),
    ),
    None => 2 * u32::from(!ours[i].is_empty() && ours[i] == theirs[j]),
  };
  // The longest run of words both sources share, in order.
  let width = other.len() + 1;
  let mut best = vec![0; (words.len() + 1) * width];
  for i in (0..words.len()).rev() {
    for j in (0..other.len()).rev() {
      let score = same(i, j);
      let pair = if score > 0 {
        score + best[(i + 1) * width + j + 1]
      } else {
        0
      };
      best[i * width + j] = pair
        .max(best[(i + 1) * width + j])
        .max(best[i * width + j + 1]);
    }
  }
  let mut pairs = vec![None; words.len()];
  let (mut i, mut j) = (0, 0);
  while i < words.len() && j < other.len() {
    let score = same(i, j);
    if score > 0 && best[i * width + j] == score + best[(i + 1) * width + j + 1] {
      pairs[i] = Some(j);
      (i, j) = (i + 1, j + 1);
    } else if best[i * width + j] == best[(i + 1) * width + j] {
      i += 1;
    } else {
      j += 1;
    }
  }
  let found = |i: usize| {
    hidden[i].as_ref()?;
    let j = pairs[i]?;
    let before = i > 0 && j > 0 && pairs[i - 1] == Some(j - 1);
    let after = pairs.get(i + 1) == Some(&Some(j + 1));
    (before || after).then(|| bare(&other[j]))
  };
  let mut at = 0;
  for line in lines {
    let count = line.text.split_whitespace().count();
    let fills: Vec<_> = (at..at + count).map(found).collect();
    at += count;
    if fills.iter().any(Option::is_some) {
      line.fill(&fills);
    }
  }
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
  /// Replaces the words that have a replacement.
  fn fill(&mut self, fills: &[Option<&str>]) {
    let replace = |text: &str, fills: &mut dyn Iterator<Item = &Option<&str>>| -> String {
      let parts = text.split_inclusive(char::is_whitespace).map(|part| {
        let fill = (!part.trim().is_empty()).then(|| fills.next().copied().flatten());
        match fill.flatten() {
          Some(fill) => part.replacen(bare(part), fill, 1),
          None => part.into(),
        }
      });
      parts.collect()
    };
    self.text = replace(&self.text, &mut fills.iter());
    // Each star can have its own time, so a word's pieces are joined before it is replaced.
    let mut fills = fills.iter();
    let mut words = Vec::new();
    let mut pieces = std::mem::take(&mut self.words).into_iter().peekable();
    while let Some(first) = pieces.next() {
      let mut whole = vec![first];
      while !whole
        .last()
        .is_some_and(|w| w.2.ends_with(char::is_whitespace))
        && let Some(piece) = pieces.next_if(|p| !p.2.starts_with(char::is_whitespace))
      {
        whole.push(piece);
      }
      let text: String = whole.iter().map(|w| w.2.as_str()).collect();
      let filled = replace(&text, &mut fills);
      if filled == text {
        words.extend(whole);
      } else {
        words.push((whole[0].0, whole[whole.len() - 1].1, filled));
      }
    }
    self.words = words;
  }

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

fn web(language: &str) -> Value {
  json!({"clientName": "WEB_REMIX", "clientVersion": "1.20261220.01.00", "hl": language})
}

async fn youtube(http: &Client, client: Value, key: &str, id: &str) -> Result<Value> {
  let endpoint = if key == "videoId" { "next" } else { "browse" };
  let body = json!({"context": {"client": client}, key: id});
  let url = format!("https://music.youtube.com/youtubei/v1/{endpoint}?prettyPrint=false");
  let request = http.post(url).json(&body).timeout(Duration::from_secs(5));
  let reply: Value = request.send().await?.error_for_status()?.json().await?;
  if reply.get("error").is_some() {
    return Err("YouTube Music request failed".into());
  }
  Ok(reply)
}

impl Find<'_> {
  async fn get(&self, url: &str, query: &[(&str, &str)]) -> reqwest::Result<Value> {
    let request = self.http.get(url).query(query);
    let request = request.timeout(Duration::from_secs(5));
    // NetEase only answers requests that seem to come from its own page.
    let request = request.header("Referer", "https://music.163.com");
    request.send().await?.error_for_status()?.json().await
  }

  /// Another recording's lyrics would drift, so its title and length must match.
  fn matches(&self, title: &Value, seconds: f64) -> bool {
    similar(&plain(&clean(string(title))), &plain(self.title))
      && (seconds - self.length).abs() <= 3.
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
      let reply = match reply.await {
        // Without an API key, Better Lyrics returns 401 for an uncached song.
        Err(e)
          if matches!(
            e.status(),
            Some(StatusCode::UNAUTHORIZED | StatusCode::NOT_FOUND)
          ) =>
        {
          return Ok(Vec::new());
        }
        other => other?,
      };
      if reply.get("error").is_some() {
        return Err("Better Lyrics request failed".into());
      }
      match reply["ttml"].as_str() {
        Some(sheet) if !sheet.is_empty() => marked(sheet),
        _ => Ok(Vec::new()),
      }
    };
    if self.song.album.is_empty() && names.is_empty() {
      return load(self.title, self.artist, None).await;
    }
    let album = (!self.song.album.is_empty()).then_some(self.song.album.as_str());
    let (short, full, loose) = tokio::join!(
      load(self.title, self.artist, album),
      async {
        if names.is_empty() || (self.song.title == self.title && names == self.artist) {
          Ok(Vec::new())
        } else {
          load(&self.song.title, &names, album).await
        }
      },
      load(self.title, self.artist, None)
    );
    let mut best = Vec::new();
    let mut failure = None;
    for result in [short, full, loose] {
      match result {
        Ok(lines) if lines.iter().any(|line| !line.words.is_empty()) => return Ok(lines),
        Ok(lines) if best.is_empty() => best = lines,
        Err(error) => failure = Some(error),
        _ => {}
      }
    }
    if best.is_empty()
      && let Some(error) = failure
    {
      return Err(error);
    }
    Ok(best)
  }

  /// Timed for this very recording, though loosely, and only told to the phone app.
  async fn youtube(&self) -> Result<Vec<Line>> {
    let phone = json!({"clientName": "ANDROID_MUSIC", "clientVersion": "7.21.50", "androidSdkVersion": 34, "hl": "en"});
    let page = youtube(self.http, web("en"), "videoId", &self.song.id)
      .await?
      .to_string();
    let Some(id) = page.split('"').find(|part| part.starts_with("MPLY")) else {
      return Ok(Vec::new());
    };
    let (timed, text) = tokio::join!(
      youtube(self.http, phone, "browseId", id),
      youtube(self.http, web("en"), "browseId", id)
    );
    let data = timed
      .as_ref()
      .ok()
      .and_then(|page| find(page, "timedLyricsData"));
    let lines = rows(data.unwrap_or_default()).filter_map(|line| {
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
    let shelf = find(&text, "musicDescriptionShelfRenderer").unwrap_or_default();
    let lines = untimed(string(&shelf["description"]["runs"][0]["text"]).trim());
    if lines.is_empty() {
      timed?;
    }
    Ok(lines)
  }

  async fn unison(&self) -> Result<Vec<Line>> {
    let reply = self
      .get(
        "https://unison.betterlyrics.org/lyrics",
        &[("v", &self.song.id)],
      )
      .await;
    let reply = match reply {
      Err(e)
        if matches!(
          e.status(),
          Some(StatusCode::UNAUTHORIZED | StatusCode::NOT_FOUND)
        ) =>
      {
        return Ok(Vec::new());
      }
      other => other?,
    };
    let data = &reply["data"];
    if reply["success"] != true || data["videoId"] != self.song.id {
      return Err("invalid Unison response".into());
    }
    let sheet = string(&data["lyrics"]);
    match string(&data["format"]) {
      "ttml" => marked(sheet),
      "lrc" => Ok(timed(sheet)),
      "plain" => Ok(untimed(sheet)),
      _ => Err("unknown Unison format".into()),
    }
  }

  async fn red(&self) -> Result<Vec<Line>> {
    let duration = self.length.to_string();
    let query = [
      ("track", self.title),
      ("artist", self.artist),
      ("duration", &duration),
    ];
    let reply = self.get("https://lrc.red/api/v1", &query).await?;
    let results = reply["results"]
      .as_array()
      .ok_or("invalid lrc.red response")?;
    let artist = plain(self.artist);
    let url = results
      .iter()
      .filter(|song| {
        self.matches(
          &song["track_name"],
          song["duration"].as_f64().unwrap_or_default(),
        ) && string(&song["artist_name"])
          .split(',')
          .any(|a| plain(a) == artist)
      })
      .find_map(|song| {
        song["lyricsUrl"]
          .as_str()
          .filter(|url| url.starts_with("https://lrc.red/s/"))
      });
    let Some(url) = url else {
      return Ok(Vec::new());
    };
    let request = self.http.get(url).timeout(Duration::from_secs(5));
    marked(&request.send().await?.error_for_status()?.text().await?)
  }

  async fn qq(&self) -> Result<Vec<Line>> {
    let duration = self.length.to_string();
    let mut query = vec![
      ("s", self.title),
      ("a", self.artist),
      ("d", duration.as_str()),
    ];
    if !self.song.album.is_empty() {
      query.push(("al", &self.song.album));
    }
    let reply = self
      .get("https://api.betterlyrics.org/qq/getLyrics", &query)
      .await;
    let reply = match reply {
      Err(e)
        if matches!(
          e.status(),
          Some(StatusCode::UNAUTHORIZED | StatusCode::NOT_FOUND)
        ) =>
      {
        return Ok(Vec::new());
      }
      other => other?,
    };
    // QQ leaves quotes and ampersands in the attribute unescaped, which no XML parser accepts.
    let body = string(&reply["lyrics"])
      .split_once("LyricContent=\"")
      .and_then(|(_, rest)| rest.rsplit_once("\"/>"));
    // Instrumental songs have a plain notice instead.
    let Some((body, _)) = body else {
      return Ok(Vec::new());
    };
    let body = body
      .replace("&quot;", "\"")
      .replace("&apos;", "'")
      .replace("&lt;", "<")
      .replace("&gt;", ">")
      .replace("&amp;", "&");
    Ok(worded(&body, Timing::Qrc))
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
    if !reply["candidates"].is_array() && reply["status"] != 0 {
      return Err("Kugou search failed".into());
    }
    let song = rows(&reply["candidates"]).find(|song| {
      let length = song["duration"].as_f64().unwrap_or_default() / 1000.;
      song["krctype"] == 2 && self.matches(&song["song"], length)
    });
    let Some(song) = song else {
      return Ok(Vec::new());
    };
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
    Ok(worded(&sheet, Timing::Krc))
  }

  async fn netease(&self) -> Result<Vec<Line>> {
    let search = format!("{} {}", self.title, self.artist);
    let query = [("s", search.as_str()), ("type", "1"), ("limit", "5")];
    let reply = self
      .get("https://music.163.com/api/search/get", &query)
      .await?;
    if reply["code"] != 200 {
      return Err("NetEase search failed".into());
    }
    let song = rows(&reply["result"]["songs"]).find(|song| {
      let length = song["duration"].as_f64().unwrap_or_default() / 1000.;
      let mut artists = rows(&song["artists"]).map(|a| plain(string(&a["name"])));
      self.matches(&song["name"], length) && artists.any(|a| a == plain(self.artist))
    });
    let Some(song) = song else {
      return Ok(Vec::new());
    };
    let id = song["id"].to_string();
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
    if reply["code"] != 200 {
      return Err("NetEase lookup failed".into());
    }
    Ok(worded(string(&reply["yrc"]["lyric"]), Timing::Yrc))
  }

  async fn lrclib(&self) -> Result<Vec<Line>> {
    let pick = |reply: &Value, check_artist: bool| -> Result<Vec<Line>> {
      let artist = plain(self.artist);
      let songs: Vec<_> = reply
        .as_array()
        .ok_or("invalid LRCLIB response")?
        .iter()
        .filter(|song| {
          self.matches(
            &song["trackName"],
            song["duration"].as_f64().unwrap_or_default(),
          ) && (!check_artist || plain(string(&song["artistName"])).contains(&artist))
        })
        .collect();
      let mut timed = songs
        .iter()
        .map(|song| timed(string(&song["syncedLyrics"])));
      if let Some(lines) = timed.find(|lines| !lines.is_empty()) {
        return Ok(lines);
      }
      let mut text = songs.iter().map(|song| string(&song["plainLyrics"]).trim());
      let text = text.find(|t| !t.is_empty()).unwrap_or_default();
      Ok(untimed(text))
    };
    let query = [("track_name", self.title), ("artist_name", self.artist)];
    let reply = self.get("https://lrclib.net/api/search", &query).await?;
    let lines = pick(&reply, false)?;
    if !lines.is_empty() || self.artist.is_empty() {
      return Ok(lines);
    }
    // Transliterated titles can differ in spelling from LRCLIB's indexed title.
    let reply = self
      .get("https://lrclib.net/api/search", &[("q", self.artist)])
      .await?;
    pick(&reply, true)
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
enum Timing {
  Krc,
  Yrc,
  Qrc,
}

fn worded(sheet: &str, format: Timing) -> Vec<Line> {
  let (open, close) = match format {
    Timing::Krc => ('<', '>'),
    _ => ('(', ')'),
  };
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
    let offset = if matches!(format, Timing::Krc) {
      start
    } else {
      0.
    };
    let mut words = Vec::<(f64, f64, String)>::new();
    if matches!(format, Timing::Qrc) {
      // QQ puts the absolute timestamp after each word.
      let mut text = String::new();
      for piece in body.split_inclusive(close) {
        let word = piece
          .strip_suffix(close)
          .and_then(|piece| piece.rsplit_once(open))
          .and_then(|(word, stamp)| Some((word, times(stamp)?)));
        if let Some((word, (from, to))) = word {
          text.push_str(word);
          words.push((from, to, std::mem::take(&mut text)));
        } else {
          // The words can contain the same bracket.
          text.push_str(piece);
        }
      }
    } else {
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
  letters
    .filter_map(|c| match c {
      'ـ' | '\u{064b}'..='\u{065f}' | '\u{0670}' => None,
      'أ' | 'إ' | 'آ' | 'ٱ' => Some('ا'),
      'ى' | 'ی' => Some('ي'),
      'ک' => Some('ك'),
      _ => Some(c),
    })
    .flat_map(char::to_lowercase)
    .collect()
}

/// Allows minor transliteration differences (such as "Fog Il" vs "Foug El") without conflating numbered tracks.
fn similar(a: &str, b: &str) -> bool {
  if a == b {
    return true;
  }
  let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
  if a.len().min(b.len()) < 5
    || !a
      .iter()
      .filter(|c| c.is_ascii_digit())
      .eq(b.iter().filter(|c| c.is_ascii_digit()))
  {
    return false;
  }
  let mut prev: Vec<usize> = (0..=b.len()).collect();
  let mut curr = vec![0; b.len() + 1];
  for (i, &ca) in a.iter().enumerate() {
    curr[0] = i + 1;
    for (j, &cb) in b.iter().enumerate() {
      let cost = usize::from(ca != cb);
      curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
    }
    std::mem::swap(&mut prev, &mut curr);
  }
  prev[b.len()] * 4 <= a.len().max(b.len())
}
