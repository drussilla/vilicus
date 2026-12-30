// Run with node --test crates/web/tests/files.mjs. The gateway's end of the socket is simulated.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { setImmediate } from "node:timers/promises";
import vm from "node:vm";

const script = readFileSync(new URL("../static/files.js", import.meta.url), "utf8");
const files = vm.runInNewContext(script + "\nfileTransfer", { setTimeout, clearTimeout, Error });
const piece = 256 * 1024;
const none = () => {};

function socket() {
  const ws = {
    sent: [],
    closed: false,
    send: (data) => ws.sent.push(typeof data === "string" ? JSON.parse(data) : data),
    close: () => (ws.closed = true),
    say: (message) =>
      ws.onmessage?.({ data: message instanceof ArrayBuffer ? message : JSON.stringify(message) }),
  };
  return ws;
}
// Lets the page's reads of the file and its replies finish.
async function settle() {
  for (let i = 0; i < 20; i++) await setImmediate();
}
async function begun(start) {
  const ws = socket();
  const result = start(async () => ws);
  result.catch(none);
  await settle();
  ws.onopen();
  return { ws, result };
}

test("an upload sends all bytes in order, at most four pieces ahead", async () => {
  const data = new Uint8Array(6 * piece + 10).map((_, i) => i % 251);
  const seen = [];
  const { ws, result } = await begun((connect) =>
    files.upload(connect, new File([data], "photo.jpg"), new AbortController().signal,
      (name, done, size) => seen.push([name, done, size])));
  assert.deepEqual(ws.sent, [{ type: "upload", name: "photo.jpg", size: data.length }]);
  ws.say({ type: "ready", offset: 0 });
  await settle();
  assert.equal(ws.sent.length, 1 + 4);
  for (let offset = piece; offset < data.length; offset += piece) {
    ws.say({ type: "ready", offset });
    await settle();
  }
  ws.say({ type: "ready", offset: data.length });
  const sent = Buffer.concat(ws.sent.slice(1).map((b) => Buffer.from(b)));
  assert.ok(sent.equals(Buffer.from(data)));
  ws.say({ type: "stored", path: "C:\\work\\upload\\x\\photo.jpg" });
  assert.equal(await result, "C:\\work\\upload\\x\\photo.jpg");
  assert.deepEqual(seen.at(-1), ["photo.jpg", data.length, data.length]);
  assert.ok(ws.closed);
});

test("a download is complete only when every byte came", async () => {
  for (const short of [false, true]) {
    const { ws, result } = await begun((connect) =>
      files.download(connect, "a/report.pdf", new AbortController().signal, none));
    assert.deepEqual(ws.sent, [{ type: "download", path: "a/report.pdf" }]);
    ws.say({ type: "file", name: "report.pdf", size: 5 });
    ws.say(new Uint8Array([1, 2, 3]).buffer);
    if (!short) ws.say(new Uint8Array([4, 5]).buffer);
    ws.say({ type: "done" });
    if (short) await assert.rejects(result, /incomplete/);
    else {
      const { name, parts } = await result;
      assert.equal(name, "report.pdf");
      assert.deepEqual([...Buffer.concat(parts.map((p) => Buffer.from(p)))], [1, 2, 3, 4, 5]);
    }
    assert.ok(ws.closed);
  }
});

test("a refusal, a lost connection and Cancel each end the transfer", async () => {
  const cancel = new AbortController();
  const start = (signal) => (connect) => files.download(connect, "a.txt", signal, none);
  const refused = await begun(start(new AbortController().signal));
  refused.ws.say({ type: "failed", reason: "a.txt: not found" });
  await assert.rejects(refused.result, { message: "a.txt: not found" });
  const lost = await begun(start(new AbortController().signal));
  lost.ws.onclose();
  await assert.rejects(lost.result, /interrupted/);
  const cancelled = await begun(start(cancel.signal));
  cancel.abort();
  await assert.rejects(cancelled.result, { name: "AbortError" });
  for (const { ws } of [refused, lost, cancelled]) assert.ok(ws.closed);
  const ws = socket();
  const never = files.download(async () => ws, "a.txt", new AbortController().signal, none);
  await settle();
  ws.onclose();
  await assert.rejects(never, /Couldn’t connect/);
});

test("a path is found in what a phone selects", () => {
  for (const [text, path] of [
    ["src/main.rs", "src/main.rs"],
    ["C:\\work\\log.txt.", "C:\\work\\log.txt"],
    ["(docs/a.md),", "docs/a.md"],
    ["Read(src/main.rs)", "src/main.rs"],
    ["src/main.rs:12:5:", "src/main.rs"],
    ["`report.pdf`", "report.pdf"],
    ['"C:\\a b\\log (1).txt"', "C:\\a b\\log (1).txt"],
    ["saved to '/tmp/a b.png'.", "/tmp/a b.png"],
    ["C:\\a b\\log (1).txt", "C:\\a b\\log (1).txt"],
    [" žluť.png ", "žluť.png"],
    ["hello", null],
    ["https://example.com/a.txt", null],
    ["src/", null],
    ["a.txt\nb.txt", null],
    ["", null],
  ])
    assert.equal(files.pathIn(text), path, text);
});

// The same cases as crates/app/src/uploads.rs.
test("paths are quoted for the shell of their computer", () => {
  for (const [path, typed] of [
    ["C:\\work\\log.txt", "C:\\work\\log.txt"],
    ["\\\\nas\\share\\žluť.png", "\\\\nas\\share\\žluť.png"],
    ["C:\\a b\\log (1).txt", '"C:\\a b\\log (1).txt"'],
    ["C:\\a,b;c&d", '"C:\\a,b;c&d"'],
    ["C:\\it's.txt", '"C:\\it\'s.txt"'],
    ["C:\\$x\\it's `n.txt", "'C:\\$x\\it''s `n.txt'"],
    ["C:\\a” b’.txt", "'C:\\a” b’’.txt'"],
    ["/home/me/log.txt", "/home/me/log.txt"],
    ["/home/me/a b.txt", "'/home/me/a b.txt'"],
    ["/home/me/it's $x", "'/home/me/it'\\''s $x'"],
    ["/home/me/a\\b", "'/home/me/a\\b'"],
  ])
    assert.equal(files.quoted(path), typed);
});

test("a saved file never opens as a page of this site", () => {
  assert.equal(files.typeOf("a.PNG"), "image/png");
  for (const name of ["a.html", "a.svg", "constructor", "noextension"])
    assert.equal(files.typeOf(name), "application/octet-stream");
});
