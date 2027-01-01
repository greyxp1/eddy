use std::sync::Arc;

use reqwest::Client;
use reqwest::header::RANGE;
use serde_json::{Value, json};
use tracing::warn;

use crate::Result;

// This client is served direct WebM Opus URLs.
const AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";
const CHUNK: usize = 4 * 1024 * 1024;
/// How far modern masters usually are above YouTube's loudness target, in decibels.
const TYPICAL: f64 = 5.;

struct Source {
  url: String,
  size: usize,
  gain: f32,
}

pub struct Audio {
  pub data: Arc<[u8]>,
  /// Brings the song to the same loudness as others.
  pub gain: f32,
}

#[derive(Debug)]
pub struct Refused {
  reason: String,
  /// YouTube asks for a sign-in on every track from an address it takes for a bot.
  pub all: bool,
}

impl std::fmt::Display for Refused {
  fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
    write!(f, "YouTube refused this track: {}", self.reason)
  }
}

impl std::error::Error for Refused {}

pub fn video_id(link: &str) -> Option<&str> {
  let id = link
    .split_once("v=")
    .or_else(|| link.split_once("youtu.be/"))
    .map_or(link, |(_, rest)| rest)
    .split(['&', '?', '#'])
    .next()?;
  (id.len() == 11
    && id
      .bytes()
      .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
  .then_some(id)
}

/// Downloads the whole track, since Songbird treats a read error as the end of the song.
pub async fn download(http: &Client, id: &str) -> Result<Audio> {
  let mut tries = 0;
  loop {
    tries += 1;
    let audio = async {
      let source = resolve(http, id).await?;
      let data = fetch(http, &source).await?.into();
      Ok::<_, crate::Error>(Audio {
        data,
        gain: source.gain,
      })
    };
    match audio.await {
      Ok(audio) => return Ok(audio),
      Err(e) if e.is::<Refused>() => return Err(e),
      // Some URLs are refused after the first chunk, which a newly resolved one fixes.
      Err(e) if tries < 6 => warn!("download attempt {tries} for {id} failed: {e}"),
      Err(e) => return Err(e),
    }
  }
}

async fn fetch(http: &Client, source: &Source) -> Result<Vec<u8>> {
  let mut audio = Vec::with_capacity(source.size);
  while audio.len() < source.size {
    let end = (audio.len() + CHUNK).min(source.size);
    let bytes = http
      .get(&source.url)
      .header(RANGE, format!("bytes={}-{}", audio.len(), end - 1))
      .send()
      .await?
      .error_for_status()
      .map_err(reqwest::Error::without_url)?
      .bytes()
      .await?;
    audio.extend_from_slice(&bytes);
    if audio.len() != end {
      return Err("incomplete download".into());
    }
  }
  Ok(audio)
}

pub fn http() -> Result<Client> {
  Ok(
    Client::builder()
      .user_agent(AGENT)
      .timeout(std::time::Duration::from_secs(30))
      .build()?,
  )
}

async fn resolve(http: &Client, id: &str) -> Result<Source> {
  let mut visitor = None::<String>;
  let reply = loop {
    let mut client = json!({
      "clientName": "VISIONOS", "clientVersion": "1.02", "hl": "en", "userAgent": AGENT,
      "deviceMake": "Apple", "deviceModel": "RealityDevice17,1",
      "osName": "visionOS", "osVersion": "26.5.23O471"
    });
    let mut request = http
      .post("https://www.youtube.com/youtubei/v1/player?prettyPrint=false")
      .header("Origin", "https://www.youtube.com")
      .header("X-YouTube-Client-Name", "101")
      .header("X-YouTube-Client-Version", "1.02");
    if let Some(visitor) = &visitor {
      client["visitorData"] = json!(visitor);
      request = request.header("X-Goog-Visitor-Id", visitor);
    }
    let reply: Value = request
      .json(&json!({
        "context": {"client": client}, "videoId": id, "contentCheckOk": true, "racyCheckOk": true,
        "playbackContext": {"contentPlaybackContext": {"html5Preference": "HTML5_PREF_WANTS"}}
      }))
      .send()
      .await?
      .error_for_status()?
      .json()
      .await?;
    let status = &reply["playabilityStatus"];
    if status["status"] == "OK" {
      break reply;
    }
    // Requests without a visitor can be refused, and the refusal supplies one.
    match reply["responseContext"]["visitorData"].as_str() {
      Some(data) if visitor.is_none() => visitor = Some(data.into()),
      _ => {
        let reason = string(&status["reason"]).to_owned();
        let all = status["status"] == "LOGIN_REQUIRED" && !reason.contains("your age");
        return Err(Refused { reason, all }.into());
      }
    }
  };
  let format = reply["streamingData"]["adaptiveFormats"]
    .as_array()
    .into_iter()
    .flatten()
    .filter(|f| {
      string(&f["mimeType"]).starts_with("audio/webm")
        && string(&f["mimeType"]).contains("opus")
        && f["url"].is_string()
        && f["contentLength"].is_string()
        && f["type"] != "FORMAT_STREAM_TYPE_OTF"
    })
    .max_by_key(|f| {
      (
        f["audioTrack"]["audioIsDefault"] != false,
        f["isDrc"] != true,
        f["bitrate"].as_u64(),
      )
    })
    .ok_or_else(|| Refused {
      reason: "no direct Opus audio available".into(),
      all: false,
    })?;
  let config = &reply["playerConfig"]["audioConfig"];
  let loudness = [&format["loudnessDb"], &config["loudnessDb"]]
    .into_iter()
    .find_map(|db| db.as_f64().filter(|db| *db != 0.))
    .unwrap_or(TYPICAL);
  Ok(Source {
    url: string(&format["url"]).into(),
    size: string(&format["contentLength"]).parse()?,
    gain: 10f64.powf((TYPICAL - loudness) / 20.).clamp(0.25, 4.) as f32,
  })
}

pub fn string(value: &Value) -> &str {
  value.as_str().unwrap_or_default()
}
