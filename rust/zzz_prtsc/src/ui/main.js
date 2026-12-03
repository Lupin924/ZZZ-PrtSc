(function () {
  "use strict";
  var $ = function (id) { return document.getElementById(id); };
  function ipc(o) {
    try { window.ipc.postMessage(JSON.stringify(o)); } catch (e) {}
  }

  // 三模式：ZZZ 配色（青柠 / 琥珀 / 墨黑），ink 为按钮文字色
  var META = [
    { name: "普通截图", label: "截一张", c1: "#d8fa00", c2: "#c2e000", ink: "#0a0b08" },
    { name: "连拍模式", label: "开始连拍", c1: "#ffde00", c2: "#ffc400", ink: "#0a0b08" },
    { name: "即时回放", label: "保存回放", c1: "#1c1d1a", c2: "#0a0b08", ink: "#f2f2ee" }
  ];

  var SLIDERS = {
    burst_duration: function (v) { return v + " s"; },
    burst_fps: function (v) { return v + " 张/秒"; },
    replay_seconds: function (v) { return v + " s"; }
  };

  var S = null;
  var hotkeyBuilt = false;
  var gamepadBuilt = false;
  var lastH = 0;
  var raf = window.requestAnimationFrame || function (f) { return setTimeout(f, 16); };

  function fit() {
    raf(function () {
      var h = Math.ceil(document.body.getBoundingClientRect().height);
      if (h > 0 && Math.abs(h - lastH) >= 2) { lastH = h; ipc({ t: "win_h", h: h }); }
    });
  }
  function setFill(el) {
    var min = parseFloat(el.min), max = parseFloat(el.max), val = parseFloat(el.value);
    var p = max > min ? ((val - min) / (max - min)) * 100 : 0;
    el.style.setProperty("--fill", p + "%");
  }
  function updateLabel(id, val) { var b = $("v-" + id); if (b && SLIDERS[id]) b.textContent = SLIDERS[id](val); }

  function buildHotkeys(list, vk) {
    var sel = $("hotkey");
    if (!hotkeyBuilt) {
      sel.innerHTML = "";
      (list || []).forEach(function (h) {
        var o = document.createElement("option");
        o.value = h.vk; o.textContent = h.name; sel.appendChild(o);
      });
      hotkeyBuilt = true;
    }
    sel.value = String(vk);
  }

  function buildGamepads(list, mask) {
    var sel = $("gamepad_btn");
    if (!gamepadBuilt) {
      sel.innerHTML = "";
      (list || []).forEach(function (g) {
        var o = document.createElement("option");
        o.value = g.mask; o.textContent = g.name; sel.appendChild(o);
      });
      gamepadBuilt = true;
    }
    sel.value = String(mask);
  }

  function render(s) {
    S = s;
    var meta = META[s.mode] || META[0];
    var root = document.documentElement;
    root.style.setProperty("--mode", meta.c1);
    root.style.setProperty("--mode2", meta.c2);
    root.style.setProperty("--modeInk", meta.ink);

    var isReplay = s.mode === 2;
    var replayOn = !!s.replayActive;

    $("runlabel").textContent = isReplay ? (replayOn ? "缓存中" : "未缓存") : "运行中";
    $("runpill").setAttribute("data-on", (isReplay ? replayOn : true) ? "1" : "0");
    $("modeName").textContent = meta.name;

    $("triggerLabel").textContent = isReplay ? (replayOn ? "保存回放" : "开始缓存") : meta.label;
    $("status").textContent = s.status || "就绪";
    $("cachebar").hidden = !(isReplay && replayOn);

    $("btnPin").classList.toggle("on", !!s.pinned);
    $("btnPin").title = s.pinned ? "已钉在桌面（点击取消）" : "钉在桌面";

    var btns = document.querySelectorAll(".seg-btn");
    for (var i = 0; i < btns.length; i++) btns[i].classList.toggle("on", i === s.mode);
    var act = btns[s.mode], ind = $("segInd");
    if (act) { ind.style.width = act.offsetWidth + "px"; ind.style.transform = "translateX(" + act.offsetLeft + "px)"; }

    var prog = $("progress");
    if (s.progress && s.progress[1]) { prog.hidden = false; $("bar").style.width = (100 * s.progress[0] / s.progress[1]) + "%"; }
    else prog.hidden = true;

    var st = s.settings || {};
    if (document.activeElement !== $("burst_folder")) $("burst_folder").value = st.burst_folder || "";
    if (document.activeElement !== $("replay_folder")) $("replay_folder").value = st.replay_folder || "";
    buildHotkeys(s.hotkeys, st.hotkey_vk);
    buildGamepads(s.gamepads, st.gamepad_button);
    if (document.activeElement !== $("replay_fps")) $("replay_fps").value = String(st.replay_fps);
    Object.keys(SLIDERS).forEach(function (id) {
      var el = $(id); if (!el || document.activeElement === el) return;
      el.value = st[id]; setFill(el); updateLabel(id, el.value);
    });
    fit();
  }

  window.__apply = function (s) { try { render(s); } catch (e) {} };

  var timers = {};
  function debouncedSet(id, val) {
    clearTimeout(timers[id]);
    timers[id] = setTimeout(function () {
      var out = (id === "replay_seconds" || id === "burst_duration") ? parseFloat(val) : parseInt(val, 10);
      ipc({ t: "set", k: id, v: out });
    }, 120);
  }

  $("trigger").addEventListener("click", function () {
    if (S && S.mode === 2) {
      if (S.replayActive) ipc({ t: "save_replay" }); else ipc({ t: "start_cache" });
    } else ipc({ t: "trigger" });
  });
  $("btnStopCache").addEventListener("click", function () { ipc({ t: "stop_cache" }); });
  $("btnFolder").addEventListener("click", function () { ipc({ t: "open_folder" }); });
  $("btnPin").addEventListener("click", function () { ipc({ t: "toggle_pin" }); });
  $("btnSettings").addEventListener("click", function () {
    var s = $("settings");
    s.hidden = !s.hidden;
    $("btnSettings").classList.toggle("active", !s.hidden);
    fit();
  });

  var segBtns = document.querySelectorAll(".seg-btn");
  for (var j = 0; j < segBtns.length; j++) {
    (function (b) {
      b.addEventListener("click", function () { ipc({ t: "set_mode", m: parseInt(b.dataset.m, 10) }); });
    })(segBtns[j]);
  }

  $("btnOpenBurst").addEventListener("click", function () {
    ipc({ t: "set", k: "burst_folder", v: $("burst_folder").value });
    ipc({ t: "open_folder", p: $("burst_folder").value });
  });
  $("burst_folder").addEventListener("change", function () {
    ipc({ t: "set", k: "burst_folder", v: $("burst_folder").value });
  });
  $("btnOpenReplay").addEventListener("click", function () {
    ipc({ t: "set", k: "replay_folder", v: $("replay_folder").value });
    ipc({ t: "open_folder", p: $("replay_folder").value });
  });
  $("replay_folder").addEventListener("change", function () {
    ipc({ t: "set", k: "replay_folder", v: $("replay_folder").value });
  });
  $("hotkey").addEventListener("change", function (e) {
    ipc({ t: "set", k: "hotkey_vk", v: parseInt(e.target.value, 10) });
  });
  $("gamepad_btn").addEventListener("change", function (e) {
    ipc({ t: "set", k: "gamepad_button", v: parseInt(e.target.value, 10) });
  });
  $("replay_fps").addEventListener("change", function (e) {
    ipc({ t: "set", k: "replay_fps", v: parseInt(e.target.value, 10) });
  });

  Object.keys(SLIDERS).forEach(function (id) {
    var el = $(id);
    el.addEventListener("input", function () { setFill(el); updateLabel(id, el.value); debouncedSet(id, el.value); });
  });

  $("btn-min").addEventListener("click", function () { ipc({ t: "winmin" }); });
  $("btn-close").addEventListener("click", function () { ipc({ t: "winclose" }); });
  $("titlebar").addEventListener("mousedown", function (e) {
    if (e.button !== 0) return;
    if (e.target.closest("button")) return;
    if (S && S.pinned) return; // 钉住后不可拖动
    ipc({ t: "drag" });
  });

  setTimeout(function () { ipc({ t: "ready" }); }, 0);
})();
