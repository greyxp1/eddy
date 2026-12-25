//! One server's queue, playback and autoplay.

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use serenity::all::{ChannelId, GuildId};
use serenity::async_trait;
use songbird::driver::Bitrate;
use songbird::events::context_data::DisconnectReason;
use songbird::input::Input;
use songbird::tracks::{Track, TrackHandle};
use songbird::{CoreEvent, Event, EventContext, EventHandler, Songbird, TrackEvent};
use tokio::sync::{OnceCell, watch};
use tokio::task::JoinSet;
use tracing::{error, info, warn};

use crate::Result;
use crate::music::{self, Song};
use crate::youtube::{self, Audio};

const HISTORY: usize = 200;
const UPCOMING: usize = 20;

#[derive(Clone, Serialize, Deserialize)]
struct Entry {
  entry: u64,
  #[serde(flatten)]
  song: Song,
  /// Chosen by a person rather than autoplay.
  picked: bool,
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
  history: VecDeque<Entry>,
  queue: Vec<Entry>,
  matched: bool,
}

type Download = Arc<OnceCell<Audio>>;

#[derive(Default)]
struct State {
  saved: Saved,
  current: Option<Entry>,
  upcoming: Vec<Entry>,
  removed: HashSet<String>,
  downloads: VecDeque<(String, Download)>,
  handle: Option<TrackHandle>,
  gain: f32,
  channel: Option<ChannelId>,
  paused: bool,
  alone: bool,
  offset: Duration,
  since: Option<Instant>,
  /// Changes with the current song, so late downloads and end events are ignored.
  generation: u64,
  refill: u64,
  entries: u64,
  failures: u32,
  error: Option<String>,
}

pub struct Room {
  pub guild: GuildId,
  voice: Arc<Songbird>,
  http: reqwest::Client,
  file: PathBuf,
  state: Mutex<State>,
  joining: tokio::sync::Mutex<()>,
  left: tokio::sync::Notify,
  changes: watch::Sender<()>,
}

struct Ended {
  room: Weak<Room>,
  generation: u64,
}

#[async_trait]
impl EventHandler for Ended {
  async fn act(&self, event: &EventContext<'_>) -> Option<Event> {
    let room = self.room.upgrade()?;
    if let EventContext::Track([(state, _), ..]) = event
      && let songbird::tracks::PlayMode::Errored(e) = &state.playing
    {
      warn!("playback failed: {e}");
    }
    room.advance(Some(self.generation));
    None
  }
}

struct Connection(Weak<Room>);

#[async_trait]
impl EventHandler for Connection {
  async fn act(&self, event: &EventContext<'_>) -> Option<Event> {
    match event {
      EventContext::DriverConnect(_) => info!("voice connected"),
      EventContext::DriverReconnect(_) => info!("voice reconnected"),
      EventContext::DriverDisconnect(data) => {
        warn!("voice disconnected: {:?} {:?}", data.kind, data.reason);
        // Being moved or removed is handled through the voice state instead.
        if !matches!(
          data.reason,
          None | Some(DisconnectReason::Requested | DisconnectReason::WsClosed(_))
        ) {
          let room = self.0.upgrade()?;
          tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            if let Err(e) = room.reconnect().await {
              error!("cannot reconnect: {e}");
            }
          });
        }
      }
      _ => {}
    }
    None
  }
}

impl State {
  fn entry(&mut self, song: Song, picked: bool) -> Entry {
    self.entries += 1;
    Entry {
      entry: self.entries,
      song,
      picked,
    }
  }

  fn position(&self) -> Duration {
    self.offset + self.since.map_or(Duration::ZERO, |s| s.elapsed())
  }

  /// Applies pause changes to the running track.
  fn apply(&mut self) {
    let Some(handle) = &self.handle else { return };
    let playing = !self.paused && !self.alone;
    if playing && self.since.is_none() {
      let _ = handle.play();
      self.since = Some(Instant::now());
    } else if !playing && self.since.is_some() {
      let _ = handle.pause();
      self.offset = self.position();
      self.since = None;
    }
  }

  /// Songbird forwards the original Opus packets only at a volume of exactly 1.
  fn volume(&self) -> f32 {
    if self.saved.matched { self.gain } else { 1. }
  }

  fn end_current(&mut self) {
    self.generation += 1;
    self.offset = Duration::ZERO;
    self.since = None;
    if let Some(handle) = self.handle.take() {
      let _ = handle.stop();
    }
    if let Some(entry) = self.current.take() {
      self.saved.history.push_back(entry);
      if self.saved.history.len() > HISTORY {
        self.saved.history.pop_front();
      }
    }
  }

  fn download(&mut self, id: &str) -> Download {
    if let Some((_, download)) = self.downloads.iter().find(|(key, _)| key == id) {
      return download.clone();
    }
    let download = Download::default();
    self.downloads.push_back((id.into(), download.clone()));
    if self.downloads.len() > 3 {
      self.downloads.pop_front();
    }
    download
  }
}

impl Room {
  pub fn new(
    guild: GuildId,
    voice: Arc<Songbird>,
    http: reqwest::Client,
    file: PathBuf,
  ) -> Arc<Self> {
    let saved: Saved = std::fs::read(&file)
      .ok()
      .and_then(|bytes| serde_json::from_slice(&bytes).ok())
      .unwrap_or_default();
    let entries = saved.history.iter().chain(&saved.queue);
    let entries = entries.map(|e| e.entry).max().unwrap_or_default();
    let room = Arc::new(Self {
      guild,
      voice,
      http,
      file,
      state: Mutex::new(State {
        saved,
        entries,
        ..State::default()
      }),
      joining: tokio::sync::Mutex::default(),
      left: tokio::sync::Notify::new(),
      changes: watch::Sender::new(()),
    });
    room.refill(true);
    room
  }

  fn state(&self) -> MutexGuard<'_, State> {
    self.state.lock().unwrap()
  }

  pub fn watch(&self) -> watch::Receiver<()> {
    self.changes.subscribe()
  }

  fn changed(&self) {
    self.changes.send_replace(());
  }

  fn save(&self, state: &State) {
    let bytes = serde_json::to_vec(&state.saved).unwrap_or_default();
    let temp = self.file.with_extension("tmp");
    if let Err(e) = std::fs::write(&temp, bytes).and_then(|()| std::fs::rename(&temp, &self.file)) {
      error!("cannot save the queue: {e}");
    }
  }

  pub fn snapshot(&self) -> Value {
    let state = self.state();
    let mut seen = HashSet::new();
    let recent: Vec<_> = state
      .saved
      .history
      .iter()
      .rev()
      .filter(|e| seen.insert(&e.song.id))
      .take(50)
      .collect();
    json!({
      "type": "state",
      "current": state.current,
      "queue": state.saved.queue,
      "upcoming": state.upcoming,
      "recent": recent,
      "position": state.position().as_secs_f64(),
      "running": state.since.is_some(),
      "paused": state.paused,
      "loading": state.current.is_some() && state.handle.is_none(),
      "matched": state.saved.matched,
      "connected": state.channel.is_some(),
      "error": state.error,
    })
  }

  pub fn current(&self) -> Option<(Song, bool)> {
    let state = self.state();
    Some((state.current.as_ref()?.song.clone(), state.paused))
  }

  pub fn channel(&self) -> Option<ChannelId> {
    self.state().channel
  }

  /// Joins the listener's channel unless the bot is already in one.
  async fn join(self: &Arc<Self>, channel: Option<ChannelId>) -> Result<()> {
    let _guard = self.joining.lock().await;
    if self.channel().is_some() {
      return Ok(());
    }
    let channel = channel.ok_or("Join a voice channel first")?;
    let call = self.voice.join(self.guild, channel).await?;
    let mut call = call.lock().await;
    call.set_bitrate(Bitrate::Bits(256_000));
    call.remove_all_global_events();
    for event in [
      CoreEvent::DriverConnect,
      CoreEvent::DriverReconnect,
      CoreEvent::DriverDisconnect,
    ] {
      call.add_global_event(event.into(), Connection(Arc::downgrade(self)));
    }
    let mut state = self.state();
    state.channel = Some(channel);
    state.alone = false;
    Ok(())
  }

  pub async fn reconnect(self: &Arc<Self>) -> Result<()> {
    let channel = self.channel().ok_or("Nothing is playing")?;
    let _guard = self.joining.lock().await;
    if let Some(call) = self.voice.get(self.guild) {
      let left = self.left.notified();
      call.lock().await.leave().await?;
      // Joining before Discord confirms the departure makes Songbird drop the new connection.
      let _ = tokio::time::timeout(Duration::from_secs(3), left).await;
    }
    self.voice.join(self.guild, channel).await?;
    Ok(())
  }

  pub async fn stop(&self) {
    {
      let mut state = self.state();
      state.end_current();
      state.channel = None;
      state.paused = false;
      self.save(&state);
    }
    self.changed();
    let _ = self.voice.remove(self.guild).await;
  }

  /// Follows the bot's own voice channel and whether anyone else is in it.
  pub async fn presence(self: &Arc<Self>, channel: Option<ChannelId>, alone: bool) {
    let Some(channel) = channel else {
      self.left.notify_waiters();
      // The bot is also absent briefly while it reconnects.
      if self.channel().is_some() && self.joining.try_lock().is_ok() {
        self.stop().await;
      }
      return;
    };
    let mut state = self.state();
    if state.channel.is_none() {
      return;
    }
    state.channel = Some(channel);
    if state.alone == alone {
      return;
    }
    state.alone = alone;
    state.apply();
    drop(state);
    self.changed();
    if alone {
      let room = self.clone();
      tokio::spawn(async move {
        let mut changes = room.watch();
        let wait = async { while room.state().alone && changes.changed().await.is_ok() {} };
        if tokio::time::timeout(Duration::from_secs(300), wait)
          .await
          .is_err()
        {
          room.stop().await;
        }
      });
    }
  }

  pub async fn add(
    self: &Arc<Self>,
    songs: Vec<Song>,
    next: bool,
    channel: Option<ChannelId>,
  ) -> Result<()> {
    self.join(channel).await?;
    let idle = {
      let mut state = self.state();
      let entries: Vec<_> = songs.into_iter().map(|s| state.entry(s, true)).collect();
      let at = if next { 0 } else { state.saved.queue.len() };
      state.saved.queue.splice(at..at, entries);
      state.error = None;
      self.save(&state);
      state.current.is_none()
    };
    if idle {
      self.advance(None);
    } else {
      self.changed();
      self.preload();
    }
    self.refill(true);
    Ok(())
  }

  pub async fn toggle(self: &Arc<Self>, channel: Option<ChannelId>) -> Result<()> {
    self.join(channel).await?;
    let idle = {
      let mut state = self.state();
      if state.current.is_some() {
        state.paused = !state.paused;
        state.apply();
      }
      state.current.is_none()
    };
    if idle {
      self.advance(None);
    }
    self.changed();
    Ok(())
  }

  pub fn skip(self: &Arc<Self>) {
    if self.channel().is_some() {
      self.advance(None);
    }
  }

  /// Restarts the song, or returns to the one before it near the start.
  pub fn previous(self: &Arc<Self>) -> Result<()> {
    {
      let mut state = self.state();
      if state.channel.is_none() {
        return Ok(());
      }
      if state.position() < Duration::from_secs(4)
        && let Some(last) = state.saved.history.pop_back()
      {
        if let Some(current) = state.current.take() {
          state.saved.queue.insert(0, current);
        }
        state.saved.queue.insert(0, last);
      } else {
        drop(state);
        return self.seek(0.);
      }
    }
    self.advance(None);
    Ok(())
  }

  pub fn seek(&self, seconds: f64) -> Result<()> {
    {
      let mut state = self.state();
      let position = Duration::try_from_secs_f64(seconds)?;
      let Some(handle) = &state.handle else {
        return Ok(());
      };
      let _ = handle.seek(position);
      state.offset = position;
      state.since = state.since.map(|_| Instant::now());
    }
    self.changed();
    Ok(())
  }

  pub fn set_matched(&self, matched: bool) {
    {
      let mut state = self.state();
      state.saved.matched = matched;
      if let Some(handle) = &state.handle {
        let _ = handle.set_volume(state.volume());
      }
      self.save(&state);
    }
    self.changed();
  }

  pub fn remove(self: &Arc<Self>, entry: u64) {
    {
      let mut state = self.state();
      state.saved.queue.retain(|e| e.entry != entry);
      if let Some(i) = state.upcoming.iter().position(|e| e.entry == entry) {
        let key = state.upcoming.remove(i).song.key();
        state.removed.insert(key);
      }
      self.save(&state);
    }
    self.changed();
    self.preload();
    self.refill(false);
  }

  /// Moves a song before another one in the queue, or to its end. Autoplay songs join the queue.
  pub fn reorder(self: &Arc<Self>, entry: u64, before: Option<u64>) {
    {
      let mut state = self.state();
      let state = &mut *state;
      let moved = [&mut state.saved.queue, &mut state.upcoming]
        .into_iter()
        .find_map(|list| {
          let i = list.iter().position(|e| e.entry == entry)?;
          Some(list.remove(i))
        });
      let Some(mut moved) = moved else { return };
      moved.picked = true;
      let queue = &mut state.saved.queue;
      let at = before
        .and_then(|id| queue.iter().position(|e| e.entry == id))
        .unwrap_or(queue.len());
      queue.insert(at, moved);
      self.save(state);
    }
    self.changed();
    self.preload();
  }

  /// Skips straight to a queued or upcoming song.
  pub fn jump(self: &Arc<Self>, entry: u64) {
    let first = self.state().saved.queue.first().map(|e| e.entry);
    if first != Some(entry) {
      self.reorder(entry, first);
    }
    if self
      .state()
      .saved
      .queue
      .first()
      .is_some_and(|e| e.entry == entry)
    {
      self.skip();
    }
  }

  /// Plays the next song. An ended track passes its generation, so only the current one counts.
  fn advance(self: &Arc<Self>, ended: Option<u64>) {
    let generation = {
      let mut state = self.state();
      if state.channel.is_none() || ended.is_some_and(|g| g != state.generation) {
        return;
      }
      state.end_current();
      state.paused = false;
      state.current = if !state.saved.queue.is_empty() {
        Some(state.saved.queue.remove(0))
      } else if !state.upcoming.is_empty() {
        Some(state.upcoming.remove(0))
      } else {
        None
      };
      self.save(&state);
      state.current.is_some().then_some(state.generation)
    };
    self.changed();
    self.refill(false);
    if let Some(generation) = generation {
      tokio::spawn(self.clone().start(generation));
    }
  }

  async fn start(self: Arc<Self>, generation: u64) {
    let (song, download) = {
      let mut state = self.state();
      let Some(song) = state.current.as_ref().map(|e| e.song.clone()) else {
        return;
      };
      if state.generation != generation {
        return;
      }
      let download = state.download(&song.id);
      (song, download)
    };
    let audio = download
      .get_or_try_init(|| youtube::download(&self.http, &song.id))
      .await;
    let call = self.voice.get(self.guild);
    let result = match (audio, call) {
      (Ok(audio), Some(call)) => {
        let mut call = call.lock().await;
        let mut state = self.state();
        if state.generation != generation {
          return;
        }
        state.gain = audio.gain;
        let track = Track::from(Input::from(audio.data.clone())).volume(state.volume());
        let handle = call.play(track.pause());
        for event in [TrackEvent::End, TrackEvent::Error] {
          let ended = Ended {
            room: Arc::downgrade(&self),
            generation,
          };
          let _ = handle.add_event(event.into(), ended);
        }
        state.handle = Some(handle);
        state.failures = 0;
        state.apply();
        Ok(())
      }
      (Err(e), _) => Err(e),
      (_, None) => return,
    };
    if let Err(e) = result {
      warn!("cannot play {}: {e}", song.id);
      let give_up = {
        let mut state = self.state();
        if state.generation != generation {
          return;
        }
        state.error = Some(format!("Couldn't play {}", song.title));
        state.failures = (state.failures + 1) % 5;
        state.failures == 0
      };
      // Something is wrong beyond one song, so stop trying.
      if give_up {
        return self.stop().await;
      }
      return self.advance(Some(generation));
    }
    self.changed();
    self.preload();
  }

  fn preload(self: &Arc<Self>) {
    let (id, download) = {
      let mut state = self.state();
      if state.handle.is_none() {
        return;
      }
      let next = state.saved.queue.first().or(state.upcoming.first());
      let Some(id) = next.map(|e| e.song.id.clone()) else {
        return;
      };
      let download = state.download(&id);
      (id, download)
    };
    let http = self.http.clone();
    tokio::spawn(async move {
      let init = || youtube::download(&http, &id);
      if let Err(e) = download.get_or_try_init(init).await {
        warn!("cannot preload {id}: {e}");
      }
    });
  }

  /// Picks upcoming songs from the radios of recently chosen songs, starting over when `fresh`.
  fn refill(self: &Arc<Self>, fresh: bool) {
    let (refill, seeds) = {
      let mut state = self.state();
      if !fresh && state.upcoming.len() >= UPCOMING / 2 {
        return;
      }
      state.refill += 1;
      let mut seeds: Vec<String> = Vec::new();
      let picked = state.saved.queue.iter().rev();
      let picked = picked
        .chain(&state.current)
        .chain(state.saved.history.iter().rev())
        .filter(|e| e.picked);
      // What is playing also counts, which keeps a long autoplay run from circling its first songs.
      for entry in picked.take(4).chain(&state.current) {
        if !seeds.contains(&entry.song.id) {
          seeds.push(entry.song.id.clone());
        }
      }
      (state.refill, seeds)
    };
    if seeds.is_empty() {
      return;
    }
    let room = self.clone();
    tokio::spawn(async move {
      let mut tasks = JoinSet::new();
      for (i, id) in seeds.into_iter().enumerate() {
        let http = room.http.clone();
        tasks.spawn(async move { (i, music::radio(&http, &id).await) });
      }
      let mut radios = Vec::new();
      for (i, radio) in tasks.join_all().await {
        match radio {
          Ok(songs) => radios.push((i, songs.into_iter().skip(1))),
          Err(e) => warn!("cannot load a radio: {e}"),
        }
      }
      radios.sort_by_key(|(i, _)| *i);
      let start = {
        let mut state = room.state();
        if state.refill != refill {
          return;
        }
        if fresh && !radios.is_empty() {
          state.upcoming.clear();
        }
        let history = state.saved.history.iter().rev().take(100);
        let mut used: HashSet<_> = history
          .chain(&state.saved.queue)
          .chain(&state.upcoming)
          .chain(&state.current)
          .map(|e| e.song.key())
          .collect();
        while state.upcoming.len() < UPCOMING {
          let mut found = false;
          for (_, radio) in &mut radios {
            let song = radio.find(|s| {
              // Hour-long mixes are not songs.
              (30..900).contains(&s.seconds())
                && !state.removed.contains(&s.key())
                && used.insert(s.key())
            });
            if let Some(song) = song {
              found = true;
              let entry = state.entry(song, false);
              state.upcoming.push(entry);
            }
          }
          if !found {
            break;
          }
        }
        state.channel.is_some() && state.current.is_none() && !state.upcoming.is_empty()
      };
      if start {
        room.advance(None);
      } else {
        room.changed();
        room.preload();
      }
    });
  }
}
