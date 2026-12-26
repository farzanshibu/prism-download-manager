// Stands in for Tauri in the app's interface (what `@tauri-apps/api` calls, see its mocks.js):
// commands go to the server, windows and dialogs to the page around this frame (host.js).

(() => {
  "use strict";
  const host = window.parent === window ? null : window.parent.prismHost;
  if (!host) {
    location.replace("/");
    return;
  }
  const label = host.kind(window);

  const callbacks = new Map();
  const listeners = new Map();
  let ids = 0;
  /** Called by the page for every event; as text, so that the objects belong to this frame. */
  window.prismEvent = (event, json) => {
    for (const id of listeners.get(event) ?? []) callbacks.get(id)?.({ event, id, payload: JSON.parse(json) });
  };

  async function send(command, args) {
    const res = await fetch(`/api/invoke/${command}`, {
      method: "POST",
      headers: { "Content-Type": "application/json", "X-Prism": "1" },
      body: JSON.stringify(args),
    }).catch(() => {
      throw "The server doesn't answer";
    });
    if (res.status === 401) host.signedOut();
    if (!res.ok) throw await res.json().catch(() => `The server answered ${res.status}`);
    return res.headers.get("Content-Type") === "application/octet-stream" ? res.arrayBuffer() : res.json();
  }

  async function exportFile(command, { path }) {
    const url = URL.createObjectURL(new Blob([await send(command, {})]));
    host.save(url, path);
    setTimeout(() => URL.revokeObjectURL(url), 60_000);
  }

  async function writeClipboard(text) {
    if (navigator.clipboard) return navigator.clipboard.writeText(text);
    // Without HTTPS browsers offer only the old way.
    const field = Object.assign(document.createElement("textarea"), { value: text });
    document.body.append(field);
    field.select();
    const copied = document.execCommand("copy");
    field.remove();
    if (!copied) throw "The browser didn't allow copying";
  }

  const hex = (text) => Array.from(new TextEncoder().encode(text), (b) => b.toString(16).padStart(2, "0")).join("");
  const onServer = (path) => {
    throw `On the server: ${path}`;
  };
  const size = () => ({ width: innerWidth, height: innerHeight });
  const position = () => {
    const { x, y } = host.bounds(window);
    return { x, y };
  };

  /** What needs a desktop in the app. */
  const local = {
    // Windows
    open_window: ({ kind, id }) => {
      if (["send", "mini", "dropzone"].includes(kind)) throw "Not available on a server";
      host.open(id ? `${kind}/${id}` : kind);
    },
    open_details: ({ id }) => host.open(`details/${id}`),
    open_tools: ({ request }) => host.open(`tools/${request?.tab === "shrink" ? "shrink" : "convert"}/${hex(JSON.stringify(request ?? {}))}`),
    dispose_window: () => host.close(window),
    main_window_starts_visible: () => true,
    native_material: () => false,
    show_main: () => {},
    set_ui_language: () => {},
    // Sounds play in the browser, files are dragged from the server's folder.
    play_sound: () => {},
    start_file_drag: () => {},
    start_files_drag: () => {},
    // Files: "Open" downloads to this computer
    open_item: ({ id }) => host.fetchFile(`/api/item/${encodeURIComponent(id)}/file`),
    open_file: ({ path }) => host.fetchFile(`/api/file?path=${encodeURIComponent(path)}`),
    reveal_item: async ({ id }) => {
      const { item } = await send("item_details", { id });
      onServer(item.saveDir);
    },
    reveal_path: ({ path }) => onServer(path),
    open_path: ({ path }) => onServer(path),
    export_list: (args) => exportFile("export_list", args),
    export_settings: (args) => exportFile("export_settings", args),
    export_diagnostics: (args) => exportFile("export_diagnostics", args),
    clipboard_write: ({ text }) => writeClipboard(text),
    clipboard_read: async () => {
      // Firefox and Safari would ask every time: there, paste with the keyboard.
      const state = await navigator.permissions?.query({ name: "clipboard-read" }).then((p) => p.state, () => "denied");
      return state && state !== "denied" ? navigator.clipboard.readText() : "";
    },

    // Tauri's plugins
    "plugin:event|listen": ({ event, handler }) => {
      if (!listeners.has(event)) listeners.set(event, new Set());
      listeners.get(event).add(handler);
      return handler;
    },
    "plugin:event|unlisten": ({ event, eventId }) => void listeners.get(event)?.delete(eventId),
    "plugin:opener|open_url": ({ url }) => void window.open(url, "_blank", "noopener"),
    "plugin:dialog|open": async ({ options }) => {
      const path = await host.pick({
        folder: !!options.directory,
        start: options.defaultPath,
        extensions: options.filters?.flatMap((f) => f.extensions),
      });
      return path && options.multiple ? [path] : path;
    },
    // Saved to this computer: only the name counts.
    "plugin:dialog|save": ({ options }) => (options.defaultPath ?? "prism").split(/[/\\]/).pop(),
    "plugin:webview|set_webview_zoom": ({ value }) => {
      document.documentElement.style.zoom = value;
    },
    "plugin:window|close": () => host.close(window),
    "plugin:window|destroy": () => host.close(window),
    "plugin:window|is_maximized": () => label === "main",
    "plugin:window|is_minimized": () => false,
    "plugin:window|is_visible": () => true,
    "plugin:window|is_focused": () => document.hasFocus(),
    "plugin:window|scale_factor": () => 1,
    "plugin:window|inner_size": size,
    "plugin:window|outer_size": size,
    "plugin:window|inner_position": position,
    "plugin:window|outer_position": position,
    "plugin:window|set_size": ({ value }) => {
      const { Logical, Physical } = JSON.parse(JSON.stringify(value));
      const { width, height } = Logical ?? Physical;
      host.resize(window, width, height);
    },
  };

  window.__TAURI_INTERNALS__ = {
    metadata: { currentWindow: { label }, currentWebview: { windowLabel: label, label } },
    invoke: async (command, args = {}) => {
      if (Object.hasOwn(local, command)) return local[command](args);
      // The rest of the window's own (show, focus, minimize…) has nothing to do here.
      if (command.startsWith("plugin:")) return null;
      return send(command, args);
    },
    transformCallback: (callback, once = false) => {
      const id = ++ids;
      callbacks.set(id, (data) => {
        if (once) callbacks.delete(id);
        return callback?.(data);
      });
      return id;
    },
    unregisterCallback: (id) => void callbacks.delete(id),
    runCallback: (id, data) => callbacks.get(id)?.(data),
    callbacks,
    convertFileSrc: (path) => `/api/file?path=${encodeURIComponent(path)}`,
  };
  window.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener: (_event, id) => void callbacks.delete(id) };

  // Not here: minimize and close (the browser's own), the browser extension (it talks to an app on
  // the same computer) and Prism Send (it looks for devices around the computer it runs on).
  const style = document.createElement("style");
  style.textContent = `
    [data-window="main"] .caption, .side-item:has(.side-beta) { display: none !important; }
    .side-foot__status { visibility: hidden; }`;
  document.head.append(style);
  localStorage.setItem("prism.connectBanner.dismissed", "1");
})();
