"use strict";

// Files between this page and a session's computer. Each one goes over a WebSocket of its own,
// which `connect` opens, so it never holds up the terminal.
const fileTransfer = (() => {
  const piece = 256 * 1024;
  // Sent ahead of what the computer has confirmed, so that a slow link stays busy.
  const ahead = 4 * piece;
  const patience = 75000;

  // Runs one transfer. `receive` gets every message of the gateway until it finishes it.
  async function exchange(connect, signal, ask, receive) {
    signal.throwIfAborted();
    const ws = await connect();
    let timer;
    try {
      return await new Promise((resolve, reject) => {
        const fail = (reason) => reject(Error(reason));
        const waiting = () => {
          clearTimeout(timer);
          timer = setTimeout(() => fail("The connection was interrupted"), patience);
        };
        signal.addEventListener("abort", () => reject(signal.reason));
        if (signal.aborted) return reject(signal.reason);
        let opened = false;
        waiting();
        ws.binaryType = "arraybuffer";
        ws.onopen = () => {
          opened = true;
          ws.send(JSON.stringify(ask));
        };
        ws.onclose = () =>
          fail(
            opened
              ? "The connection was interrupted"
              : "Couldn’t connect. Check that the session is still there and Vilicus is up to date on the gateway",
          );
        ws.onmessage = async ({ data }) => {
          waiting();
          try {
            const message = typeof data === "string" ? JSON.parse(data) : data;
            if (message.type === "failed") throw Error(message.reason);
            await receive(message, ws, resolve);
          } catch (e) {
            reject(e);
          }
        };
      });
    } finally {
      clearTimeout(timer);
      ws.onopen = ws.onclose = ws.onmessage = null;
      ws.close();
    }
  }

  // Resolves to the file's full path on the session's computer.
  function upload(connect, file, signal, progress) {
    let sent = 0,
      stored = 0,
      sending = false;
    const ask = { type: "upload", name: file.name, size: file.size };
    return exchange(connect, signal, ask, async (message, ws, finish) => {
      if (message.type === "stored") return finish(message.path);
      if (message.type !== "ready") throw Error("Unexpected answer from the gateway");
      stored = message.offset;
      progress(file.name, stored, file.size);
      if (sending) return;
      sending = true;
      while (sent < file.size && sent - stored < ahead) {
        const data = await file
          .slice(sent, sent + piece)
          .arrayBuffer()
          .catch(() => null);
        if (ws.readyState > 1) return; // Over meanwhile: cancelled or refused.
        if (!data?.byteLength) throw Error("Couldn’t read " + file.name);
        ws.send(data);
        sent += data.byteLength;
      }
      sending = false;
    });
  }

  // Resolves to the file's name and its bytes in parts.
  function download(connect, path, signal, progress) {
    const parts = [];
    let name,
      size,
      received = 0;
    const ask = { type: "download", path };
    return exchange(connect, signal, ask, (message, _ws, finish) => {
      if (message.type === "file") {
        ({ name, size } = message);
      } else if (message.type === "done") {
        if (received !== size) throw Error("The file is incomplete");
        return finish({ name, parts });
      } else if (message.byteLength) {
        parts.push(message);
        received += message.byteLength;
      } else throw Error("Unexpected answer from the gateway");
      progress(name, received, size);
    });
  }

  // The file path in a piece of terminal text, without what surrounds it: quotes, brackets,
  // punctuation, a compiler's :line:column. Null when there is none.
  function pathIn(text) {
    let path = text.trim();
    if (!path || /[\r\n]/.test(path)) return null;
    const quoted = path.match(/(["'`])(.+)\1/);
    if (quoted) path = quoted[2];
    else {
      const inside = path.match(/^[^\s()\\/]*\(([^()]+)\)\W*$/);
      if (inside) path = inside[1];
      path = path
        .replace(/^[\s"'`([{<│]+/, "")
        .replace(/[\s"'`,;.:!?\]}>│]+$/, "");
      if (!path.includes("(")) path = path.replace(/[).:,;!?]+$/, "");
      path = path.replace(/(:\d+){1,2}$/, "");
    }
    const named = /[\\/]/.test(path) || /\.[\p{L}\p{N}]+$/u.test(path);
    return named && !path.includes("://") && !/[\\/]$/.test(path) ? path : null;
  }

  // As the desktop window types it: in quotes if a shell of the path's computer or an agent could
  // take it for more than one word.
  function quoted(path) {
    const windows = /^(\\\\|[a-z]:)/i.test(path);
    const plain = windows
      ? /^[\p{L}\p{N}\\/:._\-+~]*$/u
      : /^[\p{L}\p{N}/:._\-+@%=]*$/u;
    if (plain.test(path)) return path;
    if (!windows) return "'" + path.replaceAll("'", "'\\''") + "'";
    // PowerShell takes typographic quotes for plain ones, and fills in $ between double ones.
    if (!/[$`“”„]/.test(path)) return '"' + path + '"';
    return "'" + path.replace(/['‘’‚‛]/g, "$&$&") + "'";
  }

  // Only types that a browser never runs as a page of this site.
  const types = {
    gif: "image/gif",
    heic: "image/heic",
    jpeg: "image/jpeg",
    jpg: "image/jpeg",
    mp4: "video/mp4",
    pdf: "application/pdf",
    png: "image/png",
    txt: "text/plain",
    webp: "image/webp",
    zip: "application/zip",
  };
  function typeOf(name) {
    const extension = name.split(".").pop().toLowerCase();
    return Object.hasOwn(types, extension)
      ? types[extension]
      : "application/octet-stream";
  }

  return { upload, download, pathIn, quoted, typeOf };
})();
