//! How the player and search results look in Discord.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serenity::all::{
  ButtonStyle, CreateActionRow, CreateButton, CreateEmbed, CreateInputText, CreateModal,
  CreateSelectMenu, CreateSelectMenuKind, CreateSelectMenuOption, InputTextStyle,
};

use crate::Result;
use crate::music::{self, Page, Song};
use crate::room::{Entry, Room, View};

/// Results shown at once, which is also Discord's limit of buttons in a row.
const SHOWN: usize = 5;

#[derive(Clone)]
pub struct Search {
  pub query: String,
  pub tab: String,
  pub page: Page,
  offset: usize,
}

impl Search {
  pub async fn new(http: &reqwest::Client, query: &str, tab: &str) -> Result<Self> {
    let page = match music::link(http, query).await? {
      Some(songs) => Page {
        songs,
        ..Page::default()
      },
      None => music::search(http, query, tab, None).await?,
    };
    Ok(Self {
      query: query.into(),
      tab: tab.into(),
      page,
      offset: 0,
    })
  }

  pub fn recent(songs: Vec<Song>) -> Self {
    Self {
      query: String::new(),
      tab: "songs".into(),
      page: Page {
        songs,
        ..Page::default()
      },
      offset: 0,
    }
  }

  fn len(&self) -> usize {
    self.page.songs.len() + self.page.albums.len()
  }

  /// Shows the next results, returning to the first ones after the last.
  pub async fn more(&mut self, http: &reqwest::Client) -> Result<()> {
    self.offset += SHOWN;
    if self.offset + SHOWN > self.len()
      && let Some(token) = self.page.next.take()
    {
      let more = music::search(http, &self.query, &self.tab, Some(&token)).await?;
      self.page.songs.extend(more.songs);
      self.page.albums.extend(more.albums);
      self.page.next = more.next;
    }
    if self.offset >= self.len() {
      self.offset = 0;
    }
    Ok(())
  }

  /// The heading, result embeds and buttons of a search kept under `id`.
  pub fn show(&self, id: u64, room: &Room) -> (String, Vec<CreateEmbed>, Vec<CreateActionRow>) {
    let heading = match (self.query.as_str(), self.len()) {
      ("", 0) => "Nothing has been played yet".into(),
      ("", _) => "Recently played".into(),
      (query, 0) => format!("No results for {}", escape(query)),
      (query, _) => format!("Results for {}", escape(query)),
    };
    let mut embeds = Vec::new();
    let mut adds = Vec::new();
    for i in self.offset..self.len().min(self.offset + SHOWN) {
      let number = i + 1;
      let (title, details, art, queued) = match self.page.songs.get(i) {
        Some(song) => {
          let explicit = if song.explicit { " (explicit)" } else { "" };
          let details = [&song.artist, &song.album, &song.length, &song.plays];
          let details = details.map(String::as_str);
          let details: Vec<_> = details.into_iter().filter(|d| !d.is_empty()).collect();
          (
            format!("{number}. {}{explicit}", escape(&song.title)),
            details.join(", "),
            &song.art,
            room.has(&song.id),
          )
        }
        None => {
          let album = &self.page.albums[i - self.page.songs.len()];
          let title = format!("{number}. {}", escape(&album.title));
          (title, album.subtitle.clone(), &album.art, false)
        }
      };
      let mut embed = CreateEmbed::new()
        .title(clip(&title, 250))
        .description(escape(&details));
      if !art.is_empty() {
        embed = embed.thumbnail(art);
      }
      embeds.push(embed);
      let label = if queued { "Added" } else { "Add" };
      adds.push(
        CreateButton::new(format!("add:{id}:{i}"))
          .label(format!("{label} {number}"))
          .style(ButtonStyle::Primary)
          .disabled(queued),
      );
    }
    let mut rows = Vec::new();
    if !adds.is_empty() {
      rows.push(CreateActionRow::Buttons(adds));
    }
    let button = |action: &str, label| {
      CreateButton::new(format!("{action}:{id}"))
        .label(label)
        .style(ButtonStyle::Secondary)
    };
    let mut controls = Vec::new();
    if !self.query.is_empty() && !self.query.starts_with("https://") {
      for (tab, label) in [
        ("songs", "Songs"),
        ("videos", "Videos"),
        ("albums", "Albums"),
      ] {
        controls.push(button(tab, label).disabled(self.tab == tab));
      }
    }
    if self.len() > SHOWN {
      controls.push(button("more", "More results"));
    }
    controls.push(button("again", "Search again"));
    rows.push(CreateActionRow::Buttons(controls));
    (heading, embeds, rows)
  }
}

pub fn player(view: &View) -> (CreateEmbed, Vec<CreateActionRow>) {
  let mut embed = match &view.current {
    Some(entry) => {
      let song = &entry.song;
      let mut lines = vec![escape(&song.artist)];
      if !song.album.is_empty() {
        lines.push(escape(&song.album));
      }
      lines.push(match view.left {
        _ if view.paused => "Paused".into(),
        // Discord counts this down by itself.
        Some(left) => format!("{}, ends {}", song.length, countdown(left)),
        None => "Loading".into(),
      });
      let embed = CreateEmbed::new()
        .title(clip(&escape(&song.title), 250))
        .description(lines.join("\n"));
      if song.art.is_empty() {
        embed
      } else {
        embed.thumbnail(&song.art)
      }
    }
    None => CreateEmbed::new()
      .title("Nothing is playing")
      .description("Join a voice channel, then add a song."),
  };
  for (name, list) in [("Up next", &view.queue), ("Autoplay", &view.upcoming)] {
    if !list.is_empty() {
      embed = embed.field(name, lines(list), false);
    }
  }
  if let Some(error) = &view.error {
    embed = embed.field("Problem", escape(error), false);
  }
  let button = |id, label| {
    CreateButton::new(id)
      .label(label)
      .style(ButtonStyle::Secondary)
  };
  let playing = view.current.is_some() && !view.paused;
  let mut rows = vec![CreateActionRow::Buttons(vec![
    button("search", "Add song").style(ButtonStyle::Primary),
    button("previous", "Previous"),
    button("toggle", if playing { "Pause" } else { "Play" }),
    button("skip", "Skip"),
    button("stop", "Stop"),
  ])];
  let options: Vec<_> = view
    .queue
    .iter()
    .chain(&view.upcoming)
    .take(25)
    .map(|entry| {
      CreateSelectMenuOption::new(clip(&entry.song.title, 100), entry.entry.to_string())
        .description(clip(&entry.song.artist, 100))
    })
    .collect();
  if !options.is_empty() {
    let menu = CreateSelectMenu::new("song", CreateSelectMenuKind::String { options });
    rows.push(CreateActionRow::SelectMenu(
      menu.placeholder("Play now, move or remove a song"),
    ));
  }
  rows.push(CreateActionRow::Buttons(vec![
    button("recent", "Recently played"),
    button("reconnect", "Reconnect audio"),
  ]));
  (embed, rows)
}

/// What can be done with a song picked from the player's menu.
pub fn choices(entry: &Entry) -> (String, Vec<CreateActionRow>) {
  let button = |action: &str, label| {
    CreateButton::new(format!("{action}:{}", entry.entry))
      .label(label)
      .style(ButtonStyle::Secondary)
  };
  let buttons = vec![
    button("now", "Play now").style(ButtonStyle::Primary),
    button("next", "Play next"),
    button("last", "Move to end"),
    button("remove", "Remove"),
  ];
  (
    format!(
      "{}, {}",
      escape(&entry.song.title),
      escape(&entry.song.artist)
    ),
    vec![CreateActionRow::Buttons(buttons)],
  )
}

pub fn search_box(id: String) -> CreateModal {
  let input = CreateInputText::new(
    InputTextStyle::Short,
    "Song, artist, album or link",
    "query",
  )
  .max_length(200);
  CreateModal::new(id, "Add song").components(vec![CreateActionRow::InputText(input)])
}

fn lines(list: &[Entry]) -> String {
  const LINES: usize = 5;
  let mut text: Vec<_> = list
    .iter()
    .take(LINES)
    .map(|entry| {
      let song = &entry.song;
      let name = clip(&format!("{}, {}", song.title, song.artist), 80);
      format!("{} `{}`", escape(&name), song.length)
    })
    .collect();
  if list.len() > LINES {
    text.push(format!("and {} more", list.len() - LINES));
  }
  text.join("\n")
}

fn countdown(left: Duration) -> String {
  let end = SystemTime::now() + left;
  let end = end.duration_since(UNIX_EPOCH).unwrap_or_default();
  format!("<t:{}:R>", end.as_secs())
}

pub fn clip(text: &str, length: usize) -> String {
  if text.chars().count() <= length {
    return text.into();
  }
  let short: String = text.chars().take(length - 1).collect();
  format!("{}…", short.trim_end())
}

fn escape(text: &str) -> String {
  let mut out = String::with_capacity(text.len());
  for c in text.chars() {
    if "\\*_~`|[]<>#".contains(c) {
      out.push('\\');
    }
    out.push(c);
  }
  out
}
