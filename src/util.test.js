// Unit tests for the pure helpers in util.js. Run with `npm test`
// (Node's built-in test runner — no dependencies).
import { test } from "node:test";
import assert from "node:assert/strict";

import {
  joinPath,
  relParent,
  relName,
  dedupeName,
  parseFileZillaRemoteDir,
  pathSep,
  relativeUnder,
  joinUnder,
  normalizeOpRef,
  entryComparator,
  newHistory,
  historyPush,
  historyTarget,
  historyStepTo,
  isRootPath,
  clampSize,
  nativeDragPoint,
  transferDirection,
  planLocalDrop,
  matchesQuery,
  filterSites,
  treeAncestors,
  retargetConnection,
} from "./util.js";

test("joinPath collapses a trailing separator on the base", () => {
  assert.equal(joinPath("/pub", "a.txt"), "/pub/a.txt");
  assert.equal(joinPath("/pub/", "a.txt"), "/pub/a.txt");
  assert.equal(joinPath("C:\\dir\\", "a.txt"), "C:\\dir/a.txt");
  assert.equal(joinPath("/pub", ""), "/pub"); // no child → base unchanged
});

test("relParent / relName split a /-relative path", () => {
  assert.equal(relParent("a/b/c.txt"), "a/b");
  assert.equal(relName("a/b/c.txt"), "c.txt");
  assert.equal(relParent("file.txt"), ""); // bare name
  assert.equal(relName("file.txt"), "file.txt");
});

test("dedupeName finds the first free 'name (n).ext'", () => {
  const dir = new Map([
    ["a.txt", 1],
    ["a (1).txt", 1],
    ["a (2).txt", 1],
  ]);
  assert.equal(dedupeName("a.txt", dir), "a (3).txt");
  // A name with no extension keeps the suffix at the end.
  assert.equal(dedupeName("folder", new Map()), "folder (1)");
  // Dotfiles (leading dot only) are treated as having no extension.
  assert.equal(dedupeName(".gitignore", new Map()), ".gitignore (1)");
});

test("parseFileZillaRemoteDir decodes length-prefixed segments", () => {
  assert.equal(
    parseFileZillaRemoteDir("1 0 11 public_html 14 learningcarton"),
    "/public_html/learningcarton",
  );
  // Segments may contain spaces (that's why lengths are prefixed).
  assert.equal(parseFileZillaRemoteDir("1 0 8 my stuff"), "/my stuff");
  assert.equal(parseFileZillaRemoteDir(""), "");
  assert.equal(parseFileZillaRemoteDir("1 0"), ""); // no segments
});

test("pathSep detects Windows vs POSIX", () => {
  assert.equal(pathSep("C:\\Users\\Steven"), "\\");
  assert.equal(pathSep("/home/steven"), "/");
});

test("relativeUnder returns the sub-path or null", () => {
  assert.equal(relativeUnder("/root/a/b", "/root"), "a/b");
  assert.equal(relativeUnder("/root", "/root"), ""); // same dir
  assert.equal(relativeUnder("/other/a", "/root"), null); // not under root
  // Mixed separators normalize to "/".
  assert.equal(relativeUnder("C:\\root\\a", "C:/root"), "a");
  // A prefix that isn't a path boundary is not "under".
  assert.equal(relativeUnder("/rootx/a", "/root"), null);
});

test("joinUnder re-roots using the root's own separator", () => {
  assert.equal(joinUnder("/local/root", "a/b"), "/local/root/a/b");
  assert.equal(joinUnder("C:\\root", "a/b"), "C:\\root\\a\\b");
  assert.equal(joinUnder("/root", ""), "/root"); // empty rel → root
});

test("normalizeOpRef strips 1Password's surrounding quotes/whitespace", () => {
  assert.equal(
    normalizeOpRef('"op://Private/Item/password"'),
    "op://Private/Item/password",
  );
  assert.equal(normalizeOpRef("'op://V/I/f'"), "op://V/I/f");
  assert.equal(normalizeOpRef("  op://V/I/f  "), "op://V/I/f");
  // Internal spaces (vault/item/section names) are preserved.
  assert.equal(
    normalizeOpRef('"op://Dev/Shock Hosting/cPanel User/password"'),
    "op://Dev/Shock Hosting/cPanel User/password",
  );
});

// ---- entryComparator ----

const dir = (name, modified) => ({ name, kind: "dir", size: 0, modified });
const file = (name, size, modified) => ({ name, kind: "file", size, modified });
const names = (entries, key, d) => entries.slice().sort(entryComparator(key, d)).map((e) => e.name);

test("entryComparator sorts by name, dirs first, case-insensitive", () => {
  const entries = [file("beta.txt", 1), dir("zeta"), file("Alpha.txt", 2), dir("Apps")];
  assert.deepEqual(names(entries, "name", 1), ["Apps", "zeta", "Alpha.txt", "beta.txt"]);
  // Descending flips order within each group, but dirs stay on top.
  assert.deepEqual(names(entries, "name", -1), ["zeta", "Apps", "beta.txt", "Alpha.txt"]);
});

test("entryComparator sorts by size with a name tiebreak; dirs by name", () => {
  const entries = [file("big.bin", 3000), file("b-small.txt", 5), file("a-small.txt", 5), dir("sub")];
  assert.deepEqual(names(entries, "size", 1), ["sub", "a-small.txt", "b-small.txt", "big.bin"]);
  assert.deepEqual(names(entries, "size", -1), ["sub", "big.bin", "b-small.txt", "a-small.txt"]);
});

test("entryComparator sorts by modified; missing dates sort oldest", () => {
  const entries = [file("new.txt", 1, 2000), dir("old-dir", 500), file("undated.txt", 1), dir("new-dir", 1500)];
  assert.deepEqual(names(entries, "modified", 1), ["old-dir", "new-dir", "undated.txt", "new.txt"]);
  assert.deepEqual(names(entries, "modified", -1), ["new-dir", "old-dir", "new.txt", "undated.txt"]);
});

test("historyPush records navigations and drops forward entries", () => {
  const h = newHistory();
  historyPush(h, "/a");
  historyPush(h, "/a/b");
  historyPush(h, "/a/b"); // refresh — no duplicate
  assert.deepEqual(h, { stack: ["/a", "/a/b"], index: 1 });
  h.index = historyTarget(h, -1); // back to /a
  historyPush(h, "/c"); // new branch replaces the forward entry
  assert.deepEqual(h, { stack: ["/a", "/c"], index: 1 });
});

test("historyPush caps the stack, dropping the oldest", () => {
  const h = newHistory();
  for (let i = 0; i < 5; i += 1) historyPush(h, `/d${i}`, 3);
  assert.deepEqual(h, { stack: ["/d2", "/d3", "/d4"], index: 2 });
});

test("historyTarget returns -1 at either end", () => {
  const h = newHistory();
  assert.equal(historyTarget(h, -1), -1);
  historyPush(h, "/a");
  historyPush(h, "/b");
  assert.equal(historyTarget(h, 1), -1);
  assert.equal(historyTarget(h, -1), 0);
  h.index = 0;
  assert.equal(historyTarget(h, -1), -1);
  assert.equal(historyTarget(h, 1), 1);
});

test("isRootPath spots roots on each path style", () => {
  for (const p of ["/", "C:\\", "C:", "d:/", "\\\\nas\\share", "\\\\nas\\share\\", "", null]) {
    assert.equal(isRootPath(p), true, String(p));
  }
  for (const p of ["/home", "/home/", "C:\\Users", "\\\\nas\\share\\dir", "relative"]) {
    assert.equal(isRootPath(p), false, p);
  }
});

test("clampSize keeps a size in range, minimum winning when max < min", () => {
  assert.equal(clampSize(120, 60, 400), 120);
  assert.equal(clampSize(10, 60, 400), 60);
  assert.equal(clampSize(900, 60, 400), 400);
  assert.equal(clampSize(120, 60, 40), 60); // window too small for both
  assert.equal(clampSize(NaN, 60, 400, 150), 150);
  assert.equal(clampSize(undefined, 0.15, 0.85, 2), 0.85);
});

test("historyStepTo steps only onto the expected path", () => {
  const h = newHistory();
  for (const p of ["/r", "/r/a", "/r/a/b"]) historyPush(h, p);
  assert.equal(historyStepTo(h, -1, "/r/a"), 1); // in lockstep
  assert.equal(historyStepTo(h, -1, "/elsewhere"), -1); // diverged
  assert.equal(historyStepTo(h, 1, "/r/a/b"), -1); // nothing forward
  h.index = 1;
  assert.equal(historyStepTo(h, 1, "/r/a/b"), 2);
});

test("nativeDragPoint scales only positions reported in device pixels", () => {
  const pos = { x: 1800, y: 800 };
  assert.deepEqual(nativeDragPoint(pos, 2, true), { x: 900, y: 400 }); // Windows at 200%
  assert.deepEqual(nativeDragPoint(pos, 2, false), { x: 1800, y: 800 }); // Retina Mac: already points
  assert.deepEqual(nativeDragPoint(pos, 1, true), { x: 1800, y: 800 });
  assert.deepEqual(nativeDragPoint(pos, 0, true), { x: 1800, y: 800 }); // no usable scale
});

test("transferDirection names the move between two sides", () => {
  assert.equal(transferDirection("local", "remote"), "upload");
  assert.equal(transferDirection("remote", "local"), "download");
  assert.equal(transferDirection("local", "local"), "copy");
  assert.equal(transferDirection("remote", "remote"), null);
});

test("planLocalDrop copies what isn't already there (Windows paths)", () => {
  const file = { kind: "file", name: "a.txt", path: "C:\\Temp\\drop\\a.txt" };
  const here = { kind: "file", name: "b.txt", path: "c:/Sites/addons/b.txt" };
  const folderHere = { kind: "dir", name: "mcp", path: "C:\\Sites\\addons\\mcp" };
  const plan = planLocalDrop([file, here, folderHere], "C:\\Sites\\Addons\\", true);
  assert.deepEqual(plan.copy, [file]);
  assert.deepEqual(plan.same, [here, folderHere]); // case and separators don't matter
  assert.deepEqual(plan.inside, []);
});

test("planLocalDrop refuses a folder dropped into itself", () => {
  const site = { kind: "dir", name: "site", path: "/home/me/site" };
  const sibling = { kind: "dir", name: "site2", path: "/home/me/site2" };
  assert.deepEqual(planLocalDrop([site], "/home/me/site", false).inside, [site]);
  assert.deepEqual(planLocalDrop([site], "/home/me/site/assets/img", false).inside, [site]);
  // A name that merely starts the same is a different folder.
  assert.deepEqual(planLocalDrop([sibling], "/home/me/site2x", false).copy, [sibling]);
  // A file is never "inside" anything, and POSIX paths keep their case.
  const file = { kind: "file", name: "a", path: "/home/me/a" };
  assert.deepEqual(planLocalDrop([file], "/home/Me", false).copy, [file]);
  assert.deepEqual(planLocalDrop([file], "/home/me/", false).same, [file]);
  assert.deepEqual(planLocalDrop([{ kind: "file", name: "a", path: "/a" }], "/", false).same.length, 1);
});

test("matchesQuery needs every term, in any order and case", () => {
  assert.ok(matchesQuery("Acme Staging sftp", ""));
  assert.ok(matchesQuery("Acme Staging sftp", "  "));
  assert.ok(matchesQuery("Acme Staging sftp", "stag ACME"));
  assert.ok(!matchesQuery("Acme Staging sftp", "acme prod"));
  assert.ok(!matchesQuery(undefined, "x"));
});

test("filterSites searches name, host, protocol, user and cloud bucket", () => {
  const sites = [
    { id: "1", name: "Acme live", host: "ftp.acme.test", protocol: "ftp", username: "deploy" },
    { id: "2", name: "", host: "files.example.test", protocol: "sftp", username: "root" },
    { id: "3", name: "Backups", protocol: "s3", config: { bucket: "acme-archive" } },
  ];
  const ids = (q) => filterSites(sites, q).map((s) => s.id);
  assert.deepEqual(ids(""), ["1", "2", "3"]);
  assert.deepEqual(ids("acme"), ["1", "3"]);
  assert.deepEqual(ids("sftp"), ["2"]);
  assert.deepEqual(ids("root example"), ["2"]);
  assert.deepEqual(ids("s3 archive"), ["3"]);
  assert.deepEqual(ids("nothing"), []);
});

test("treeAncestors walks from the deepest root holding the path", () => {
  assert.deepEqual(treeAncestors("/var/www/site", ["/"]), ["/", "/var", "/var/www"]);
  assert.deepEqual(treeAncestors("/var", ["/"]), ["/"]);
  assert.deepEqual(treeAncestors("/", ["/"]), []);
  // A mounted volume or cloud folder is a root of its own, inside "/".
  const mac = ["/Users/me", "/", "/Volumes/Backup", "/Users/me/Library/CloudStorage/GoogleDrive-x"];
  assert.deepEqual(treeAncestors("/Volumes/Backup/a/b", mac), ["/Volumes/Backup", "/Volumes/Backup/a"]);
  assert.deepEqual(treeAncestors("/Volumes/Backup", mac), []);
  assert.deepEqual(treeAncestors("/Users/me/Docs", mac), ["/Users/me"]);
  assert.deepEqual(
    treeAncestors("/Users/me/Library/CloudStorage/GoogleDrive-x/My Drive", mac),
    ["/Users/me/Library/CloudStorage/GoogleDrive-x"],
  );
  assert.deepEqual(treeAncestors("/Users/meagan/x", mac), ["/", "/Users", "/Users/meagan"]);
  // Windows drives, any slash direction or drive-letter case.
  assert.deepEqual(treeAncestors("C:\\Users\\me\\Docs", ["C:\\", "D:\\"]), ["C:\\", "C:\\Users", "C:\\Users\\me"]);
  assert.deepEqual(treeAncestors("c:/Users/me", ["C:\\"]), ["C:\\", "C:\\Users"]);
  assert.deepEqual(treeAncestors("C:\\", ["C:\\"]), []);
  assert.deepEqual(treeAncestors("E:\\x\\y", ["C:\\"]), []);
});

test("retargetConnection moves a retry to the reconnected server", () => {
  const closed = new Map([
    [1, "sftp|example.com|22|me"],
    [2, "ftp|other.net|21|me"],
  ]);
  const tabs = [
    { id: 3, origin: "sftp|example.com|22|me" },
    { id: 4, origin: "sftp|example.com|22|me" },
    { id: 5, origin: "sftp|example.com|22|someone-else" },
  ];
  // Still open: unchanged.
  assert.equal(retargetConnection(3, tabs, closed, 4), 3);
  // Closed and reconnected: the active match wins, else the first.
  assert.equal(retargetConnection(1, tabs, closed, 4), 4);
  assert.equal(retargetConnection(1, tabs, closed, 5), 3);
  // Same host under another account is a different origin.
  assert.equal(retargetConnection(1, [tabs[2]], closed, 5), null);
  // No open connection to that server, or an id never seen.
  assert.equal(retargetConnection(2, tabs, closed, 3), null);
  assert.equal(retargetConnection(9, tabs, closed, 3), null);
});
