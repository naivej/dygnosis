const assert = require("node:assert/strict");
const { Buffer } = require("node:buffer");
const { createHash } = require("node:crypto");
const { gunzipSync, gzipSync } = require("node:zlib");
const fs = require("node:fs/promises");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");
const { copyHelpAssets } = require("../scripts/help.cjs");
const { collectNotice } = require("../scripts/licenses.cjs");
const { verifyLicense } = require("../../../scripts/package-common.cjs");

async function fixture(t) {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), "dygnosis package contents "));
  t.after(() => {
    assert.equal(path.dirname(path.resolve(root)), path.resolve(os.tmpdir()));
    assert.ok(path.basename(root).startsWith("dygnosis package contents "));
    return fs.rm(root, { recursive: true, force: true });
  });
  return root;
}

// Guard against omitting a used image or retaining unused/stale screenshots.
test("Help copies only referenced images and removes assets from the previous build", async t => {
  const root = await fixture(t), source = path.join(root, "source"), output = path.join(root, "output");
  const files = ["assets/nested/used.svg", "assets/chart.png", "assets/nested/chart.jpg"];
  await fs.mkdir(path.join(source, "assets/nested"), { recursive: true });
  for (const file of files) await fs.writeFile(path.join(source, file), file);
  // Rebuild with different subsets. A missing input cannot clear the
  // previous result and switching subsets must drop unreferenced images.
  for (let mask = (1 << files.length) - 1; mask >= 0; --mask) {
    const selected = files.filter((_, i) => mask & (1 << i));
    await copyHelpAssets(selected, source, output);
    await assert.rejects(copyHelpAssets([...selected, "assets/missing.svg"], source, output), { code: "ENOENT" });
    for (const file of files) {
      const result = path.join(output, file);
      if (selected.includes(file)) assert.equal(await fs.readFile(result, "utf8"), file);
      else await assert.rejects(fs.stat(result), { code: "ENOENT" });
    }
  }
  await assert.rejects(fs.stat(path.join(output, "assets")), { code: "ENOENT" });
});

// Guard against losing attribution or changing bytes when two packages share a license.
test("license notices retain each component and source filename while identical texts share one file", async t => {
  const root = await fixture(t), licenses = path.join(root, "licenses");
  const components = [];
  for (const [name, filename, contents] of [["first", "LICENSE", "shared\r\n"], ["second", "COPYING", "shared\r\n"], ["third", "NOTICE", "different\n"]]) {
    const directory = path.join(root, name);
    await fs.mkdir(directory);
    await fs.writeFile(path.join(directory, filename), contents);
    components.push(await collectNotice(licenses, "npm", { name, version: "1.0.0", license: "MIT", authors: [name] }, directory));
  }
  assert.deepEqual(components.map(notice => notice.name), ["first", "second", "third"]);
  assert.deepEqual(components.map(notice => notice.authors), [["first"], ["second"], ["third"]]);
  assert.deepEqual(components.map(notice => notice.files[0].original_path), ["LICENSE", "COPYING", "NOTICE"]);
  assert.equal(components[0].files[0].path, components[1].files[0].path);
  assert.notEqual(components[0].files[0].path, components[2].files[0].path);
  assert.equal(await fs.readFile(path.join(root, components[0].files[0].path), "utf8"), "shared\r\n");
  assert.deepEqual((await fs.readdir(path.join(licenses, "texts"))).sort(), [...new Set(components.map(notice => notice.files[0].sha256))].sort());
});

// Dropping a byte, rewriting CRLF or hashing the compressed representation
// would make the attribution differ from the exact upstream file.
test("license storage preserves the original bytes and rejects changes across sizes and encodings", async t => {
  const root = await fixture(t), source = path.join(root, "rust");
  await fs.mkdir(source);
  for (const size of [87, 2 ** 20 - 1, 2 ** 20, 2 ** 20 + 1, 2 ** 21]) {
    for (const content of ["© Authors\r\n", "LICENSE\n"]) {
      const bytes = Buffer.alloc(size, content);
      await fs.writeFile(path.join(source, "COPYRIGHT.html"), bytes);
      const notice = await collectNotice(path.join(root, "licenses"), "toolchain", { name: "rust", license: "MIT" }, source);
      const [file] = notice.files;
      assert.equal(file.sha256, createHash("sha256").update(bytes).digest("hex"));
      assert.equal(file.original_path, "COPYRIGHT.html");
      const stored = await fs.readFile(path.join(root, file.path));
      assert.deepEqual(file.path.endsWith(".gz") ? gunzipSync(stored) : stored, bytes);
      if (size >= 2 ** 20) assert.ok(stored.length < bytes.length / 2);
      verifyLicense(file, stored);
      bytes[0] ^= 1;
      assert.throws(() => verifyLicense(file, file.encoding ? gzipSync(bytes) : bytes), /Changed license/);
      assert.throws(() => verifyLicense({ ...file, path: "../file" }, stored));
      assert.throws(() => verifyLicense({ ...file, encoding: "unknown" }, stored));
      assert.throws(() => verifyLicense(file, stored.subarray(0, stored.length - 1)));
    }
  }
});
