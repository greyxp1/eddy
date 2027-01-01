const $ = (id) => document.getElementById(id);
const calm = matchMedia("(prefers-reduced-motion: reduce)");
const params = new URLSearchParams(location.search);
const icons = {
  next: "M3 6h12v2H3zm0 4h12v2H3zm0 4h7v2H3zm10-1 7 4-7 4z",
  add: "M11 4h2v7h7v2h-7v7h-2v-7H4v-2h7z",
  added: "m9.5 17.6-5.3-5.3 1.4-1.4 3.9 3.9 8.9-8.9 1.4 1.4z",
  remove: "m18.7 6.7-1.4-1.4-5.3 5.3-5.3-5.3-1.4 1.4 5.3 5.3-5.3 5.3 1.4 1.4 5.3-5.3 5.3 5.3 1.4-1.4-5.3-5.3z",
  play: "M8 5v14l11-7z",
  grip: "M4 8h16v2H4zm0 6h16v2H4z",
};

// Shown in the call before the rest are only counted.
const FACES = 5;

// The most songs the queue holds.
const LIMIT = 1000;

let state = { queue: [], upcoming: [], recent: [], people: [], off: [], position: 0 };
// Everyone's songs, while the state only holds the ones that will play.
let queued = [];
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

/** Lets rows glide to the places a change gives them. */
function glide(list, change) {
  const rows = () => (calm.matches || document.hidden ? [] : list.querySelectorAll(".item"));
  const before = new Map([...rows()].map((row) => [row, row.getBoundingClientRect().top]));
  change();
  for (const row of rows()) {
    const from = before.get(row);
    const by = from === undefined ? 0 : from - row.getBoundingClientRect().top;
    if (from === undefined) row.animate([{ opacity: 0 }, { opacity: 1 }], 200);
    else if (by && Math.abs(by) < 500) row.animate([{ translate: `0 ${by}px` }, { translate: "0 0" }], { duration: 200, easing: "ease-out" });
  }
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
  node.onkeydown = (event) => {
    if (event.key === "Enter") node.click();
  };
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
const face = (person, title) => el("img", { className: "face", src: avatar(person.avatar), alt: title, title });
const added = ({ by }) => (by ? [face(by, `Added by ${by.name}`)] : []);

function art(item, size) {
  // Discord only loads other sites through paths mapped in the developer portal.
  const src = item.art
    .replace(/=w\d+-h\d+/, `=w${size}-h${size}`)
    .replace(/=s\d+/, `=s${size}`)
    .replace(/^https:\/\/([\w-]+)\.(googleusercontent|ggpht)\.com/, "/art/$1")
    .replace(/^https:\/\/i\.ytimg\.com/, "/ytimg");
  const image = el("img", { className: "art", src, alt: "", loading: "lazy", decoding: "async" });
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
// What others did meanwhile, held back while a message offers Undo.
let waiting = [];
// Whether it offers to return to a song.
let returning = false;
/** Something went wrong, which stays long enough to notice beside a game. */
const fail = (text) => toast(text, null, null, 8000);

function toast(text, label, action, time = label ? 7000 : 3000) {
  const [message, button] = $("toast").children;
  returning = false;
  message.textContent = text;
  button.hidden = !label;
  button.textContent = label ?? "";
  const hide = () => {
    // Someone is about to press it.
    if ($("toast").matches(":hover, :focus-within") && label) return (toastTimer = setTimeout(hide, 1000));
    done();
  };
  const done = () => {
    clearTimeout(toastTimer);
    $("toast").classList.remove("shown");
    button.inert = true;
    waiting.shift()?.();
  };
  button.inert = false;
  button.onclick = () => {
    done();
    action();
  };
  $("toast").classList.add("shown");
  clearTimeout(toastTimer);
  toastTimer = setTimeout(hide, time);
}

// Calls

let socket;
let calls = 0;
const pending = new Map();

function call(type, details, preview) {
  return new Promise((resolve, reject) => {
    if (socket?.readyState !== WebSocket.OPEN) return reject(new Error("Reconnecting, try again in a moment"));
    pending.set(++calls, { resolve, reject, preview });
    socket.send(JSON.stringify({ ...details, type, id: calls }));
  });
}

/** Runs a call whose only outcome worth showing is a failure. */
const act = (type, details) => call(type, details).catch((error) => fail(error.message));

async function add(songs, next = false, skipped = 0) {
  const queued = next && songs.length === 1 && state.queue.find((entry) => entry.id === songs[0].id);
  if (queued) {
    await act("move", { entry: queued.entry, before: state.queue[0].entry });
    return toast(`Playing next: ${queued.title}`);
  }
  try {
    const { entries, started } = await call("add", { songs, next });
    const name = entries.length > 1 ? `${entries.length} ${state.shuffle ? "shuffled " : ""}songs` : songs[0].title;
    const rest = skipped ? `, skipped ${skipped} already in the queue` : "";
    if (started) return toast(`Playing ${name}${rest}`);
    toast(next ? `Playing next: ${name}` : `Added ${name}${rest}`, "Undo", () => act("remove", { entries }));
  } catch (error) {
    fail(error.message);
  }
}

async function remove(entries, done) {
  try {
    await call("remove", { entries });
    toast(done, "Undo", () => act("restore", { entries }));
  } catch (error) {
    fail(error.message);
  }
}

// Pages

/** Popular ways in for a server without any songs yet. */
const IDEAS = ["Top hits", "Chill", "Lo-fi beats", "Gaming", "Party", "Throwbacks"];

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
  clearTimeout(typing);
  view().scroll = $("list").scrollTop;
  if (back) {
    pages.length = ++at;
    history.pushState({ at }, "");
  }
  // The last results stay up, faded, until new ones replace them.
  const last = pages[at] && !view().loaded && view().stale ? view().stale : pages[at];
  if (!back && next.kind === "search" && last.kind === "search" && last.request.tab === next.request.tab) next.stale = last;
  pages[at] = next;
  showQueue(false);
  render();
  if (next.kind !== "now") load(next);
}

/** Queues a song, asking first when it is already there. */
function addOnce(song) {
  const playing = state.current?.id === song.id;
  if (!playing && !state.queue.some((entry) => entry.id === song.id)) return add([song]);
  toast(`${song.title} is ${playing ? "playing now" : "already in the queue"}`, "Add again", () => add([song]));
}

/** Queues the songs that nobody has playing or waiting yet. */
function addMissing(songs) {
  const known = new Set([state.current, ...queued].map((song) => song?.id));
  const missing = songs.filter(({ id }) => !known.has(id) && known.add(id));
  if (missing.length) return add(missing, false, songs.length - missing.length);
  toast(`All ${songs.length} songs are already in the queue`, "Add again", () => add(songs));
}

/** Queues everything on a page, including songs that have not been loaded yet. */
async function addAll(target) {
  target.adding = true;
  target.failed = false;
  render();
  while (target.next && target.songs.length < LIMIT && !target.failed) await (target.loading || load(target, target.next));
  const songs = target.songs.slice(0, LIMIT);
  if (target.failed) fail("Couldn't load the whole playlist, try again");
  else await addMissing(songs);
  target.adding = false;
  if (target === view()) render();
}

function showQueue(shown) {
  document.body.classList.toggle("queue", shown);
  $("showqueue").setAttribute("aria-expanded", shown);
  if (shown && state.queue.length > 1) hint("dragged", "Drag a song by its handle to move it");
}

/** Leaves the current page for the song that is playing. */
function showNow() {
  $("query").value = "";
  clearTimeout(typing);
  $("query").blur();
  if (view().kind === "now") showQueue(false);
  else show(page("now"), true);
}

const open = (kind, id) => show(page(kind, { [kind]: id }), true);

onpopstate = (event) => {
  view().scroll = $("list").scrollTop;
  at = pages[event.state?.at] ? event.state.at : 0;
  showQueue(false);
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
  target.stale = null;
  if (target === view()) render();
}

// Kept so that loading more songs or going back does not build a page again.
const rows = new WeakMap();

function row(song) {
  if (!rows.has(song)) rows.set(song, createRow(song));
  return rows.get(song);
}

function createRow(song) {
  const queue = icon("add", `Add ${song.title} to the queue`, () => addOnce(song));
  const next = icon("next", `Play ${song.title} next`, () => add([song], true));
  // Without a pointer to hover with, the drawing alone explains too little.
  next.append(el("span", {}, "Next"));
  queue.append(el("span", {}, "Add"));
  const node = el(
    "div",
    { className: view().request.tab === "videos" ? "row video" : "row", song, queue },
    art(song, 96),
    el("span", { className: "title" }, song.title, ...badge(song)),
    el("span", {}, ...credits(song)),
    el("span", { className: "album-name" }, albumLink(song)),
    el("span", { className: "plays" }, song.plays),
    el("span", { className: "length" }, song.length),
    el("div", { className: "actions" }, next, queue),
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
    node.queue.replaceChildren(drawing(queued ? "added" : "add"), el("span", {}, queued ? "Added" : "Add"));
    node.queue.title = queued ? `${node.song.title} is in the queue` : `Add ${node.song.title} to the queue`;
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
  const stale = !current.loaded && !current.failed && current.stale;
  const { kind, request, heading } = current;
  const { songs, tiles } = stale || current;
  $("results").classList.toggle("stale", Boolean(stale));
  $("results").inert = Boolean(stale);
  $("start").hidden = kind !== "now" || Boolean(state.current);
  $("big").hidden = kind !== "now" || !state.current;
  $("main").hidden = kind === "now";
  $("back").hidden = at === 0;
  if (kind === "now") return state.current ? showLyrics() : renderStart();
  $("tabs").hidden = kind !== "search" || request.query.startsWith("https://");
  $("suggestions").hidden = $("tabs").hidden || !["songs", "videos"].includes(request.tab) || Boolean(current.failed) || (current.loaded && !songs.length && !tiles.length);
  for (const tab of $("tabs").children) tab.setAttribute("aria-pressed", tab.dataset.tab === request.tab);
  $("results").classList.toggle("counted", songs.some((song) => song.plays));
  const about = [];
  if (heading) about.push(el("h1", {}, heading.title), el("small", {}, heading.subtitle));
  if (songs.length > 1 && kind !== "artist" && (heading || request.query?.startsWith("https://"))) {
    about.push(el("div", { className: "pills" }, pill(current.adding ? "Adding songs" : "Add all", () => addAll(current), { title: "Add every song to the queue", disabled: Boolean(current.adding) })));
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
    $("list").scrollTop = scroll;
    current.scroll = undefined;
  } else if (!current.loaded) $("list").scrollTop = 0;
  markQueued();
  renderEnd();
}

function renderEnd() {
  const { kind, request, stale, loading, loaded, failed, next, songs, tiles } = view();
  const end = [];
  if (failed) {
    end.push(el("p", {}, failed), pill("Try again", () => load(view(), next)));
  } else if (loading || !loaded) {
    if (stale && !loaded) return $("end").replaceChildren();
    const shape = kind === "search" && !["songs", "videos"].includes(request.tab) ? "tiles" : "rows";
    end.push(el("div", { className: `loading-${shape}`, ariaLabel: "Loading" }, ...Array.from({ length: next ? 3 : 8 }, () => el("i"))));
  }
  else if (!songs.length && !tiles.length) end.push(el("p", {}, kind === "search" ? `No ${request.tab} found for "${request.query}"` : "Nothing here"));
  if (loaded && !loading && !songs.length && kind === "search" && request.tab === "songs" && !request.query.startsWith("https://")) end.push(pill("Search videos", () => search(request.query, "videos")));
  $("end").replaceChildren(...end);
}

new IntersectionObserver(
  ([entry]) => {
    const { next, loading, failed } = view();
    if (entry.isIntersecting && next && !loading && !failed) load(view(), next);
  },
  { root: $("list"), rootMargin: "600px" },
).observe($("end"));

$("home").onclick = showNow;
$("back").onclick = () => history.back();

// Search box

let typing;
function search(query, tab = view().request.tab ?? "songs") {
  clearTimeout(typing);
  const text = query.trim().replace(/^(?=([\w.]+\.)?youtu(be\.com|\.be)\/)/, "https://");
  // Going back avoids a second copy of the same page, which would leave a back button that does nothing.
  if (!text) return view().kind !== "now" && (pages[at - 1].kind === "now" ? history.back() : show(page("now")));
  const { kind, request, failed } = view();
  if (kind === "search" && request.query === text && request.tab === tab && !failed) return;
  // Typing on refines the same search, while the first letter leaves the page behind.
  show(page("search", { query: text, tab }), view().kind !== "search");
}

$("query").oninput = () => {
  $("suggestions").classList.remove("done");
  clearTimeout(typing);
  const text = $("query").value.trim();
  if (!text) return search("");
  typing = setTimeout(async () => {
    search(text);
    if (text.startsWith("https://")) return;
    const list = await call("suggest", { query: text }).catch(() => []);
    if ($("query").value.trim() === text) showSuggestions(list.filter((other) => other !== text));
  }, 250);
};
$("search").onsubmit = (event) => {
  event.preventDefault();
  showSuggestions([]);
  search($("query").value);
  $("query").blur();
};
// Discord keeps Ctrl+A for itself, so the first click selects the old search for replacing.
$("query").onpointerdown = () => {
  if (document.activeElement === $("query")) return;
  // Clicking text that is still selected clears the selection after the click.
  $("query").addEventListener("click", () => setTimeout(() => $("query").select()), { once: true });
};

function showSuggestions(list) {
  const chip = (text) => {
    const node = el("button", { type: "button" }, text);
    node.onclick = () => {
      $("query").value = text;
      search(text);
      showSuggestions([]);
    };
    return node;
  };
  $("suggestions").replaceChildren(...list.map(chip));
  // Room is only kept for suggestions that may still come.
  $("suggestions").classList.toggle("done", !list.length);
}

for (const tab of $("tabs").children) tab.onclick = () => search(view().request.query, tab.dataset.tab);

// Queue

function item(entry) {
  const id = entry.entry;
  const how = entry.picked ? "by dragging or with the arrow keys" : "into the queue by dragging or with the up arrow";
  const grip = icon("grip", `Move ${entry.title} ${how}`, () => {});
  grip.onkeydown = (event) => {
    const step = { ArrowUp: -1, ArrowDown: 1 }[event.key];
    if (!step) return;
    event.preventDefault();
    const at = state.queue.findIndex((other) => other.entry === id);
    if (at < 0) return step < 0 && act("move", { entry: id, before: null });
    if (at + step < 0 || at + step >= state.queue.length) return;
    act("move", { entry: id, before: state.queue[step < 0 ? at - 1 : at + 2]?.entry ?? null });
  };
  const play = el("button", { className: "cover", type: "button", title: `Play ${entry.title} now for everyone` }, art(entry, 80), drawing("play"));
  play.onclick = async () => {
    const left = state.current;
    try {
      await call("jump", { entry: id });
    } catch (error) {
      return fail(error.message);
    }
    const back = () => act("back", { entry: left.entry });
    toast(`Playing ${entry.title}`, ...(left ? ["Undo", back] : []));
    returning = true;
  };
  const meta = el("div", { className: "meta" }, el("b", { title: entry.title }, entry.title), el("small", {}, ...badge(entry), ...credits(entry)));
  const drop = icon("remove", `Remove ${entry.title}`, () => remove([id], `Removed ${entry.title}`));
  const owner = entry.by?.name ?? (entry.picked ? "someone" : "Autoplay");
  const node = el("li", { className: "item", title: `Added by ${owner}` }, play, meta, ...added(entry), el("time", {}, entry.length), drop, grip);
  node.dataset.entry = id;
  grip.onpointerdown = (event) => startDrag(event, node, grip);
  node.onpointerdown = (event) => {
    if (event.button === 0 && !event.target.closest("button, a, .link, input")) startDrag(event, node, node);
  };
  return node;
}

/** A song from earlier, for queueing it again. */
function pastItem(song) {
  const kept = $("past").rows?.get(song.id);
  if (kept) return kept;
  const again = icon("add", `Add ${song.title} to the queue`, () => addOnce(song));
  const meta = el("div", { className: "meta" }, el("b", { title: song.title }, song.title), el("small", {}, ...badge(song), ...credits(song)));
  return el("li", { className: "item" }, art(song, 80), meta, el("time", {}, song.length), again);
}

/** The playing song at the top of the queue, with bars that move along. */
function playingItem(song) {
  const name = link(song.title, showNow);
  name.title = "Show lyrics";
  const meta = el("div", { className: "meta" }, el("b", {}, name), el("small", {}, ...badge(song), ...credits(song)));
  const bars = el("span", { className: "bars" }, el("i"), el("i"), el("i"));
  return el("li", { className: "item" }, art(song, 80), meta, ...added(song), bars);
}

function startDrag(event, node, handle) {
  event.preventDefault();
  handle.setPointerCapture(event.pointerId);
  const list = $("queue");
  // Large screens enlarge the page, but not where the pointer says it is.
  const zoom = parseFloat(getComputedStyle(document.body).zoom) || 1;
  let from = event.clientY / zoom + list.scrollTop;
  const top = node.getBoundingClientRect().top;
  let y = event.clientY;
  dragging = { before: undefined };
  node.classList.add("dragging");
  list.classList.add("dropping");
  const own = node.parentElement === $("picked");
  if (!own) $("why").textContent = "Drag up into the queue";
  // The box for an empty queue pushes everything below it down.
  from += (node.getBoundingClientRect().top - top) / zoom;
  // Where everything was, since rows move aside to show where the song will land.
  const place = (row) => ({ row, top: row.getBoundingClientRect().top / zoom + list.scrollTop, height: row.offsetHeight });
  const all = [...$("picked").children].map(place);
  const rows = all.filter(({ row }) => row !== node);
  const height = node.offsetHeight;
  const at = own ? all.findIndex(({ row }) => row === node) : all.length;
  const below = own ? [] : [$("later").firstElementChild, ...[...$("upcoming").children].slice(0, [...$("upcoming").children].indexOf(node))];
  const end = $("later").getBoundingClientRect().top / zoom + list.scrollTop;
  const settle = () => {
    const point = y / zoom + list.scrollTop;
    node.style.translate = `0 ${point - from}px`;
    // Autoplay songs only join the queue when they are taken up to it.
    const joins = own || point < end;
    const found = rows.findIndex(({ top, height: tall }) => point < top + tall / 2);
    const to = found < 0 ? rows.length : found;
    dragging.before = joins ? (rows[to] ? Number(rows[to].row.dataset.entry) : (state.queue[all.length]?.entry ?? null)) : undefined;
    rows.forEach(({ row }, i) => (row.style.translate = `0 ${(joins && i >= to ? height : 0) - (own && i >= at ? height : 0)}px`));
    for (const row of below) row.style.translate = `0 ${joins && all.length ? height : 0}px`;
  };
  // Holding a song at either edge keeps the list moving.
  const scroll = setInterval(() => {
    const box = list.getBoundingClientRect();
    const by = y < box.top + 40 ? -8 : y > box.bottom - 40 ? 8 : 0;
    if (!by || !node.style.translate) return;
    list.scrollBy(0, by);
    settle();
  }, 16);
  handle.onpointermove = (move) => {
    y = move.clientY;
    settle();
  };
  const finish = (drop) => () => {
    const { before } = dragging;
    const entry = Number(node.dataset.entry);
    clearInterval(scroll);
    removeEventListener("keydown", cancel, true);
    handle.onpointermove = handle.onpointerup = handle.onpointercancel = null;
    dragging = null;
    list.classList.remove("dropping");
    if (drop && before !== undefined && before !== entry) {
      // Shown right away, so the song does not jump back while the bot is told.
      const moved = [...state.queue, ...state.upcoming].find((other) => other.entry === entry);
      state.queue = state.queue.filter((other) => other !== moved);
      state.upcoming = state.upcoming.filter((other) => other !== moved);
      const index = state.queue.findIndex((other) => other.entry === before);
      state.queue.splice(index < 0 ? state.queue.length : index, 0, moved);
      act("move", { entry, before });
    }
    glide(list, () => {
      for (const row of [node, ...rows.map(({ row }) => row), ...below]) row.style.translate = "";
      node.classList.remove("dragging");
      renderQueue(false);
    });
  };
  const cancel = (press) => {
    if (press.key !== "Escape") return;
    press.stopPropagation();
    finish(false)();
  };
  addEventListener("keydown", cancel, true);
  handle.onpointerup = finish(true);
  handle.onpointercancel = finish(false);
}

let items = new Map();
let shown = 100;

function renderQueue(glides = true) {
  if (dragging) return;
  const focused = document.activeElement;
  const held = focused.closest("#queue .item");
  const place = held && [...$("queue").querySelectorAll(".item")].indexOf(held);
  const before = items;
  items = new Map();
  const keep = (entry) => {
    const key = `${entry.entry} ${entry.picked}`;
    items.set(key, before.get(key) ?? item(entry));
    return items.get(key);
  };
  const picked = state.queue.slice(0, shown).map(keep);
  const upcoming = state.upcoming.map(keep);
  const fill = () => {
    arrange($("picked"), picked);
    arrange($("upcoming"), upcoming);
  };
  if (glides) glide($("queue"), fill);
  else fill();
  const past = state.current ? state.recent.slice(0, 12) : [];
  const ids = past.map((song) => song.id).join();
  if ($("past").ids !== ids) {
    $("past").ids = ids;
    const rows = past.map(pastItem);
    $("past").rows = new Map(past.map((song, i) => [song.id, rows[i]]));
    arrange($("past"), rows);
  }
  $("why").textContent = state.queue.length ? "Once the queue is empty" : "Based on what you've played";
  // Moving or removing a song takes the keyboard focus along with it.
  if (!held || document.activeElement === focused) return;
  const same = $("queue").querySelector(`[data-entry="${held.dataset.entry}"]`);
  const next = focused.isConnected ? focused : same ? same.querySelector(focused.classList.contains("grip") ? ".grip" : ".remove") : [...$("queue").querySelectorAll(".item .remove")];
  (next.length ? next[Math.min(place - $("playing").children.length, next.length - 1)] : (next.focus ? next : $("toggle"))).focus();
}

$("queue").onscroll = () => {
  const { scrollTop, clientHeight } = $("queue");
  const last = $("picked").lastElementChild;
  if (shown >= state.queue.length || scrollTop + clientHeight + 600 < last.offsetTop) return;
  shown += 100;
  renderQueue();
};

$("clear").onclick = () => {
  const people = [...owners().values()];
  const names = people.filter(({ id }) => !state.off.includes(id)).map(({ name }) => name);
  remove(state.queue.map((entry) => entry.entry), names.length < people.length ? `Cleared songs from ${new Intl.ListFormat("en-GB").format(names)}` : "Cleared the queue");
};

$("shuffle").onclick = () => act("shuffle", { on: !state.shuffle });

const owners = () => new Map(queued.filter(({ by }) => by).map(({ by }) => [by.id, by]));

/** Offers to turn people's songs off once several have some waiting. */
function renderFilter() {
  const people = [...owners().values()];
  const choices = people.map((person) => {
    const on = !state.off.includes(person.id);
    const node = el("button", { type: "button" }, face(person, `Turn ${on ? "off" : "on"} ${person.name}'s songs`));
    node.setAttribute("aria-label", `${person.name}'s songs`);
    node.setAttribute("aria-pressed", on);
    node.onclick = () => act("filter", { person: person.id, on: !on });
    return node;
  });
  $("filter").replaceChildren(...(people.length > 1 ? choices : []));
}

$("showqueue").onclick = () => showQueue(!document.body.classList.contains("queue"));

// Start

// Rebuilt only when its songs change, which leaves someone's scrolling and hovering alone.
let started = "";

function renderStart() {
  const { recent } = state;
  const next = [...state.upcoming, ...state.recent].slice(0, 3);
  const called = state.people.length > 0;
  const queued = state.queue.length > 0;
  const shows = JSON.stringify([called, queued, ...[recent, next].map((songs) => songs.map((song) => song.id))]);
  if (shows === started) return;
  started = shows;
  const pills = [];
  if (called && (queued || state.upcoming.length)) pills.push(pill(queued ? "Play queue" : "Start Autoplay", () => act("toggle", { paused: false })));
  if (called && recent.length > 1) pills.push(pill("Shuffle recent", () => addMissing(shuffled(recent)), { title: "Play your recent songs in random order" }));
  const ideas = IDEAS.map((idea) => pill(idea, () => {
    $("query").value = idea;
    search(idea, "playlists");
  }));
  const join = called ? [] : [el("p", { className: "join" }, "Join a voice channel first")];
  const about = el("div", {}, el("h1", {}, "What are we playing?"), ...join, el("p", {}, `${called ? "" : "Once you're in, "}Eddy plays for everyone in the call`), el("div", { className: pills.length ? "pills" : "pills ideas" }, ...(pills.length ? pills : recent.length ? [] : ideas)));
  const fan = el("div", { className: "fan" }, ...next.map((song) => art(song, 320)));
  const again = (song) => {
    const node = el("button", { className: "tile", type: "button", title: `Play ${song.title}, ${song.artist}` }, el("span", { className: "cover" }, art(song, 320), drawing("play")), el("b", {}, song.title), el("small", {}, song.artist));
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
  const loaded = covers.map((cover) => new Promise((done) => cover.addEventListener("load", done, { once: true })));
  // Some covers never load, which should not hold back the others.
  await Promise.race([Promise.all(loaded), new Promise((done) => setTimeout(done, 5000))]);
  if (key !== painted || !covers.some((cover) => cover.naturalWidth)) return;
  const small = el("canvas", { width: 6, height: 4 });
  const context = small.getContext("2d", { willReadFrequently: true });
  context.imageSmoothingQuality = "high";
  const columns = covers.length > 1 ? 3 : 1;
  const [width, height] = [6 / columns, 4 / Math.ceil(covers.length / columns)];
  covers.forEach((cover, i) => cover.naturalWidth && context.drawImage(cover, (i % columns) * width, Math.floor(i / columns) * height, width, height));
  const picture = context.getImageData(0, 0, 6, 4);
  const { data } = picture;
  const accent = songs[0].id === state.current?.id && vivid(data);
  // Averaging a cover dulls its colours, and a bright one would drown the text.
  const light = data.reduce((sum, value) => sum + value, 0) / data.length;
  const dim = Math.min(1, 105 / light);
  for (let i = 0; i < data.length; i += 4) {
    const grey = (data[i] + data[i + 1] + data[i + 2]) / 3;
    for (let c = i; c < i + 3; c++) data[c] = (grey + (data[c] - grey) * 2) * dim;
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
// Set while someone is reading elsewhere in the lyrics.
let browsing = null;

function renderCover(song) {
  if ($("cover").song === song.entry) return;
  $("cover").song = song.entry;
  const cover = art(song, 544);
  cover.loading = "eager";
  const album = song.album ? [el("p", {}, albumLink(song))] : [];
  $("cover").replaceChildren(cover, el("h1", {}, song.title, ...badge(song)), el("p", {}, ...credits(song)), ...album);
}

function showLyrics() {
  if (lyrics.id !== state.current.id) loadLyrics(state.current);
  follow();
}

async function loadLyrics({ entry, picked, by, ...song }) {
  const mine = (lyrics = { id: song.id, lines: [], note: "Loading lyrics", loading: true });
  renderLyrics();
  try {
    const lines = await call("lyrics", { song }, (preview) => {
      if (mine !== lyrics) return;
      mine.lines = preview;
      mine.loading = false;
      mine.note = "";
      renderLyrics();
    });
    mine.lines = lines;
    mine.note = mine.lines.length ? "" : "No lyrics found for this song";
  } catch (error) {
    if (mine.lines.length) return;
    mine.note = error.message;
    mine.failed = true;
  }
  mine.loading = false;
  if (mine !== lyrics) return;
  renderLyrics();
  // Has the next song's lyrics ready when it starts.
  const next = state.queue[0] ?? state.upcoming[0];
  if (next) call("lyrics", { song: next }).catch(() => {});
  if (lyrics.timed && $("lyrics").offsetParent) hint("tapped", "Tap a line to play from there");
}

/** Keeps the syllables of a word on one line. Languages without spaces may break anywhere. */
function spelled(words) {
  const whole = [];
  let open = false;
  for (const [, , text] of words) {
    if (!open) whole.push(el("span", { className: "whole" }));
    whole.at(-1).append(el("span", { className: "word" }, text));
    open = !/\s$|[\u3040-\u30ff\u3400-\u9fff\uac00-\ud7af]/.test(text);
  }
  return whole;
}

function renderLyrics() {
  line = null;
  stopBrowsing();
  const timed = (lyrics.timed = lyrics.lines.some((l) => l.start !== null));
  const lines = lyrics.lines.map(({ start, text, words }) => {
    const node = el("p", { className: start === null ? "" : "timed", dir: "auto" }, ...(words.length ? spelled(words) : [text || "\u00a0"]));
    if (start !== null) {
      node.tabIndex = -1;
      node.role = "button";
      node.title = "Play from here for everyone";
      node.onclick = () => {
        const [from, { entry }] = [position(), state.current];
        stopBrowsing();
        seek(start);
        toast(`Moved to ${clock(start)}`, "Undo", () => state.current?.entry === entry && seek(from));
      };
    }
    return node;
  });
  $("lyrics").className = timed ? "timed" : lyrics.loading ? "loading" : lyrics.note ? "none" : "";
  $("lyrics").replaceChildren(...(lyrics.loading ? [7, 5, 9, 6, 8].map((width) => el("i", { style: `width: ${width * 10}%` })) : lyrics.note ? [el("p", { className: "note" }, lyrics.note)] : lines));
  if (lyrics.failed) $("lyrics").firstElementChild.append(" ", pill("Try again", () => loadLyrics(state.current)));
  $("lyrics").scrollTop = 0;
  $("lyrics").tabIndex = lyrics.lines.length ? 0 : -1;
  $("lyrics").setAttribute("aria-label", timed ? "Lyrics. Arrow keys pick a line and Enter plays from it." : "Lyrics");
  follow();
}

function stopBrowsing() {
  clearTimeout(browsing);
  browsing = null;
}

/** Pauses the automatic scrolling until someone has stopped reading ahead for a moment. */
function browse() {
  clearTimeout(browsing);
  browsing = setTimeout(() => {
    browsing = null;
    if (state.running) center();
  }, 5000);
}

/** Brings the line being sung into the middle, unless someone is reading elsewhere. */
function center() {
  if (!line || browsing) return;
  const top = line.offsetTop - ($("lyrics").clientHeight - line.offsetHeight) / 2;
  $("lyrics").scrollTo({ top, behavior: calm.matches ? "instant" : "smooth" });
}

$("lyrics").onwheel = $("lyrics").ontouchmove = browse;
$("lyrics").onkeydown = (event) => {
  if (["PageUp", "PageDown", "Home", "End"].includes(event.key)) browse();
  if (["Enter", " "].includes(event.key) && event.target !== $("lyrics")) {
    event.preventDefault();
    return event.target.click();
  }
  const step = { ArrowUp: "previousElementSibling", ArrowDown: "nextElementSibling" }[event.key];
  if (!step || !lyrics.timed) return;
  event.preventDefault();
  browse();
  const from = event.target === $("lyrics") ? line : event.target;
  let next = from ? from[step] : $("lyrics").firstElementChild;
  while (next && !next.matches(".timed")) next = next[step];
  next?.focus({ preventScroll: true });
  next?.scrollIntoView({ block: "center" });
};

// How early the next line takes over, which gives it time to scroll into place before it is sung.
const LEAD = 0.25;

let timer;
/** Keeps the lyrics in step until the music pauses or they are out of sight. */
function follow() {
  clearTimeout(timer);
  timer = setTimeout(followLyrics);
}
addEventListener("resize", () => {
  if (line) unlight(line);
  line?.classList.remove("sung");
  line = null;
  follow();
});

/** Lights up a line's words as they are sung. The browser moves a bright copy into view by itself,
 * at the screen's full rate, so nothing has to be drawn or kept in time from here. */
function light(node, words) {
  const spans = node.querySelectorAll(".word");
  const side = getComputedStyle(node).direction === "rtl" ? 100 : -100;
  node.lights = words.flatMap(([start, end, text], i) => {
    const inner = el("span", {}, text);
    const cover = el("span", { className: "lit" }, inner);
    cover.setAttribute("aria-hidden", true);
    spans[i].append(cover);
    const timing = { duration: Math.max(end - start, 0.05) * 1000, fill: "both" };
    // Sliding both ways uncovers the copy without moving it.
    const moves = [[cover, side], [inner, -side]];
    return moves.map(([part, from]) => Object.assign(part.animate({ transform: [`translateX(${from}%)`, "none"] }, timing), { start }));
  });
}

function unlight(node) {
  for (const cover of node.querySelectorAll(".lit")) {
    cover.classList.add("over");
    setTimeout(() => cover.remove(), 300);
  }
  node.lights = null;
}

function followLyrics() {
  if (view().kind !== "now" || !lyrics.timed || lyrics.id !== state.current?.id || !$("lyrics").offsetParent) return;
  const now = position() - DELAY;
  const index = lyrics.lines.findLastIndex(({ start }) => start !== null && start <= now + LEAD);
  const node = index < 0 ? null : $("lyrics").children[index];
  if (node !== line) {
    if (line) unlight(line);
    line?.classList.remove("sung");
    node?.classList.add("sung");
    line = node;
    if (node) light(node, lyrics.lines[index].words);
    center();
  }
  for (const move of node?.lights ?? []) {
    const at = (now - move.start) * 1000;
    // Playing one that is over or still to come would start it at once.
    if (state.running) move.startTime = document.timeline.currentTime - at;
    else {
      move.pause();
      move.currentTime = at;
    }
  }
  const next = lyrics.lines.slice(index + 1).find(({ start }) => start !== null);
  if (state.running && next) timer = setTimeout(followLyrics, (next.start - LEAD - now) * 1000 + 5);
}

// Player

function position() {
  const elapsed = state.running ? (performance.now() - received) / 1000 : 0;
  const total = state.current ? duration(state.current) : 0;
  return Math.min(state.position + elapsed, total);
}

let lastDisplayedSecond = -1;
let lastBars = 0;
let barNodes = [];

function tick() {
  if (document.hidden) return;
  const total = state.current ? duration(state.current) : 0;
  const now = seeking ? $("seek").valueAsNumber : position();
  const max = total || 1;
  if ($("seek").max !== String(max)) $("seek").max = max;
  if (!seeking) $("seek").value = now;
  $("seek").style.setProperty("--at", `${total ? (now / total) * 100 : 0}%`);
  // The slider moves every frame, while text and accessibility updates only change once a second.
  const second = Math.floor(now);
  if (second !== lastDisplayedSecond || !total) {
    lastDisplayedSecond = second;
    $("seek").setAttribute("aria-valuetext", `${clock(now)} of ${clock(total)}`);
    $("elapsed").textContent = total ? clock(now) : "";
    $("total").textContent = total ? clock(total) : "";
  }
  if (state.running && !calm.matches && performance.now() - lastBars >= 120) {
    lastBars = performance.now();
    for (const bar of barNodes) bar.style.transform = `scaleY(${0.3 + Math.random() * 0.7})`;
  }
}

let ticking;

function animate() {
  ticking = 0;
  tick();
  if (state.running && !document.hidden) ticking = requestAnimationFrame(animate);
}

function seek(seconds, entry = state.current?.entry) {
  if (socket.readyState !== WebSocket.OPEN) return fail("Reconnecting, try again in a moment");
  // The song may have changed while someone was choosing a place in it.
  if (entry !== state.current?.entry) return tick();
  state.position = seconds;
  received = performance.now();
  follow();
  act("seek", { seconds, entry });
}

$("seek").oninput = () => {
  chosen ??= state.current?.entry;
  seeking = true;
  tick();
};
// Holding an arrow key would otherwise move the song for everyone at every step.
let settling;
let chosen = null;
let pressed = false;
$("seek").addEventListener("keydown", () => (pressed = true));
$("seek").addEventListener("pointerdown", () => (pressed = false));
$("seek").onchange = () => {
  clearTimeout(settling);
  settling = setTimeout(() => {
    seeking = false;
    seek($("seek").valueAsNumber, chosen);
    chosen = null;
  }, pressed ? 400 : 0);
};

let shownPeople = "";

/** Keeps the position and the bars moving while music plays. */
function pace() {
  if (ticking) cancelAnimationFrame(ticking);
  ticking = 0;
  if (state.running && !document.hidden) ticking = requestAnimationFrame(animate);
}

document.addEventListener("visibilitychange", pace);

function renderPlayer() {
  const song = state.current;
  const playing = Boolean(song) && !state.paused && !state.alone;
  document.body.classList.toggle("playing", playing);
  document.body.classList.toggle("loading", state.loading);
  $("toggle").setAttribute("aria-label", state.loading ? "Loading" : playing ? "Pause" : "Play");
  $("seek").disabled = !song || state.loading;
  $("previous").disabled = $("skip").disabled = $("stop").disabled = $("reconnect").disabled = !song;
  // Eddy resumes by itself once someone is back.
  $("toggle").disabled = state.alone || !(song || (state.people.length && (state.queue.length || state.upcoming.length)));
  document.body.classList.toggle("moving", state.running);
  document.body.classList.toggle("alone", state.alone);
  document.body.classList.toggle("apart", !song && !state.people.length);
  $("face").hidden = !state.face;
  if (state.face && !$("face").src) $("face").src = avatar(state.face);
  for (const node of document.querySelectorAll(".voice")) node.textContent = state.channel ?? "";
  const people = JSON.stringify(state.people);
  if (shownPeople !== people) {
    shownPeople = people;
    const rest = state.people.slice(FACES);
    for (const node of document.querySelectorAll(".people")) {
      const more = rest.length ? [el("span", { className: "face", title: rest.map((person) => person.name).join(", ") }, `+${rest.length}`)] : [];
      node.replaceChildren(...state.people.slice(0, FACES).map((person) => face(person, person.name)), ...more);
    }
  }
  if ($("now").song !== (song?.entry ?? null)) {
    $("now").song = song?.entry ?? null;
    if (song) {
      lastDisplayedSecond = -1;
      const image = art(song, 96);
      const name = link(song.title, showNow);
      name.title = "Show lyrics";
      image.onclick = showNow;
      $("now").replaceChildren(image, el("div", { className: "meta" }, el("b", {}, name), el("small", { className: "credits" }, ...badge(song), ...credits(song)), el("small", { className: "status" })));
      $("playing").replaceChildren(playingItem(song));
      barNodes = [...$("playing").querySelectorAll(".bars i")];
      renderCover(song);
    } else {
      $("playing").replaceChildren();
      barNodes = [];
    }
  }
  // Takes the artist's place while there is something to explain.
  const reason = state.loading ? "Loading" : state.alone ? "Resumes when someone joins" : state.paused && state.paused_by ? `Paused by ${state.paused_by.name}` : state.paused ? "Paused" : "";
  document.body.classList.toggle("explained", Boolean(song && reason));
  if (song) $("now").querySelector(".status").textContent = reason;
  if (!song) {
    const hint = state.people.length ? "Pick a song to start" : "Join a call to start";
    if ($("now").textContent !== `Nothing playing${hint}`) $("now").replaceChildren(el("div", { className: "meta" }, el("b", {}, "Nothing playing"), el("small", {}, hint)));
  }
  const covers = song ? [song] : state.recent.slice(0, 6);
  if (covers.length) paint(covers);
  document.title = song ? `${song.title}, ${song.artist}` : "Eddy";
  document.body.classList.toggle("idle", !song);
  if (view().kind === "now") render();
  pace();
  tick();
}

for (const action of ["previous", "toggle", "skip", "reconnect", "stop"]) {
  $(action).onclick = () => {
    const song = state.current;
    // Others may press the same button at the same moment.
    act(action, action === "skip" ? { entry: song?.entry } : action === "toggle" ? { paused: Boolean(song) && !state.paused } : {});
    if (action === "reconnect") toast("Reconnecting the audio");
    if (action === "skip" && song) toast(`Skipped ${song.title}`, "Undo", () => act("back", { entry: song.entry }));
    if (action === "stop") toast("Stopped for everyone", "Resume", () => act("back", { entry: song.entry }));
    returning = ["skip", "stop"].includes(action);
    if ($("menu").matches(":popover-open")) $("menu").hidePopover();
  };
}

$("louder").onclick = () => {
  $("menu").hidePopover();
  $("volumehelp").showPopover();
};

document.onkeydown = (event) => {
  if (event.key === "Escape" && !document.querySelector(":popover-open")) {
    if (document.body.classList.contains("queue")) return showQueue(false);
    showNow();
  }
  const typed = event.target.closest("input");
  if (event.key === "z" && (event.ctrlKey || event.metaKey) && !typed && !$("toast").lastElementChild.inert && !$("toast").lastElementChild.hidden) {
    event.preventDefault();
    return $("toast").lastElementChild.click();
  }
  if (event.key === "/" && !typed) {
    event.preventDefault();
    return $("query").focus();
  }
  if (event.ctrlKey || event.metaKey || event.altKey || event.target.closest("input, button, [tabindex]")) return;
  if (event.key === " ") {
    event.preventDefault();
    $("toggle").click();
  }
};

// A clicked button would otherwise answer the space bar in place of play and pause.
document.addEventListener("click", (event) => event.detail && event.target.closest("button, #seek, .link, #lyrics")&& document.activeElement.blur(), true);

// Connection

/** Keeps something for the next visit, or only for this one where the browser does not allow it. */
const memory = {};
function remember(name, value) {
  if (value) memory[name] = value;
  try {
    if (value) localStorage[name] = value;
    return localStorage[name];
  } catch {
    return memory[name];
  }
}

/** Explains once what a touch screen has no way to show by hovering. */
function hint(name, text) {
  if (!matchMedia("(hover: none)").matches || $("toast").classList.contains("shown") || remember(name)) return;
  remember(name, "seen");
  toast(text, null, null, 6000);
}

let forgetting;
let recently = [];
let failures = 0;
function retry() {
  failures++;
  setTimeout(connect, Math.min(1000 * failures, 10000));
}

function connect() {
  const url = new URL("ws", location.href.split("?")[0]);
  url.protocol = url.protocol.replace("http", "ws");
  url.searchParams.set("instance", params.get("instance_id"));
  const known = remember("known");
  if (known) url.searchParams.set("known", known);
  socket = new WebSocket(url);
  socket.onopen = () => {
    failures = 0;
    if (lyrics.failed) lyrics = { lines: [] };
    resume();
  };
  socket.onclose = () => {
    document.body.classList.add("offline");
    $("offline").textContent = document.body.classList.contains("connecting") ? "Can't connect yet, trying again" : "Connection lost, reconnecting";
    for (const { reject } of pending.values()) reject(new Error("The connection was lost"));
    pending.clear();
    retry();
  };
  socket.onmessage = ({ data }) => {
    const message = JSON.parse(data);
    if (message.type === "notice") {
      const { by, text, entries } = message;
      const undo = entries.length ? ["Undo", () => act("restore", { entries })] : message.back ? ["Undo", () => act("back", { entry: message.back })] : [];
      const done = `${by?.name ?? "Someone"} ${text}`;
      recently = [done, ...recently].slice(0, 5);
      for (const node of document.querySelectorAll(".latest")) Object.assign(node, { textContent: recently.slice(0, 2).join("\n"), title: recently.join("\n") });
      clearTimeout(forgetting);
      forgetting = setTimeout(() => document.querySelectorAll(".latest").forEach((node) => (node.textContent = "")), 300000);
      const show = () => {
        toast(done, ...undo);
        returning = Boolean(message.back);
      };
      const offering = $("toast").classList.contains("shown") && !$("toast").lastElementChild.hidden;
      // Only the last song that was left can be returned to.
      if (message.back) waiting = waiting.filter((other) => !other.back);
      show.back = message.back;
      if (offering && !(message.back && returning)) waiting = [...waiting, show].slice(-3);
      else show();
      return;
    }
    if (message.type !== "state") {
      const { resolve, reject, preview } = pending.get(message.id);
      if (message.preview) return preview?.(message.preview);
      pending.delete(message.id);
      return message.error ? reject(new Error(message.error)) : resolve(message.result);
    }
    if (message.known) remember("known", message.known);
    const { error, off } = state;
    // The queue only comes along when it has changed.
    state = { ...state, ...message };
    queued = message.queue ?? queued;
    const listed = message.queue || String(state.off) !== String(off);
    if (listed) state.queue = queued.filter(({ picked, by }) => !picked || !state.off.includes(by?.id));
    received = performance.now();
    document.body.classList.remove("offline", "connecting");
    document.querySelector("header").inert = false;
    if (state.error && state.error !== error) fail(state.error);
    renderPlayer();
    $("shuffle").disabled = state.shuffle === null;
    $("shuffle").setAttribute("aria-pressed", Boolean(state.shuffle));
    if (listed) {
      renderFilter();
      renderQueue();
    }
    markQueued();
  };
}

// Discord keeps its loading screen up until the page introduces itself.
const [client_id] = location.hostname.split(".");
const hello = { v: 1, encoding: "json", client_id, frame_id: params.get("frame_id") };
(window.parent.opener ?? window.parent).postMessage([0, hello], document.referrer || "*");

render();
connect();
