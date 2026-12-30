"use strict";
const el = (id) => document.getElementById(id);
// Local browser operations have no gateway request of their own. Never send event objects,
// form values, terminal text or the clipboard to the diagnostic endpoint.
function logged(action, handler) {
  return async (event) => {
    const start = performance.now();
    let ok = false;
    try {
      await handler(event);
      ok = true;
    } finally {
      const duration = Math.round((performance.now() - start) * 1000);
      void gatewayClient.reportAction(action, duration, ok).catch(() => {});
    }
  };
}
let machines = [],
  listSignature,
  socket,
  terminal,
  terminalFontReady,
  activeId,
  reconnectTimer;
let ready = false,
  running = false,
  paired = true;
const drafts = new Map();
let sentOnConnection = false;
function remember(key, text) {
  try {
    if (text) localStorage.setItem("vilicus." + key, text);
    else localStorage.removeItem("vilicus." + key);
  } catch {}
}
function recalled(key) {
  try {
    return localStorage.getItem("vilicus." + key);
  } catch {
    return null;
  }
}
function interrupted() {
  if (sentOnConnection && activeId) {
    remember("interrupted." + activeId, "1");
    el("interrupted").hidden = false;
  }
  sentOnConnection = false;
}
el("reviewed").onclick = logged("review", () => {
  remember("interrupted." + activeId, "");
  el("interrupted").hidden = true;
});
// A session's own name; "." stands for a session without one.
const ownName = (s) => {
  const name = (s.task || "").trim();
  return name === "." ? "" : name;
};
const sessionName = (s) => ownName(s) || s.title || s.command || "Shell";
// In the list, with its title behind it when another session of its project has its name.
const listName = (s, all) => {
  const project = (x) => (x.project || "").trim().toLowerCase();
  const name = ownName(s);
  const twin =
    name &&
    all.some(
      (x) => x !== s && ownName(x) === name && project(x) === project(s),
    );
  return twin && s.title ? name + " · " + s.title : sessionName(s);
};
const selected = () =>
  location.hash.startsWith("#session/") ? location.hash.slice(9) : null;

function pairScreen(show) {
  paired = !show;
  el("pair").hidden = !show;
  el("workspace").hidden = show;
  if (show) {
    closeCopy();
    setTools(false);
    document.body.classList.remove("viewing");
    stopTerminal();
  }
}

const pairingKey = "vilicus.pairingCode";
if ("serviceWorker" in navigator)
  navigator.serviceWorker.register("/sw.js").catch(() => {
    el("offlineHint").hidden = false;
  });
function takeLegacyCode() {
  try {
    const code = localStorage.getItem(pairingKey);
    localStorage.removeItem(pairingKey);
    return code;
  } catch {
    return null;
  }
}

async function login(code) {
  paired = false;
  el("pairForm").querySelector("button").disabled = true;
  try {
    const r = await gatewayClient.enroll(code.trim());
    if (!r.ok)
      throw Error(
        r.status === 401
          ? "Check the code on the pairing card. New gateways may take a few seconds to sync."
          : "Could not pair with this gateway.",
      );
    el("code").value = "";
    el("pairError").textContent = "";
    pairScreen(false);
    await refresh();
  } catch (e) {
    pairScreen(true);
    el("pairError").textContent = e.message;
  } finally {
    el("pairForm").querySelector("button").disabled = false;
  }
}
el("pairForm").onsubmit = (e) => {
  e.preventDefault();
  void login(el("code").value);
};

function node(tag, text, cls) {
  const n = document.createElement(tag);
  if (text) n.textContent = text;
  if (cls) n.className = cls;
  return n;
}

function list() {
  const byProject = el("groupBy").value === "project";
  const signature = JSON.stringify([machines, selected(), byProject]);
  if (signature === listSignature) return;
  listSignature = signature;
  const groups = document.createDocumentFragment();
  const projects = new Map();
  const all = machines.flatMap((machine) => machine.sessions);
  let total = 0;
  for (const machine of machines) {
    const group = node("section", "", "machine");
    const h = node("h2");
    h.append(
      node("i", "", "dot " + machine.status),
      document.createTextNode(machine.name),
      node("small", machine.status),
    );
    group.append(h);
    for (const s of machine.sessions) {
      total++;
      let destination = group;
      if (byProject) {
        const name = s.project?.trim() || "";
        const key = name.toLowerCase();
        if (!projects.has(key)) {
          const section = node("section", "", "machine");
          section.append(node("h2", name || "Other sessions"));
          projects.set(key, section);
        }
        destination = projects.get(key);
      }
      const b = node("button", "", "row");
      b.disabled = machine.status !== "online";
      b.setAttribute("aria-current", String(s.id === selected()));
      const state = activityLabel(s, machine);
      const details = node("span");
      const badge = node("span", state);
      badge.dataset.tone = activityTone(state);
      details.append(
        badge,
        document.createTextNode(
          " · " +
            (byProject ? machine.name : s.project || s.cwd || machine.name),
        ),
      );
      b.append(node("strong", listName(s, all)), details);
      b.onclick = logged("select_session", () => {
        location.hash = "session/" + s.id;
      });
      destination.append(b);
    }
    if (!machine.sessions.length)
      group.append(
        node(
          "p",
          machine.status === "online"
            ? "No sessions"
            : "Waiting for connection",
        ),
      );
    if (!byProject || !machine.sessions.length) groups.append(group);
  }
  const ordered = [...projects.keys()].sort(
    (a, b) => Number(!a) - Number(!b) || a.localeCompare(b),
  );
  groups.prepend(...ordered.map((key) => projects.get(key)));
  el("machines").replaceChildren(groups);
  el("count").textContent = total === 1 ? "1 session" : total + " sessions";
}
el("groupBy").onchange = logged("group_sessions", list);

function activityLabel(session, machine) {
  if (machine.status !== "online")
    return machine.status === "connecting" ? "Connecting" : "Offline";
  if (session.status.state === "exited") return "Exited";
  if (session.activity?.stuck) return "Stuck";
  switch (session.activity?.state) {
    case "starting":
      return "Starting";
    case "working":
      return "Working";
    case "waiting":
      return "Waiting for you";
    case "idle":
      return "Idle";
    case "ended":
      return "Ended";
    default:
      return "Running";
  }
}

function activityTone(label) {
  if (label === "Waiting for you" || label === "Stuck") return "attention";
  return label === "Working" ? "working" : "";
}

function setSessionState(label) {
  const tone = activityTone(label);
  el("state").textContent = label;
  el("state").dataset.tone = tone;
  el("toolsToggle").dataset.tone = tone;
  el("toolsToggle").title = label ? `Tools · ${label}` : "Tools";
}

let refreshing = false;
async function refresh() {
  if (!paired || refreshing) return;
  refreshing = true;
  try {
    if (copying()) return;
    const result = await gatewayClient.discover();
    machines = result.machines;
    if (result.changed) {
      interrupted();
      disconnectSocket();
      ready = false;
      updateControls();
      if (copying()) missedFrames = true;
    }
    el("gatewayName").textContent =
      "Gateway · " + new URL(gatewayClient.origin).host;
    if (copying()) return;
    el("listStatus").textContent = "";
    list();
    route();
  } catch (e) {
    if (e.status === 401 && e.origin === location.origin) {
      pairScreen(true);
      return;
    }
    const message = "Waiting for a gateway. Check your VPN.";
    el("listStatus").textContent = message;
    if (!copying() && !ready) setSessionState(message);
  } finally {
    refreshing = false;
  }
}

let connectionAttempt = 0,
  opening = false;
function disconnectSocket() {
  connectionAttempt++;
  opening = false;
  clearTimeout(reconnectTimer);
  reconnectTimer = null;
  if (socket) {
    socket.onclose = socket.onmessage = null;
    socket.close();
    socket = null;
  }
}

function stopTerminal() {
  disconnectSocket();
  resumePosition = null;
  if (terminal) {
    terminal.dispose();
    terminal = null;
  }
  ready = false;
  setSessionState("");
  updateControls();
}

function updateControls() {
  el("controls").disabled = el("keyControls").disabled = !(ready && running);
  el("selectText").disabled = el("downloadFile").disabled = !ready;
  el("attach").disabled = !ready;
}

function setTools(open) {
  el("tools").hidden = !open;
  el("toolsToggle").setAttribute("aria-expanded", String(open));
}
el("toolsToggle").onclick = logged("toggle_tools", () => setTools(el("tools").hidden));
document.addEventListener("pointerdown", (e) => {
  if (!el("tools").hidden && !e.target.closest("#tools, #toolsToggle"))
    setTools(false);
});
document.addEventListener("keydown", (e) => {
  if (e.key !== "Escape") return;
  if (copying()) closeCopy(true);
  else if (!el("tools").hidden) {
    setTools(false);
    el("toolsToggle").focus();
  }
});

function fitDraft() {
  const draft = el("draft");
  draft.style.height = "auto";
  if (draft.scrollHeight) draft.style.height = draft.scrollHeight + "px";
}
el("draft").oninput = () => {
  if (activeId) remember("draft." + activeId, el("draft").value);
  fitDraft();
};

// Keep xterm's rendered grid and scrollback in place throughout selection.
const viewport = el("viewport");
const copying = () => !el("copyBar").hidden;
let touchStart,
  anchor,
  ignoreMouseUntil = 0,
  missedFrames = false,
  resumePosition;

function openCopy() {
  if (!ready || !terminal || copying()) return;
  setTools(false);
  el("composer").inert = true;
  el("copyBar").hidden = false;
  anchor = null;
  missedFrames = false;
  el("copyStatus").textContent = "Tap start, then end";
  showSelection();
  el("doneCopy").focus({ preventScroll: true });
}

function showSelection() {
  const text = terminal.getSelection();
  el("copySelection").disabled = !text;
  el("downloadSelection").disabled = !fileTransfer.pathIn(text);
}

function closeCopy(resume = false) {
  touchStart = anchor = null;
  if (!copying()) return;
  el("copyBar").hidden = true;
  el("composer").inert = false;
  terminal?.clearSelection();
  if (!resume) return;
  el("toolsToggle").focus({ preventScroll: true });
  if (terminal && (missedFrames || !socket)) {
    const buffer = terminal.buffer.active;
    resumePosition = {
      row: buffer.viewportY < buffer.baseY ? buffer.viewportY : null,
      top: viewport.scrollTop,
      left: viewport.scrollLeft,
    };
    disconnectSocket();
    ready = false;
  }
  route();
}
el("selectText").onclick = logged("select_text", openCopy);
el("doneCopy").onclick = logged("close_selection", () => closeCopy(true));

function cellAt(event) {
  const rect = terminal?.element
    ?.querySelector(".xterm-screen")
    ?.getBoundingClientRect();
  const x = event.clientX,
    y = event.clientY;
  if (
    !rect ||
    x < rect.left ||
    x >= rect.right ||
    y < rect.top ||
    y >= rect.bottom
  )
    return null;
  const col = Math.floor(((x - rect.left) * terminal.cols) / rect.width);
  const row =
    terminal.buffer.active.viewportY +
    Math.floor(((y - rect.top) * terminal.rows) / rect.height);
  return row * terminal.cols + col;
}

function touchSelect(index, word) {
  const buffer = terminal.buffer.active,
    cols = terminal.cols;
  const line = (i) => buffer.getLine(Math.floor(i / cols));
  const cell = (i) => line(i)?.getCell(i % cols);
  let start = index;
  if (cell(start)?.getWidth() === 0 && start % cols > 0) start--;
  let end = start + (cell(start)?.getWidth() || 1);
  // A soft wrap belongs to the same word. Hard line breaks delimit words.
  const joinsPrevious = (i) => i % cols !== 0 || line(i)?.isWrapped;
  const inWord = (i) => {
    const c = cell(i);
    return c && (c.getWidth() === 0 || /\S/u.test(c.getChars()));
  };
  if (word && inWord(start)) {
    while (start > 0 && joinsPrevious(start) && inWord(start - 1)) start--;
    while (end < buffer.length * cols && joinsPrevious(end) && inWord(end))
      end++;
  }
  if (anchor && !word) {
    start = Math.min(start, anchor.start);
    end = Math.max(end, anchor.end);
    anchor = null;
  } else {
    anchor = { start, end };
  }
  terminal.select(start % cols, Math.floor(start / cols), end - start);
  el("copyStatus").textContent = anchor ? "Tap end to extend" : "Text selected";
  showSelection();
}

viewport.addEventListener(
  "pointerdown",
  (event) => {
    touchStart = null;
    if (event.pointerType !== "touch" || !event.isPrimary) return;
    const cell = cellAt(event);
    if (cell !== null)
      touchStart = {
        cell,
        x: event.clientX,
        y: event.clientY,
        at: event.timeStamp,
      };
  },
  true,
);
viewport.addEventListener(
  "pointermove",
  (event) => {
    if (
      touchStart &&
      Math.hypot(event.clientX - touchStart.x, event.clientY - touchStart.y) > 8
    )
      touchStart = null;
  },
  true,
);
for (const name of ["pointercancel", "scroll"])
  viewport.addEventListener(
    name,
    () => {
      touchStart = null;
    },
    true,
  );
viewport.addEventListener(
  "pointerup",
  (event) => {
    const start = touchStart;
    touchStart = null;
    if (!start || !terminal || event.pointerType !== "touch") return;
    const held = event.timeStamp - start.at >= 450;
    if (!copying() && (!ready || !held)) return;
    if (!copying()) openCopy();
    ignoreMouseUntil = performance.now() + 800;
    touchSelect(start.cell, held);
  },
  true,
);
// A compatibility mousedown after touchend would start xterm's mouse selection over again.
viewport.addEventListener(
  "mousedown",
  (event) => {
    if (
      copying() &&
      (event.sourceCapabilities?.firesTouchEvents ||
        performance.now() < ignoreMouseUntil)
    ) {
      event.preventDefault();
      event.stopPropagation();
    }
  },
  true,
);

el("copySelection").addEventListener("pointerdown", (e) => e.preventDefault());
el("copySelection").onclick = logged("copy_selection", async () => {
  const text = terminal?.getSelection();
  if (!text) return;
  try {
    await navigator.clipboard.writeText(text);
    el("copyStatus").textContent = "Copied";
  } catch {
    window.prompt("Copy the selected terminal text", text);
  }
});

// Files to upload and paths to download, one at a time. They outlive the shown session: an
// uploaded file's path goes into the draft of the session it was attached to.
const files = {
  queue: [], // { session, file } or { session, path }
  running: null, // Its AbortController, while the first one is transferred.
  progress: null,
  error: "",
  received: [], // Files that wait for a tap on Save.
};
const apple =
  /iPhone|iPad|iPod/.test(navigator.userAgent) ||
  (navigator.platform === "MacIntel" && navigator.maxTouchPoints > 1);

function showFiles() {
  const [job] = files.queue;
  const [got] = files.received;
  const running = Boolean(files.running);
  el("transfer").hidden = !running && !files.error && !got;
  el("transferProgress").hidden = !running;
  el("saveFile").hidden = running || Boolean(files.error) || !got;
  el("retryTransfer").hidden = running || !files.error || !job;
  el("changePath").hidden = running || !files.error || !job?.path;
  el("endTransfer").textContent = running ? "Cancel" : "Dismiss";
  if (running) {
    const { name, done, size } = files.progress;
    const more = files.queue.length - 1;
    const bar = el("transferProgress");
    if (size) bar.value = done / size;
    else bar.removeAttribute("value");
    el("transferText").textContent =
      (job.file ? "Uploading " : "Downloading ") +
      name +
      (size ? ` · ${Math.floor((done / size) * 100)}%` : "") +
      (more ? ` · ${more} more` : "");
  } else {
    el("transferText").textContent =
      files.error || (got ? got.name + " is ready" : "");
  }
}

async function runFiles() {
  if (files.running) return;
  files.error = "";
  while (files.queue.length && !files.error) {
    const job = files.queue[0];
    const { signal } = (files.running = new AbortController());
    const connect = () => gatewayClient.connectFiles(job.session);
    const progress = (name, done, size) => {
      files.progress = { name, done, size };
      showFiles();
    };
    progress(job.file?.name ?? job.path, 0, 0);
    try {
      if (job.file)
        addToDraft(
          job.session,
          await fileTransfer.upload(connect, job.file, signal, progress),
        );
      else
        receivedFile(
          await fileTransfer.download(connect, job.path, signal, progress),
        );
      files.queue.shift();
    } catch (e) {
      if (signal.aborted) files.queue = [];
      else files.error = e.message;
    } finally {
      files.running = null;
    }
  }
  showFiles();
}

function transferFiles(jobs) {
  // A path that wasn't found shouldn't hold up what comes after it. Files are tried again.
  if (files.error && files.queue[0]?.path) files.queue.shift();
  files.queue.push(...jobs);
  void runFiles();
}

function attachFiles(list) {
  const session = activeId;
  if (session && list.length)
    transferFiles(list.map((file) => ({ session, file })));
}

function addToDraft(id, path) {
  const shown = id === activeId;
  const draft = shown
    ? el("draft").value
    : drafts.get(id) || recalled("draft." + id) || "";
  const text =
    draft + (/\S$/.test(draft) ? " " : "") + fileTransfer.quoted(path) + " ";
  remember("draft." + id, text);
  if (!shown) return drafts.set(id, text);
  el("draft").value = text;
  fitDraft();
  el("draft").scrollTop = el("draft").scrollHeight;
}

function receivedFile({ name, parts }) {
  const file = new File(parts, name, { type: fileTransfer.typeOf(name) });
  // iOS saves a file only from its share sheet, which needs a tap.
  if (apple && navigator.canShare?.({ files: [file] })) files.received.push(file);
  else saveAs(file);
}

function saveAs(file) {
  const link = node("a");
  link.href = URL.createObjectURL(file);
  link.download = file.name;
  link.click();
  setTimeout(() => URL.revokeObjectURL(link.href), 60000);
}

el("attach").onclick = logged("attach_files", () => el("files").click());
el("files").onchange = () => {
  attachFiles([...el("files").files]);
  el("files").value = "";
};
el("saveFile").onclick = logged("save_file", async () => {
  const [file] = files.received;
  try {
    await navigator.share({ files: [file] });
  } catch (e) {
    if (e.name === "AbortError") return; // Closed without a choice.
    saveAs(file);
  }
  files.received.shift();
  showFiles();
});
el("retryTransfer").onclick = () => void runFiles();
el("endTransfer").onclick = () => {
  if (files.running) return files.running.abort();
  if (files.error) {
    files.error = "";
    files.queue = [];
  } else files.received.shift();
  showFiles();
};

let pathSession;
function openPath(session, path = "") {
  pathSession = session;
  setTools(false);
  el("pathForm").hidden = false;
  el("filePath").value = path;
  el("filePath").focus();
}
el("downloadFile").onclick = () => openPath(activeId);
el("changePath").onclick = () => {
  const { session, path } = files.queue.shift();
  files.error = "";
  void runFiles();
  openPath(session, path);
};
el("closePath").onclick = () => {
  el("pathForm").hidden = true;
};
el("pathForm").onsubmit = logged("download_file", (e) => {
  e.preventDefault();
  const path = el("filePath").value.trim().replace(/^(["'])(.+)\1$/, "$2");
  if (!path) return;
  el("pathForm").hidden = true;
  transferFiles([{ session: pathSession, path }]);
});
el("downloadSelection").addEventListener("pointerdown", (e) =>
  e.preventDefault(),
);
el("downloadSelection").onclick = logged("download_file", () => {
  const path = fileTransfer.pathIn(terminal?.getSelection() || "");
  if (!path) return;
  closeCopy(true);
  transferFiles([{ session: activeId, path }]);
});

const holdsFiles = (e) => e.dataTransfer?.types.includes("Files");
window.addEventListener("dragover", (e) => {
  if (!holdsFiles(e)) return;
  e.preventDefault();
  e.dataTransfer.dropEffect = activeId ? "copy" : "none";
  el("viewer").classList.toggle("dropping", Boolean(activeId));
});
window.addEventListener("dragleave", (e) => {
  if (!e.relatedTarget) el("viewer").classList.remove("dropping");
});
window.addEventListener("drop", (e) => {
  if (!holdsFiles(e)) return;
  // Elsewhere the browser would leave this page to open the file.
  e.preventDefault();
  el("viewer").classList.remove("dropping");
  const folder = [...e.dataTransfer.items].some(
    (item) => item.webkitGetAsEntry?.()?.isDirectory,
  );
  if (!folder) return attachFiles([...e.dataTransfer.files]);
  if (files.running || files.queue.length) return;
  files.error = "Folders can’t be uploaded. Drop files";
  showFiles();
});
document.addEventListener("paste", (e) => {
  const list = [...(e.clipboardData?.files || [])];
  // Office programs add a picture of the text they copy.
  if (!activeId || !list.length || e.clipboardData.getData("text/plain")) return;
  e.preventDefault();
  attachFiles(list);
});

function route() {
  if (!paired) return;
  const id = selected();
  const changed = id !== activeId;
  if (!changed && copying()) return;
  if (changed) {
    if (activeId) drafts.set(activeId, el("draft").value);
    closeCopy();
    setTools(false);
    el("pathForm").hidden = true;
    stopTerminal();
    activeId = id;
    sentOnConnection = false;
    remember("lastSession", id);
    el("draft").value = drafts.get(id) || recalled("draft." + id) || "";
    el("interrupted").hidden = !id || !recalled("interrupted." + id);
  }
  document.body.classList.toggle("viewing", Boolean(id));
  el("active").hidden = !id;
  el("empty").hidden = Boolean(id);
  if (!id) return;
  if (changed) fitDraft();
  const machine = machines.find((m) => m.sessions.some((s) => s.id === id));
  const s = machine?.sessions.find((s) => s.id === id);
  el("where").textContent = [machine?.name, s?.project]
    .filter(Boolean)
    .join(" · ");
  el("title").textContent = s ? sessionName(s) : "Session";
  running = s?.status.state === "running";
  if (machine?.status !== "online") {
    stopTerminal();
    setSessionState(s ? "Machine offline" : "Session unavailable");
  } else {
    updateControls();
    if (ready) setSessionState(activityLabel(s, machine));
    if (!socket && !opening && !reconnectTimer) void openTerminal(id);
  }
}

async function openTerminal(id) {
  const attempt = ++connectionAttempt;
  opening = true;
  setSessionState("Connecting…");
  let ws;
  try {
    ws = await gatewayClient.connect(id);
    if (attempt !== connectionAttempt) {
      ws.close();
      return;
    }
  } catch {
    if (attempt === connectionAttempt) setSessionState("Reconnecting…");
    return;
  } finally {
    if (attempt === connectionAttempt) opening = false;
  }
  socket = ws;
  // Wait before opening xterm so its first cell measurement uses the bundled font.
  terminalFontReady ??= document.fonts
    .load('14px "Vilicus Terminal"')
    .catch(() => {});
  let rendered = terminalFontReady;
  ws.onmessage = ({ data }) => {
    // xterm writes asynchronously. A resize must follow all previously received bytes.
    rendered = rendered.then(() => renderFrame(data)).catch(() => ws.close());
  };
  function renderFrame(data) {
    if (socket !== ws) return;
    if (copying()) {
      missedFrames = true;
      return;
    }
    const msg = JSON.parse(data);
    if (msg.id !== id) return;
    if (msg.type === "snapshot") {
      terminal?.dispose();
      terminal = new Terminal({
        cols: msg.cols,
        rows: msg.rows,
        scrollback: 5000,
        disableStdin: true,
        fontFamily: '"Vilicus Terminal", monospace',
        fontSize: 14,
        theme: {
          background: "#101015",
          foreground: "#dedee8",
          selectionBackground: "#6753af",
          selectionInactiveBackground: "#6753af",
        },
      });
      terminal.open(el("terminal"));
      terminal.onSelectionChange(() => {
        if (copying()) showSelection();
      });
      ready = false;
      updateControls();
    }
    if (!terminal) return;
    if (msg.type === "resized") terminal.resize(msg.cols, msg.rows);
    if (msg.type === "snapshot" || msg.type === "output") {
      const raw = atob(msg.data);
      return new Promise((resolve) =>
        terminal.write(
          Uint8Array.from(raw, (c) => c.charCodeAt(0)),
          () => {
            if (socket === ws && msg.type === "snapshot" && !copying()) {
              const viewport = el("viewport");
              const height =
                el("terminal").getBoundingClientRect().height / terminal.rows;
              if (resumePosition?.row != null)
                terminal.scrollToLine(resumePosition.row);
              if (resumePosition) viewport.scrollLeft = resumePosition.left;
              viewport.scrollTop =
                resumePosition?.top ??
                Math.max(
                  0,
                  (terminal.buffer.active.cursorY + 2) * height -
                    viewport.clientHeight,
                );
              resumePosition = null;
              ready = true;
              route();
            }
            resolve();
          },
        ),
      );
    }
  }
  ws.onclose = () => {
    if (socket !== ws) return;
    interrupted();
    socket = null;
    ready = false;
    updateControls();
    setSessionState("Reconnecting…");
    reconnectTimer = setTimeout(() => {
      reconnectTimer = null;
      void refresh();
    }, 1200);
  };
}

function send(payload) {
  if (copying() || !ready || !running || socket?.readyState !== WebSocket.OPEN)
    return false;
  const json = JSON.stringify(payload);
  if (new TextEncoder().encode(json).length > 64000) {
    setSessionState("Input too long. Send in parts.");
    setTools(true);
    return false;
  }
  socket.send(json);
  sentOnConnection = true;
  return true;
}
function sendDraft(enter) {
  const text = el("draft").value;
  if ((text || enter) && send({ type: "text", text, enter })) {
    el("draft").value = "";
    remember("draft." + activeId, "");
    drafts.delete(activeId);
    fitDraft();
  }
}
el("composer").onsubmit = (e) => {
  e.preventDefault();
  sendDraft(true);
};
el("typeOnly").onclick = () => {
  sendDraft(false);
  setTools(false);
};
el("draft").onkeydown = (e) => {
  if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) {
    e.preventDefault();
    sendDraft(true);
  }
};
for (const key of [
  "Esc",
  "Tab",
  "Enter",
  "Up",
  "Down",
  "Left",
  "Right",
  "Backspace",
  "Ctrl+C",
]) {
  const b = node("button", key);
  b.type = "button";
  b.onclick = () => send({ type: "key", key });
  el("keys").append(b);
}
el("back").onclick = logged("back", () => {
  location.hash = "";
});
window.addEventListener("hashchange", () => {
  list();
  route();
});
document.addEventListener("visibilitychange", () => {
  if (!document.hidden && paired && !copying()) {
    stopTerminal();
    void refresh();
  }
});
setInterval(() => {
  if (!document.hidden) void refresh();
}, 2500);
async function start() {
  const legacyCode = takeLegacyCode();
  const invite = new URLSearchParams(location.hash.slice(1)).get("pair");
  if (invite) {
    history.replaceState(null, "", "/");
    return login(invite);
  }
  const last = recalled("lastSession");
  if (!location.hash && last && /^[a-f0-9-]{36}$/i.test(last))
    history.replaceState(null, "", "/#session/" + last);
  if (legacyCode) await gatewayClient.enroll(legacyCode).catch(() => {});
  return refresh();
}
void start();
