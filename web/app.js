const $ = (id) => document.getElementById(id);
const params = new URLSearchParams(location.search);
const inDiscord = params.has("frame_id");
const icons = {
  next: "M3 6h12v2H3zm0 4h12v2H3zm0 4h7v2H3zm10-1 7 4-7 4z",
  add: "M11 4h2v7h7v2h-7v7h-2v-7H4v-2h7z",
  added: "m9.5 17.6-5.3-5.3 1.4-1.4 3.9 3.9 8.9-8.9 1.4 1.4z",
  remove: "m18.7 6.7-1.4-1.4-5.3 5.3-5.3-5.3-1.4 1.4 5.3 5.3-5.3 5.3 1.4 1.4 5.3-5.3 5.3 5.3 1.4-1.4-5.3-5.3z",
  grip: "M4 8h16v2H4zm0 6h16v2H4z",
};

let socket;
let state = { queue: [], upcoming: [], recent: [], position: 0 };
let received = 0;
let view = { tab: "songs", query: "", songs: [], albums: [], next: null };
let request = 0;
let suggestion = 0;
let loading = false;
let dragging = null;
let seeking = false;

function el(tag, props = {}, ...children) {
  const node = Object.assign(document.createElement(tag), props);
  node.append(...children);
  return node;
}

function icon(name, label, action) {
  const button = el("button", { className: `icon ${name}`, type: "button", title: label });
  button.setAttribute("aria-label", label);
  button.innerHTML = `<svg viewBox="0 0 24 24"><path d="${icons[name]}"/></svg>`;
  button.onclick = (event) => {
    event.stopPropagation();
    action();
  };
  return button;
}

function art(item, size) {
  let url = item.art.replace(/=w\d+-h\d+/, `=w${size}-h${size}`);
  // Discord only loads other sites through paths mapped in the developer portal.
  if (inDiscord) {
    url = url
      .replace(/^https:\/\/([\w-]+)\.googleusercontent\.com/, "/art/$1")
      .replace(/^https:\/\/i\.ytimg\.com/, "/ytimg");
  }
  return el("img", { className: item.video ? "art wide" : "art", src: url, alt: "", loading: "lazy" });
}

function title(song, tag) {
  const node = el(tag, { className: "title", title: song.title }, song.title);
  if (song.explicit) node.append(el("i", { className: "badge", title: "Explicit" }, "E"));
  return node;
}

const clock = (seconds) => {
  const s = Math.max(0, Math.floor(seconds));
  const minutes = Math.floor(s / 60);
  const pad = (n) => String(n).padStart(2, "0");
  return minutes < 60 ? `${minutes}:${pad(s % 60)}` : `${Math.floor(minutes / 60)}:${pad(minutes % 60)}:${pad(s % 60)}`;
};
const duration = (song) => song.length.split(":").reduce((total, part) => total * 60 + Number(part), 0);

let toastTimer;
function toast(text) {
  $("toast").textContent = text;
  $("toast").classList.add("shown");
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => $("toast").classList.remove("shown"), 3000);
}

function send(message) {
  if (socket?.readyState === WebSocket.OPEN) socket.send(JSON.stringify(message));
  else toast("Reconnecting");
}

function add(songs, next = false) {
  // Queue fields belong to the entry, not the song.
  send({ type: "add", next, songs: songs.map(({ entry, picked, ...song }) => song) });
  toast(songs.length > 1 ? `Added ${songs.length} songs` : `${next ? "Playing next" : "Added"}: ${songs[0].title}`);
}

// Results

function row(song) {
  const queued = state.current?.id === song.id || state.queue.some((entry) => entry.id === song.id);
  const add1 = queued
    ? icon("added", "Already in the queue", () => toast(`${song.title} is already in the queue`))
    : icon("add", "Add to queue", () => add([song]));
  const node = el(
    "div",
    { className: "row" },
    art(song, 96),
    title(song, "span"),
    el("span", { title: song.artist }, song.artist),
    el("span", { className: "album-name", title: song.album }, song.album),
    el("span", { className: "plays" }, song.plays),
    el("span", { className: "length" }, song.length),
    el("div", { className: "actions" }, icon("next", "Play next", () => add([song], true)), add1),
  );
  node.onclick = () => add1.click();
  return node;
}

function albumTile(album) {
  const tile = el("button", { className: "album" }, art(album, 320), el("b", { title: album.title }, album.title), el("small", {}, album.subtitle));
  tile.onclick = () => {
    const back = view;
    view = { ...view, album, back, songs: [], albums: [], next: null };
    load({ type: "album", album: album.id });
  };
  return tile;
}

function renderResults() {
  const home = !view.query;
  const songs = home ? state.recent : view.songs;
  $("tabs").hidden = home || view.query.startsWith("https://");
  for (const tab of $("tabs").children) tab.setAttribute("aria-selected", tab.dataset.tab === view.tab);
  const heading = [];
  if (view.album) {
    const back = el("button", { className: "pill" }, "Back");
    back.onclick = () => {
      view = view.back;
      request++;
      loading = false;
      renderResults();
    };
    heading.push(back, el("h1", {}, view.album.title));
  } else if (home && songs.length) {
    heading.push(el("h1", {}, "Recently played"));
  }
  if (!home && songs.length > 1 && (view.album || view.query.startsWith("https://"))) {
    const all = el("button", { className: "pill" }, "Add all");
    all.onclick = () => add(songs);
    heading.push(all);
  }
  $("heading").replaceChildren(...heading);
  const albums = view.albums.length ? [el("div", { className: "albums" }, ...view.albums.map(albumTile))] : [];
  $("results").replaceChildren(...songs.map(row), ...albums);
  renderEnd();
}

function renderEnd() {
  const empty = !view.songs.length && !view.albums.length;
  $("end").textContent = loading
    ? "Loading"
    : view.query && empty
      ? "No results"
      : !view.query && !state.recent.length
        ? "Search for a song to start the music"
        : "";
}

function load(message) {
  loading = true;
  send({ ...message, id: ++request });
  renderResults();
}

function search(query, tab = view.tab) {
  suggestion++;
  $("suggestions").hidden = true;
  view = { tab, query: query.trim(), songs: [], albums: [], next: null };
  $("main").scrollTop = 0;
  if (view.query) load({ type: "search", query: view.query, tab });
  else {
    request++;
    loading = false;
    renderResults();
  }
}

new IntersectionObserver(
  ([entry]) => {
    if (!entry.isIntersecting || loading || !view.next || view.album) return;
    const next = view.next;
    view.next = null;
    loading = true;
    renderEnd();
    send({ type: "search", query: view.query, tab: view.tab, next, id: ++request });
  },
  { root: $("main"), rootMargin: "600px" },
).observe($("end"));

// Search box

let typing;
$("query").oninput = () => {
  clearTimeout(typing);
  const query = $("query").value.trim();
  if (!query) return search("");
  typing = setTimeout(() => {
    search(query);
    if (!query.startsWith("https://")) send({ type: "suggest", query, id: ++suggestion });
  }, 250);
};
$("search").onsubmit = (event) => {
  event.preventDefault();
  clearTimeout(typing);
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
  const at = items.findIndex((item) => item.classList.contains("selected"));
  const next = event.key === "ArrowDown" ? at + 1 : at < 0 ? items.length - 1 : at - 1;
  items[at]?.classList.remove("selected");
  items[next]?.classList.add("selected");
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
  $("suggestions").hidden = !list.length || document.activeElement !== $("query");
}

for (const tab of $("tabs").children) tab.onclick = () => search(view.query, tab.dataset.tab);

// Queue

function item(entry) {
  const grip = el("span", { className: "grip", title: "Drag to reorder" });
  grip.innerHTML = `<svg viewBox="0 0 24 24"><path d="${icons.grip}"/></svg>`;
  const image = art({ ...entry, video: false }, 80);
  const meta = el("div", { className: "meta", title: "Play now" }, title(entry, "b"), el("small", {}, entry.artist));
  image.onclick = meta.onclick = () => send({ type: "jump", entry: entry.entry });
  const remove = icon("remove", "Remove", () => send({ type: "remove", entry: entry.entry }));
  const node = el("li", { className: "item" }, grip, image, meta, el("time", {}, entry.length), remove);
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
    if (drop && before !== undefined && before !== entry) send({ type: "move", entry, before });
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

$("showqueue").onclick = () => document.body.classList.toggle("queue");

// Player

function position() {
  const elapsed = state.running ? (performance.now() - received) / 1000 : 0;
  const total = state.current ? duration(state.current) : 0;
  return Math.min(state.position + elapsed, total);
}

function tick() {
  const total = state.current ? duration(state.current) : 0;
  const at = seeking ? $("seek").valueAsNumber : position();
  $("seek").max = total || 1;
  if (!seeking) $("seek").value = at;
  $("seek").style.setProperty("--at", `${total ? (at / total) * 100 : 0}%`);
  $("time").textContent = total ? `${clock(at)} / ${clock(total)}` : "";
}
setInterval(tick, 250);

$("seek").oninput = () => {
  seeking = true;
  tick();
};
$("seek").onchange = () => {
  seeking = false;
  state.position = $("seek").valueAsNumber;
  received = performance.now();
  send({ type: "seek", seconds: state.position });
};

function renderPlayer() {
  const song = state.current;
  document.body.classList.toggle("playing", Boolean(song) && !state.paused);
  document.body.classList.toggle("loading", state.loading);
  $("toggle").setAttribute("aria-label", song && !state.paused ? "Pause" : "Play");
  $("seek").disabled = !song || state.loading;
  $("matched").checked = state.matched;
  $("now").replaceChildren(
    ...(song ? [art({ ...song, video: false }, 96), el("div", { className: "meta" }, title(song, "b"), el("small", {}, [song.artist, song.album].filter(Boolean).join(", ")))] : []),
  );
  document.title = song ? `${song.title}, ${song.artist}` : "Jukebox";
  tick();
}

for (const action of ["previous", "toggle", "skip", "reconnect", "stop"]) {
  $(action).onclick = () => {
    send({ type: action });
    if ($("menu").matches(":popover-open")) $("menu").hidePopover();
  };
}
$("matched").onchange = () => send({ type: "matched", on: $("matched").checked });

document.onkeydown = (event) => {
  if (event.ctrlKey || event.metaKey || event.altKey || event.target.closest("input, button")) return;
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
function connect() {
  const url = new URL("ws", location.href.split(/[?#]/)[0]);
  url.protocol = url.protocol.replace("http", "ws");
  if (inDiscord) url.searchParams.set("instance", params.get("instance_id"));
  else url.searchParams.set("key", location.hash.slice(1));
  socket = new WebSocket(url);
  socket.onopen = () => {
    failures = 0;
    if (loading) search(view.query);
  };
  socket.onclose = () => {
    if (++failures === 3) toast(inDiscord ? "Can't reach the player" : "This link has expired. Run /play in Discord for a new one.");
    setTimeout(connect, Math.min(1000 * failures, 10000));
  };
  socket.onmessage = ({ data }) => {
    const message = JSON.parse(data);
    if (message.type === "state") {
      const { error } = state;
      state = message;
      received = performance.now();
      if (state.error && state.error !== error) toast(state.error);
      renderPlayer();
      renderQueue();
      renderResults();
    } else if (message.type === "results" && message.id === request) {
      loading = false;
      view.songs = view.songs.concat(message.page.songs);
      view.albums = view.albums.concat(message.page.albums);
      view.next = message.page.next;
      renderResults();
    } else if (message.type === "suggestions" && message.id === suggestion) {
      showSuggestions(message.suggestions);
    } else if (message.type === "error") {
      loading = false;
      toast(message.message);
      renderEnd();
    }
  };
}

if (inDiscord) {
  // Discord keeps its loading screen up until the page introduces itself.
  const [client_id] = location.hostname.split(".");
  const hello = { v: 1, encoding: "json", client_id, frame_id: params.get("frame_id") };
  (window.parent.opener ?? window.parent).postMessage([0, hello], document.referrer || "*");
}
renderResults();
connect();
