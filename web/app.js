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

function added({ by }) {
  if (!by) return [];
  const face = el("img", { className: "face", src: by.avatar, alt: "", title: `Added by ${by.name}` });
  return [face];
}

function art(item, size) {
  // Discord only loads other sites through paths mapped in the developer portal.
  const src = item.art
    .replace(/=w\d+-h\d+/, `=w${size}-h${size}`)
    .replace(/^https:\/\/([\w-]+)\.googleusercontent\.com/, "/art/$1")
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
const pages = [page("now")];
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
  document.body.classList.remove("queue");
  render();
  if (next.kind !== "now") load(next);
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

async function load(target, next) {
  target.loading = true;
  target.failed = false;
  if (target === view()) renderEnd();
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

function row(song) {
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
  const props = { className: item.artist ? "tile round" : "tile", type: "button" };
  const node = el("button", props, art(item, 320), el("b", { title: item.title }, item.title), el("small", {}, item.subtitle));
  node.onclick = () => open(item.artist ? "artist" : "album", item.id);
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

const section = (name, content) => el("section", {}, el("h2", {}, name), content);
const grid = (nodes) => el("div", { className: "tiles" }, ...nodes);

function render() {
  const current = view();
  const { kind, request, songs, tiles, heading } = current;
  $("big").hidden = kind !== "now";
  $("back").hidden = at === 0;
  if (kind === "now") return renderBig();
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
  if (kind === "artist") {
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
  const { loading, loaded, failed, next, songs, tiles } = view();
  const end = [];
  if (failed) {
    const retry = el("button", { className: "pill" }, "Try again");
    retry.onclick = () => load(view(), next);
    end.push(el("p", {}, failed), retry);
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
  const node = el("li", { className: "item" }, grip, image, meta, ...added(entry), el("time", {}, entry.length), icon("remove", "Remove", () => remove(entry)));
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

$("showqueue").onclick = () => document.body.classList.toggle("queue");

// Now playing

// Roughly how long sound takes to reach listeners through Discord.
const DELAY = 0.2;

let lyrics = { lines: [] };
let line = null;
let browsed = 0;

function renderBig() {
  const song = state.current;
  if (!song) {
    lyrics = { lines: [], note: state.upcoming.length ? "Search for a song, or press play to start Autoplay" : "Search for a song to start the music" };
    $("cover").song = null;
    $("cover").replaceChildren();
    return renderLyrics();
  }
  if ($("cover").song !== song.entry) {
    $("cover").song = song.entry;
    const album = song.album ? [el("p", {}, albumLink(song))] : [];
    $("cover").replaceChildren(art(song, 544), el("h1", {}, song.title, ...badge(song)), el("p", {}, ...credits(song)), ...album, ...(song.by ? [el("p", { className: "by" }, ...added(song), `Added by ${song.by.name}`)] : []));
  }
  if (lyrics.id !== song.id) loadLyrics(song);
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
}

// Reading ahead pauses the automatic scrolling for a moment.
$("lyrics").onwheel = $("lyrics").ontouchmove = () => (browsed = performance.now());

function followLyrics() {
  requestAnimationFrame(followLyrics);
  if (view().kind !== "now" || !lyrics.lines.length || lyrics.id !== state.current?.id) return;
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
    node.children[i].style.setProperty("--sung", `${sung * 100}%`);
  });
}
followLyrics();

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
}
setInterval(tick, 250);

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
  $("voice").textContent = !state.channel ? "" : state.alone ? `Paused, nobody is in ${state.channel}` : `Playing in ${state.channel}`;
  if (song) {
    const image = art(song, 96);
    const name = el("b", { title: "Show lyrics" }, song.title);
    image.onclick = name.onclick = showNow;
    $("now").replaceChildren(image, el("div", { className: "meta" }, name, el("small", {}, ...badge(song), ...credits(song))));
  } else {
    $("now").replaceChildren(el("small", {}, "Join a voice channel, then add a song"));
  }
  document.title = song ? `${song.title}, ${song.artist}` : "Jukebox";
  if (view().kind === "now") renderBig();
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

async function connect() {
  let session;
  try {
    const reply = await fetch("session");
    if (!reply.ok) throw new Error();
    session = await reply.text();
  } catch {
    return retry();
  }
  const url = new URL("ws", location.href.split("?")[0]);
  url.protocol = url.protocol.replace("http", "ws");
  url.searchParams.set("session", session);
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
    state = message;
    received = performance.now();
    if (state.error && state.error !== error) toast(state.error);
    renderPlayer();
    renderQueue();
    markQueued();
  };
}

// Discord keeps its loading screen up until the page introduces itself.
const [client_id] = location.hostname.split(".");
const hello = { v: 1, encoding: "json", client_id, frame_id: new URLSearchParams(location.search).get("frame_id") };
(window.parent.opener ?? window.parent).postMessage([0, hello], document.referrer || "*");

render();
connect();
