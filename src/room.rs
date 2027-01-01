//! One server's queue, playback and autoplay.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rand::seq::SliceRandom;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use serenity::all::{ChannelId, GuildId, Member, UserId};
use serenity::async_trait;
use serenity::futures::future::join_all;
use songbird::driver::Bitrate;
use songbird::events::context_data::DisconnectReason;
use songbird::input::Input;
use songbird::tracks::{ReadyState, Track, TrackHandle};
use songbird::{CoreEvent, Event, EventContext, EventHandler, Songbird, TrackEvent};
use tokio::sync::{OnceCell, broadcast, watch};
use tracing::{error, info, warn};

use crate::Result;
use crate::music::{self, Song};
use crate::youtube::{self, Refused};

const HISTORY: usize = 200;
const UPCOMING: usize = 20;
/// Keeps the queue small enough to send to every open player.
const QUEUE: usize = 1000;
/// How many seconds a paused song stays in the call. Songbird keeps numbering packets that it does
/// not send, and listeners may hear nothing for a while after a large jump.
const PARK: u32 = 30;
const GONE: &str = "That song is no longer in the queue";
const LATE: &str = "Too late to undo";
const RECENT: usize = 24;
/// As loud as Discord's own slider makes the original at 50%, which leaves room to turn it up.
const VOLUME: f32 = 0.056;

#[derive(Clone, Serialize, Deserialize)]
pub struct Person {
  /// Tells people apart when their names match.
  #[serde(default)]
  pub id: UserId,
  pub name: String,
  pub avatar: String,
}

impl From<&Member> for Person {
  fn from(member: &Member) -> Self {
    Self {
      id: member.user.id,
      name: member.display_name().into(),
      avatar: member.face(),
    }
  }
}

#[derive(Clone, Serialize, Deserialize)]
struct Entry {
  entry: u64,
  #[serde(flatten)]
  song: Song,
  /// Chosen by a person rather than autoplay.
  picked: bool,
  /// Who chose it.
  by: Option<Person>,
  /// Put at the front by hand, where shuffling leaves it.
  #[serde(default)]
  first: bool,
}

impl Entry {
  fn owner(&self) -> Option<UserId> {
    self.by.as_ref().map(|person| person.id)
  }
}

/// Something a person did that the others in the call should hear about.
#[derive(Clone)]
pub struct Notice {
  /// The page it was done on, which already knows.
  pub page: u64,
  pub by: Option<Person>,
  pub text: String,
  /// Removed songs, which anyone may bring back.
  pub entries: Vec<u64>,
  /// The song that was left and can be returned to.
  pub back: Option<u64>,
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
  history: VecDeque<Entry>,
  /// Saved so that a restart does not lose it.
  #[serde(default)]
  current: Option<Entry>,
  queue: Vec<Entry>,
  /// Who turned shuffle off.
  #[serde(default)]
  ordered: HashSet<UserId>,
}

/// What a player was last sent, as the songs ahead and the last one that ended.
pub type Listed = Option<(Vec<(u64, bool)>, Option<u64>)>;

/// The song someone just left, for going back to it.
struct Left {
  song: Entry,
  position: Duration,
  paused: bool,
  /// The song played instead, unless the music was stopped.
  next: Option<Taken>,
}

/// A song and its former place.
struct Taken {
  entry: Entry,
  queued: bool,
  at: usize,
}

type Download = Arc<OnceCell<youtube::Audio>>;

#[derive(Default)]
struct State {
  saved: Saved,
  upcoming: Vec<Entry>,
  /// Whose songs wait while the others' play.
  off: HashSet<UserId>,
  /// Plays next, whoever added it.
  chosen: Option<u64>,
  removed: HashSet<String>,
  left: Option<Left>,
  /// Where to pick up a song that is being returned to, and whether it was paused.
  resume: Option<(u64, Duration, bool)>,
  /// Removed songs and their former places, for undoing.
  trash: VecDeque<(usize, Entry)>,
  downloads: VecDeque<(String, Download)>,
  handle: Option<TrackHandle>,
  channel: Option<ChannelId>,
  paused: bool,
  paused_by: Option<Person>,
  alone: bool,
  offset: Duration,
  since: Option<Instant>,
  /// Changes with the current song, so late downloads and end events are ignored.
  generation: u64,
  refill: u64,
  entries: u64,
  failures: u32,
  /// The current song failed for a reason that affects every song, so resuming tries it again.
  blocked: bool,
  /// The current song was taken out of the call during a long pause.
  parked: bool,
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
  pub notices: broadcast::Sender<Notice>,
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
    room.advance(self.generation);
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

pub fn read<T: DeserializeOwned + Default>(file: &Path) -> T {
  let bytes = std::fs::read(file).unwrap_or_default();
  serde_json::from_slice(&bytes).unwrap_or_default()
}

pub fn write(file: &Path, value: &impl Serialize) -> Result<()> {
  let temp = file.with_extension("tmp");
  std::fs::write(&temp, serde_json::to_vec(value)?)?;
  Ok(std::fs::rename(&temp, file)?)
}

type Radio = std::iter::Skip<std::vec::IntoIter<Song>>;

/// Loads the songs related to each of the given ones.
async fn radios(http: &reqwest::Client, seeds: Vec<String>) -> Vec<Radio> {
  let radios = seeds.iter().map(|id| music::radio(http, id));
  let radios = join_all(radios).await.into_iter();
  let radios = radios.filter_map(|radio| {
    radio
      .inspect_err(|e| warn!("cannot load a radio: {e}"))
      .ok()
  });
  // Each starts with the song it is based on.
  radios.map(|songs| songs.into_iter().skip(1)).collect()
}

/// Takes acceptable songs from each radio in turn.
fn blend(radios: &mut [Radio], count: usize, mut accept: impl FnMut(&Song) -> bool) -> Vec<Song> {
  let mut songs = Vec::new();
  while songs.len() < count {
    let before = songs.len();
    for radio in &mut *radios {
      // Hour-long mixes are not songs.
      songs.extend(radio.find(|s| (30..900).contains(&s.seconds()) && accept(s)));
    }
    if songs.len() == before {
      break;
    }
  }
  songs
}

impl State {
  fn entry(&mut self, song: Song, picked: bool, by: Option<Person>) -> Entry {
    self.entries += 1;
    Entry {
      entry: self.entries,
      song,
      picked,
      by,
      first: false,
    }
  }

  /// Queues someone's songs so that everyone who added some takes turns. Songs already queued keep
  /// their order.
  fn deal(&mut self, entries: Vec<Entry>) {
    let Some(owner) = entries.first().map(Entry::owner) else {
      return;
    };
    let queue = &mut self.saved.queue;
    // Songs left waiting should not play in place of the one just chosen.
    let (mut at, last) = match &self.saved.current {
      None => (0, queue.first().map(Entry::owner)),
      Some(current) => match queue.iter().rposition(|e| e.owner() == owner) {
        Some(last) => (last + 1, Some(owner)),
        None => (0, Some(current.owner())),
      },
    };
    let mut played: HashSet<_> = last.into_iter().collect();
    for entry in entries {
      // Everyone else has one turn first.
      while queue.get(at).is_some_and(|e| played.insert(e.owner())) {
        at += 1;
      }
      queue.insert(at, entry);
      at += 1;
      played = HashSet::from([owner]);
    }
  }

  /// Whether someone's songs are shuffled, which only people who can be told apart can turn off.
  fn shuffles(&self, owner: Option<UserId>) -> bool {
    owner.is_some_and(|owner| !self.saved.ordered.contains(&owner))
  }

  /// The places of someone's songs that may change order among themselves.
  fn places(&self, owner: Option<UserId>) -> Vec<usize> {
    let queue = self.saved.queue.iter().enumerate();
    let own = queue.filter(|(_, e)| e.owner() == owner && !e.first);
    own.map(|(at, _)| at).collect()
  }

  /// Spreads someone's songs numbered `since` or later at random among their others, which keep
  /// their order.
  fn mix(&mut self, places: &[usize], since: u64) {
    let songs = places.iter().map(|at| self.saved.queue[*at].clone());
    let (mut new, old): (Vec<_>, Vec<_>) = songs.partition(|e| e.entry >= since);
    let mut turns = [vec![true; new.len()], vec![false; old.len()]].concat();
    let rng = &mut rand::rng();
    new.shuffle(rng);
    turns.shuffle(rng);
    let (mut new, mut old) = (new.into_iter(), old.into_iter());
    for (at, turn) in places.iter().zip(turns) {
      if let Some(entry) = if turn { new.next() } else { old.next() } {
        self.saved.queue[*at] = entry;
      }
    }
  }

  fn plays(&self, entry: &Entry) -> bool {
    !entry.picked || entry.owner().is_none_or(|owner| !self.off.contains(&owner))
  }

  /// Turns everyone back on once only songs that are turned off are left, which would otherwise
  /// never play.
  fn settle(&mut self) {
    if !self.saved.queue.iter().any(|e| self.plays(e)) {
      self.welcome();
    }
  }

  /// Turns everyone back on.
  fn welcome(&mut self) {
    if !self.off.is_empty() {
      self.off.clear();
      self.even();
    }
  }

  /// Has everyone take turns again, since those who kept playing have used up their next ones.
  fn even(&mut self) {
    let queue = std::mem::take(&mut self.saved.queue);
    let (first, rest): (Vec<_>, Vec<_>) = queue.into_iter().partition(|e| e.first);
    let last = first.last().or(self.saved.current.as_ref());
    let last = last.or(self.saved.history.back()).map(Entry::owner);
    let mut turns: Vec<(_, VecDeque<_>)> = Vec::new();
    for entry in rest {
      let owner = entry.owner();
      match turns.iter_mut().find(|(other, _)| *other == owner) {
        Some((_, songs)) => songs.push_back(entry),
        None => turns.push((owner, [entry].into())),
      }
    }
    // Whoever played last lets the others go first.
    turns.sort_by_key(|(owner, _)| Some(*owner) == last);
    self.saved.queue = first;
    while turns.iter().any(|(_, songs)| !songs.is_empty()) {
      let round = turns.iter_mut().filter_map(|(_, songs)| songs.pop_front());
      self.saved.queue.extend(round);
    }
  }

  /// The place in the queue of the song to play next.
  fn next(&self) -> Option<usize> {
    let queue = &self.saved.queue;
    let chosen = queue.iter().position(|e| Some(e.entry) == self.chosen);
    chosen.or_else(|| queue.iter().position(|e| self.plays(e)))
  }

  /// Turns someone back on when they queue a song.
  fn admit(&mut self, by: Option<&Person>) {
    if by.is_some_and(|person| self.off.remove(&person.id)) {
      self.even();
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

  /// Takes a paused song out of the call, keeping its position.
  fn park(&mut self) {
    self.generation += 1;
    self.parked = true;
    if let Some(handle) = self.handle.take() {
      let _ = handle.stop();
    }
  }

  /// Whether a parked song should be put back into the call now.
  fn unpark(&mut self) -> bool {
    !self.paused && !self.alone && std::mem::take(&mut self.parked)
  }

  /// Notes the current song and what is about to play instead, for going back.
  fn leave(&mut self, next: Option<Taken>) {
    let position = self.position();
    if let Some(song) = self.saved.current.clone() {
      self.left = Some(Left {
        song,
        position,
        paused: self.paused,
        next,
      });
    }
  }

  fn find(&self, entry: u64) -> Option<Taken> {
    let lists = [(true, &self.saved.queue), (false, &self.upcoming)];
    lists.into_iter().find_map(|(queued, list)| {
      let at = list.iter().position(|e| e.entry == entry)?;
      let entry = list[at].clone();
      Some(Taken { entry, queued, at })
    })
  }

  /// Whether the song that was left can still be returned to.
  fn returnable(&self, entry: u64) -> bool {
    let current = self.saved.current.as_ref().map(|e| e.entry);
    self.left.as_ref().is_some_and(|left| {
      left.song.entry == entry && current == left.next.as_ref().map(|t| t.entry.entry)
    })
  }

  fn end_current(&mut self) {
    self.generation += 1;
    self.blocked = false;
    self.parked = false;
    self.offset = Duration::ZERO;
    self.since = None;
    if let Some(handle) = self.handle.take() {
      let _ = handle.stop();
    }
    if let Some(entry) = self.saved.current.take() {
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
    let mut saved: Saved = read(&file);
    if let Some(mut current) = saved.current.take() {
      current.first = true;
      saved.queue.insert(0, current);
    }
    let entries = saved.history.iter().chain(&saved.queue);
    let last = entries.map(|e| e.entry).max().unwrap_or_default();
    // Open players may still show songs from before a restart, whose numbers must stay unused.
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let entries = last.max(now.map_or(0, |t| t.as_millis() as u64));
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
      notices: broadcast::Sender::new(16),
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

  pub fn changed(&self) {
    self.changes.send_replace(());
  }

  fn save(&self, state: &State) {
    if let Err(e) = write(&self.file, &state.saved) {
      error!("cannot save the queue: {e}");
    }
  }

  /// What players show. The songs ahead and behind are left out while they are the ones already
  /// `listed`.
  pub fn snapshot(&self, listed: &mut Listed) -> Value {
    let state = self.state();
    let mut snapshot = json!({
      "type": "state",
      "current": state.saved.current,
      "position": state.position().as_secs_f64(),
      "running": state.since.is_some(),
      "paused": state.paused,
      "paused_by": state.paused_by,
      "alone": state.alone,
      "loading": state.saved.current.is_some()
        && state.handle.is_none()
        && !(state.blocked || state.parked),
      "error": state.error,
      "off": state.off,
    });
    let songs = state.saved.queue.iter().chain(&state.upcoming);
    let songs = songs.map(|e| (e.entry, e.picked)).collect();
    let songs = Some((songs, state.saved.history.back().map(|e| e.entry)));
    if *listed != songs {
      let mut seen = HashSet::new();
      let recent = state.saved.history.iter().rev().map(|e| &e.song);
      let recent = recent.filter(|s| seen.insert(s.key())).take(RECENT);
      snapshot["recent"] = json!(recent.collect::<Vec<_>>());
      snapshot["queue"] = json!(state.saved.queue);
      snapshot["upcoming"] = json!(state.upcoming);
      *listed = songs;
    }
    snapshot
  }

  /// The title of the playing song, or of one ahead.
  pub fn title(&self, entry: Option<u64>) -> Option<String> {
    let state = self.state();
    let mut songs = state.saved.queue.iter().chain(&state.upcoming);
    let found = match entry {
      Some(entry) => songs.find(|e| e.entry == entry),
      None => state.saved.current.as_ref(),
    };
    found.map(|e| e.song.title.clone())
  }

  pub fn playing(&self) -> Option<u64> {
    self.state().saved.current.as_ref().map(|e| e.entry)
  }

  pub fn paused(&self) -> bool {
    self.state().paused
  }

  /// The playing song's title and artist.
  pub fn current(&self) -> Option<String> {
    let state = self.state();
    let song = &state.saved.current.as_ref()?.song;
    Some(format!("{}, {}", song.title, song.artist))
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
    // Someone may have stopped the music meanwhile.
    if self.channel().is_none() {
      return Ok(());
    }
    self.voice.join(self.guild, channel).await?;
    Ok(())
  }

  pub async fn stop(&self) {
    {
      let mut state = self.state();
      // Resuming should be heard, even if the song was paused.
      state.paused = false;
      state.leave(None);
      state.end_current();
      state.channel = None;
      state.welcome();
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
    let unparked = state.unpark().then_some(state.generation);
    drop(state);
    if let Some(generation) = unparked {
      tokio::spawn(self.clone().start(generation));
    }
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
    by: Option<Person>,
  ) -> Result<Value> {
    self.join(channel).await?;
    let (ids, idle) = {
      let mut state = self.state();
      let space = QUEUE.saturating_sub(state.saved.queue.len());
      if space == 0 {
        return Err(format!("The queue is full at {QUEUE} songs").into());
      }
      let since = state.entries + 1;
      let mut entries: Vec<_> = songs
        .into_iter()
        .take(space)
        .map(|s| state.entry(s, true, by.clone()))
        .collect();
      state.admit(by.as_ref());
      let ids: Vec<_> = entries.iter().map(|e| e.entry).collect();
      let owner = by.as_ref().map(|person| person.id);
      if next {
        entries.iter_mut().for_each(|e| e.first = true);
        state.saved.queue.splice(0..0, entries);
      } else if state.shuffles(owner) {
        entries.shuffle(&mut rand::rng());
        state.deal(entries);
        let mut places = state.places(owner);
        // Something just chosen starts the music, not a song left waiting.
        if state.saved.current.is_none() {
          places.retain(|at| *at > 0);
        }
        state.mix(&places, since);
      } else {
        state.deal(entries);
      }
      state.error = None;
      self.save(&state);
      (
        ids,
        state.saved.current.is_none().then_some(state.generation),
      )
    };
    if let Some(generation) = idle {
      self.advance(generation);
    } else {
      self.changed();
      self.preload();
    }
    self.refill(true);
    Ok(json!({"entries": ids, "started": idle.is_some()}))
  }

  pub async fn toggle(
    self: &Arc<Self>,
    paused: Option<bool>,
    channel: Option<ChannelId>,
    by: Option<Person>,
  ) -> Result<bool> {
    self.join(channel).await?;
    let (generation, idle, retry) = {
      let mut state = self.state();
      if state.saved.current.is_some() {
        // Two people pausing together both want silence.
        if paused == Some(state.paused) {
          return Ok(false);
        }
        state.paused = !state.paused;
        state.paused_by = by;
        state.apply();
      }
      let retry = std::mem::take(&mut state.blocked) | state.unpark();
      if retry {
        state.error = None;
      }
      (state.generation, state.saved.current.is_none(), retry)
    };
    if idle {
      self.advance(generation);
    } else if retry {
      tokio::spawn(self.clone().start(generation));
    }
    self.changed();
    Ok(true)
  }

  /// Skips a song, unless someone else already has.
  pub fn skip(self: &Arc<Self>, entry: Option<u64>) -> bool {
    let generation = {
      let mut state = self.state();
      let current = state.saved.current.as_ref().map(|e| e.entry);
      if state.channel.is_none() || (entry.is_some() && entry != current) {
        return false;
      }
      if entry.is_some() {
        let next = match state.next() {
          Some(at) => Some((state.saved.queue[at].clone(), true, at)),
          None => state.upcoming.first().map(|e| (e.clone(), false, 0)),
        };
        let next = next.map(|(entry, queued, at)| Taken { entry, queued, at });
        state.leave(next);
      }
      state.generation
    };
    self.advance(generation);
    true
  }

  /// Restarts the song, or returns to the one before it near the start.
  pub fn previous(self: &Arc<Self>) -> Result<()> {
    let generation = {
      let mut state = self.state();
      if state.channel.is_none() {
        return Ok(());
      }
      if state.position() < Duration::from_secs(4)
        && let Some(last) = state.saved.history.pop_back()
      {
        if let Some(mut current) = state.saved.current.take() {
          current.first = true;
          state.saved.queue.insert(0, current);
        }
        state.chosen = Some(last.entry);
        state.saved.queue.insert(0, last);
      } else {
        drop(state);
        return self.seek(0., None).map(|_| ());
      }
      state.generation
    };
    self.advance(generation);
    Ok(())
  }

  pub fn seek(&self, seconds: f64, entry: Option<u64>) -> Result<bool> {
    {
      let mut state = self.state();
      // The song may have changed while someone was choosing a place in it.
      if entry.is_some() && entry != state.saved.current.as_ref().map(|e| e.entry) {
        return Ok(false);
      }
      if state.saved.current.is_none() {
        return Ok(false);
      }
      let position = Duration::try_from_secs_f64(seconds)?;
      // A song that is still loading starts from here instead.
      if let Some(handle) = &state.handle {
        let _ = handle.seek(position);
      }
      state.offset = position;
      state.since = state.since.map(|_| Instant::now());
    }
    self.changed();
    Ok(true)
  }

  pub fn remove(self: &Arc<Self>, entries: &[u64]) {
    {
      let mut state = self.state();
      let state = &mut *state;
      for id in entries {
        for list in [&mut state.saved.queue, &mut state.upcoming] {
          if let Some(i) = list.iter().position(|e| e.entry == *id) {
            let entry = list.remove(i);
            if !entry.picked {
              state.removed.insert(entry.song.key());
            }
            state.trash.push_back((i, entry));
          }
        }
      }
      state.settle();
      while state.trash.len() > QUEUE {
        state.trash.pop_front();
      }
      self.save(state);
    }
    self.changed();
    self.preload();
    self.refill(false);
  }

  /// Turns someone's waiting songs on or off. Returns their name if this changed anything, and
  /// whether it left everyone on.
  pub fn filter(self: &Arc<Self>, person: UserId, on: bool) -> Option<(String, bool)> {
    let changed = {
      let mut state = self.state();
      let mut people = state.saved.queue.iter().filter_map(|e| e.by.as_ref());
      let name = people.find(|by| by.id == person)?.name.clone();
      let changed = if on {
        state.off.remove(&person)
      } else {
        state.off.insert(person)
      };
      if !changed {
        return None;
      }
      if on {
        state.even();
      }
      state.settle();
      (name, !on && state.off.is_empty())
    };
    self.changed();
    self.preload();
    Some(changed)
  }

  pub fn shuffles(&self, person: UserId) -> bool {
    self.state().shuffles(Some(person))
  }

  /// Shuffles someone's songs from now on, or puts them back in the order they were added. Returns
  /// whether that moved any.
  pub fn shuffle(self: &Arc<Self>, person: UserId, on: bool) -> bool {
    let places = {
      let mut state = self.state();
      if state.shuffles(Some(person)) == on {
        return false;
      }
      let places = state.places(Some(person));
      if on {
        state.saved.ordered.remove(&person);
        state.mix(&places, 0);
      } else {
        state.saved.ordered.insert(person);
        let songs = places.iter().map(|at| state.saved.queue[*at].clone());
        let mut songs: Vec<_> = songs.collect();
        songs.sort_by_key(|e| e.entry);
        for (at, entry) in places.iter().zip(songs) {
          state.saved.queue[*at] = entry;
        }
      }
      self.save(&state);
      places
    };
    self.changed();
    self.preload();
    places.len() > 1
  }

  /// Puts removed songs back where they were.
  pub fn restore(self: &Arc<Self>, entries: &[u64]) {
    {
      let mut state = self.state();
      let state = &mut *state;
      // Each place was noted after the earlier removals, so the last one goes back first.
      for id in entries.iter().rev() {
        let at = state.trash.iter().rposition(|(_, e)| e.entry == *id);
        let Some((i, entry)) = at.and_then(|at| state.trash.remove(at)) else {
          continue;
        };
        state.removed.remove(&entry.song.key());
        let list = if entry.picked {
          &mut state.saved.queue
        } else {
          &mut state.upcoming
        };
        list.insert(i.min(list.len()), entry);
      }
      state.settle();
      self.save(state);
    }
    self.changed();
    self.preload();
  }

  /// Moves a song before another one in the queue, or to its end. Autoplay songs join the queue.
  pub fn reorder(self: &Arc<Self>, entry: u64, before: Option<u64>, by: Option<Person>) {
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
      if !moved.picked {
        state.admit(by.as_ref());
        moved.picked = true;
        moved.by = by;
      }
      let queue = &state.saved.queue;
      let at = before
        .and_then(|id| queue.iter().position(|e| e.entry == id))
        .unwrap_or(queue.len());
      moved.first = !queue[..at].iter().any(|e| state.plays(e));
      state.saved.queue.insert(at, moved);
      self.save(state);
    }
    self.changed();
    self.preload();
  }

  /// Skips straight to a queued or upcoming song.
  pub async fn jump(
    self: &Arc<Self>,
    entry: u64,
    channel: Option<ChannelId>,
    by: Option<Person>,
  ) -> Result<()> {
    let known = |state: &State| {
      state.find(entry).is_some()
        || state
          .saved
          .current
          .as_ref()
          .is_some_and(|e| e.entry == entry)
    };
    if !known(&self.state()) {
      return Err(GONE.into());
    }
    self.join(channel).await?;
    let first = {
      let mut state = self.state();
      if state
        .saved
        .current
        .as_ref()
        .is_some_and(|e| e.entry == entry)
      {
        return Ok(());
      }
      let next = state.find(entry).ok_or(GONE)?;
      state.leave(Some(next));
      state.saved.queue.first().map(|e| e.entry)
    };
    if first != Some(entry) {
      self.reorder(entry, first, by);
    }
    let ready = {
      let mut state = self.state();
      let first = state.saved.queue.first().map(|e| e.entry);
      let ready = first == Some(entry);
      if ready {
        state.chosen = first;
      }
      ready
    };
    if ready {
      self.skip(None);
    }
    Ok(())
  }

  /// Returns to the song that was left by skipping, jumping to another one or stopping, as if neither
  /// had happened. Fails once another song has been left or played.
  pub async fn back(self: &Arc<Self>, entry: u64, channel: Option<ChannelId>) -> Result<()> {
    if !self.state().returnable(entry) {
      return Err(LATE.into());
    }
    self.join(channel).await?;
    let generation = {
      let mut state = self.state();
      let state = &mut *state;
      if !state.returnable(entry) {
        return Err(LATE.into());
      }
      let left = state.left.take().ok_or(LATE)?;
      state.saved.current = None;
      if let Some(Taken { entry, queued, at }) = left.next {
        let list = if queued {
          &mut state.saved.queue
        } else {
          &mut state.upcoming
        };
        list.insert(at.min(list.len()), entry);
      }
      let history = &mut state.saved.history;
      if history.back().is_some_and(|e| e.entry == left.song.entry) {
        history.pop_back();
      }
      state.resume = Some((left.song.entry, left.position, left.paused));
      state.chosen = Some(left.song.entry);
      state.saved.queue.insert(0, left.song);
      state.generation
    };
    self.advance(generation);
    Ok(())
  }

  /// Plays the next song, unless the one that was seen playing has made way already.
  fn advance(self: &Arc<Self>, seen: u64) {
    let generation = {
      let mut state = self.state();
      if state.channel.is_none() || seen != state.generation {
        return;
      }
      state.end_current();
      state.paused = false;
      let next = state.next();
      state.chosen = None;
      state.saved.current = if let Some(at) = next {
        Some(state.saved.queue.remove(at))
      } else if !state.upcoming.is_empty() {
        Some(state.upcoming.remove(0))
      } else {
        None
      };
      if let Some((entry, position, paused)) = state.resume.take()
        && state
          .saved
          .current
          .as_ref()
          .is_some_and(|e| e.entry == entry)
      {
        state.offset = position;
        state.paused = paused;
      }
      state.settle();
      self.save(&state);
      state.saved.current.is_some().then_some(state.generation)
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
      let Some(song) = state.saved.current.as_ref().map(|e| e.song.clone()) else {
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
        let track = Track::from(Input::from(audio.data.clone())).volume(VOLUME * audio.gain);
        let handle = call.play(track.pause());
        for event in [TrackEvent::End, TrackEvent::Error] {
          let ended = Ended {
            room: Arc::downgrade(&self),
            generation,
          };
          let _ = handle.add_event(event.into(), ended);
        }
        if !state.offset.is_zero() {
          let _ = handle.seek(state.offset);
        }
        state.handle = Some(handle);
        state.failures = 0;
        state.error = None;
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
        if !e.downcast_ref::<Refused>().is_some_and(|e| !e.all) {
          state.blocked = true;
          state.paused = true;
          state.paused_by = None;
          state.failures = 0;
          state.error = Some(format!(
            "Couldn't play {}, press play to try again",
            song.title
          ));
          drop(state);
          return self.changed();
        }
        state.error = Some(format!("Couldn't play {}", song.title));
        state.failures = (state.failures + 1) % 5;
        state.failures == 0
      };
      // Something is wrong beyond one song, so stop trying.
      if give_up {
        return self.stop().await;
      }
      return self.advance(generation);
    }
    self.changed();
    self.preload();
    self.keep_time(generation).await;
  }

  /// Follows the audio that was really sent, which starts late and can stall, so that the lyrics
  /// stay in step with it.
  async fn keep_time(&self, generation: u64) {
    let mut paused = 0;
    loop {
      tokio::time::sleep(Duration::from_secs(1)).await;
      let (handle, since) = {
        let mut state = self.state();
        if state.generation != generation {
          return;
        }
        paused = if state.since.is_none() { paused + 1 } else { 0 };
        if paused == PARK {
          return state.park();
        }
        let Some(handle) = &state.handle else { return };
        (handle.clone(), state.since)
      };
      if since.is_none() {
        continue;
      }
      let Ok(info) = handle.get_info().await else {
        return;
      };
      let mut state = self.state();
      // Someone may have paused or moved it meanwhile.
      if state.generation != generation
        || state.since != since
        || info.ready != ReadyState::Playable
      {
        continue;
      }
      if state.position().abs_diff(info.position) > Duration::from_millis(40) {
        state.offset = info.position;
        state.since = Some(Instant::now());
        drop(state);
        self.changed();
      }
    }
  }

  fn preload(self: &Arc<Self>) {
    let (id, download) = {
      let mut state = self.state();
      if state.handle.is_none() {
        return;
      }
      let next = state.next().map(|at| &state.saved.queue[at]);
      let next = next.or(state.upcoming.first());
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
      let picked = state.saved.queue.iter().rev().filter(|e| state.plays(e));
      let picked = picked
        .chain(&state.saved.current)
        .chain(state.saved.history.iter().rev())
        .filter(|e| e.picked);
      // What is playing also counts, which keeps a long autoplay run from circling its first songs.
      for entry in picked.take(4).chain(&state.saved.current) {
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
      let mut radios = radios(&room.http, seeds).await;
      let start = {
        let mut state = room.state();
        if state.refill != refill {
          return;
        }
        if fresh && !radios.is_empty() {
          // The next few stay, since someone may be looking forward to them.
          state.upcoming.truncate(UPCOMING / 4);
        }
        let history = state.saved.history.iter().rev().take(100);
        let mut used: HashSet<_> = history
          .chain(&state.saved.queue)
          .chain(&state.upcoming)
          .chain(&state.saved.current)
          .map(|e| e.song.key())
          .collect();
        let count = UPCOMING.saturating_sub(state.upcoming.len());
        let songs = blend(&mut radios, count, |s| {
          !state.removed.contains(&s.key()) && used.insert(s.key())
        });
        for song in songs {
          let entry = state.entry(song, false, None);
          state.upcoming.push(entry);
        }
        let start = state.channel.is_some() && state.saved.current.is_none();
        (start && !state.upcoming.is_empty()).then_some(state.generation)
      };
      if let Some(generation) = start {
        room.advance(generation);
      } else {
        room.changed();
        room.preload();
      }
    });
  }
}
