const assert = require("node:assert/strict");
const crypto = require("node:crypto");
const fs = require("node:fs/promises");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");
const { URL } = require("node:url");
const YAML = require("yaml");
const { execute, productRoot } = require("../scripts/common.cjs");
const { sourceFileHashes } = require("../scripts/source-hash.cjs");

// A release built with checkout conversion must still identify the precise
// tree bytes. A local edit must affect only the checkout half of provenance.
test("lock provenance separates every line-ending pair and a dirty checkout", async t => {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), "dygnosis source "));
  t.after(() => fs.rm(root, { recursive: true, force: true }));
  const git = (...args) => execute("git", ["-c", "core.autocrlf=false", ...args], { cwd: root }).trim();
  git("init", "--quiet");
  const hash = text => crypto.createHash("sha256").update(text).digest("hex");
  const relative = "client folder/lock.json";
  const target = path.join(root, relative);
  await fs.mkdir(path.dirname(target));
  await fs.writeFile(path.join(root, ".gitattributes"), "* -text\n");
  const rows = ["{", '  "label": "π"', "}", ""];
  for (const ending of ["\n", "\r\n"]) {
    const committed = rows.join(ending);
    await fs.writeFile(target, committed);
    git("add", "--force", "--", relative);
    const tree = git("write-tree");
    for (const checkout of [rows.join("\n"), rows.join("\r\n"), committed.trimEnd(), committed.replace("π", "β")]) {
      await fs.writeFile(target, checkout);
      assert.deepEqual(await sourceFileHashes(root, tree, relative), {
        committed: hash(committed), checkout: hash(checkout),
      });
    }
  }
});

// A colon followed by a space in an unquoted description once prevented
// agents from loading the Dynare skill. Read the metadata as YAML.
test("agent skill names and descriptions survive both checkout line endings", async () => {
  const root = path.join(productRoot, ".agents", "skills");
  const directories = (await fs.readdir(root, { withFileTypes: true }))
    .filter(entry => entry.isDirectory()).map(entry => entry.name);
  assert.ok(directories.includes("use-dynare"));
  for (const name of directories) {
    const text = await fs.readFile(path.join(root, name, "SKILL.md"), "utf8");
    for (const ending of ["\n", "\r\n"]) {
      const source = text.replace(/\r?\n/g, ending);
      const front = /^---\r?\n([\s\S]*?)\r?\n---(?:\r?\n|$)/.exec(source);
      assert.ok(front, name);
      const metadata = YAML.parse(front[1]);
      assert.equal(metadata.name, name);
      assert.equal(typeof metadata.description, "string", name);
      assert.ok(metadata.description.trim(), name);
    }
  }
});

// Windows checkout once changed the fixture inventory. Exercise Git's real
// checkout filters without touching the user's worktree or local settings.
test("the inventory keeps its exact LF bytes across Git checkout modes", () => {
  const relative = "tests/fixtures/inventory.json";
  const read = (...args) => execute("git", args, { cwd: productRoot, encoding: null });
  const source = read("show", "HEAD:" + relative);
  assert.equal(source.includes(13), false);
  for (const auto of ["true", "input", "false"]) {
    for (const end of ["lf", "crlf"]) {
      const bytes = read("-c", "core.autocrlf=" + auto, "-c", "core.eol=" + end,
        "cat-file", "--filters", "--path=" + relative, "HEAD:" + relative);
      assert.deepEqual(bytes, source, "autocrlf=" + auto + ", eol=" + end);
    }
  }
});

test("source provenance distinguishes committed bytes from checkout line endings", async () => {
  const commit = execute("git", ["rev-parse", "HEAD"], { cwd: productRoot }).trim();
  const hash = bytes => crypto.createHash("sha256").update(bytes).digest("hex");
  for (const relative of ["Cargo.lock", "editors/vscode/package-lock.json"]) {
    const committed = execute("git", ["show", `${commit}:${relative}`], { cwd: productRoot, encoding: null });
    const text = committed.toString("utf8");
    const hashes = await sourceFileHashes(productRoot, commit, relative);
    assert.equal(hashes.committed, hash(committed));
    assert.equal(hashes.checkout, hash(await fs.readFile(path.join(productRoot, relative))));
    assert.equal(hashes.committed, hash(text.replaceAll("\r\n", "\n")));
    assert.notEqual(hashes.committed, hash(text.replaceAll("\r\n", "\n").replaceAll("\n", "\r\n")));
  }
});

// Root Help links, archived docs and extension-relative README assets have
// different bases. A new release must not silently move any of the three.
test("listing links keep their source tree across commits and heading fragments", () => {
  const { listingSource } = require("../scripts/package.cjs");
  const remote = "https://github.com/naivej/dygnosis";
  for (const commit of ["a".repeat(40), "0123456789"]) {
    for (const suffix of ["notes.md", "folder/page.md#part-1", "a%20b.md#sub"]) {
      const original = `[Help](help/${suffix}) [Old](docs/${suffix}) [External](https://example.org/help/${suffix})`;
      const { changelog, options } = listingSource(original, commit);
      assert.equal(changelog,
        `[Help](${remote}/blob/${commit}/help/${suffix}) [Old](${remote}/blob/v0.11.6/docs/${suffix}) [External](https://example.org/help/${suffix})`);
      assert.equal(listingSource(changelog, commit).changelog, changelog);
      assert.equal(new URL(suffix, options.baseContentUrl + "/").href,
        `${remote}/blob/${commit}/editors/vscode/${suffix}`);
      assert.equal(new URL("media/icon.png", options.baseImagesUrl + "/").href,
        `${remote}/raw/${commit}/editors/vscode/media/icon.png`);
    }
  }
});
