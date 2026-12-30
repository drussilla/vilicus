"use strict";

// Keep the app at its installed origin. Only the API and terminal socket move.
const gatewayClient = (() => {
  const home = location.origin;
  // A signed request includes the challenge, signature and response.
  const requestTimeout = 12000;
  const backupDelay = 2000;
  const storage = "vilicus.gateways.v1";
  const maxAge = 24 * 60 * 60 * 1000;
  const verified = new Map();
  function recent(origin) {
    const age = Date.now() - verified.get(origin);
    return age >= 0 && age < maxAge;
  }
  let candidates = [home],
    active = home,
    identity;
  function origins(values) {
    return [
      ...new Set(
        values.filter((s) => {
          try {
            return new URL(s).protocol === "https:" && new URL(s).origin === s;
          } catch {
            return false;
          }
        }),
      ),
    ];
  }
  try {
    const saved = JSON.parse(localStorage.getItem(storage));
    if (saved) {
      for (const [origin, time] of Object.entries(saved.verified || {})) {
        if (Number.isFinite(time)) verified.set(origin, time);
      }
      // Older versions saved only origins. Use those for the initial
      // connection, but never treat discovery as proof of readiness.
      const savedOrigins = saved.verified
        ? saved.origins.filter(recent)
        : saved.origins;
      candidates = origins([home, ...savedOrigins]);
      if (candidates.includes(saved.active)) active = saved.active;
    }
  } catch {}

  function save() {
    try {
      localStorage.setItem(
        storage,
        JSON.stringify({
          origins: candidates.filter(recent),
          active,
          verified: Object.fromEntries(verified),
        }),
      );
    } catch {}
  }

  function bytes64(buffer) {
    return btoa(String.fromCharCode(...new Uint8Array(buffer)))
      .replaceAll("+", "-")
      .replaceAll("/", "_")
      .replaceAll("=", "");
  }
  function openDatabase() {
    return new Promise((resolve, reject) => {
      const request = indexedDB.open("vilicus-phone", 1);
      request.onupgradeneeded = () => request.result.createObjectStore("keys");
      request.onsuccess = () => resolve(request.result);
      request.onerror = () => reject(request.error);
    });
  }
  async function phone(create = false) {
    if (identity) return identity;
    const db = await openDatabase();
    try {
      const read = () =>
        new Promise((resolve, reject) => {
          const r = db.transaction("keys").objectStore("keys").get("device");
          r.onsuccess = () => resolve(r.result);
          r.onerror = () => reject(r.error);
        });
      identity = await read();
      if (!identity && create) {
        const keys = await crypto.subtle.generateKey(
          { name: "ECDSA", namedCurve: "P-256" },
          false,
          ["sign", "verify"],
        );
        const device = {
          secret: keys.privateKey,
          publicKey: bytes64(
            await crypto.subtle.exportKey("raw", keys.publicKey),
          ),
        };
        await new Promise((resolve, reject) => {
          const tx = db.transaction("keys", "readwrite");
          tx.objectStore("keys").add(device, "device");
          tx.oncomplete = resolve;
          tx.onabort = () =>
            tx.error?.name === "ConstraintError" ? resolve() : reject(tx.error);
        });
        identity = await read();
      }
      return identity;
    } finally {
      db.close();
    }
  }
  async function enroll(code) {
    // Older browsers can still use their same-origin session cookie.
    const device = await phone(true).catch(() => null);
    const r = await fetch(device ? "/api/enroll" : "/api/login", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ code, key: device?.publicKey }),
      signal: AbortSignal.timeout(requestTimeout),
    });
    if (!device || !r.ok) return r;
    const db = await openDatabase();
    try {
      await new Promise((resolve, reject) => {
        const tx = db.transaction("keys", "readwrite");
        tx.objectStore("keys").put({ ...device, enrolled: true }, "device");
        tx.oncomplete = resolve;
        tx.onabort = () => reject(tx.error);
      });
      identity = { ...device, enrolled: true };
    } finally {
      db.close();
    }
    active = home;
    return r;
  }
  async function proof(origin, path, signal) {
    const device = await phone();
    if (!device) return null;
    const r = await fetch(origin + "/api/challenge", {
      credentials: "omit",
      redirect: "error",
      signal,
    });
    if (!r.ok) throw Error("Gateway unavailable");
    const nonce = await r.json();
    const message = ["vilicus-web-v1", home, origin, path, nonce].join("\n");
    const signature = await crypto.subtle.sign(
      { name: "ECDSA", hash: "SHA-256" },
      device.secret,
      new TextEncoder().encode(message),
    );
    return [device.publicKey, nonce, bytes64(signature)].join(".");
  }
  async function request(
    origin,
    path,
    body,
    signal = AbortSignal.timeout(requestTimeout),
  ) {
    const stored = await phone().catch(() => null);
    const device = stored?.enrolled && stored;
    if (!device && origin !== home) throw Error("Pair first");
    const authorization = device && (await proof(origin, path, signal));
    const r = await fetch(origin + path, {
      method: body === undefined ? "GET" : "POST",
      body,
      credentials: authorization ? "omit" : "same-origin",
      headers: authorization
        ? { Authorization: "Vilicus " + authorization }
        : {},
      redirect: "error",
      signal,
    });
    if (!r.ok)
      throw Object.assign(Error("Gateway unavailable"), {
        status: r.status,
        origin,
      });
    return r;
  }
  async function fetchFleet(origin, signal) {
    const response = await request(origin, "/api/fleet", undefined, signal);
    return { origin, data: await response.json() };
  }
  const checks = new Map();
  function checkStandbys() {
    if (!identity?.enrolled) return;
    for (const origin of candidates) {
      if (origin === active || (checks.get(origin)?.next || 0) > Date.now())
        continue;
      const check = { status: "Checking", next: Infinity };
      checks.set(origin, check);
      request(origin, "/api/ready")
        .then(() => {
          if (checks.get(origin) !== check) return;
          check.status = "Ready for failover";
          check.next = Date.now() + 60000;
          verified.set(origin, Date.now());
          save();
        })
        .catch((e) => {
          if (checks.get(origin) !== check) return;
          if (e.status === 401 || e.status === 403) {
            verified.delete(origin);
            candidates = candidates.filter((s) => s === home || s !== origin);
            save();
          }
          check.status =
            e.status === 401
              ? "Pairing is syncing"
              : "Check connection or certificate";
          check.next = Date.now() + 5000;
        })
        .finally(showGateways);
    }
  }
  let gatewaySignature;
  async function showGateways() {
    const key = identity?.publicKey || "";
    const signature = JSON.stringify([
      active,
      candidates.map((o) => [o, checks.get(o)?.status]),
      key,
    ]);
    if (signature === gatewaySignature) return;
    gatewaySignature = signature;
    const list = document.getElementById("gatewayList");
    list.replaceChildren(
      ...candidates.map((origin) => {
        const li = document.createElement("li"),
          link = document.createElement("a");
        link.href = origin;
        link.target = "_blank";
        link.rel = "noopener noreferrer";
        link.textContent = new URL(origin).host;
        li.append(link);
        li.append(
          " · " +
            (origin === active
              ? "Connected"
              : checks.get(origin)?.status || "Discovered"),
        );
        return li;
      }),
    );
    document.getElementById("gateways").hidden = false;
    if (key) {
      const hash = await crypto.subtle.digest(
        "SHA-256",
        new TextEncoder().encode(key),
      );
      document.getElementById("phoneId").textContent =
        "Phone ID · " + bytes64(hash).slice(0, 16);
    }
  }
  // Race only read-only session lists. A failed primary starts the backups
  // immediately, a slow one keeps its chance to finish. Cancel losing reads.
  async function findGateway() {
    const others = candidates.filter(
      (s) => s !== active && (s === home || !verified.has(s) || recent(s)),
    );
    if (!others.length) return fetchFleet(active);
    const controller = new AbortController();
    const deadline = setTimeout(() => controller.abort(), requestTimeout);
    let timer;
    try {
      const first = fetchFleet(active, controller.signal);
      const startBackups = new Promise((resolve) => {
        timer = setTimeout(resolve, backupDelay);
        first.catch(resolve);
      });
      return await Promise.any([
        first,
        ...others.map(async (origin) => {
          await startBackups;
          return fetchFleet(origin, controller.signal);
        }),
      ]);
    } catch (error) {
      const denied = error.errors.find(
        (e) => e.origin === home && e.status === 401,
      );
      throw denied || error.errors[0];
    } finally {
      clearTimeout(timer);
      clearTimeout(deadline);
      controller.abort();
    }
  }
  async function discover() {
    const found = await findGateway();
    const changed = active !== found.origin;
    active = found.origin;
    verified.set(active, Date.now());
    // Missing from the online list can mean asleep. A new gateway also
    // tells us which offline addresses still belong to enabled members.
    const offline = found.data.offlineGateways;
    const backups = candidates.filter(
      (s) => recent(s) && (offline == null || offline.includes(s)),
    );
    candidates = origins([home, active, ...found.data.gateways, ...backups]);
    for (const origin of verified.keys()) {
      if (!candidates.includes(origin) || !recent(origin)) verified.delete(origin);
    }
    for (const origin of checks.keys()) {
      if (!candidates.includes(origin) || origin === active) checks.delete(origin);
    }
    checkStandbys();
    await showGateways();
    save();
    return { machines: found.data.machines, changed };
  }
  async function connect(id, resource = "") {
    const origin = active,
      path = "/api/session/" + encodeURIComponent(id) + resource;
    const auth = await phone().catch(() => null);
    const token =
      auth?.enrolled &&
      (await proof(origin, path, AbortSignal.timeout(requestTimeout)));
    if (origin !== active) throw Error("Gateway changed");
    return new WebSocket(
      origin.replace(/^https:/, "wss:") + path,
      token ? ["vilicus.v1", "proof." + token] : [],
    );
  }
  return {
    enroll,
    reportAction: (action, duration_us, ok) =>
      request(
        active,
        "/api/actions",
        JSON.stringify({ action, duration_us, ok }),
        AbortSignal.timeout(3500),
      ),
    discover,
    connect: (id) => connect(id),
    connectFiles: (id) => connect(id, "/files"),
    get origin() {
      return active;
    },
  };
})();
