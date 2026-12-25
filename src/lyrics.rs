//! Lyrics from LRCLIB, timed by line where available.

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
}

pub async fn lyrics(http: &Client, song: &Song) -> Result<Vec<Line>> {
  let title = clean(&song.title);
  let artist = match song.artists.first() {
    Some(artist) => artist.name.as_str(),
    None => song.artist.split([',', '&']).next().unwrap_or_default(),
  };
  let reply: Value = http
    .get("https://lrclib.net/api/search")
    .query(&[
      ("track_name", title.as_str()),
      ("artist_name", artist.trim()),
    ])
    .header("User-Agent", "jukebox (https://github.com/greyxp1/jukebox)")
    .send()
    .await?
    .error_for_status()?
    .json()
    .await?;
  // Another recording's lyrics would drift, so its title and length must match.
  let drift =
    |row: &Value| (row["duration"].as_f64().unwrap_or_default() - song.seconds() as f64).abs();
  let mut rows: Vec<_> = reply
    .as_array()
    .into_iter()
    .flatten()
    .filter(|row| plain(&clean(string(&row["trackName"]))) == plain(&title) && drift(row) <= 3.)
    .collect();
  rows.sort_by(|a, b| drift(a).total_cmp(&drift(b)));
  let timed = rows.iter().map(|row| timed(string(&row["syncedLyrics"])));
  if let Some(lines) = timed.into_iter().find(|lines| !lines.is_empty()) {
    return Ok(lines);
  }
  let text = rows.iter().map(|row| string(&row["plainLyrics"]).trim());
  let text = text.into_iter().find(|t| !t.is_empty()).unwrap_or_default();
  let lines = text.lines().map(|text| Line {
    start: None,
    text: text.into(),
  });
  Ok(lines.collect())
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
