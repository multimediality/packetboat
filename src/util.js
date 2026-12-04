// Pure, dependency-free helpers shared by the app and its tests. Anything here
// must stay free of DOM, Tauri, and module state so it can be unit-tested under
// Node (see util.test.js).

// Join a directory path and a child name, collapsing a trailing separator on the
// base (works for both POSIX "/" and Windows "\").
export function joinPath(base, sub) {
  if (!sub) return base;
  return `${base.replace(/[/\\]+$/, "")}/${sub}`;
}

// The parent portion of a "/"-relative path ("" if it's a bare name).
export function relParent(rel) {
  const i = rel.lastIndexOf("/");
  return i < 0 ? "" : rel.slice(0, i);
}

// The final component of a "/"-relative path.
export function relName(rel) {
  const i = rel.lastIndexOf("/");
  return i < 0 ? rel : rel.slice(i + 1);
}

// Pick a non-colliding "name (n).ext" for `name` within a directory (a Map keyed
// by existing entry names).
export function dedupeName(name, dirMap) {
  const dot = name.lastIndexOf(".");
  const base = dot > 0 ? name.slice(0, dot) : name;
  const ext = dot > 0 ? name.slice(dot) : "";
  let n = 1;
  let candidate;
  do {
    candidate = `${base} (${n})${ext}`;
    n += 1;
  } while (dirMap.has(candidate));
  return candidate;
}

// Parse FileZilla's serialized RemoteDir. It's a space-separated, length-prefixed
// format: "<serverType> <prefixLen> [<segLen> <segment>]…" — length prefixes let
// segments contain spaces. e.g. "1 0 11 public_html 14 learningcarton" →
// "/public_html/learningcarton". Returns "" when empty/unparseable.
export function parseFileZillaRemoteDir(raw) {
  const s = (raw || "").trim();
  if (!s) return "";
  let i = 0;
  const nextToken = () => {
    let j = s.indexOf(" ", i);
    if (j === -1) j = s.length;
    const tok = s.slice(i, j);
    i = j + 1;
    return tok;
  };
  nextToken(); // server type (1 = Unix) — ignored
  const prefixLen = parseInt(nextToken(), 10) || 0;
  if (prefixLen > 0) i += prefixLen + 1; // skip a server prefix (VMS/MVS), if any
  const segments = [];
  while (i < s.length) {
    const len = parseInt(nextToken(), 10);
    if (isNaN(len)) break;
    segments.push(s.slice(i, i + len));
    i += len + 1;
  }
  return segments.length ? "/" + segments.join("/") : "";
}

// The path separator a path uses (Windows "\" if it contains one, else "/").
export function pathSep(p) {
  return p.includes("\\") ? "\\" : "/";
}

// `path` relative to `root` (compared with forward slashes), or null if `path`
// isn't under `root`.
export function relativeUnder(path, root) {
  const np = path.replace(/\\/g, "/").replace(/\/+$/, "");
  const nr = root.replace(/\\/g, "/").replace(/\/+$/, "");
  if (np === nr) return "";
  return np.startsWith(nr + "/") ? np.slice(nr.length + 1) : null;
}

// Re-root a "/"-relative path under `root`, using `root`'s own separator.
export function joinUnder(root, rel) {
  if (!rel) return root;
  const sep = pathSep(root);
  return root.replace(/[/\\]+$/, "") + sep + rel.split("/").join(sep);
}

// 1Password's "Copy Secret Reference" wraps the value in quotes; strip any
// surrounding quotes/whitespace so a pasted reference is usable as-is.
export function normalizeOpRef(v) {
  return v.replace(/^[\s"']+|[\s"']+$/g, "");
}

// Comparator for file-list entries, sorting by `key` ("name" | "size" |
// "modified") in direction `dir` (1 ascending, -1 descending). Directories
// always group before files, whatever the key or direction — only the order
// *within* each group flips. Name (case-insensitive) breaks ties, so entries
// with equal sizes/dates stay in a predictable order; directories have no
// size, so under the "size" key they fall through to the name tiebreak.
// A missing modified time sorts as oldest.
export function entryComparator(key, dir = 1) {
  const byName = (a, b) => a.name.localeCompare(b.name, undefined, { sensitivity: "base" });
  return (a, b) => {
    const ad = a.kind === "dir";
    if (ad !== (b.kind === "dir")) return ad ? -1 : 1;
    let cmp = 0;
    if (key === "size" && !ad) cmp = a.size - b.size;
    else if (key === "modified") cmp = (a.modified || 0) - (b.modified || 0);
    if (cmp === 0) cmp = byName(a, b);
    return dir * (cmp < 0 ? -1 : cmp > 0 ? 1 : 0);
  };
}

// ---- Per-pane navigation history (mouse back/forward, Alt+Left/Right) ----
// A history is { stack: [path…], index } — `index` points at the current path.

export function newHistory() {
  return { stack: [], index: -1 };
}

// Record a normal (non-history) navigation to `path`: drops any forward
// entries, like a browser. Re-visiting the current path (a refresh) is a no-op.
// Capped at `max` entries, oldest dropped first.
export function historyPush(h, path, max = 100) {
  if (h.stack[h.index] === path) return;
  h.stack.length = h.index + 1;
  h.stack.push(path);
  if (h.stack.length > max) h.stack.splice(0, h.stack.length - max);
  h.index = h.stack.length - 1;
}

// The index `delta` steps away (-1 back, +1 forward), or -1 if there's nothing
// there. Doesn't move — the caller sets `h.index` once the navigation succeeds,
// so a failed listing doesn't strand the history on a folder that never opened.
export function historyTarget(h, delta) {
  const i = h.index + delta;
  return i >= 0 && i < h.stack.length ? i : -1;
}

// Like historyTarget, but only when the entry `delta` steps away is `path` —
// used to step a second history in lockstep with the first (synchronized
// browsing), falling back to an ordinary visit when the two have diverged.
export function historyStepTo(h, delta, path) {
  const i = historyTarget(h, delta);
  return i >= 0 && h.stack[i] === path ? i : -1;
}

// Whether a directory path is a filesystem root with no parent to go up to:
// "/" for POSIX and remote paths, a bare drive ("C:\", "C:") or UNC share
// root ("\\server\share") on Windows.
export function isRootPath(path) {
  if (!path) return true;
  if (/^[/\\]+$/.test(path)) return true;
  if (/^[A-Za-z]:[/\\]*$/.test(path)) return true;
  return /^\\\\[^\\/]+[\\/]+[^\\/]+[\\/]*$/.test(path);
}

// Clamp a resizable region's size to [min, max]. When the window is too small
// to honour both (max < min) the minimum wins; a non-numeric size falls back
// to `fallback` (itself clamped).
export function clampSize(value, min, max, fallback = min) {
  const v = Number.isFinite(value) ? value : fallback;
  return Math.max(min, Math.min(max, v));
}

// Where a native (Tauri) drag event is, in CSS pixels. The event calls its
// position "physical", but only Windows reports device pixels; macOS and Linux
// already report logical points, so dividing those by the display scale lands
// on the wrong element (on a 2x Mac: the pane to the left of the cursor).
export function nativeDragPoint(position, scale, physical) {
  const s = physical && scale > 0 ? scale : 1;
  return { x: position.x / s, y: position.y / s };
}

// What moving entries from one side to the other is to the transfer engine:
// an upload, a download or, local to local (a drop from the file manager onto
// the local pane), a copy. Null for remote to remote, which isn't supported.
export function transferDirection(srcSide, destSide) {
  if (srcSide === "local" && destSide === "local") return "copy";
  if (srcSide === destSide) return null;
  return destSide === "remote" ? "upload" : "download";
}

// Sort the entries dropped onto local folder `destDir` into the ones to `copy`
// there and the ones that can't be: `same` are already in that folder (a file
// copied onto itself would be emptied), `inside` are folders that hold the
// destination (copying one into itself never ends). `windows` compares paths
// the way Windows does: either separator, any case.
export function planLocalDrop(entries, destDir, windows) {
  const sep = windows ? "\\" : "/";
  const key = (p) =>
    windows ? p.replace(/\//g, "\\").toLowerCase().replace(/\\+$/, "") : p.replace(/\/+$/, "");
  const dest = key(destDir);
  const plan = { copy: [], same: [], inside: [] };
  for (const entry of entries) {
    const k = key(entry.path);
    const parent = k.slice(0, Math.max(0, k.lastIndexOf(sep)));
    if (parent === dest) plan.same.push(entry);
    else if (entry.kind === "dir" && (dest === k || dest.startsWith(k + sep))) plan.inside.push(entry);
    else plan.copy.push(entry);
  }
  return plan;
}

// True when every whitespace-separated term of `query` occurs somewhere in
// `text`, ignoring case. An empty query matches everything.
export function matchesQuery(text, query) {
  const hay = String(text || "").toLowerCase();
  return String(query || "")
    .toLowerCase()
    .split(/\s+/)
    .filter(Boolean)
    .every((term) => hay.includes(term));
}

// What a saved site can be found by: its name, host, protocol, user name and,
// for cloud sites, bucket / endpoint. Never anything secret.
export function siteSearchText(site) {
  const c = site.config || {};
  return [site.name, site.host, site.protocol, site.username, c.bucket, c.endpoint]
    .filter(Boolean)
    .join(" ");
}

// The saved sites matching a search, in their original order.
export function filterSites(sites, query) {
  return sites.filter((site) => matchesQuery(siteSearchText(site), query));
}

// The tree nodes to expand so `path` shows: from the root that holds it down to
// its parent. `roots` are the tree's top-level paths, which may nest (on macOS
// "/" and a volume or cloud folder inside it); the deepest one holding `path`
// wins, so a folder on a mounted volume opens under that volume. Works for
// POSIX and Windows drive paths; none when no root holds the path.
export function treeAncestors(path, roots) {
  const windows = /^[A-Za-z]:/.test(path);
  const sep = windows ? "\\" : "/";
  const norm = (p) => {
    const s = windows ? p.replace(/\//g, "\\") : p;
    return s.replace(/[\\/]+$/, "");
  };
  const key = (p) => (windows ? norm(p).toLowerCase() : norm(p));
  const target = key(path);
  let root = null;
  for (const r of roots) {
    const k = key(r);
    if (target !== k && !target.startsWith(k + sep)) continue;
    if (root === null || k.length > key(root).length) root = r;
  }
  if (root === null || key(root) === target) return [];
  const base = norm(root);
  const rest = norm(path).slice(base.length).split(sep).filter(Boolean);
  const res = [root];
  let cur = base;
  for (let i = 0; i < rest.length - 1; i++) {
    cur += sep + rest[i];
    res.push(cur);
  }
  return res;
}

// Which live connection a retried transfer should run on. Every connect gets
// a new id, so a transfer that failed on a connection since closed would be
// refused ("not connected") even after reconnecting to the same server.
// `tabs` are the open connections as { id, origin }, `closedOrigins` maps a
// closed connection's id to its origin (server + account), and `activeId` is
// the tab in front. Returns `connId` while it is still open; otherwise an open
// connection to the same origin (the active one when several match); null
// when there is none.
export function retargetConnection(connId, tabs, closedOrigins, activeId) {
  if (tabs.some((t) => t.id === connId)) return connId;
  const origin = closedOrigins.get(connId);
  if (!origin) return null;
  const same = tabs.filter((t) => t.origin === origin);
  if (same.length === 0) return null;
  return (same.find((t) => t.id === activeId) || same[0]).id;
}
