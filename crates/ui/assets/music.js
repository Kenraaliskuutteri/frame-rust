(() => {
  "use strict";

  const musicState = {
    active: false,
    saveTimer: null,
    config: {
      sourceFilter: "all",
      visualizerEnabled: true,
      visualizerStyle: "bars",
      backdropStyle: "blur",
      showAlbumArt: true,
      showTrackInfo: true,
      showProgress: true,
      excludeBrowsers: false,
      showControls: true,
    },
  };

  function post(payload) {
    if (window.ipc && typeof window.ipc.postMessage === "function") {
      window.ipc.postMessage(JSON.stringify(payload));
    }
  }

  function el(id) {
    return document.getElementById(id);
  }

  function t(key, fallback) {
    if (typeof window.__frameT === "function") {
      return window.__frameT(key, fallback);
    }
    return fallback;
  }

  function isMusicActiveFromStatus(st) {
    if (!st || st.state !== "running") return false;
    if (typeof st.musicActive === "boolean") return st.musicActive;
    if (!st.activePath) return false;
    const norm = String(st.activePath).replace(/\\/g, "/").replace(/\/+$/, "").toLowerCase();
    return norm.endsWith("/frame-rust/music") || norm.endsWith("/music.json");
  }

  function buildVisualizerBars() {
    const viz = el("music-prev-viz");
    if (!viz) return;
    if (musicState.config.visualizerStyle === "wave") {
      viz.innerHTML =
        '<svg viewBox="0 0 360 44" preserveAspectRatio="none" class="music-prev-wave-svg" fill="none" stroke="#fff" stroke-linecap="round">' +
        '<path d="M0 22 C30 22 50 14 80 19 S130 30 160 12 S200 4 225 17 S290 24 360 22" stroke-width="1.4" opacity="0.95"/>' +
        '<path d="M0 22 C40 22 60 30 95 26 S140 16 175 30 S240 36 270 25 S320 22 360 22" stroke-width="1.1" opacity="0.65"/>' +
        "</svg>";
      return;
    }
    const frag = document.createDocumentFragment();
    for (let i = 0; i < 48; i += 1) {
      const bar = document.createElement("span");
      bar.className = "music-prev-vbar";
      bar.style.height = `${34 + Math.round(52 * Math.abs(Math.sin(i * 0.47)) * (0.6 + 0.4 * Math.abs(Math.cos(i * 0.19))))}%`;
      frag.appendChild(bar);
    }
    viz.replaceChildren(frag);
  }

  function renderPivot(containerId, attrName, value) {
    const wrap = el(containerId);
    if (!wrap) return;
    wrap.querySelectorAll(`[${attrName}]`).forEach((btn) => {
      btn.classList.toggle("is-active", btn.getAttribute(attrName) === value);
    });
  }

  const adjustments = {
    blur: "backgroundBlur",
    brightness: "backgroundBrightness",
    opacity: "backgroundOpacity",
  };
  let targets = null;

  function renderDisplays(snapshot) {
    const group = el("music-displays");
    if (!group) return;
    const monitors = snapshot.monitors || [];
    const perDisplay = snapshot.settings.displayMode === "per_monitor";
    const available = new Set(monitors.map(m => m.deviceName));
    const preferred = snapshot.settings.defaultMonitor;
    if (!perDisplay) {
      targets = new Set(["default"]);
    } else if (!targets) {
      targets = new Set([available.has(preferred) ? preferred : "default"]);
    } else {
      // Never broaden an explicit selection when its monitor is unplugged.
      for (const key of targets) {
        if (key !== "default" && !available.has(key)) targets.delete(key);
      }
    }

    group.replaceChildren();
    const sync = () => {
      for (const input of group.querySelectorAll("input")) {
        input.checked = targets.has(input.value);
      }
      el("music-btn-apply").disabled = targets.size === 0;
    };
    function add(key, name) {
      const row = document.createElement("div");
      row.className = "music-display-row";
      const text = document.createElement("span");
      text.textContent = name;
      const label = document.createElement("label");
      label.className = "win-toggle";
      const track = document.createElement("span");
      track.className = "win-toggle-track";
      const input = document.createElement("input");
      input.type = "checkbox";
      input.value = key;
      input.setAttribute("aria-label", name);
      input.addEventListener("change", () => {
        if (key === "default") targets.clear();
        else targets.delete("default");
        if (input.checked) targets.add(key);
        else targets.delete(key);
        sync();
      });
      label.append(input, track);
      row.append(text, label);
      group.append(row);
    }
    add("default", t("displays.allDisplays", "All Displays"));
    if (perDisplay) {
      for (const m of monitors) add(m.deviceName, m.label + " · " + m.width + "×" + m.height);
    }
    sync();
  }

  function renderLibrary(items) {
    const select = el("music-library");
    const path = musicState.config.backgroundPath;
    select.replaceChildren(new Option(t("music.builtInBackground", "Built-in background"), ""));
    for (const item of items || []) {
      const file = item.musicBackgroundFile || item.path;
      if (/\.(png|jpe?g|webp)$/i.test(file)) {
        select.add(new Option(item.title, file));
      }
    }
    if (path && !Array.from(select.options).some(o => o.value === path)) {
      select.add(new Option(path.split(/[\\/]/).pop(), path));
    }
    select.value = path || "";
  }

  // The part of a slider left of its thumb is painted from `--pct`.
  function fillSlider(slider) {
    const min = Number(slider.min);
    const share = (Number(slider.value) - min) / (Number(slider.max) - min);
    slider.style.setProperty("--pct", `${share * 100}%`);
  }

  function renderMusicUi() {
    const c = musicState.config;
    el("music-custom").hidden = !c.backgroundPath;
    el("music-library").value = c.backgroundPath || "";
    for (const [id, key] of Object.entries(adjustments)) {
      const slider = el("music-" + id);
      if (c[key] != null) slider.value = c[key];
      fillSlider(slider);
    }
    renderPivot("music-source-pivot", "data-music-source", c.sourceFilter);
    renderPivot("music-viz-style-pivot", "data-music-viz-style", c.visualizerStyle);
    renderPivot("music-backdrop-pivot", "data-music-backdrop", c.backdropStyle);

    const vizChk = el("music-viz-enabled");
    const artChk = el("music-show-art");
    const infoChk = el("music-show-info");
    const progChk = el("music-show-progress");
    const exclChk = el("music-exclude-browsers");
    const ctrlChk = el("music-show-controls");
    if (vizChk) vizChk.checked = Boolean(c.visualizerEnabled);
    if (artChk) artChk.checked = Boolean(c.showAlbumArt);
    if (infoChk) infoChk.checked = Boolean(c.showTrackInfo);
    if (progChk) progChk.checked = Boolean(c.showProgress);
    if (exclChk) exclChk.checked = Boolean(c.excludeBrowsers);
    if (ctrlChk) ctrlChk.checked = Boolean(c.showControls);

    const exclRow = el("music-exclude-browsers-row");
    if (exclRow) exclRow.classList.toggle("is-disabled", c.sourceFilter !== "all");

    const styleRow = el("music-viz-style-row");
    if (styleRow) styleRow.classList.toggle("is-disabled", !c.visualizerEnabled);

    const card = el("music-preview-card");
    if (card) card.setAttribute("data-backdrop", c.backdropStyle);
    const prevArt = el("music-prev-art");
    if (prevArt) prevArt.hidden = !c.showAlbumArt;
    const prevInfo = el("music-prev-info");
    if (prevInfo) prevInfo.hidden = !c.showTrackInfo;
    const prevProg = el("music-prev-prog");
    if (prevProg) prevProg.hidden = !c.showProgress;
    const prevCtrl = el("music-prev-controls");
    // Wallpaper windows get no clicks on Linux, so the wallpaper draws no buttons there.
    const controls = c.showControls && document.documentElement.dataset.platform !== "linux";
    if (prevCtrl) prevCtrl.hidden = !controls;
    const prevRight = el("music-prev-right");
    if (prevRight) prevRight.hidden = !c.showTrackInfo && !c.showProgress && !controls;
    const prevViz = el("music-prev-viz");
    if (prevViz) {
      prevViz.hidden = !c.visualizerEnabled;
      prevViz.setAttribute("data-viz", c.visualizerStyle);
      if (c.visualizerEnabled) buildVisualizerBars();
    }

    const badge = prevInfo ? prevInfo.querySelector(".music-prev-badge") : null;
    if (badge) {
      // The wallpaper names the player that is actually playing; any one stands in here.
      const srcLabel = c.sourceFilter === "apple_music" ? "APPLE MUSIC" : "SPOTIFY";
      badge.textContent = t("music.previewNowPlaying", "NOW PLAYING · {source}").replace("{source}", srcLabel);
    }

    const pill = el("music-active-pill");
    const stopBtn = el("music-btn-stop");
    const applyBtn = el("music-btn-apply");
    if (pill) {
      pill.textContent = musicState.active
        ? t("music.active", "Active on Desktop")
        : t("music.inactive", "Not Active");
      pill.classList.toggle("is-active", musicState.active);
    }
    if (stopBtn) stopBtn.hidden = !musicState.active;
    if (applyBtn) {
      applyBtn.textContent = musicState.active
        ? t("music.reapply", "Reload Wallpaper")
        : t("music.apply", "Apply to Desktop");
    }
  }

  function saveMusicSettings() {
    renderMusicUi();
    if (musicState.saveTimer) clearTimeout(musicState.saveTimer);
    musicState.saveTimer = setTimeout(() => {
      musicState.saveTimer = null;
      post({
        cmd: "saveMusicSettings",
        music: { ...musicState.config },
        applyIfActive: true,
      });
    }, 180);
  }

  function bindPivot(containerId, attrName, field) {
    const wrap = el(containerId);
    if (!wrap) return;
    wrap.addEventListener("click", (ev) => {
      const btn = ev.target.closest(`[${attrName}]`);
      if (!btn) return;
      const next = btn.getAttribute(attrName);
      if (!next) return;
      if (field === "backdropStyle" && musicState.config.backgroundPath) {
        musicState.config.backgroundPath = null;
      } else if (musicState.config[field] === next) return;
      musicState.config[field] = next;
      saveMusicSettings();
    });
  }

  function wireMusicEvents() {
    el("music-browse").addEventListener("click", () => {
      post({ cmd: "pickMusicBackground", music: { ...musicState.config } });
    });
    el("music-library").addEventListener("change", event => {
      musicState.config.backgroundPath = event.target.value || null;
      saveMusicSettings();
    });
    for (const [id, key] of Object.entries(adjustments)) {
      el("music-" + id).addEventListener("input", event => fillSlider(event.target));
      el("music-" + id).addEventListener("change", event => {
        musicState.config[key] = Number(event.target.value);
        saveMusicSettings();
      });
    }
    bindPivot("music-source-pivot", "data-music-source", "sourceFilter");
    bindPivot("music-viz-style-pivot", "data-music-viz-style", "visualizerStyle");
    bindPivot("music-backdrop-pivot", "data-music-backdrop", "backdropStyle");

    const toggles = [
      ["music-viz-enabled", "visualizerEnabled"],
      ["music-show-art", "showAlbumArt"],
      ["music-show-info", "showTrackInfo"],
      ["music-show-progress", "showProgress"],
      ["music-exclude-browsers", "excludeBrowsers"],
      ["music-show-controls", "showControls"],
    ];
    for (const [id, field] of toggles) {
      const chk = el(id);
      if (!chk) continue;
      chk.addEventListener("change", () => {
        musicState.config[field] = Boolean(chk.checked);
        saveMusicSettings();
      });
    }

    const applyBtn = el("music-btn-apply");
    if (applyBtn) {
      applyBtn.addEventListener("click", () => {
        if (musicState.saveTimer) {
          clearTimeout(musicState.saveTimer);
          musicState.saveTimer = null;
        }
        for (const monitorKey of targets || [undefined]) {
          post({ cmd: "applyMusicWallpaper", monitorKey, music: { ...musicState.config } });
        }
      });
    }

    const stopBtn = el("music-btn-stop");
    if (stopBtn) {
      stopBtn.addEventListener("click", () => {
        if (musicState.saveTimer) {
          clearTimeout(musicState.saveTimer);
          musicState.saveTimer = null;
        }
        post({ cmd: "stopMusicWallpaper" });
      });
    }

    renderMusicUi();
  }

  window.__frameMusicLanguageChanged = renderMusicUi;

  window.__frameMusicReceiveState = function (snapshot) {
    // Avoid overwriting pending unsaved local toggles during the debounce window.
    if (!musicState.saveTimer && snapshot && snapshot.settings && snapshot.settings.music) {
      musicState.config = { ...musicState.config, ...snapshot.settings.music };
    }
    if (snapshot && snapshot.settings) {
      renderDisplays(snapshot);
      renderLibrary(snapshot.library);
    }
    musicState.active = isMusicActiveFromStatus(snapshot && snapshot.status);
    renderMusicUi();
  };

  window.__frameMusicReceiveStatus = function (status) {
    const nextActive = isMusicActiveFromStatus(status);
    if (nextActive !== musicState.active) {
      musicState.active = nextActive;
      renderMusicUi();
    }
  };

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", wireMusicEvents);
  } else {
    wireMusicEvents();
  }
})();
