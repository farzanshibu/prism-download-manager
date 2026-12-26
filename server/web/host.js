// The desktop for the interface's windows: the main window fills the page, each dialog is a frame
// over it. Every frame loads the app's own interface with bridge.js in front, which calls
// `prismHost` below. When a window opens is as in the app (app/src-tauri/src/main.rs).

(() => {
  "use strict";
  // Sizes as in app/src-tauri/src/windows.rs.
  const SIZES = {
    capture: [600, 440], batch: [820, 600], video: [680, 640], complete: [500, 300], details: [760, 600],
    progress: [700, 420], torrent: [680, 600], torrentfiles: [680, 560], model: [760, 680], tools: [640, 600],
    addurl: [600, 300],
  };
  const MAX_WINDOWS = 4;

  const frames = new Set();
  let top = 1;
  let general = {};
  let downloads = "/";
  /** Downloads whose progress window was opened for their current run. */
  const followed = new Set();

  const element = (tag, props = {}, ...children) => {
    const el = Object.assign(document.createElement(tag), props);
    el.append(...children);
    return el;
  };
  const count = (kind) => [...frames].filter((f) => f.dataset.kind === kind).length;
  const hex = (text) => Array.from(new TextEncoder().encode(text), (b) => b.toString(16).padStart(2, "0")).join("");

  async function api(path, options = {}) {
    const res = await fetch(path, { ...options, headers: { "X-Prism": "1", ...options.headers } });
    if (res.status === 401) location.reload();
    if (!res.ok) throw await res.json().catch(() => "The server doesn't answer");
    return res;
  }

  // ----- windows

  function place(f, x, y, w, h) {
    f.style.width = `${Math.min(w, innerWidth)}px`;
    f.style.height = `${Math.min(h, innerHeight)}px`;
    f.style.left = `${Math.max(0, Math.min(x, innerWidth - 80))}px`;
    f.style.top = `${Math.max(0, Math.min(y, innerHeight - 40))}px`;
  }

  /** Title bars move their window. */
  function movable(f) {
    f.contentWindow.addEventListener("pointerdown", (e) => {
      f.style.zIndex = ++top;
      if (f.dataset.kind === "main" || !e.target.closest?.("[data-tauri-drag-region]") || e.target.closest("button")) return;
      const from = [e.screenX, e.screenY, f.offsetLeft, f.offsetTop];
      const move = (m) => place(f, from[2] + m.screenX - from[0], from[3] + m.screenY - from[1], f.offsetWidth, f.offsetHeight);
      f.contentWindow.addEventListener("pointermove", move);
      f.contentWindow.addEventListener("pointerup", () => f.contentWindow.removeEventListener("pointermove", move), { once: true });
    }, true);
  }

  function open(hash) {
    const kind = hash.split("/")[0] || "main";
    const same = [...frames].find((f) => f.dataset.hash === hash);
    if (same) {
      same.style.zIndex = ++top;
      same.contentWindow?.focus();
      return;
    }
    const f = element("iframe", { src: `/app#/${hash}`, title: `Prism ${kind}`, allow: "clipboard-read; clipboard-write" });
    Object.assign(f.dataset, { kind, hash });
    if (kind !== "main") {
      const [w, h] = SIZES[kind] ?? [720, 560];
      const step = (frames.size % 5) * 26;
      place(f, (innerWidth - w) / 2 + step, Math.max(12, (innerHeight - h) / 2 - 20) + step, w, h);
      f.style.zIndex = ++top;
    }
    f.addEventListener("load", () => {
      movable(f);
      f.contentWindow.focus();
    });
    frames.add(f);
    document.body.append(f);
  }

  function close(f) {
    if (f.dataset.kind === "main") return;
    frames.delete(f);
    f.remove();
  }

  function toast(title, body = "") {
    let list = document.querySelector(".toasts");
    if (!list) document.body.append((list = element("div", { className: "toasts", role: "status" })));
    const note = element("div", {}, element("strong", { textContent: title }), body);
    list.append(note);
    setTimeout(() => note.remove(), 7000);
  }

  // ----- the core's events

  function follow(item) {
    const active = ["connecting", "downloading", "retrying", "processing"].includes(item.status);
    if (active) {
      if (!general.showProgressWindow || general.progressWindowInBackgroundOnly || followed.has(item.id)) return;
      if (item.queueId === "huggingface" || count("progress") >= MAX_WINDOWS) return;
      followed.add(item.id);
      open(`progress/${item.id}`);
    } else if (followed.delete(item.id) && item.status === "completed") {
      const f = [...frames].find((w) => w.dataset.hash === `progress/${item.id}`);
      if (f) close(f);
    }
  }

  /** What the app does about an event besides telling its windows. Only in a tab that is looked
   * at: with several open, a dialog shows in one. */
  function react({ type, payload }) {
    if (type === "settingsChanged") general = payload.general;
    if (document.visibilityState !== "visible") return;
    switch (type) {
      case "itemsAdded": return payload.forEach(follow);
      case "itemUpdated": return follow(payload);
      case "captureRequested": return open(`capture/${payload.id}`);
      case "batchRequested": return open(`batch/${payload.id}`);
      case "videoRequested": return open(`video/${payload.id}`);
      case "openTorrent": return open(`torrent/${hex(payload.source)}`);
      case "openModel": return open(payload.source ? `model/${hex(payload.source)}` : "model");
      case "completed": {
        const quiet = !general.showCompletionDialog || general.completionWindowInBackgroundOnly
          || (general.noCompletionWindowForQueues && payload.queueId) || count("complete") >= MAX_WINDOWS;
        return quiet ? toast("Download complete", payload.fileName) : open(`complete/${payload.id}`);
      }
      case "failed": return toast("Download failed", `${payload.fileName}\n${payload.error ?? ""}`);
      case "notify": return toast(payload.title, payload.body);
      case "queueFinished": return toast("Queue finished", payload.name);
    }
  }

  function listen() {
    let missed = false;
    const events = new EventSource("/api/events");
    events.onopen = async () => {
      if (!missed) return;
      missed = false;
      // What happened meanwhile is unknown: the main window starts over with the current list.
      await start().catch(() => {});
      for (const f of frames) if (f.dataset.kind === "main") f.contentWindow.location.reload();
    };
    events.onmessage = (e) => {
      for (const f of frames) f.contentWindow?.prismEvent?.("core", e.data);
      react(JSON.parse(e.data));
    };
    events.onerror = async () => {
      missed = true;
      if (events.readyState !== EventSource.CLOSED) return;
      // The browser gave up: signed out (the page asks for the password), or a proxy's error.
      await api("/api/server").catch(() => {});
      setTimeout(() => location.reload(), 5000);
    };
  }

  // ----- files

  /** The app's file dialogs, for the server's folders. Returns a path or null. */
  function pick({ folder, start, extensions }) {
    return new Promise((resolve) => {
      let here = null;
      let chosen = null;
      const where = element("div", { className: "where" });
      const list = element("div", { className: "list" });
      const error = element("p", { className: "error" });
      error.setAttribute("role", "alert");
      const input = element("input", { type: "file", hidden: true });
      const upload = element("button", { textContent: "Upload from this computer…", hidden: folder, onclick: () => input.click() });
      const create = element("button", { textContent: "New folder…" });
      const cancel = element("button", { textContent: "Cancel" });
      const ok = element("button", { className: "primary", textContent: "Choose" });
      const dialog = element("dialog", {}, element("div", { className: "box" },
        element("h2", { textContent: folder ? "Choose a folder on the server" : "Choose a file on the server" }),
        where, list, error,
        element("div", { className: "actions" }, create, upload, input, element("span", { className: "gap" }), cancel, ok)));

      const done = (path) => {
        dialog.close();
        dialog.remove();
        resolve(path);
      };
      const attempt = (work) => async () => {
        error.textContent = "";
        try {
          await work();
        } catch (e) {
          error.textContent = String(e);
        }
      };
      const wanted = (name) => {
        const any = !extensions?.length || extensions.includes("*");
        return any || extensions.some((x) => name.toLowerCase().endsWith(`.${x.toLowerCase()}`));
      };
      const at = (name) => `${here.path.replace(/\/$/, "")}/${name}`;

      async function show(path) {
        here = await (await api(`/api/fs?path=${encodeURIComponent(path)}`)).json();
        chosen = folder ? here.path : null;
        ok.disabled = !folder;
        where.textContent = here.path;
        const row = (name, target) => element("button", { className: "folder", textContent: name, onclick: attempt(() => show(target)) });
        list.replaceChildren(...(here.parent ? [row("..", here.parent)] : []), ...here.folders.map((n) => row(n, at(n))));
        if (folder) return;
        list.append(...here.files.filter(wanted).map((name) => {
          const b = element("button", { textContent: name, ondblclick: () => done(at(name)) });
          b.onclick = () => {
            for (const other of list.children) other.removeAttribute("aria-pressed");
            b.setAttribute("aria-pressed", "true");
            chosen = at(name);
            ok.disabled = false;
          };
          return b;
        }));
      }

      create.onclick = attempt(async () => {
        const name = prompt("Name of the new folder")?.trim();
        if (!name) return;
        const res = await api("/api/fs/folder", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ path: here.path, name }),
        });
        await show(await res.json());
      });
      input.onchange = attempt(async () => {
        const file = input.files[0];
        input.value = "";
        if (!file) return;
        upload.disabled = true;
        try {
          const to = `path=${encodeURIComponent(here.path)}&name=${encodeURIComponent(file.name)}`;
          done(await (await api(`/api/fs/upload?${to}`, { method: "POST", body: file })).json());
        } finally {
          upload.disabled = false;
        }
      });
      cancel.onclick = () => done(null);
      dialog.oncancel = (e) => {
        e.preventDefault();
        done(null);
      };
      ok.onclick = () => done(chosen);

      document.body.append(dialog);
      dialog.showModal();
      // The folder that was set can be gone: the downloads folder then, else the top.
      attempt(() => show(start || downloads).catch(() => show(downloads)).catch(() => show("/")))();
    });
  }

  function save(url, name = "") {
    const a = element("a", { href: url, download: name, hidden: true });
    document.body.append(a);
    a.click();
    a.remove();
  }

  /** Downloads a file of the server to this computer, or says why not. */
  async function fetchFile(url) {
    await api(url, { method: "HEAD" }).catch(async () => {
      // A HEAD answer has no text.
      const res = await api(url, { headers: { Range: "bytes=0-0" } });
      await res.body?.cancel();
    });
    save(url);
  }

  async function start() {
    const about = await (await api("/api/server")).json();
    general = about.general;
    downloads = about.downloads;
  }

  const frameOf = (w) => [...frames].find((f) => f.contentWindow === w);
  window.prismHost = {
    open,
    pick,
    save,
    fetchFile,
    kind: (w) => frameOf(w)?.dataset.kind ?? "main",
    close: (w) => close(frameOf(w)),
    bounds: (w) => frameOf(w).getBoundingClientRect(),
    resize: (w, width, height) => {
      const f = frameOf(w);
      if (f.dataset.kind !== "main") place(f, f.offsetLeft, f.offsetTop, width, height);
    },
    signedOut: () => location.reload(),
  };

  start().then(() => {
    open("");
    listen();
  }, (e) => toast("Prism could not start", String(e)));
})();
