"use strict";

const csrfToken = document.querySelector('meta[name="csrf-token"]').getAttribute("content") || "";
const $ = (id) => document.getElementById(id);
let ringInputsDirty = false;
for (const id of ["ring-seconds", "ring-mib"]) {
  $(id).addEventListener("input", () => { ringInputsDirty = true; });
}
let retentionInputsDirty = false;
$("retention-seconds").addEventListener("input", () => { retentionInputsDirty = true; });

function setStatus(el, text, kind) {
  el.textContent = text;
  el.className = "status-line" + (kind ? " " + kind : "");
}

async function api(path, options = {}) {
  const headers = Object.assign({}, options.headers || {});
  if (options.method && options.method !== "GET") {
    headers["X-CSRF-Token"] = csrfToken;
    headers["Content-Type"] = "application/json";
  }
  const res = await fetch(path, Object.assign({}, options, { headers, credentials: "same-origin" }));
  if (res.status === 401 || res.status === 403) {
    window.location.href = "/login";
    throw new Error("Session expired");
  }
  return res;
}

function fmtBytes(n) {
  if (n < 1024) return n + " B";
  if (n < 1048576) return (n / 1024).toFixed(1) + " KiB";
  return (n / 1048576).toFixed(1) + " MiB";
}

function fmtSeconds(ms) {
  const s = Math.max(0, Math.round(ms / 1000));
  const m = Math.floor(s / 60);
  return m > 0 ? `${m}m ${s % 60}s` : `${s}s`;
}

function fmtTime(ms) {
  return new Date(ms).toLocaleTimeString([], { hour12: false });
}

function fmtRetention(secs) {
  if (!secs) return "no expiry";
  if (secs % 86400 === 0) return `keep ${secs / 86400}d`;
  if (secs % 3600 === 0) return `keep ${secs / 3600}h`;
  if (secs % 60 === 0) return `keep ${secs / 60}m`;
  return `keep ${secs}s`;
}

function el(tag, className, text) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

function renderJobs(jobs) {
  const list = $("job-list");
  list.replaceChildren();
  $("job-count").textContent = String(jobs.length);
  if (!jobs.length) {
    list.appendChild(el("li", "empty", "No jobs yet"));
    return;
  }
  for (const job of jobs.slice(0, 10)) {
    const li = el("li");
    const main = el("div", "item-main");
    const title = el("div", "item-title", job.filename || (job.label ? "Persist: " + job.label : "Persist clip"));
    main.appendChild(title);
    const meta = [
      fmtTime(job.started_at_ms),
      job.requested_secs ? `last ${job.requested_secs}s` : "entire ring",
      job.status === "done" ? `${job.frames} frames · ${fmtBytes(job.size_bytes)}` : "",
      job.error ? job.error.slice(0, 120) : "",
    ].filter(Boolean).join(" · ");
    main.appendChild(el("div", "item-meta", meta));
    li.appendChild(main);
    li.appendChild(el("span", "pill " + job.status, job.status));
    list.appendChild(li);
  }
}

function renderRecordings(recordings) {
  const list = $("rec-list");
  list.replaceChildren();
  $("rec-count").textContent = String(recordings.length);
  if (!recordings.length) {
    list.appendChild(el("li", "empty", "No recordings yet"));
    return;
  }
  for (const rec of recordings) {
    const li = el("li");
    const main = el("div", "item-main");
    main.appendChild(el("div", "item-title", rec.name));
    main.appendChild(el("div", "item-meta",
      `${fmtTime(rec.created_at_ms)} · ${fmtSeconds(rec.duration_ms)} · ${rec.frames} frames · ${fmtBytes(rec.size_bytes)}`));
    li.appendChild(main);
    const actions = el("div", "item-actions");
    const play = el("button", "btn play-btn", "Play");
    play.type = "button";
    play.addEventListener("click", () => openPlayer(rec.name));
    const dl = el("a", "btn save-btn", "Save");
    dl.href = "/api/recordings/" + encodeURIComponent(rec.name);
    dl.setAttribute("download", rec.name);
    const del = el("button", "btn danger delete-btn", "Delete");
    del.type = "button";
    del.addEventListener("click", () => deleteRecording(rec.name));
    actions.append(play, dl, del);
    li.appendChild(actions);
    list.appendChild(li);
  }
}

function openPlayer(name) {
  $("player-title").textContent = name;
  $("player-video").src = "/api/recordings/" + encodeURIComponent(name);
  $("player-dialog").showModal();
}

$("player-close").addEventListener("click", () => {
  $("player-video").pause();
  $("player-video").removeAttribute("src");
  $("player-dialog").close();
});

async function deleteRecording(name) {
  if (!window.confirm("Delete " + name + "?")) return;
  const res = await api("/api/recordings/" + encodeURIComponent(name), { method: "DELETE" });
  if (!res.ok) window.alert("Delete failed: " + res.status);
  else refresh();
}

async function deleteAllRecordings() {
  const count = Number($("rec-count").textContent) || 0;
  if (!count) return;
  if (!window.confirm("Delete all " + count + " recording" + (count === 1 ? "" : "s") + "? This cannot be undone.")) return;
  const btn = $("delete-all-btn");
  btn.disabled = true;
  try {
    const res = await api("/api/recordings", { method: "DELETE" });
    const body = await res.json();
    setStatus($("retention-msg"),
      res.ok ? `Deleted ${body.deleted} recording(s)` : (body.error || "Delete failed"),
      res.ok ? "ok" : "err");
    if (res.ok) refresh();
  } catch (err) {
    setStatus($("retention-msg"), String(err), "err");
  } finally {
    btn.disabled = false;
  }
}

$("delete-all-btn").addEventListener("click", deleteAllRecordings);

$("retention-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const btn = $("retention-btn");
  btn.disabled = true;
  const secs = Number($("retention-seconds").value);
  try {
    const res = await api("/api/retention", {
      method: "POST",
      body: JSON.stringify({ retention_secs: secs }),
    });
    const body = await res.json();
    setStatus($("retention-msg"), res.ok
      ? (secs > 0 ? `Auto-delete after ${secs}s · ${body.pruned} expired removed` : "Expiration disabled")
      : (body.error || "Rejected"), res.ok ? "ok" : "err");
    if (res.ok) retentionInputsDirty = false;
    refresh();
  } catch (err) {
    setStatus($("retention-msg"), String(err), "err");
  } finally {
    btn.disabled = false;
  }
});

async function refresh() {
  try {
    const res = await api("/api/status");
    if (!res.ok) return;
    const data = await res.json();
    const ring = data.ring;
    const video = data.video;

    $("clock").textContent = fmtTime(data.server_time_ms);
    $("user").textContent = data.username;
    $("live-format").textContent = `${video.width}×${video.height} ${video.fourcc} · ${video.fps} fps`;
    const age = data.server_time_ms - video.last_frame_ts_ms;
    const stale = age > 4000;
    $("live-dot").className = "brand-dot" + (stale ? " off" : "");
    $("live-state").textContent = stale ? "NO SIGNAL" : "LIVE";
    $("live-state").parentElement.className = "viewer-overlay" + (stale ? " stale" : "");

    const pct = Math.min(100, Math.max(0, ring.utilization_pct));
    $("mem-text").textContent = `${fmtBytes(ring.bytes)} / ${fmtBytes(ring.max_bytes)} (${pct.toFixed(1)}%)`;
    $("mem-bar").style.width = pct.toFixed(1) + "%";
    $("mem-bar").dataset.level = pct >= 85 ? "high" : pct >= 65 ? "warn" : "ok";
    $("ring-compression").textContent = "audio " + ring.audio_compression;
    $("stat-coverage").textContent = `${fmtSeconds(ring.duration_ms)} / ${fmtSeconds(ring.max_duration_ms)}`;
    $("stat-frames").textContent = String(ring.video_frames);
    $("stat-audio").textContent = String(ring.audio_chunks);
    $("stat-dropped").textContent = String(ring.dropped);

    $("src-device").textContent = video.card || video.device;
    $("src-format").textContent = `${video.fourcc} · ${video.device}`;
    $("src-jpeg").textContent = video.jpeg_source + " (" + fmtBytes(ring.video_bytes / Math.max(1, ring.video_frames)) + "/frame)";
    $("src-audio").textContent = data.audio
      ? `${data.audio.device} · ${data.audio.rate} Hz · ${data.audio.channels}ch · ${data.audio.compression}`
      : "disabled / unavailable";
    $("src-errors").textContent = `${video.frames} / ${video.errors + data.audio_errors}`;

    if (!ringInputsDirty) {
      $("ring-seconds").value = String(Math.round(ring.max_duration_ms / 1000));
      $("ring-mib").value = String(Math.round(ring.max_bytes / 1048576));
    }
    $("retention-pill").textContent = fmtRetention(data.retention_secs);
    if (!retentionInputsDirty) $("retention-seconds").value = String(data.retention_secs);
    renderJobs(data.jobs);
    renderRecordings(data.recordings);
  } catch (e) {
    if (e.message !== "Session expired") console.error(e);
  }
}

$("persist-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const btn = $("persist-btn");
  btn.disabled = true;
  setStatus($("persist-msg"), "Starting export…");
  const seconds = $("persist-seconds").value;
  try {
    const res = await api("/api/persist", {
      method: "POST",
      body: JSON.stringify({
        duration_secs: seconds ? Number(seconds) : null,
        label: $("persist-label").value || null,
      }),
    });
    const body = await res.json();
    if (!res.ok) {
      setStatus($("persist-msg"), body.error || "Persist failed", "err");
    } else {
      setStatus($("persist-msg"), "Queued job " + body.id.slice(0, 8), "ok");
      $("persist-label").value = "";
      refresh();
    }
  } catch (err) {
    setStatus($("persist-msg"), String(err), "err");
  } finally {
    btn.disabled = false;
  }
});

$("ring-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const btn = $("ring-btn");
  btn.disabled = true;
  try {
    const res = await api("/api/ring", {
      method: "POST",
      body: JSON.stringify({
        duration_secs: Number($("ring-seconds").value),
        max_bytes: Math.round(Number($("ring-mib").value) * 1048576),
      }),
    });
    const body = await res.json();
    setStatus($("ring-msg"), res.ok ? "Limits applied" : (body.error || "Rejected"), res.ok ? "ok" : "err");
    if (res.ok) ringInputsDirty = false;
    refresh();
  } catch (err) {
    setStatus($("ring-msg"), String(err), "err");
  } finally {
    btn.disabled = false;
  }
});

$("logout-btn").addEventListener("click", async () => {
  await api("/logout", { method: "POST" });
  window.location.href = "/login";
});

$("live-img").addEventListener("error", () => {
  $("live-state").textContent = "STREAM OFFLINE";
  $("live-state").parentElement.className = "viewer-overlay stale";
});

refresh();
setInterval(refresh, 2000);
