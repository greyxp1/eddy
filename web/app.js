const $ = (id) => document.getElementById(id);
const icons = {
  next: "M3 6h12v2H3zm0 4h12v2H3zm0 4h7v2H3zm10-1 7 4-7 4z",
  add: "M11 4h2v7h7v2h-7v7h-2v-7H4v-2h7z",
  added: "m9.5 17.6-5.3-5.3 1.4-1.4 3.9 3.9 8.9-8.9 1.4 1.4z",
  remove: "m18.7 6.7-1.4-1.4-5.3 5.3-5.3-5.3-1.4 1.4 5.3 5.3-5.3 5.3 1.4 1.4 5.3-5.3 5.3 5.3 1.4-1.4-5.3-5.3z",
  grip: "M4 8h16v2H4zm0 6h16v2H4z",
};

let state = { queue: [], upcoming: [], position: 0 };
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

function art(item, size) {
  const src = item.art.replace(/=w\d+-h\d+/, `=w${size}-h${size}`);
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
  const name = songs.length > 1 ? `${songs.length} songs` : songs[0].title;
  try {
    const { entries, started } = await call("add", { songs, next });
    if (started) return toast(`Playing ${name}`);
    toast(next ? `Playing next: ${name}` : `Added ${name}`, "Undo", () => act("remove", { entries }));
  } catch (error) {
    toast(error.message);
  }
}

async function remove(entry) {
  await act("remove", { entries: [entry.entry] });
  toast(`Removed ${entry.title}`, "Undo", () => act("restore", { entry: entry.entry }));
}

// Pages

const page = (kind, request = {}) => ({ kind, request, songs: [], tiles: [], next: null, loading: false, loaded: false });
const pages = [page("home")];
let at = 0;
const view = () => pages[at];
history.replaceState({ at }, "");

/** Shows a page, in place of the current one unless it should be possible to go back. */
function show(next, back) {
  view().scroll = $("main").scrollTop;
  if (back) {
    pages.length = ++at;
    history.pushState({ at }, "");
  }
  pages[at] = next;
  expand(false);
  document.body.classList.remove("queue");
  render();
  load(next);
}

const open = (kind, id) => show(page(kind, { [kind]: id }), true);

onpopstate = (event) => {
  view().scroll = $("main").scrollTop;
  at = pages[event.state?.at] ? event.state.at : 0;
  expand(false);
  $("query").value = view().request.query ?? "";
  render();
  if (!view().loaded && !view().loading) load(view());
};

async function load(target, next) {
  target.loading = true;
  target.failed = false;
  if (target === view()) renderEnd();
  try {
    const result = await call(target.kind, { ...target.request, ...(next && { next }) });
    if (target.kind === "home") target.home = result;
    else {
      target.heading ??= result.heading;
      target.songs.push(...result.songs);
      target.tiles.push(...result.tiles);
      target.next = result.next;
    }
    target.loaded = true;
  } catch (error) {
    target.failed = error.message;
    target.next = next;
  }
  target.loading = false;
  if (target === view()) render();
}

function row(song) {
  const queue = icon("add", "Add to queue", () => {
    if (!node.classList.contains("queued")) return add([song]);
    toast(`${song.title} is already in the queue`, "Add again", () => add([song]));
  });
  const node = el(
    "div",
    { className: song.video ? "row video" : "row", song, queue },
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

function songTile(song) {
  const queue = icon("add", "Add to queue", () => node.click());
  const node = el(
    "div",
    { className: "tile", song, queue, tabIndex: 0 },
    el("div", { className: "frame" }, art(song, 320), queue),
    el("b", { title: song.title }, song.title),
    el("small", {}, ...badge(song), ...credits(song)),
  );
  node.role = "button";
  node.onclick = () => {
    if (!node.classList.contains("queued")) return add([song]);
    toast(`${song.title} is already in the queue`, "Add again", () => add([song]));
  };
  node.onkeydown = (event) => event.target === node && event.key === "Enter" && node.click();
  return node;
}

function pageTile(item) {
  const props = { className: item.artist ? "tile round" : "tile", type: "button" };
  const node = el("button", props, el("div", { className: "frame" }, art(item, 320)), el("b", { title: item.title }, item.title), el("small", {}, item.subtitle));
  node.onclick = () => open(item.artist ? "artist" : "album", item.id);
  return node;
}

/** Marks the songs that are already playing or queued by someone. */
function markQueued() {
  const ids = new Set(state.queue.map((entry) => entry.id));
  if (state.current) ids.add(state.current.id);
  for (const node of $("results").querySelectorAll(".row, .tile")) {
    if (!node.song) continue;
    const queued = ids.has(node.song.id);
    if (queued === node.classList.contains("queued")) continue;
    node.classList.toggle("queued", queued);
    node.queue.replaceChildren(drawing(queued ? "added" : "add"));
    node.queue.title = queued ? "Already in the queue" : "Add to queue";
    node.queue.setAttribute("aria-label", node.queue.title);
  }
}

const section = (name, content) => el("section", {}, el("h2", {}, name), content);
const grid = (nodes) => el("div", { className: "tiles" }, ...nodes);

function render() {
  const current = view();
  const { kind, request, songs, tiles, heading, home } = current;
  $("tabs").hidden = kind !== "search" || request.query.startsWith("https://");
  for (const tab of $("tabs").children) tab.setAttribute("aria-selected", tab.dataset.tab === request.tab);
  const top = [];
  if (heading) {
    top.push(art(heading, 320), el("div", {}, el("h1", {}, heading.title), el("small", {}, heading.subtitle)));
    $("heading").className = heading.artist ? "round" : "";
  }
  if (songs.length > 1 && (kind === "album" || request.query?.startsWith("https://"))) {
    const all = el("button", { className: "pill" }, "Add all");
    all.onclick = () => add(songs);
    top.push(all);
  }
  $("heading").replaceChildren(...top);
  const content = [];
  if (home) {
    if (home.suggested.length) content.push(section("Suggested for you", grid(home.suggested.map(songTile))));
    if (home.most.length) content.push(section("Most played", el("div", {}, ...home.most.map(row))));
    if (home.recent.length) content.push(section("Recently played", el("div", {}, ...home.recent.map(row))));
  } else if (kind === "artist") {
    if (songs.length) content.push(section("Top songs", el("div", {}, ...songs.map(row))));
    if (tiles.length) content.push(section("Albums and singles", grid(tiles.map(pageTile))));
  } else {
    content.push(...songs.map(row));
    if (tiles.length) content.push(grid(tiles.map(pageTile)));
  }
  const scroll = current.scroll;
  $("results").replaceChildren(...content);
  if (scroll !== undefined && current.loaded) {
    $("main").scrollTop = scroll;
    current.scroll = undefined;
  } else if (!current.loaded) $("main").scrollTop = 0;
  markQueued();
  renderEnd();
}

function renderEnd() {
  const { kind, loading, loaded, failed, next, songs, tiles, home } = view();
  const end = [];
  if (failed) {
    const retry = el("button", { className: "pill" }, "Try again");
    retry.onclick = () => load(view(), next);
    end.push(el("p", {}, failed), retry);
  } else if (loading || !loaded) end.push("Loading");
  else if (kind === "home" && !home.recent.length) end.push("Search for a song to start the music");
  else if (kind !== "home" && !songs.length && !tiles.length) end.push("No results");
  $("end").replaceChildren(...end);
}

new IntersectionObserver(
  ([entry]) => {
    const { next, loading, failed } = view();
    if (entry.isIntersecting && next && !loading && !failed) load(view(), next);
  },
  { root: $("main"), rootMargin: "600px" },
).observe($("end"));

$("home").onclick = () => {
  $("query").value = "";
  show(page("home"), view().kind !== "home");
};

// Search box

let typing;
function search(query, tab = view().request.tab ?? "songs") {
  clearTimeout(typing);
  $("suggestions").hidden = true;
  const text = query.trim();
  if (!text) return view().kind !== "home" && show(page("home"));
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
  const node = el("li", { className: "item" }, grip, image, meta, el("time", {}, entry.length), icon("remove", "Remove", () => remove(entry)));
  node.dataset.entry = entry.entry;
  grip.onpointerdown = (event) => startDrag(event, node, grip);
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
    dragging.before = over ? Number(over.dataset.entry) : null;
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
    clear();
    if (drop && before !== undefined && before !== entry) act("move", { entry, before });
    renderQueue();
  };
  grip.onpointerup = finish(true);
  grip.onpointercancel = finish(false);
}

function renderQueue() {
  if (dragging) return;
  $("picked").replaceChildren(...state.queue.map(item));
  $("upcoming").replaceChildren(...state.upcoming.map(item));
}

$("showqueue").onclick = () => {
  expand(false);
  document.body.classList.toggle("queue");
};

// Now playing

let lyrics = {};
let line = null;
let browsed = 0;

function expand(on) {
  $("big").hidden = !on || !state.current;
  document.body.classList.toggle("expanded", !$("big").hidden);
  if (!on) return;
  document.body.classList.remove("queue");
  renderBig();
}

$("expand").onclick = () => expand($("big").hidden);

function renderBig() {
  const song = state.current;
  if ($("big").hidden) return;
  if (!song) return expand(false);
  if ($("cover").song !== song.id) {
    $("cover").song = song.id;
    const album = song.album ? [el("p", {}, albumLink(song))] : [];
    $("cover").replaceChildren(art(song, 544), el("h1", {}, song.title, ...badge(song)), el("p", {}, ...credits(song)), ...album);
  }
  if (lyrics.id !== song.id) loadLyrics(song);
}

async function loadLyrics({ entry, picked, heard, ...song }) {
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
  const lines = lyrics.lines.map(({ start, text }) => {
    const node = el("p", { className: start === null ? "" : "timed" }, text || "\u00a0");
    if (start !== null) node.onclick = () => seek(start);
    return node;
  });
  $("lyrics").className = timed ? "timed" : "";
  $("lyrics").replaceChildren(...(lyrics.note ? [el("p", { className: "note" }, lyrics.note)] : lines));
  $("lyrics").scrollTop = 0;
}

// Reading ahead pauses the automatic scrolling for a moment.
$("lyrics").onwheel = $("lyrics").ontouchmove = () => (browsed = performance.now());

function followLyrics() {
  if ($("big").hidden || lyrics.id !== state.current?.id) return;
  const now = position();
  const index = lyrics.lines.findLastIndex((l) => l.start !== null && l.start <= now);
  const node = $("lyrics").children[index];
  if (index < 0 || !node) return line?.classList.remove("sung");
  if (node !== line) {
    line?.classList.remove("sung");
    node.classList.add("sung");
    line = node;
    if (browsed && performance.now() - browsed < 4000) return;
    const top = node.offsetTop - ($("lyrics").clientHeight - node.offsetHeight) / 2;
    $("lyrics").scrollTo({ top, behavior: matchMedia("(prefers-reduced-motion: reduce)").matches ? "instant" : "smooth" });
  }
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
  $("time").textContent = total ? `${clock(now)} / ${clock(total)}` : "";
  followLyrics();
}
setInterval(tick, 200);

function seek(seconds) {
  state.position = seconds;
  received = performance.now();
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
  $("expand").hidden = !song;
  $("voice").textContent = !state.channel ? "" : state.alone ? `Paused, nobody is in ${state.channel}` : `Playing in ${state.channel}`;
  if (song) {
    const image = art(song, 96);
    const name = el("b", { title: "Show lyrics" }, song.title);
    image.onclick = name.onclick = () => expand($("big").hidden);
    $("now").replaceChildren(image, el("div", { className: "meta" }, name, el("small", {}, ...badge(song), ...credits(song))));
  } else {
    $("now").replaceChildren(el("small", {}, "Join a voice channel, then add a song"));
  }
  document.title = song ? `${song.title}, ${song.artist}` : "Jukebox";
  renderBig();
  tick();
}

for (const action of ["previous", "toggle", "skip", "reconnect", "stop"]) {
  $(action).onclick = () => {
    act(action);
    if ($("menu").matches(":popover-open")) $("menu").hidePopover();
  };
}

document.onkeydown = (event) => {
  if (event.key === "Escape") expand(false);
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

// An installed player opens without its link, so the last one that worked is remembered.
const key = location.hash.slice(1) || localStorage.link || "";
// Opening a link in a tab that already shows the player only changes the hash.
onhashchange = () => location.reload();

let failures = 0;
function connect() {
  const url = new URL("ws", location.href.split(/[?#]/)[0]);
  url.protocol = url.protocol.replace("http", "ws");
  url.searchParams.set("key", key);
  socket = new WebSocket(url);
  socket.onopen = () => {
    failures = 0;
    localStorage.link = key;
    if (!view().loaded || view().failed) load(view(), view().next);
  };
  socket.onclose = () => {
    for (const { reject } of pending.values()) reject(new Error("The connection was lost"));
    pending.clear();
    if (++failures === 3) toast("Can't reach the player. Run /play in Discord to open it again.");
    setTimeout(connect, Math.min(1000 * failures, 10000));
  };
  socket.onmessage = ({ data }) => {
    const message = JSON.parse(data);
    if (message.type !== "state") {
      const { resolve, reject } = pending.get(message.id);
      pending.delete(message.id);
      return message.error ? reject(new Error(message.error)) : resolve(message.result);
    }
    const { error } = state;
    state = message;
    received = performance.now();
    if (state.error && state.error !== error) toast(state.error);
    renderPlayer();
    renderQueue();
    markQueued();
  };
}

renderEnd();
connect();
