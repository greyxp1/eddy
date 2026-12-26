const $ = (id) => document.getElementById(id);
const params = new URLSearchParams(location.search);
const icons = {
  next: "M3 6h12v2H3zm0 4h12v2H3zm0 4h7v2H3zm10-1 7 4-7 4z",
  add: "M11 4h2v7h7v2h-7v7h-2v-7H4v-2h7z",
  added: "m9.5 17.6-5.3-5.3 1.4-1.4 3.9 3.9 8.9-8.9 1.4 1.4z",
  remove: "m18.7 6.7-1.4-1.4-5.3 5.3-5.3-5.3-1.4 1.4 5.3 5.3-5.3 5.3 1.4 1.4 5.3-5.3 5.3 5.3 1.4-1.4-5.3-5.3z",
  grip: "M4 8h16v2H4zm0 6h16v2H4z",
};

// Shown in the call before the rest are only counted.
const FACES = 5;

// The most songs the queue holds.
const LIMIT = 1000;

let state = { queue: [], upcoming: [], recent: [], people: [], position: 0 };
let received = 0;
let dragging = null;
let seeking = false;

function el(tag, props = {}, ...children) {
  const node = Object.assign(document.createElement(tag), props);
  node.append(...children);
  return node;
}

function drawing(name) {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 24 24");
  svg.innerHTML = `<path d="${icons[name]}"/>`;
  return svg;
}

function icon(name, label, action) {
  const button = el("button", { className: `icon ${name}`, type: "button", title: label }, drawing(name));
  button.setAttribute("aria-label", label);
  button.onclick = (event) => {
    event.stopPropagation();
    action();
  };
  return button;
}

/** Makes these the list's children, leaving the ones already in place alone. */
function arrange(list, nodes) {
  const kept = new Set(nodes);
  for (const node of [...list.children]) if (!kept.has(node)) node.remove();
  nodes.forEach((node, i) => {
    if (list.children[i] !== node) list.insertBefore(node, list.children[i] ?? null);
  });
}

/** A name inside text that opens a page. */
function link(name, action) {
  const node = el("span", { className: "link", tabIndex: 0 }, name);
  node.role = "link";
  node.onclick = (event) => {
    event.stopPropagation();
    action();
  };
  node.onkeydown = (event) => event.key === "Enter" && node.click();
  return node;
}

const artistLink = (name, id) => link(name, () => open("artist", id));
const albumLink = (song) => (song.album_id ? link(song.album, () => open("album", song.album_id)) : song.album);

function credits(song) {
  const nodes = [];
  let rest = song.artist;
  for (const { name, id } of song.artists ?? []) {
    const at = rest.indexOf(name);
    if (at < 0) continue;
    nodes.push(rest.slice(0, at), artistLink(name, id));
    rest = rest.slice(at + name.length);
  }
  return [...nodes, rest];
}

const badge = (song) => (song.explicit ? [el("span", { className: "badge", title: "Explicit" }, "E")] : []);

const avatar = (address) => address.replace(/\?size=\d+/, "?size=64");
const face = (person, title) => el("img", { className: "face", src: avatar(person.avatar), alt: "", title });
const added = ({ by }) => (by ? [face(by, `Added by ${by.name}`)] : []);

function art(item, size) {
  // Discord only loads other sites through paths mapped in the developer portal.
  const src = item.art
    .replace(/=w\d+-h\d+/, `=w${size}-h${size}`)
    .replace(/=s\d+/, `=s${size}`)
    .replace(/^https:\/\/([\w-]+)\.(googleusercontent|ggpht)\.com/, "/art/$1")
    .replace(/^https:\/\/i\.ytimg\.com/, "/ytimg");
  const image = el("img", { className: "art", src, alt: "", loading: "lazy" });
  // Google briefly refuses covers when many are requested at once.
  let tries = 0;
  image.onerror = () => {
    if (++tries < 5) setTimeout(() => (image.src = src), tries * 1000 + Math.random() * 1000);
  };
  return image;
}

const clock = (seconds) => {
  const s = Math.max(0, Math.floor(seconds));
  const minutes = Math.floor(s / 60);
  const pad = (n) => String(n).padStart(2, "0");
  return minutes < 60 ? `${minutes}:${pad(s % 60)}` : `${Math.floor(minutes / 60)}:${pad(minutes % 60)}:${pad(s % 60)}`;
};
const duration = (song) => song.length.split(":").reduce((total, part) => total * 60 + Number(part), 0);

let toastTimer;
function toast(text, label, action) {
  const [message, button] = $("toast").children;
  message.textContent = text;
  button.hidden = !label;
  button.textContent = label ?? "";
  const hide = () => $("toast").classList.remove("shown");
  button.onclick = () => {
    hide();
    action();
  };
  $("toast").classList.add("shown");
  clearTimeout(toastTimer);
  toastTimer = setTimeout(hide, label ? 7000 : 3000);
}

// Calls

let socket;
let calls = 0;
const pending = new Map();

function call(type, details) {
  return new Promise((resolve, reject) => {
    if (socket?.readyState !== WebSocket.OPEN) return reject(new Error("Reconnecting, try again in a moment"));
    pending.set(++calls, { resolve, reject });
    socket.send(JSON.stringify({ ...details, type, id: calls }));
  });
}

/** Runs a call whose only outcome worth showing is a failure. */
const act = (type, details) => call(type, details).catch((error) => toast(error.message));

async function add(songs, next = false) {
  try {
    const { entries, started } = await call("add", { songs, next });
    const name = entries.length > 1 ? `${entries.length} songs` : songs[0].title;
    if (started) return toast(`Playing ${name}`);
    toast(next ? `Playing next: ${name}` : `Added ${name}`, "Undo", () => act("remove", { entries }));
  } catch (error) {
    toast(error.message);
  }
}

async function remove(entry) {
  await act("remove", { entries: [entry.entry] });
  toast(`Removed ${entry.title}`, "Undo", () => act("restore", { entries: [entry.entry] }));
}

// Pages

const page = (kind, request = {}) => ({ kind, request, songs: [], tiles: [], next: null, loading: false, loaded: false });
const pages = [page("now")];
let at = 0;
const view = () => pages[at];
history.replaceState({ at }, "");

function shuffled(songs) {
  const mixed = [...songs];
  for (let i = mixed.length - 1; i > 0; i--) {
    const j = Math.floor(Math.random() * (i + 1));
    [mixed[i], mixed[j]] = [mixed[j], mixed[i]];
  }
  return mixed;
}

/** Shows a page, in place of the current one unless it should be possible to go back. */
function show(next, back) {
  view().scroll = $("main").scrollTop;
  if (back) {
    pages.length = ++at;
    history.pushState({ at }, "");
  }
  pages[at] = next;
  document.body.classList.remove("queue");
  render();
  if (next.kind !== "now") load(next);
}

/** Queues everything on a page, including songs that have not been loaded yet. */
async function addAll(target, shuffle) {
  target.adding = true;
  target.failed = false;
  render();
  while (target.next && target.songs.length < LIMIT && !target.failed) await (target.loading || load(target, target.next));
  const songs = target.songs.slice(0, LIMIT);
  if (target.failed) toast("Couldn't load the whole playlist, try again");
  else await add(shuffle ? shuffled(songs) : songs);
  target.adding = false;
  if (target === view()) render();
}

/** Leaves the current page for the song that is playing. */
function showNow() {
  $("query").value = "";
  if (view().kind === "now") document.body.classList.remove("queue");
  else show(page("now"), true);
}

const open = (kind, id) => show(page(kind, { [kind]: id }), true);

onpopstate = (event) => {
  view().scroll = $("main").scrollTop;
  at = pages[event.state?.at] ? event.state.at : 0;
  document.body.classList.remove("queue");
  $("query").value = view().request.query ?? "";
  render();
  resume();
};

/** Loads the current page if that has not happened yet or failed. */
function resume() {
  const { kind, loaded, loading, failed, next } = view();
  if (kind !== "now" && !loading && (!loaded || failed)) load(view(), next);
}

function load(target, next) {
  target.failed = false;
  target.loading = fetchPage(target, next);
  if (target === view()) renderEnd();
  return target.loading;
}

async function fetchPage(target, next) {
  try {
    const result = await call(target.kind, { ...target.request, ...(next && { next }) });
    target.heading ??= result.heading;
    target.songs.push(...result.songs);
    target.tiles.push(...result.tiles);
    target.next = result.next;
    target.loaded = true;
  } catch (error) {
    target.failed = error.message;
    target.next = next;
  }
  target.loading = false;
  if (target === view()) render();
}

// Kept so that loading more songs or going back does not build a page again.
const rows = new WeakMap();

function row(song) {
  if (!rows.has(song)) rows.set(song, createRow(song));
  return rows.get(song);
}

function createRow(song) {
  const queue = icon("add", "Add to queue", () => {
    if (!node.classList.contains("queued")) return add([song]);
    toast(`${song.title} is already in the queue`, "Add again", () => add([song]));
  });
  const node = el(
    "div",
    { className: view().request.tab === "videos" ? "row video" : "row", song, queue },
    art(song, 96),
    el("span", { className: "title" }, song.title, ...badge(song)),
    el("span", {}, ...credits(song)),
    el("span", { className: "album-name" }, albumLink(song)),
    el("span", { className: "plays" }, song.plays),
    el("span", { className: "length" }, song.length),
    el("div", { className: "actions" }, icon("next", "Play next", () => add([song], true)), queue),
  );
  node.onclick = () => queue.click();
  return node;
}

function pageTile(item) {
  const props = { className: item.kind === "artist" ? "tile round" : "tile", type: "button" };
  const node = el("button", props, art(item, 320), el("b", { title: item.title }, item.title), el("small", {}, item.subtitle));
  node.onclick = () => open(item.kind, item.id);
  return node;
}

/** Marks the songs that are already playing or queued by someone. */
function markQueued() {
  const ids = new Set(state.queue.map((entry) => entry.id));
  if (state.current) ids.add(state.current.id);
  for (const node of $("results").querySelectorAll(".row")) {
    const queued = ids.has(node.song.id);
    if (queued === node.classList.contains("queued")) continue;
    node.classList.toggle("queued", queued);
    node.queue.replaceChildren(drawing(queued ? "added" : "add"));
    node.queue.title = queued ? "Already in the queue" : "Add to queue";
    node.queue.setAttribute("aria-label", node.queue.title);
  }
}

function pill(name, action, props) {
  const node = el("button", { className: "pill", ...props }, name);
  node.onclick = action;
  return node;
}

const section = (name, content) => el("section", {}, el("h2", {}, name), content);
const grid = (nodes) => el("div", { className: "tiles" }, ...nodes);

function render() {
  const current = view();
  const { kind, request, songs, tiles, heading } = current;
  $("start").hidden = kind !== "now" || Boolean(state.current);
  $("big").hidden = kind !== "now" || !state.current;
  $("main").hidden = kind === "now";
  $("back").hidden = at === 0;
  if (kind === "now") return state.current ? showLyrics() : renderStart();
  $("tabs").hidden = kind !== "search" || request.query.startsWith("https://");
  for (const tab of $("tabs").children) tab.setAttribute("aria-selected", tab.dataset.tab === request.tab);
  const about = [];
  if (heading) about.push(el("h1", {}, heading.title), el("small", {}, heading.subtitle));
  if (songs.length > 1 && kind !== "artist" && (heading || request.query?.startsWith("https://"))) {
    const button = (name, title, shuffle) => pill(name, () => addAll(current, shuffle), { title, disabled: Boolean(current.adding) });
    about.push(el("div", { className: "pills" }, button(current.adding ? "Adding songs" : "Add all", "Add every song to the queue"), button("Shuffle", "Add every song in random order", true)));
  }
  $("heading").className = heading?.kind === "artist" ? "round" : "";
  $("heading").replaceChildren(...(heading ? [art(heading, 320)] : []), ...(about.length ? [el("div", {}, ...about)] : []));
  const content = [];
  if (kind === "artist") {
    if (songs.length) content.push(section("Top songs", el("div", {}, ...songs.map(row))));
    if (tiles.length) content.push(section("Albums and singles", grid(tiles.map(pageTile))));
  } else {
    content.push(...songs.map(row));
    if (tiles.length) content.push(grid(tiles.map(pageTile)));
  }
  const scroll = current.scroll;
  arrange($("results"), content);
  if (scroll !== undefined && current.loaded) {
    $("main").scrollTop = scroll;
    current.scroll = undefined;
  } else if (!current.loaded) $("main").scrollTop = 0;
  markQueued();
  renderEnd();
}

function renderEnd() {
  const { loading, loaded, failed, next, songs, tiles } = view();
  const end = [];
  if (failed) {
    end.push(el("p", {}, failed), pill("Try again", () => load(view(), next)));
  } else if (loading || !loaded) end.push("Loading");
  else if (!songs.length && !tiles.length) end.push("No results");
  $("end").replaceChildren(...end);
}

new IntersectionObserver(
  ([entry]) => {
    const { next, loading, failed } = view();
    if (entry.isIntersecting && next && !loading && !failed) load(view(), next);
  },
  { root: $("main"), rootMargin: "600px" },
).observe($("end"));

$("home").onclick = showNow;
$("back").onclick = () => history.back();

// Search box

let typing;
function search(query, tab = view().request.tab ?? "songs") {
  clearTimeout(typing);
  $("suggestions").hidden = true;
  const text = query.trim();
  if (!text) return view().kind !== "now" && show(page("now"));
  // Typing on refines the same search, while the first letter leaves the page behind.
  show(page("search", { query: text, tab }), view().kind !== "search");
}

$("query").oninput = () => {
  clearTimeout(typing);
  const text = $("query").value.trim();
  if (!text) return search("");
  typing = setTimeout(async () => {
    search(text);
    if (text.startsWith("https://")) return;
    const list = await call("suggest", { query: text }).catch(() => []);
    if ($("query").value.trim() === text && document.activeElement === $("query")) showSuggestions(list);
  }, 250);
};
$("search").onsubmit = (event) => {
  event.preventDefault();
  const selected = $("suggestions").querySelector(".selected");
  if (selected && !$("suggestions").hidden) $("query").value = selected.textContent;
  search($("query").value);
  $("query").blur();
};
$("query").onkeydown = (event) => {
  if (event.key === "Escape") $("suggestions").hidden = true;
  if (!["ArrowDown", "ArrowUp"].includes(event.key) || $("suggestions").hidden) return;
  event.preventDefault();
  const items = [...$("suggestions").children];
  const from = items.findIndex((item) => item.classList.contains("selected"));
  const to = event.key === "ArrowDown" ? from + 1 : from < 0 ? items.length - 1 : from - 1;
  items[from]?.classList.remove("selected");
  items[to]?.classList.add("selected");
};
$("query").onblur = () => ($("suggestions").hidden = true);
// Discord keeps Ctrl+A for itself, so the first click selects the old search for replacing.
$("query").onpointerdown = () => {
  if (document.activeElement === $("query")) return;
  // Clicking text that is still selected clears the selection after the click.
  $("query").addEventListener("click", () => setTimeout(() => $("query").select()), { once: true });
};

function showSuggestions(list) {
  $("suggestions").replaceChildren(
    ...list.map((text) => {
      const item = el("li", {}, text);
      item.onpointerdown = (event) => {
        event.preventDefault();
        $("query").value = text;
        search(text);
        $("query").blur();
      };
      return item;
    }),
  );
  $("suggestions").hidden = !list.length;
}

for (const tab of $("tabs").children) tab.onclick = () => search(view().request.query, tab.dataset.tab);

// Queue

function item(entry) {
  const grip = el("span", { className: "grip", title: "Drag to reorder" }, drawing("grip"));
  const image = art(entry, 80);
  const play = () => act("jump", { entry: entry.entry });
  const name = el("b", { title: `Play ${entry.title} now` }, entry.title);
  const meta = el("div", { className: "meta" }, name, el("small", {}, ...badge(entry), ...credits(entry)));
  image.onclick = meta.onclick = play;
  const node = el("li", { className: "item" }, image, meta, ...added(entry), el("time", {}, entry.length), grip, icon("remove", "Remove", () => remove(entry)));
  node.dataset.entry = entry.entry;
  grip.onpointerdown = (event) => startDrag(event, node, grip);
  return node;
}

/** The playing song at the top of the queue, with bars that move along. */
function playingItem(song) {
  const name = el("b", { title: "Show lyrics" }, song.title);
  const meta = el("div", { className: "meta" }, name, el("small", {}, ...badge(song), ...credits(song)));
  const bars = el("span", { className: "bars" }, el("i"), el("i"), el("i"));
  const node = el("li", { className: "item" }, art(song, 80), meta, ...added(song), bars);
  node.onclick = showNow;
  return node;
}

function startDrag(event, node, grip) {
  event.preventDefault();
  grip.setPointerCapture(event.pointerId);
  dragging = { before: undefined };
  node.classList.add("dragging");
  const clear = () => document.querySelectorAll(".before, .after").forEach((n) => n.classList.remove("before", "after"));
  grip.onpointermove = (move) => {
    clear();
    const rows = [...$("picked").children];
    const over = rows.find((r) => {
      const box = r.getBoundingClientRect();
      return move.clientY < box.top + box.height / 2;
    });
    dragging.before = over ? Number(over.dataset.entry) : (state.queue[rows.length]?.entry ?? null);
    if (over) over.classList.add("before");
    else rows.at(-1)?.classList.add("after");
    const box = $("queue").getBoundingClientRect();
    if (move.clientY < box.top + 40) $("queue").scrollBy(0, -12);
    if (move.clientY > box.bottom - 40) $("queue").scrollBy(0, 12);
  };
  const finish = (drop) => () => {
    const { before } = dragging;
    const entry = Number(node.dataset.entry);
    dragging = null;
    node.classList.remove("dragging");
    clear();
    if (drop && before !== undefined && before !== entry) act("move", { entry, before });
    renderQueue();
  };
  grip.onpointerup = finish(true);
  grip.onpointercancel = finish(false);
}

let items = new Map();
let shown = 100;

function renderQueue() {
  if (dragging) return;
  const before = items;
  items = new Map();
  const keep = (entry) => {
    const key = `${entry.entry} ${entry.picked}`;
    items.set(key, before.get(key) ?? item(entry));
    return items.get(key);
  };
  arrange($("picked"), state.queue.slice(0, shown).map(keep));
  arrange($("upcoming"), state.upcoming.map(keep));
  $("count").textContent = state.queue.length > 1 ? `${state.queue.length} songs` : "";
}

$("queue").onscroll = () => {
  const { scrollTop, clientHeight } = $("queue");
  const last = $("picked").lastElementChild;
  if (shown >= state.queue.length || scrollTop + clientHeight + 600 < last.offsetTop) return;
  shown += 100;
  renderQueue();
};

$("clear").onclick = async () => {
  const entries = state.queue.map((entry) => entry.entry);
  await act("remove", { entries });
  toast("Cleared the queue", "Undo", () => act("restore", { entries }));
};

$("showqueue").onclick = () => document.body.classList.toggle("queue");

// Start

// Rebuilt only when its songs change, which leaves someone's scrolling and hovering alone.
let started = "";

function renderStart() {
  const { recent } = state;
  const next = [...state.upcoming, ...state.recent].slice(0, 3);
  const shows = JSON.stringify([recent, next].map((songs) => songs.map((song) => song.id)));
  if (shows === started) return;
  started = shows;
  const pills = [];
  if (state.upcoming.length) pills.push(pill("Start Autoplay", () => act("toggle")));
  if (recent.length > 1) pills.push(pill("Shuffle recent", () => add(shuffled(recent)), { title: "Play your recent songs in random order" }));
  const about = el("div", {}, el("h1", {}, "What are we playing?"), el("p", {}, "Search or paste a YouTube link"), el("div", { className: "pills" }, ...pills));
  const fan = el("div", { className: "fan" }, ...next.map((song) => art(song, 320)));
  const again = (song) => {
    const node = el("button", { className: "tile", type: "button", title: `Play ${song.title}` }, art(song, 320), el("b", {}, song.title), el("small", {}, song.artist));
    node.onclick = () => add([song]);
    return node;
  };
  $("start").replaceChildren(el("div", { className: "hero" }, about, fan), ...(recent.length ? [section("Recently played", grid(recent.map(again)))] : []));
}

// Colours

/** Turns a cover's strongest colour into one that stands out on the dark page. */
function vivid(pixels) {
  let best = { strength: 0.12, color: "#fff" };
  for (let i = 0; i < pixels.length; i += 4) {
    const [r, g, b] = pixels.slice(i, i + 3);
    const max = Math.max(r, g, b);
    const range = max - Math.min(r, g, b);
    if (range / 255 <= best.strength) continue;
    const hue = max === r ? (g - b) / range : max === g ? (b - r) / range + 2 : (r - g) / range + 4;
    best = { strength: range / 255, color: `hsl(${hue * 60} 90% 68%)` };
  }
  return best.color;
}

let painted = "";

/** Fades to a background in the covers' colours. Stretching a tiny picture blurs it for free. */
async function paint(songs) {
  const key = songs.map((song) => song.id).join();
  if (key === painted) return;
  painted = key;
  const covers = songs.map((song) => Object.assign(art(song, 60), { loading: "eager" }));
  await Promise.all(covers.map((cover) => new Promise((done) => cover.addEventListener("load", done, { once: true }))));
  if (key !== painted) return;
  const small = el("canvas", { width: 6, height: 4 });
  const context = small.getContext("2d", { willReadFrequently: true });
  context.imageSmoothingQuality = "high";
  const columns = covers.length > 1 ? 3 : 1;
  const [width, height] = [6 / columns, 4 / Math.ceil(covers.length / columns)];
  covers.forEach((cover, i) => context.drawImage(cover, (i % columns) * width, Math.floor(i / columns) * height, width, height));
  const picture = context.getImageData(0, 0, 6, 4);
  const { data } = picture;
  const accent = songs[0].id === state.current?.id && vivid(data);
  // Averaging a cover dulls its colours.
  for (let i = 0; i < data.length; i += 4) {
    const grey = (data[i] + data[i + 1] + data[i + 2]) / 3;
    for (let c = i; c < i + 3; c++) data[c] = grey + (data[c] - grey) * 2;
  }
  context.putImageData(picture, 0, 0);
  document.documentElement.style.setProperty("--accent", accent || "");
  const glow = el("canvas", { width: 96, height: 64 });
  const large = glow.getContext("2d");
  large.imageSmoothingQuality = "high";
  large.drawImage(small, 0.5, 0.5, 5, 3, 0, 0, 96, 64);
  const old = [...$("glow").children];
  $("glow").append(glow);
  setTimeout(() => old.forEach((node) => node.remove()), 1000);
}

// Now playing

// Roughly how long sound takes to reach listeners through Discord.
const DELAY = 0.2;

let lyrics = { lines: [] };
let line = null;
let browsed = 0;

function renderCover(song) {
  if ($("cover").song === song.entry) return;
  $("cover").song = song.entry;
  const cover = art(song, 544);
  cover.loading = "eager";
  const album = song.album ? [el("p", {}, albumLink(song))] : [];
  const by = song.by ? [el("p", { className: "by" }, ...added(song), `Added by ${song.by.name}`)] : [];
  $("cover").replaceChildren(cover, el("h1", {}, song.title, ...badge(song)), el("p", {}, ...credits(song)), ...album, ...by);
}

function showLyrics() {
  if (lyrics.id !== state.current.id) loadLyrics(state.current);
  follow();
}

async function loadLyrics({ entry, picked, by, ...song }) {
  const mine = (lyrics = { id: song.id, lines: [], note: "Loading lyrics" });
  renderLyrics();
  try {
    mine.lines = await call("lyrics", { song });
    mine.note = mine.lines.length ? "" : "No lyrics found for this song";
  } catch {
    mine.note = "Couldn't load the lyrics";
  }
  if (mine === lyrics) renderLyrics();
}

function renderLyrics() {
  line = null;
  browsed = 0;
  const timed = lyrics.lines.some((l) => l.start !== null);
  const lines = lyrics.lines.map(({ start, text, words }) => {
    const parts = words.map(([, , word]) => el("span", { className: "word" }, word));
    const node = el("p", { className: start === null ? "" : "timed" }, ...(parts.length ? parts : [text || "\u00a0"]));
    if (start !== null) node.onclick = () => seek(start);
    return node;
  });
  $("lyrics").className = timed ? "timed" : "";
  $("lyrics").replaceChildren(...(lyrics.note ? [el("p", { className: "note" }, lyrics.note)] : lines));
  $("lyrics").scrollTop = 0;
  follow();
}

// Reading ahead pauses the automatic scrolling for a moment.
$("lyrics").onwheel = $("lyrics").ontouchmove = () => (browsed = performance.now());

let frame = 0;
/** Keeps the lyrics in step until the music pauses or they are out of sight. */
function follow() {
  frame ||= requestAnimationFrame(followLyrics);
}

function followLyrics() {
  frame = 0;
  if (view().kind !== "now" || !lyrics.lines.length || lyrics.id !== state.current?.id) return;
  if (state.running) follow();
  const now = position() - DELAY;
  const index = lyrics.lines.findLastIndex(({ start }) => start !== null && start <= now);
  const node = index < 0 ? null : $("lyrics").children[index];
  if (node !== line) {
    line?.classList.remove("sung");
    node?.classList.add("sung");
    line = node;
    if (node && !(browsed && performance.now() - browsed < 4000)) {
      const top = node.offsetTop - ($("lyrics").clientHeight - node.offsetHeight) / 2;
      $("lyrics").scrollTo({ top, behavior: matchMedia("(prefers-reduced-motion: reduce)").matches ? "instant" : "smooth" });
    }
  }
  if (!node) return;
  lyrics.lines[index].words.forEach(([start, end], i) => {
    const sung = Math.min(Math.max((now - start) / (end - start || 1), 0), 1);
    const word = node.children[i];
    if (word.sung !== sung) word.style.setProperty("--sung", `${(word.sung = sung) * 100}%`);
  });
}

// Player

function position() {
  const elapsed = state.running ? (performance.now() - received) / 1000 : 0;
  const total = state.current ? duration(state.current) : 0;
  return Math.min(state.position + elapsed, total);
}

function tick() {
  const total = state.current ? duration(state.current) : 0;
  const now = seeking ? $("seek").valueAsNumber : position();
  $("seek").max = total || 1;
  if (!seeking) $("seek").value = now;
  $("seek").style.setProperty("--at", `${total ? (now / total) * 100 : 0}%`);
  $("elapsed").textContent = total ? clock(now) : "";
  $("total").textContent = total ? clock(total) : "";
}
setInterval(tick, 250);

function seek(seconds) {
  state.position = seconds;
  received = performance.now();
  follow();
  act("seek", { seconds });
}

$("seek").oninput = () => {
  seeking = true;
  tick();
};
$("seek").onchange = () => {
  seeking = false;
  seek($("seek").valueAsNumber);
};

function renderPlayer() {
  const song = state.current;
  const playing = Boolean(song) && !state.paused;
  document.body.classList.toggle("playing", playing);
  document.body.classList.toggle("loading", state.loading);
  $("toggle").setAttribute("aria-label", playing ? "Pause" : "Play");
  $("seek").disabled = !song || state.loading;
  document.body.classList.toggle("moving", state.running);
  $("face").hidden = !state.face;
  if (state.face && !$("face").src) $("face").src = avatar(state.face);
  $("voice").textContent = !state.channel ? "" : state.alone ? `Paused, nobody is in ${state.channel}` : state.channel;
  const people = JSON.stringify(state.people);
  if ($("people").shows !== people) {
    $("people").shows = people;
    const rest = state.people.slice(FACES);
    const more = rest.length ? [el("span", { className: "face", title: rest.map((person) => person.name).join(", ") }, `+${rest.length}`)] : [];
    $("people").replaceChildren(...state.people.slice(0, FACES).map((person) => face(person, person.name)), ...more);
  }
  if ($("now").song !== (song?.entry ?? null)) {
    $("now").song = song?.entry ?? null;
    if (song) {
      const image = art(song, 96);
      const name = el("b", { title: "Show lyrics" }, song.title);
      image.onclick = name.onclick = showNow;
      $("now").replaceChildren(image, el("div", { className: "meta" }, name, el("small", {}, ...badge(song), ...credits(song))));
      $("playing").replaceChildren(playingItem(song));
      renderCover(song);
    } else $("playing").replaceChildren();
  }
  if (!song) {
    const hint = state.people.length ? "Pick a song to start" : "Join a voice channel, then pick a song";
    if ($("now").textContent !== `Nothing playing${hint}`) $("now").replaceChildren(el("div", { className: "meta" }, el("b", {}, "Nothing playing"), el("small", {}, hint)));
  }
  const covers = song ? [song] : state.recent.slice(0, 6);
  if (covers.length) paint(covers);
  document.title = song ? `${song.title}, ${song.artist}` : "Eddy";
  document.body.classList.toggle("idle", !song);
  if (view().kind === "now") render();
  tick();
}

for (const action of ["previous", "toggle", "skip", "reconnect", "stop"]) {
  $(action).onclick = () => {
    act(action);
    if ($("menu").matches(":popover-open")) $("menu").hidePopover();
  };
}

document.onkeydown = (event) => {
  if (event.key === "Escape" && event.target !== $("query")) showNow();
  if (event.ctrlKey || event.metaKey || event.altKey || event.target.closest("input, button, [tabindex]")) return;
  if (event.key === " ") {
    event.preventDefault();
    $("toggle").click();
  } else if (event.key === "/") {
    event.preventDefault();
    $("query").focus();
  }
};

// Connection

let failures = 0;
function retry() {
  if (++failures === 3) toast("Can't reach the player, still trying");
  setTimeout(connect, Math.min(1000 * failures, 10000));
}

function connect() {
  const url = new URL("ws", location.href.split("?")[0]);
  url.protocol = url.protocol.replace("http", "ws");
  url.searchParams.set("instance", params.get("instance_id"));
  socket = new WebSocket(url);
  socket.onopen = () => {
    failures = 0;
    resume();
  };
  socket.onclose = () => {
    for (const { reject } of pending.values()) reject(new Error("The connection was lost"));
    pending.clear();
    retry();
  };
  socket.onmessage = ({ data }) => {
    const message = JSON.parse(data);
    if (message.type !== "state") {
      const { resolve, reject } = pending.get(message.id);
      pending.delete(message.id);
      return message.error ? reject(new Error(message.error)) : resolve(message.result);
    }
    const { error } = state;
    // The queue only comes along when it has changed.
    state = { ...state, ...message };
    received = performance.now();
    if (state.error && state.error !== error) toast(state.error);
    renderPlayer();
    if (message.queue) renderQueue();
    markQueued();
  };
}

// Discord keeps its loading screen up until the page introduces itself.
const [client_id] = location.hostname.split(".");
const hello = { v: 1, encoding: "json", client_id, frame_id: params.get("frame_id") };
(window.parent.opener ?? window.parent).postMessage([0, hello], document.referrer || "*");

render();
connect();
