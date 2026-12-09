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

  // 窗口高度自适应：必须量「内容自然高度」。
  // .body 是 flex:1，会被窗口撑满 → body.scrollHeight 恒等于窗口高，
  // 关闭设置时测不出变矮。所以累加 .body 下「可见子块」的 offsetHeight。
  function contentHeight() {
    var tb = document.querySelector(".titlebar");
    var bodyEl = document.querySelector(".body");
    if (!bodyEl) return 0;
    var h = tb ? Math.ceil(tb.getBoundingClientRect().height) : 0;
    h += 10; // body 上内边距
    var kids = bodyEl.children;
    var gap = 8; // .body gap
    var vis = 0;
    for (var i = 0; i < kids.length; i++) {
      var el = kids[i];
      if (el.hidden) continue;
      var cs = getComputedStyle(el);
      if (cs.display === "none") continue;
      h += Math.ceil(el.getBoundingClientRect().height);
      vis++;
    }
    if (vis > 1) h += gap * (vis - 1);
    h += 10; // body 下内边距
    return h;
  }

  function fit() {
    raf(function () {
      var h = contentHeight();
      if (h <= 0) return;
      if (Math.abs(h - lastH) >= 2) {
        lastH = h;
        ipc({ t: "win_h", h: h });
      }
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

    // 主按钮只剩图标：文案转为 tooltip / 无障碍标签
    var actLabel = isReplay ? (replayOn ? "保存回放" : "开始缓存") : meta.label;
    $("triggerLabel").textContent = actLabel;
    $("trigger").title = actLabel;
    $("trigger").setAttribute("aria-label", actLabel);
    $("status").textContent = s.status || "就绪";
    $("cachebar").hidden = !(isReplay && replayOn);

    $("btnPin").classList.toggle("on", !!s.pinned);
    $("btnPin").title = s.pinned ? "已钉在桌面（点击取消）" : "钉在桌面";
    document.body.classList.toggle("pinned", !!s.pinned);

    // 手柄：唯一入口在标题栏图标（#padled），用亮/灰表达连接状态
    var connected = !!s.padConnected;
    var led = $("padled");
    if (led) {
      led.classList.toggle("on", connected);
      led.title = connected ? "手柄已连接 · 点击重新检测" : "手柄未连接 · 点击检测";
    }
    var btns = document.querySelectorAll(".seg-btn");
    for (var i = 0; i < btns.length; i++) btns[i].classList.toggle("on", i === s.mode);
    var act = btns[s.mode], ind = $("segInd");
    if (act) { ind.style.width = act.offsetWidth + "px"; ind.style.transform = "translateX(" + act.offsetLeft + "px)"; }

    var prog = $("progress");
    if (s.progress && s.progress[1]) { prog.hidden = false; $("bar").style.width = (100 * s.progress[0] / s.progress[1]) + "%"; }
    else prog.hidden = true;

    var st = s.settings || {};

    // 回放缓存进度：已缓存 / 目标 秒数 + 实测帧率
    // 实测帧率低于目标 75% 时变琥珀色，提示降「回放画质」
    var cache = s.cache;
    var tgtSec = st.replay_seconds || 6;
    if (cache && cache[1]) {
      var bufSec = cache[0] / 1000;
      var tgt = cache[1] / 1000;
      var fps = cache[2] || 0;
      var want = st.replay_fps || 30;
      $("cacheText").textContent = "缓存 " + bufSec.toFixed(1) + " / " + tgt.toFixed(0) + " s";
      $("cacheFps").textContent = fps.toFixed(0) + " fps";
      $("cacheFps").setAttribute("data-low", fps < want * 0.75 ? "1" : "0");
      $("cacheFps").title = (s.cacheEnc ? s.cacheEnc + " · " : "") + "实测 " + fps.toFixed(1) + " fps（目标 " + want + "）";
      $("cacheText").title = s.cacheEnc ? "编码管线：" + s.cacheEnc : "";
      $("cacheFill").style.width = Math.min(100, 100 * (cache[0] / cache[1])) + "%";
    } else {
      $("cacheText").textContent = "缓存 0.0 / " + tgtSec + " s";
      $("cacheFps").textContent = "-- fps";
      $("cacheFps").setAttribute("data-low", "0");
      $("cacheFill").style.width = "0%";
    }
    // 保存位置：显示根目录，副行提示自动派生子目录
    var rootText = st.save_root || "";
    $("saveRootText").textContent = rootText || "选择文件夹…";
    $("saveRootText").title = rootText;
    buildHotkeys(s.hotkeys, st.hotkey_vk);
    if (document.activeElement !== $("replay_fps")) $("replay_fps").value = String(st.replay_fps);
    if (document.activeElement !== $("replay_max_height")) $("replay_max_height").value = String(st.replay_max_height == null ? 720 : st.replay_max_height);
    if ($("auto_start")) $("auto_start").checked = !!st.auto_start;
    Object.keys(SLIDERS).forEach(function (id) {
      var el = $(id); if (!el || document.activeElement === el) return;
      el.value = st[id]; setFill(el); updateLabel(id, el.value);
    });
    renderLogs(s.logs || []);
    fit();
  }

  // 简易日志区：只显示最近 6 条，自动滚到底；用 textContent 防止注入。
  // 行格式固定为 "HH:MM:SS 文案"（由 Rust 端 add_log 生成）。
  function renderLogs(logs) {
    var box = $("loglist");
    if (!box) return;
    var tail = logs.slice(-6);
    var sig = tail.join("\n");
    if (box.__sig === sig) return;
    box.__sig = sig;
    box.innerHTML = "";
    if (!tail.length) {
      var e = document.createElement("div");
      e.className = "logrow empty";
      e.textContent = "暂无事件";
      box.appendChild(e);
    } else {
      tail.forEach(function (line) {
        var d = document.createElement("div");
        d.className = "logrow";
        var m = /^(\d\d:\d\d:\d\d)\s+([\s\S]*)$/.exec(line) || [null, "", line];
        var t = document.createElement("span");
        t.className = "logt"; t.textContent = m[1];
        var x = document.createElement("span");
        x.className = "logm"; x.textContent = m[2]; x.title = m[2];
        d.appendChild(t); d.appendChild(x);
        box.appendChild(d);
      });
    }
    box.scrollTop = box.scrollHeight;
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
  // 保存位置：点击弹出系统树状目录选择器，选中即写回根目录
  $("btnPickRoot").addEventListener("click", function () {
    ipc({ t: "pick_folder", k: "save_root", cur: (S && S.settings && S.settings.save_root) || "" });
  });
  $("btnPin").addEventListener("click", function () { ipc({ t: "toggle_pin" }); });
  $("btnSettings").addEventListener("click", function () {
    var s = $("settings");
    s.hidden = !s.hidden;
    $("btnSettings").classList.toggle("active", !s.hidden);
    fit();
  });
  // 标题栏手柄按钮：唯一的手柄状态指示 + 主动检测入口
  $("padled").addEventListener("click", function () {
    var led = $("padled");
    led.classList.add("scanning");
    led.title = "正在检测手柄…";
    ipc({ t: "rescan_pad" });
    setTimeout(function () {
      led.classList.remove("scanning");
    }, 1500);
  });

  var segBtns = document.querySelectorAll(".seg-btn");
  for (var j = 0; j < segBtns.length; j++) {
    (function (b) {
      b.addEventListener("click", function () { ipc({ t: "set_mode", m: parseInt(b.dataset.m, 10) }); });
    })(segBtns[j]);
  }

  $("hotkey").addEventListener("change", function (e) {
    ipc({ t: "set", k: "hotkey_vk", v: parseInt(e.target.value, 10) });
  });
  $("auto_start").addEventListener("change", function (e) {
    ipc({ t: "set", k: "auto_start", v: e.target.checked });
  });
  $("replay_fps").addEventListener("change", function (e) {
    ipc({ t: "set", k: "replay_fps", v: parseInt(e.target.value, 10) });
  });
  $("replay_max_height").addEventListener("change", function (e) {
    ipc({ t: "set", k: "replay_max_height", v: parseInt(e.target.value, 10) });
  });

  Object.keys(SLIDERS).forEach(function (id) {
    var el = $(id);
    el.addEventListener("input", function () { setFill(el); updateLabel(id, el.value); debouncedSet(id, el.value); });
  });

  $("btn-min").addEventListener("click", function () { ipc({ t: "winmin" }); });
  $("btn-close").addEventListener("click", function () { $("confirm").hidden = false; });
  $("btnQuitCancel").addEventListener("click", function () { $("confirm").hidden = true; });
  $("btnQuitOk").addEventListener("click", function () {
    // 先切到「正在退出」视觉态，避免点击后界面毫无反馈被误认为卡死
    var btn = $("btnQuitOk");
    btn.textContent = "正在退出…";
    btn.disabled = true;
    $("btnQuitCancel").disabled = true;
    ipc({ t: "winclose" });
  });
  document.addEventListener("keydown", function (e) {
    if (e.key === "Escape" && !$("confirm").hidden) $("confirm").hidden = true;
  });
  $("titlebar").addEventListener("mousedown", function (e) {
    if (e.button !== 0) return;
    if (e.target.closest("button")) return;
    if (S && S.pinned) return; // 钉住后不可拖动
    ipc({ t: "drag" });
  });

  setTimeout(function () { ipc({ t: "ready" }); }, 0);
})();
