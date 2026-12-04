import test from "node:test";
import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { chmodSync, cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const APP = join(dirname(fileURLToPath(import.meta.url)), "..");
const AGENTS = { id: "agents", type: "block", content: { mod: "agents" } };

// An app folder showing layout `main`, and a stand-in herdr-app that clones and switches
// layouts as the real one does and writes down what it was asked.
function rig({ layout = { children: [AGENTS] }, check = 0, open = true } = {}) {
  const root = mkdtempSync(join(tmpdir(), "triage-install-"));
  const home = join(root, "herdr-app");
  mkdirSync(join(home, "layouts"), { recursive: true });
  mkdirSync(join(root, "bin"));
  writeFileSync(join(home, "layouts/main.json"), JSON.stringify(layout));
  writeFileSync(join(home, "keys.json"), JSON.stringify({ global: {} }));
  writeFileSync(join(root, "bin/herdr-app"), `#!/bin/sh
echo "$*" >> "${root}/asked"
case "$1 $2" in
  "status "*) ${open ? `echo '{"layout":"main"}'` : "exit 2"} ;;
  "check "*) exit ${check} ;;
  "do layout.clone") cp "${home}/layouts/main.json" "${home}/layouts/main-triage.json" ;;
esac
`);
  chmodSync(join(root, "bin/herdr-app"), 0o755);
  const run = (script = join(APP, "install.sh"), env = {}) => spawnSync("sh", [script], {
    encoding: "utf8", env: { ...process.env, HERDR_APP_HOME: home, PATH: `${join(root, "bin")}:${process.env.PATH}`, ...env },
  });
  const asked = () => existsSync(join(root, "asked")) ? readFileSync(join(root, "asked"), "utf8") : "";
  const read = file => JSON.parse(readFileSync(join(home, file), "utf8"));
  return { root, home, run, asked, read };
}

test("installs the mod, a copy of the shown layout with it in place of the Agents list, and the key", () => {
  const { home, run, asked, read } = rig();
  const done = run();
  assert.equal(done.status, 0, done.stderr);
  assert.ok(existsSync(join(home, "mods/triage/main.js")));
  assert.deepEqual(read("layouts/main-triage.json").children[0].content, { mod: "triage" });
  assert.deepEqual(read("layouts/main.json").children[0].content, { mod: "agents" });
  assert.match(asked(), /do layout\.switch \{"name":"main-triage"\}/);
  assert.equal(read("keys.json").global["alt-a"], "triage.focus");
});

test("a mod the app cannot load is not installed over the one that works, open app or not", () => {
  for (const open of [true, false]) {
    const { home, run, asked } = rig({ check: 1, open });
    mkdirSync(join(home, "mods/triage"), { recursive: true });
    writeFileSync(join(home, "mods/triage/main.js"), "// the one that works");
    const done = run();
    assert.equal(done.status, 1);
    assert.equal(readFileSync(join(home, "mods/triage/main.js"), "utf8"), "// the one that works");
    assert.doesNotMatch(asked(), /check .*mods\/triage/, "it checks the copy it fetched, not the installed one");
  }
});

test("if the new mod cannot be put in place, the one that was there is back", () => {
  const { root, home, run } = rig();
  mkdirSync(join(home, "mods/triage"), { recursive: true });
  writeFileSync(join(home, "mods/triage/main.js"), "// the one that works");
  writeFileSync(join(root, "bin/mv"), `#!/bin/sh
case "$2" in */mods/triage) case "$1" in ${"$"}{FAIL:-*/triage.install/new}) echo "mv: refused" >&2; exit 1 ;; esac ;; esac
exec /usr/bin/mv "$@"
`);
  chmodSync(join(root, "bin/mv"), 0o755);
  const done = run();
  assert.equal(done.status, 1);
  assert.equal(readFileSync(join(home, "mods/triage/main.js"), "utf8"), "// the one that works");

  const stuck = run(undefined, { FAIL: "*" });
  assert.equal(stuck.status, 1);
  assert.equal(readFileSync(join(home, "triage.before/main.js"), "utf8"), "// the one that works", "it cannot go back either: kept");
  assert.match(stuck.stderr, /triage\.before/);

  const next = run();
  assert.equal(next.status, 1, "the next run puts it back before anything else");
  assert.equal(readFileSync(join(home, "mods/triage/main.js"), "utf8"), "// the one that works");
});

test("it deletes nothing it did not make: an earlier backup, or another install's work", () => {
  const { home, run } = rig();
  mkdirSync(join(home, "mods/triage"), { recursive: true });
  writeFileSync(join(home, "mods/triage/main.js"), "// installed");
  mkdirSync(join(home, "triage.before"));
  writeFileSync(join(home, "triage.before/main.js"), "// set aside earlier");
  const kept = run();
  assert.equal(kept.status, 1);
  assert.match(kept.stderr, /triage\.before/);
  assert.equal(readFileSync(join(home, "triage.before/main.js"), "utf8"), "// set aside earlier");
  assert.equal(readFileSync(join(home, "mods/triage/main.js"), "utf8"), "// installed");
  assert.ok(!existsSync(join(home, "triage.install")), "its own lock is gone");

  const other = rig();
  mkdirSync(join(other.home, "triage.install/new"), { recursive: true });
  writeFileSync(join(other.home, "triage.install/new/main.js"), "// another run's");
  const busy = other.run();
  assert.equal(busy.status, 1);
  assert.match(busy.stderr, /another install/);
  assert.equal(readFileSync(join(other.home, "triage.install/new/main.js"), "utf8"), "// another run's");
  assert.ok(!existsSync(join(other.home, "mods/triage")));
});

test("with the app closed it installs the checked mod and says how to finish", () => {
  const { home, run } = rig({ open: false });
  const done = run();
  assert.equal(done.status, 0, done.stderr);
  assert.ok(existsSync(join(home, "mods/triage/main.js")));
  assert.match(done.stdout, /not open/);
});

test("a layout of your own that has the copy's name is left as it is", () => {
  const { home, run, asked, read } = rig();
  const own = { children: [AGENTS], mine: true };
  writeFileSync(join(home, "layouts/main-triage.json"), JSON.stringify(own));
  const done = run();
  assert.equal(done.status, 0, done.stderr);
  assert.deepEqual(read("layouts/main-triage.json"), own);
  assert.doesNotMatch(asked(), /layout\.(clone|switch)/);
  assert.match(done.stdout, /put \{"mod": "triage"\}/);
});

test("running it again switches to the copy it made", () => {
  const { run, asked } = rig();
  run();
  const again = run();
  assert.equal(again.status, 0, again.stderr);
  assert.equal(asked().match(/layout\.clone/g).length, 1);
  assert.equal(asked().match(/layout\.switch/g).length, 2);
});

test("a layout with no Agents block is not copied or switched away from", () => {
  const { home, run, asked } = rig({ layout: { children: [{ id: "tabs", type: "block" }] } });
  const done = run();
  assert.equal(done.status, 0, done.stderr);
  assert.ok(!existsSync(join(home, "layouts/main-triage.json")));
  assert.doesNotMatch(asked(), /layout\./);
  assert.match(done.stdout, /put \{"mod": "triage"\}/);
});

test("piped from GitHub, it takes the mod out of the archive with a tar that knows no --wildcards", () => {
  const { root, home, run } = rig();
  const archive = join(root, "archive");
  cpSync(join(APP, "mods"), join(archive, "herdr-triage-main/herdr-app/mods"), { recursive: true });
  execFileSync("tar", ["-czf", join(root, "main.tar.gz"), "-C", archive, "herdr-triage-main"]);
  const real = execFileSync("sh", ["-c", "command -v tar"], { encoding: "utf8" }).trim();
  writeFileSync(join(root, "bin/curl"), `#!/bin/sh\ncat "${root}/main.tar.gz"\n`);
  writeFileSync(join(root, "bin/tar"), `#!/bin/sh
for arg in "$@"; do [ "$arg" = --wildcards ] && { echo "tar: Option --wildcards is not supported" >&2; exit 1; }; done
exec ${real} "$@"
`);
  chmodSync(join(root, "bin/curl"), 0o755);
  chmodSync(join(root, "bin/tar"), 0o755);
  // As `curl … | sh` runs it: the script is not beside a checkout.
  cpSync(join(APP, "install.sh"), join(root, "install.sh"));
  const done = run(join(root, "install.sh"));
  assert.equal(done.status, 0, done.stderr);
  assert.ok(existsSync(join(home, "mods/triage/triage.js")));
});
