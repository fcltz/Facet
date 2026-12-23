(() => {
  const INVOKE_CHANNELS = new Set([
    "app.getInfo",
    "fingerprint.generate",
    "fingerprint.session",
    "browser.getInfo",
    "browser.detect",
    "browser.validate",
    "browser.selectExecutable",
    "browser.openProfileFolder",
    "browser.updateStatus",
    "browser.checkUpdate",
    "browser.installUpdate",
    "settings.get",
    "settings.update",
    "settings.getGeoIpToken",
    "settings.setGeoIpToken",
    "profiles.list",
    "profiles.get",
    "profiles.create",
    "profiles.bulkCreate",
    "profiles.update",
    "profiles.clone",
    "profiles.moveToGroup",
    "profiles.assignProxy",
    "profiles.trash",
    "profiles.restore",
    "profiles.deletePermanently",
    "profiles.emptyTrash",
    "groups.list",
    "groups.create",
    "groups.update",
    "groups.delete",
    "tags.list",
    "tags.create",
    "tags.update",
    "tags.delete",
    "proxies.list",
    "proxies.get",
    "proxies.getPassword",
    "proxies.create",
    "proxies.update",
    "proxies.delete",
    "proxies.parseImport",
    "proxies.import",
    "proxies.check",
    "proxies.cancelCheck",
    "proxies.testDraft",
    "proxies.rotate",
    "extensions.list",
    "extensions.importFile",
    "extensions.importWebStore",
    "extensions.refresh",
    "extensions.replace",
    "extensions.setDefault",
    "extensions.setPreferences",
    "extensions.assign",
    "extensions.delete",
    "extensions.getConfig",
    "extensions.setConfig",
    "extensions.captureConfig",
    "extensions.profileState",
    "extensions.reapplyConfig",
    "runtime.statuses",
    "runtime.start",
    "runtime.stop",
    "runtime.restart",
    "cookies.status",
    "cookies.pickFile",
    "cookies.import",
    "cookies.export",
    "cookies.clearPending",
    "transfer.export",
    "transfer.pickImport",
    "transfer.unlock",
    "transfer.import",
    "transfer.discard",
    "jobs.cancel",
    "profilesRoot.pick",
    "profilesRoot.move",
    "backup.run",
    "backup.pickFolder",
    "backup.openFolder",
    "backup.pickRestore",
    "backup.restore",
    "cloud.getStatus",
    "cloud.configure",
    "cloud.test",
    "cloud.listRemote",
    "cloud.push",
    "cloud.pull",
    "cloud.deleteRemote",
  ]);

  const EVENT_CHANNELS = new Set([
    "runtime.statusChanged",
    "fingerprint.changed",
    "runtime.proxyHealth",
    "runtime.traffic",
    "profiles.changed",
    "proxies.changed",
    "proxies.checkProgress",
    "extensions.changed",
    "extensions.configResult",
    "catalog.changed",
    "settings.changed",
    "jobs.progress",
    "cookies.applied",
    "browsers.changed",
    "browser.updateProgress",
    "cloud.changed",
  ]);

  const listeners = new Map();
  let listening = false;

  function ensureEventSubscription() {
    if (listening) return;
    const internals = window.__TAURI_INTERNALS__;
    if (!internals || typeof internals.invoke !== "function" || typeof internals.transformCallback !== "function") {
      return;
    }
    listening = true;
    const handlerId = internals.transformCallback((evt) => {
      const data = evt && evt.payload;
      if (!data || typeof data.channel !== "string") return;
      const set = listeners.get(data.channel);
      if (!set) return;
      for (const fn of [...set]) {
        try {
          fn(data.payload);
        } catch {}
      }
    });
    internals.invoke("plugin:event|listen", {
      event: "facet://event",
      target: { kind: "Any" },
      handler: handlerId,
    }).catch(() => {
      listening = false;
    });
  }

  ensureEventSubscription();

  const bridge = Object.freeze({
    invoke(channel, input) {
      if (!INVOKE_CHANNELS.has(channel)) {
        return Promise.resolve({
          ok: false,
          error: {
            code: "UNKNOWN_CHANNEL",
            message: "Canal não permitido: " + channel,
          },
        });
      }
      const internals = window.__TAURI_INTERNALS__;
      if (!internals || typeof internals.invoke !== "function") {
        return Promise.resolve({
          ok: false,
          error: {
            code: "INTERNAL_ERROR",
            message: "Ponte nativa indisponível",
          },
        });
      }
      return internals
        .invoke("facet_invoke", {
          channel,
          input: input === undefined ? null : input,
        })
        .catch((err) => ({
          ok: false,
          error: {
            code: "INTERNAL_ERROR",
            message: typeof err === "string" ? err : err?.message || "Erro na ponte IPC",
          },
        }));
    },
    on(event, listener) {
      if (!EVENT_CHANNELS.has(event)) {
        throw new Error("Evento não permitido: " + event);
      }
      ensureEventSubscription();
      let set = listeners.get(event);
      if (!set) {
        set = new Set();
        listeners.set(event, set);
      }
      set.add(listener);
      return () => {
        const cur = listeners.get(event);
        if (cur) cur.delete(listener);
      };
    },
    platform: __FACET_PLATFORM__,
    initialLanguage: __FACET_INITIAL_LANGUAGE__,
    initialWelcome: __FACET_INITIAL_WELCOME__,
  });

  Object.defineProperty(window, "api", {
    value: bridge,
    writable: false,
    configurable: false,
    enumerable: true,
  });
})();
