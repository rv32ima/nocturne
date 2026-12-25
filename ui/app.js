const DAYS = ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"];
const DAY_SHORT = { monday: "Mon", tuesday: "Tue", wednesday: "Wed", thursday: "Thu", friday: "Fri", saturday: "Sat", sunday: "Sun" };

const MIN_F = 55;
const MAX_F = 110;
const ARC_START_DEG = 140;
const ARC_SWEEP_DEG = 260;

let state = null;
let activeView = "bedside";
let mobileSide = "left";
let schedSide = "left";
let schedDay = currentWeekdayKey();
let schedDraft = null;
let draggingSide = null;
let toastTimer = null;

function currentWeekdayKey() {
  const map = ["sunday", "monday", "tuesday", "wednesday", "thursday", "friday", "saturday"];
  return map[new Date().getDay()];
}

function fToC(f) { return (f - 32) * 5 / 9; }
function fmtTemp(f, decimals = 0) {
  if (f == null || Number.isNaN(f)) return "--";
  const unit = state?.config?.temperature_unit || "fahrenheit";
  const val = unit === "celsius" ? fToC(f) : f;
  return `${val.toFixed(decimals)}°`;
}
function unitLabel() {
  return (state?.config?.temperature_unit || "fahrenheit") === "celsius" ? "°C" : "°F";
}

function thermalColors(tempF) {
  const t = Math.max(0, Math.min(1, (tempF - MIN_F) / (MAX_F - MIN_F)));
  if (t < 0.42) {
    return { accent: "#38bdf8", aura: "rgba(56, 189, 248, 0.22)", stroke: "#38bdf8" };
  }
  if (t < 0.56) {
    return { accent: "#94a3b8", aura: "rgba(148, 163, 184, 0.16)", stroke: "#cbd5e1" };
  }
  if (t < 0.85) {
    return { accent: "#f59e0b", aura: "rgba(245, 158, 11, 0.24)", stroke: "#f59e0b" };
  }
  return { accent: "#fb7185", aura: "rgba(251, 113, 133, 0.25)", stroke: "#fb7185" };
}

function polar(cx, cy, r, deg) {
  const rad = (deg * Math.PI) / 180;
  return { x: cx + r * Math.cos(rad), y: cy + r * Math.sin(rad) };
}

function arcPath(cx, cy, r, startDeg, endDeg) {
  const s = polar(cx, cy, r, startDeg);
  const e = polar(cx, cy, r, endDeg);
  const large = endDeg - startDeg > 180 ? 1 : 0;
  return `M ${s.x.toFixed(2)} ${s.y.toFixed(2)} A ${r} ${r} 0 ${large} 1 ${e.x.toFixed(2)} ${e.y.toFixed(2)}`;
}

function tempToAngle(tempF) {
  const t = Math.max(0, Math.min(1, (tempF - MIN_F) / (MAX_F - MIN_F)));
  return ARC_START_DEG + t * ARC_SWEEP_DEG;
}

function angleToTemp(deg) {
  let rel = (deg - ARC_START_DEG + 360) % 360;
  if (rel > ARC_SWEEP_DEG + 50) rel = 0;
  if (rel > ARC_SWEEP_DEG) rel = ARC_SWEEP_DEG;
  return Math.round(MIN_F + (rel / ARC_SWEEP_DEG) * (MAX_F - MIN_F));
}

function toast(msg) {
  const el = document.getElementById("toast");
  el.textContent = msg;
  el.classList.add("show");
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => el.classList.remove("show"), 2000);
}

async function api(path, method = "POST", body = undefined) {
  const opts = { method, headers: {} };
  if (body !== undefined) {
    opts.headers["Content-Type"] = "application/json";
    opts.body = JSON.stringify(body);
  }
  const res = await fetch(path, opts);
  if (!res.ok) throw new Error(`HTTP ${res.status}`);
  if (res.status === 204) return null;
  const data = await res.json();
  if (data && data.hardware) {
    state = data;
    render();
  }
  return data;
}

// Convert HH:MM to overnight axis [20:00 .. 12:00] -> minutes from 20:00 (0..960)
function hhmmToNightMin(hhmm) {
  const [h, m] = (hhmm || "22:00").split(":").map(Number);
  const mins = h * 60 + m;
  return mins >= 12 * 60 ? mins - 20 * 60 : mins + 4 * 60;
}

function buildOvernightPoints(sched) {
  if (!sched) return [];
  const pts = [{ time: sched.power_on, temp_f: sched.on_temp_f, kind: "on" }];
  for (const p of sched.points || []) {
    pts.push({ time: p.time, temp_f: p.temp_f, kind: "pt" });
  }
  pts.sort((a, b) => hhmmToNightMin(a.time) - hhmmToNightMin(b.time));
  const lastTemp = pts.length ? pts[pts.length - 1].temp_f : sched.on_temp_f;
  pts.push({ time: sched.power_off, temp_f: lastTemp, kind: "off" });
  return pts;
}

function renderMiniCurveSvg(sched, accent) {
  const pts = buildOvernightPoints(sched);
  if (!pts.length) return "";
  const w = 320, h = 58, padX = 10, padY = 8;
  const mapX = (hhmm) => {
    const m = Math.max(0, Math.min(960, hhmmToNightMin(hhmm)));
    return padX + (m / 960) * (w - padX * 2);
  };
  const mapY = (f) => {
    const t = Math.max(0, Math.min(1, (f - MIN_F) / (MAX_F - MIN_F)));
    return (h - padY) - t * (h - padY * 2);
  };

  let d = "";
  pts.forEach((p, i) => {
    const x = mapX(p.time);
    const y = mapY(p.temp_f);
    if (i === 0) d += `M ${x.toFixed(1)} ${y.toFixed(1)}`;
    else d += ` L ${x.toFixed(1)} ${mapY(pts[i - 1].temp_f).toFixed(1)} L ${x.toFixed(1)} ${y.toFixed(1)}`;
  });

  const now = new Date();
  const nowStr = `${String(now.getHours()).padStart(2, "0")}:${String(now.getMinutes()).padStart(2, "0")}`;
  const nowMin = hhmmToNightMin(nowStr);
  const nowLine = nowMin >= 0 && nowMin <= 960
    ? `<line x1="${mapX(nowStr).toFixed(1)}" y1="2" x2="${mapX(nowStr).toFixed(1)}" y2="${h - 2}" stroke="rgba(255,255,255,0.45)" stroke-dasharray="2 3" stroke-width="1"/>`
    : "";

  const alarmMark = sched.alarm?.enabled
    ? `<circle cx="${mapX(sched.alarm.time).toFixed(1)}" cy="${mapY(pts[pts.length - 1].temp_f).toFixed(1)}" r="3.5" fill="#fbbf24"/>`
    : "";

  const dots = pts.slice(0, -1).map((p) =>
    `<circle cx="${mapX(p.time).toFixed(1)}" cy="${mapY(p.temp_f).toFixed(1)}" r="2.5" fill="${accent}"/>`
  ).join("");

  return `
    <svg viewBox="0 0 ${w} ${h}" preserveAspectRatio="none">
      <line x1="${padX}" y1="${mapY(82.5).toFixed(1)}" x2="${w - padX}" y2="${mapY(82.5).toFixed(1)}" stroke="rgba(255,255,255,0.06)" stroke-dasharray="3 4"/>
      <path d="${d}" fill="none" stroke="${accent}" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" opacity="0.88"/>
      ${dots}
      ${alarmMark}
      ${nowLine}
    </svg>
  `;
}

function renderZoneCard(side) {
  const card = document.getElementById(`card-${side}`);
  const rt = state[side];
  const cfg = state.config[side];
  const colors = thermalColors(rt.target_temp_f);

  card.classList.toggle("is-off", !rt.is_on);
  card.classList.toggle("mobile-hidden", side !== mobileSide);
  card.style.setProperty("--aura", colors.aura);
  card.style.setProperty("--accent", colors.accent);

  const cx = 124, cy = 124, r = 98;
  const targetAng = tempToAngle(rt.target_temp_f);
  const knob = polar(cx, cy, r, targetAng);
  const trackD = arcPath(cx, cy, r, ARC_START_DEG, ARC_START_DEG + ARC_SWEEP_DEG);
  const activeD = arcPath(cx, cy, r, ARC_START_DEG, Math.max(ARC_START_DEG + 1, targetAng));

  let currMarker = "";
  if (rt.current_temp_f != null) {
    const cAng = tempToAngle(rt.current_temp_f);
    const p1 = polar(cx, cy, r - 11, cAng);
    const p2 = polar(cx, cy, r + 11, cAng);
    currMarker = `<line x1="${p1.x.toFixed(1)}" y1="${p1.y.toFixed(1)}" x2="${p2.x.toFixed(1)}" y2="${p2.y.toFixed(1)}" stroke="rgba(221,228,238,0.65)" stroke-width="2" stroke-linecap="round"/>`;
  }

  let ticks = "";
  for (let f = MIN_F; f <= MAX_F; f += 5) {
    const a = tempToAngle(f);
    const major = f % 10 === 0;
    const p1 = polar(cx, cy, r - (major ? 16 : 13), a);
    const p2 = polar(cx, cy, r - 10, a);
    ticks += `<line x1="${p1.x.toFixed(1)}" y1="${p1.y.toFixed(1)}" x2="${p2.x.toFixed(1)}" y2="${p2.y.toFixed(1)}" stroke="rgba(255,255,255,${major ? 0.18 : 0.08})" stroke-width="1"/>`;
  }

  let statusWord = "Standby";
  if (rt.is_on) {
    if (rt.current_temp_f != null) {
      const diff = rt.target_temp_f - rt.current_temp_f;
      statusWord = diff > 1.2 ? "Warming" : diff < -1.2 ? "Cooling" : "Holding";
    } else {
      statusWord = "Active";
    }
  }

  const waterSub = rt.current_temp_f != null
    ? `water ${fmtTemp(rt.current_temp_f, 1)}`
    : "water --";

  const dayKey = currentWeekdayKey();
  const todaySched = cfg.schedules?.[dayKey];
  const alarmStr = todaySched?.alarm?.enabled ? `alarm ${todaySched.alarm.time}` : "no alarm";
  const hrHtml = rt.present && rt.heart_rate_bpm
    ? `<span class="hr-readout">${Math.round(rt.heart_rate_bpm)} bpm</span>`
    : "";

  const mockHtml = state.mock_mode ? `
    <div class="mock-bar">
      <button class="pill-btn" data-act="mock-pres" data-side="${side}">${rt.present ? "Sim Leave Bed" : "Sim Get In Bed"}</button>
      <button class="pill-btn" data-act="mock-tap" data-side="${side}" data-taps="2">2× Tap</button>
      <button class="pill-btn" data-act="mock-tap" data-side="${side}" data-taps="3">3× Tap</button>
      <button class="pill-btn" data-act="mock-tap" data-side="${side}" data-taps="4">4× Tap</button>
    </div>` : "";

  card.innerHTML = `
    <div class="zone-head">
      <div class="zone-title-wrap">
        <span class="zone-name">${cfg.name}</span>
        <span class="presence-badge ${rt.present ? "occupied" : ""}">
          <span class="pulse-dot"></span>
          <span>${rt.present ? "In bed" : "Empty"}</span>
          ${hrHtml}
        </span>
      </div>
      <button class="pill-btn ${cfg.away ? "active" : ""}" data-act="away" data-side="${side}">
        ${cfg.away ? "Away" : "Home"}
      </button>
    </div>

    <div class="dial-wrap" data-dial-side="${side}">
      <svg class="dial-svg" viewBox="0 0 248 248">
        ${ticks}
        <path d="${trackD}" fill="none" stroke="rgba(255,255,255,0.08)" stroke-width="10" stroke-linecap="round"/>
        <path d="${activeD}" fill="none" stroke="${rt.is_on ? colors.stroke : "rgba(148,163,184,0.28)"}" stroke-width="10" stroke-linecap="round"/>
        ${currMarker}
        <circle cx="${knob.x.toFixed(1)}" cy="${knob.y.toFixed(1)}" r="12" fill="#090b0f" stroke="${rt.is_on ? colors.stroke : "#6f7a8a"}" stroke-width="3"/>
      </svg>
      <div class="dial-center">
        <div class="dial-state">${statusWord}</div>
        <div class="dial-temp">${fmtTemp(rt.target_temp_f, 0)}</div>
        <div class="dial-sub">${waterSub}</div>
      </div>
    </div>

    <div class="dial-controls">
      <button class="step-btn" data-act="step" data-side="${side}" data-delta="-1" aria-label="Cooler">−</button>
      <button class="power-btn ${rt.is_on ? "on" : ""}" data-act="power" data-side="${side}" aria-label="Toggle power">
        <svg viewBox="0 0 24 24" width="24" height="24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round">
          <path d="M12 3v9"/><path d="M18.36 6.64a9 9 0 1 1-12.73 0"/>
        </svg>
      </button>
      <button class="step-btn" data-act="step" data-side="${side}" data-delta="1" aria-label="Warmer">+</button>
    </div>

    <div class="preset-row">
      <button class="pill-btn" data-act="preset" data-side="${side}" data-temp="66">Cool ${fmtTemp(66)}</button>
      <button class="pill-btn" data-act="preset" data-side="${side}" data-temp="82">Neutral ${fmtTemp(82)}</button>
      <button class="pill-btn" data-act="preset" data-side="${side}" data-temp="108">Toast ${fmtTemp(108)}</button>
      ${rt.alarm_ringing
        ? `<button class="pill-btn alarm-hot" data-act="dismiss" data-side="${side}">Dismiss Alarm</button>`
        : `<button class="pill-btn" data-act="vibrate" data-side="${side}">Pulse</button>`
      }
    </div>

    <div class="mini-curve">
      <div class="mini-curve-head">
        <span>tonight · ${todaySched?.enabled ? `${todaySched.power_on} → ${todaySched.power_off}` : "schedule off"}</span>
        <span>${alarmStr}</span>
      </div>
      ${renderMiniCurveSvg(todaySched, colors.stroke)}
    </div>

    ${mockHtml}
  `;

  attachDialDrag(card.querySelector(".dial-wrap"), side);
}

function attachDialDrag(el, side) {
  if (!el) return;
  const updateFromEvent = (e, commit) => {
    const rect = el.getBoundingClientRect();
    const cx = rect.left + rect.width / 2;
    const cy = rect.top + rect.height / 2;
    const pt = e.touches ? e.touches[0] : e;
    const deg = (Math.atan2(pt.clientY - cy, pt.clientX - cx) * 180 / Math.PI + 360) % 360;
    const newF = angleToTemp(deg);
    if (state[side].target_temp_f !== newF) {
      state[side].target_temp_f = newF;
      state[side].is_on = true;
      renderZoneCard(side);
    }
    if (commit) {
      api(`/api/side/${side}/thermal`, "POST", { is_on: true, target_temp_f: newF }).catch(() => {});
    }
  };

  el.onpointerdown = (e) => {
    draggingSide = side;
    el.setPointerCapture(e.pointerId);
    updateFromEvent(e, false);
  };
  el.onpointermove = (e) => {
    if (draggingSide === side) updateFromEvent(e, false);
  };
  el.onpointerup = (e) => {
    if (draggingSide === side) {
      draggingSide = null;
      updateFromEvent(e, true);
    }
  };
}

function renderScheduleView() {
  if (!state) return;
  document.getElementById("sched-side-left").textContent = state.config.left.name;
  document.getElementById("sched-side-right").textContent = state.config.right.name;
  document.querySelectorAll("#sched-side-seg .seg").forEach((b) => {
    b.classList.toggle("active", b.dataset.side === schedSide);
  });

  const pills = document.getElementById("sched-day-pills");
  pills.innerHTML = DAYS.map((d) =>
    `<button class="day-pill ${d === schedDay ? "active" : ""}" data-day="${d}">${DAY_SHORT[d]}</button>`
  ).join("");

  if (!schedDraft) {
    schedDraft = structuredClone(state.config[schedSide].schedules[schedDay]);
  }
  renderScheduleCurveSvg(schedDraft);

  const ed = document.getElementById("sched-editor");
  const ptsHtml = (schedDraft.points || []).map((p, idx) => `
    <div class="point-row">
      <input type="time" value="${p.time}" data-pt-time="${idx}" />
      <input type="number" min="55" max="110" step="1" value="${Math.round(p.temp_f)}" data-pt-temp="${idx}" />
      <span style="color:var(--ink-muted);font-size:12px;">°F</span>
      <button class="btn btn-ghost btn-sm" data-del-pt="${idx}">×</button>
    </div>
  `).join("");

  ed.innerHTML = `
    <div class="subcard">
      <div class="subcard-title">
        <span>Thermal Window</span>
        <label style="display:flex;align-items:center;gap:6px;text-transform:none;">
          <input type="checkbox" id="ed-enabled" ${schedDraft.enabled ? "checked" : ""}/> Enabled
        </label>
      </div>
      <div class="field-row"><label>Bedtime Power On</label><input type="time" id="ed-on" value="${schedDraft.power_on}"/></div>
      <div class="field-row"><label>Bedtime Temp (°F)</label><input type="number" id="ed-on-temp" min="55" max="110" value="${Math.round(schedDraft.on_temp_f)}"/></div>
      <div class="field-row"><label>Morning Power Off</label><input type="time" id="ed-off" value="${schedDraft.power_off}"/></div>
      <div class="subcard-title" style="margin-top:6px;">
        <span>Curve Steps</span>
        <button class="btn btn-ghost btn-sm" id="btn-add-pt">+ Step</button>
      </div>
      ${ptsHtml || `<div style="color:var(--ink-dim);font-size:12px;">No intermediate steps</div>`}
    </div>

    <div class="subcard">
      <div class="subcard-title">
        <span>Vibration Wake Alarm</span>
        <label style="display:flex;align-items:center;gap:6px;text-transform:none;">
          <input type="checkbox" id="ed-alarm-en" ${schedDraft.alarm.enabled ? "checked" : ""}/> Enabled
        </label>
      </div>
      <div class="field-row"><label>Alarm Time</label><input type="time" id="ed-alarm-time" value="${schedDraft.alarm.time}"/></div>
      <div class="field-row">
        <label>Intensity (<span id="ed-int-val">${schedDraft.alarm.intensity}%</span>)</label>
        <input type="range" id="ed-alarm-int" min="10" max="100" value="${schedDraft.alarm.intensity}"/>
      </div>
      <div class="field-row">
        <label>Pattern</label>
        <select id="ed-alarm-pat">
          <option value="single" ${schedDraft.alarm.pattern === "single" ? "selected" : ""}>Single</option>
          <option value="double" ${schedDraft.alarm.pattern === "double" ? "selected" : ""}>Double</option>
        </select>
      </div>
      <div class="field-row"><label>Duration (sec)</label><input type="number" id="ed-alarm-dur" min="5" max="300" value="${schedDraft.alarm.duration_secs}"/></div>
      <div class="field-row"><label>Warm-up Temp (°F)</label><input type="number" id="ed-alarm-temp" min="55" max="110" value="${Math.round(schedDraft.alarm.temp_f ?? 82)}"/></div>
      <button class="btn btn-ghost btn-sm" id="btn-test-alarm" style="align-self:flex-start;margin-top:4px;">Test Vibration (3s)</button>
    </div>
  `;

  // Bind live edits to schedDraft + SVG redraw
  const sync = () => {
    schedDraft.enabled = document.getElementById("ed-enabled").checked;
    schedDraft.power_on = document.getElementById("ed-on").value;
    schedDraft.on_temp_f = Number(document.getElementById("ed-on-temp").value) || 70;
    schedDraft.power_off = document.getElementById("ed-off").value;
    schedDraft.alarm.enabled = document.getElementById("ed-alarm-en").checked;
    schedDraft.alarm.time = document.getElementById("ed-alarm-time").value;
    schedDraft.alarm.intensity = Number(document.getElementById("ed-alarm-int").value);
    document.getElementById("ed-int-val").textContent = `${schedDraft.alarm.intensity}%`;
    schedDraft.alarm.pattern = document.getElementById("ed-alarm-pat").value;
    schedDraft.alarm.duration_secs = Number(document.getElementById("ed-alarm-dur").value) || 60;
    schedDraft.alarm.temp_f = Number(document.getElementById("ed-alarm-temp").value) || 82;
    ed.querySelectorAll("[data-pt-time]").forEach((inp) => {
      schedDraft.points[Number(inp.dataset.ptTime)].time = inp.value;
    });
    ed.querySelectorAll("[data-pt-temp]").forEach((inp) => {
      schedDraft.points[Number(inp.dataset.ptTemp)].temp_f = Number(inp.value) || 82;
    });
    renderScheduleCurveSvg(schedDraft);
  };
  ed.querySelectorAll("input, select").forEach((el) => el.addEventListener("input", sync));
  document.getElementById("btn-add-pt").onclick = () => {
    schedDraft.points.push({ time: "04:00", temp_f: 76 });
    renderScheduleView();
  };
  ed.querySelectorAll("[data-del-pt]").forEach((btn) => {
    btn.onclick = () => {
      schedDraft.points.splice(Number(btn.dataset.delPt), 1);
      renderScheduleView();
    };
  });
  document.getElementById("btn-test-alarm").onclick = () => {
    api(`/api/side/${schedSide}/vibrate`, "POST", {
      intensity: schedDraft.alarm.intensity,
      pattern: schedDraft.alarm.pattern,
      duration_secs: 3,
    }).then(() => toast("Vibration pulse sent"));
  };
}

function renderScheduleCurveSvg(sched) {
  const svg = document.getElementById("sched-curve-svg");
  const pts = buildOvernightPoints(sched);
  const w = 640, h = 210, padL = 44, padR = 20, padT = 22, padB = 30;
  const mapX = (hhmm) => padL + (Math.max(0, Math.min(960, hhmmToNightMin(hhmm))) / 960) * (w - padL - padR);
  const mapY = (f) => (h - padB) - ((Math.max(MIN_F, Math.min(MAX_F, f)) - MIN_F) / (MAX_F - MIN_F)) * (h - padT - padB);

  const gridTemps = [60, 75, 90, 105];
  const hGrid = gridTemps.map((f) => {
    const y = mapY(f).toFixed(1);
    return `
      <line x1="${padL}" y1="${y}" x2="${w - padR}" y2="${y}" stroke="rgba(255,255,255,0.06)"/>
      <text x="${padL - 8}" y="${Number(y) + 4}" text-anchor="end" fill="#6f7a8a" font-family="var(--font-mono)" font-size="10">${fmtTemp(f)}</text>
    `;
  }).join("");

  const gridTimes = ["20:00", "22:00", "00:00", "02:00", "04:00", "06:00", "08:00", "10:00", "12:00"];
  const vGrid = gridTimes.map((t) => {
    const x = mapX(t).toFixed(1);
    return `
      <line x1="${x}" y1="${padT}" x2="${x}" y2="${h - padB}" stroke="rgba(255,255,255,0.04)"/>
      <text x="${x}" y="${h - 10}" text-anchor="middle" fill="#6f7a8a" font-family="var(--font-mono)" font-size="10">${t}</text>
    `;
  }).join("");

  let lineD = "";
  let fillD = "";
  pts.forEach((p, i) => {
    const x = mapX(p.time);
    const y = mapY(p.temp_f);
    if (i === 0) {
      lineD += `M ${x.toFixed(1)} ${y.toFixed(1)}`;
      fillD += `M ${x.toFixed(1)} ${(h - padB).toFixed(1)} L ${x.toFixed(1)} ${y.toFixed(1)}`;
    } else {
      const py = mapY(pts[i - 1].temp_f);
      lineD += ` L ${x.toFixed(1)} ${py.toFixed(1)} L ${x.toFixed(1)} ${y.toFixed(1)}`;
      fillD += ` L ${x.toFixed(1)} ${py.toFixed(1)} L ${x.toFixed(1)} ${y.toFixed(1)}`;
    }
    if (i === pts.length - 1) {
      fillD += ` L ${x.toFixed(1)} ${(h - padB).toFixed(1)} Z`;
    }
  });

  const nodes = pts.slice(0, -1).map((p) => {
    const x = mapX(p.time);
    const y = mapY(p.temp_f);
    const col = thermalColors(p.temp_f).stroke;
    return `
      <circle cx="${x.toFixed(1)}" cy="${y.toFixed(1)}" r="5" fill="#040507" stroke="${col}" stroke-width="2.5"/>
      <text x="${x.toFixed(1)}" y="${(y - 10).toFixed(1)}" text-anchor="middle" fill="#dde4ee" font-family="var(--font-mono)" font-size="10">${fmtTemp(p.temp_f)}</text>
    `;
  }).join("");

  const alarmEl = sched.alarm?.enabled ? (() => {
    const ax = mapX(sched.alarm.time).toFixed(1);
    return `
      <line x1="${ax}" y1="${padT}" x2="${ax}" y2="${h - padB}" stroke="#fbbf24" stroke-dasharray="3 3" stroke-width="1.2"/>
      <text x="${ax}" y="${padT - 6}" text-anchor="middle" fill="#fbbf24" font-family="var(--font-mono)" font-size="10">alarm ${sched.alarm.time}</text>
    `;
  })() : "";

  svg.innerHTML = `
    <defs>
      <linearGradient id="curveGrad" x1="0" y1="1" x2="0" y2="0">
        <stop offset="0%" stop-color="#38bdf8"/>
        <stop offset="52%" stop-color="#94a3b8"/>
        <stop offset="80%" stop-color="#f59e0b"/>
        <stop offset="100%" stop-color="#fb7185"/>
      </linearGradient>
      <linearGradient id="curveFill" x1="0" y1="0" x2="0" y2="1">
        <stop offset="0%" stop-color="rgba(245,158,11,0.16)"/>
        <stop offset="100%" stop-color="rgba(56,189,248,0.02)"/>
      </linearGradient>
    </defs>
    ${hGrid}
    ${vGrid}
    <path d="${fillD}" fill="url(#curveFill)"/>
    <path d="${lineD}" fill="none" stroke="url(#curveGrad)" stroke-width="2.6" stroke-linejoin="round"/>
    ${alarmEl}
    ${nodes}
  `;
}

function renderHardwareView() {
  if (!state) return;
  const hw = state.hardware;

  // Vitals
  document.getElementById("panel-vitals").innerHTML = `
    <div class="panel-title"><span>Thermal & Hub Vitals</span><span>uptime ${Math.floor(state.uptime_secs / 60)}m</span></div>
    <div class="metrics-grid">
      <div class="metric-box"><div class="metric-label">${state.config.left.name} Loop</div><div class="metric-val">${state.left.current_temp_c != null ? state.left.current_temp_c.toFixed(2) + " °C" : "--"}</div></div>
      <div class="metric-box"><div class="metric-label">${state.config.right.name} Loop</div><div class="metric-val">${state.right.current_temp_c != null ? state.right.current_temp_c.toFixed(2) + " °C" : "--"}</div></div>
      <div class="metric-box"><div class="metric-label">Heatsink</div><div class="metric-val">${hw.heatsink_c != null ? hw.heatsink_c.toFixed(1) + " °C" : "--"}</div></div>
      <div class="metric-box"><div class="metric-label">Hub Dew Point</div><div class="metric-val">${hw.condensation ? hw.condensation.dew_point_c.toFixed(1) + " °C" : "--"}</div></div>
      <div class="metric-box"><div class="metric-label">Top / Bottom Fan</div><div class="metric-val">${hw.top_fan_rpm ?? "--"} / ${hw.bottom_fan_rpm ?? "--"}</div></div>
      <div class="metric-box"><div class="metric-label">Solenoid</div><div class="metric-val">${hw.solenoid_amps != null ? (hw.solenoid_amps * 1000).toFixed(2) + " mA" : "--"}</div></div>
    </div>
  `;

  // Water & Priming
  const cw = hw.capwater;
  let cwPct = 50;
  if (cw && cw.empty != null && cw.full != null && cw.empty !== cw.full) {
    cwPct = Math.max(0, Math.min(100, ((cw.empty - cw.raw) / (cw.empty - cw.full)) * 100));
  }
  document.getElementById("panel-water").innerHTML = `
    <div class="panel-title"><span>Water & Priming</span><span>${hw.priming ? "PRIMING" : hw.water_tank_present === false ? "LOW / REMOVED" : "OK"}</span></div>
    <div class="metric-box">
      <div class="metric-label">[capwater] raw capacitive sensor</div>
      <div class="metric-val">${cw ? cw.raw.toFixed(4) : "waiting for MCU sample…"}</div>
      ${cw ? `
        <div class="capwater-bar"><div class="capwater-marker" style="left:${cwPct.toFixed(1)}%"></div></div>
        <div style="display:flex;justify-content:space-between;font-family:var(--font-mono);font-size:10px;color:var(--ink-muted);">
          <span>empty ${cw.empty?.toFixed(2) ?? "--"}</span><span>full ${cw.full?.toFixed(2) ?? "--"}</span>
        </div>` : ""}
    </div>
    <div class="field-row">
      <label>Daily Prime</label>
      <div style="display:flex;gap:8px;align-items:center;">
        <input type="checkbox" id="hw-prime-en" ${state.config.prime.enabled ? "checked" : ""}/>
        <input type="time" id="hw-prime-time" value="${state.config.prime.time}"/>
        <button class="btn btn-ghost btn-sm" id="btn-save-prime">Save</button>
      </div>
    </div>
    <button class="btn btn-primary" id="btn-prime-now" ${hw.priming ? "disabled" : ""}>${hw.priming ? "Priming in Progress…" : "Prime Pod Now"}</button>
  `;
  document.getElementById("btn-prime-now").onclick = () => api("/api/prime").then(() => toast("Prime started"));
  document.getElementById("btn-save-prime").onclick = () => {
    api("/api/prime/config", "PUT", {
      enabled: document.getElementById("hw-prime-en").checked,
      time: document.getElementById("hw-prime-time").value,
    }).then(() => toast("Daily prime updated"));
  };

  // 6-Zone Capacitance
  const maxZone = Math.max(1300, ...hw.cap_zones);
  const minZone = 850;
  const bars = hw.cap_zones.map((z, i) => {
    const pct = Math.max(6, Math.min(100, ((z - minZone) / (maxZone - minZone)) * 100));
    const hot = i < 3 ? state.left.present : state.right.present;
    const lbl = i < 3 ? `L${i + 1}` : `R${i - 2}`;
    return `
      <div class="cap-col">
        <div class="cap-fill ${hot ? "hot" : ""}" style="height:${pct.toFixed(0)}%" title="${z}"></div>
        <div class="cap-lbl">${lbl}</div>
      </div>`;
  }).join("");
  document.getElementById("panel-presence").innerHTML = `
    <div class="panel-title"><span>6-Zone Capacitance</span><span>${hw.cap_calibrating ? "CALIBRATING 10s…" : "LIVE"}</span></div>
    <div class="cap-bars">${bars}</div>
    <button class="btn btn-ghost" id="btn-cal-pres" ${hw.cap_calibrating ? "disabled" : ""}>
      ${hw.cap_calibrating ? "Keep Bed Empty…" : "Calibrate Empty Bed Baseline (10s)"}
    </button>
  `;
  document.getElementById("btn-cal-pres").onclick = () => {
    api("/api/calibrate-presence").then(() => toast("Calibrating empty bed for 10s"));
  };

  // LED
  const rgb = hw.led_rgb || [0, 180, 216];
  const hex = "#" + rgb.map((c) => c.toString(16).padStart(2, "0")).join("");
  document.getElementById("panel-led").innerHTML = `
    <div class="panel-title"><span>Hub RGB LED (IS31FL3194)</span><span>${hw.led_enabled ? "ON" : "OFF"}</span></div>
    <div class="swatch-row">
      ${[["#38bdf8", [56, 189, 248]], ["#f59e0b", [245, 158, 11]], ["#a78bfa", [167, 139, 250]], ["#34d399", [52, 211, 153]], ["#fb7185", [251, 113, 133]]]
        .map(([c, arr]) => `<button class="swatch" style="background:${c}" data-led-rgb="${arr.join(",")}"></button>`).join("")}
      <input type="color" id="hw-led-color" value="${hex}" style="width:32px;height:32px;border:none;background:none;cursor:pointer;"/>
    </div>
    <div class="field-row">
      <label>Brightness (${hw.led_brightness})</label>
      <input type="range" id="hw-led-br" min="1" max="255" value="${hw.led_brightness}"/>
    </div>
    <div style="display:flex;gap:8px;">
      <button class="btn btn-ghost" id="btn-led-toggle">${hw.led_enabled ? "Turn LED Off" : "Turn LED On"}</button>
    </div>
  `;
  const sendLed = (enabled, cArr, br) => api("/api/led", "POST", { mode: enabled ? "manual" : "off", enabled, rgb: cArr, brightness: br });
  document.querySelectorAll("[data-led-rgb]").forEach((b) => {
    b.onclick = () => sendLed(true, b.dataset.ledRgb.split(",").map(Number), Number(document.getElementById("hw-led-br").value));
  });
  document.getElementById("hw-led-color").onchange = (e) => {
    const v = e.target.value;
    const arr = [parseInt(v.slice(1, 3), 16), parseInt(v.slice(3, 5), 16), parseInt(v.slice(5, 7), 16)];
    sendLed(true, arr, Number(document.getElementById("hw-led-br").value));
  };
  document.getElementById("hw-led-br").onchange = (e) => sendLed(true, rgb, Number(e.target.value));
  document.getElementById("btn-led-toggle").onclick = () => sendLed(!hw.led_enabled, rgb, Number(document.getElementById("hw-led-br").value));

  // Tap Gestures summary
  const fmtAct = (a) => {
    if (!a) return "None";
    if (a.action === "temp_delta") return `${a.delta_f > 0 ? "+" : ""}${a.delta_f}°F`;
    if (a.action === "dismiss_or_toggle_power") return "Dismiss / Power";
    return a.action;
  };
  document.getElementById("panel-taps").innerHTML = `
    <div class="panel-title"><span>Cover Tap Gestures (0x40 Haptics)</span></div>
    <div class="metrics-grid">
      ${["left", "right"].map((s) => `
        <div class="metric-box">
          <div class="metric-label">${state.config[s].name}</div>
          <div style="font-family:var(--font-mono);font-size:12px;margin-top:6px;line-height:1.7;color:var(--ink);">
            2× ${fmtAct(state.config[s].taps.double_tap)}<br/>
            3× ${fmtAct(state.config[s].taps.triple_tap)}<br/>
            4× ${fmtAct(state.config[s].taps.quad_tap)}
          </div>
        </div>
      `).join("")}
    </div>
  `;

  // Live MCU Logs
  const logHtml = (state.logs || []).slice().reverse().map((l) => {
    const ts = l.ts.slice(11, 19);
    return `<div class="log-line"><span class="log-ts">${ts}</span><span class="log-src">[${l.source}]</span>${escapeHtml(l.line)}</div>`;
  }).join("");
  document.getElementById("panel-logs").innerHTML = `
    <div class="panel-title"><span>MCU Diagnostic Feed</span><span>${(state.logs || []).length} lines</span></div>
    <div class="log-box">${logHtml || "Waiting for MCU frames…"}</div>
  `;
}

function escapeHtml(s) {
  return s.replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", "\"": "&quot;", "'": "&#39;" }[c]));
}

function renderHeader() {
  if (!state) return;
  document.getElementById("mock-pill").classList.toggle("hidden", !state.mock_mode);
  document.getElementById("dot-frozen").classList.toggle("up", state.hardware.frozen_link);
  document.getElementById("dot-sensor").classList.toggle("up", state.hardware.sensor_link);
  document.getElementById("dot-mqtt").classList.toggle("up", state.hardware.mqtt_connected);

  const water = document.getElementById("chip-water");
  if (state.hardware.priming) {
    water.textContent = "priming…";
    water.className = "chip chip-mock";
  } else if (state.hardware.water_tank_present === false) {
    water.textContent = "water low";
    water.className = "chip chip-err";
  } else if (state.hardware.water_tank_present === true) {
    water.textContent = "water ok";
    water.className = "chip chip-ok";
  } else {
    water.textContent = "water --";
    water.className = "chip";
  }

  const amb = document.getElementById("chip-ambient");
  amb.textContent = state.hardware.ambient ? `room ${fmtTemp(state.hardware.ambient.temp_f, 0)}` : "room --";
  document.getElementById("btn-unit").textContent = unitLabel();
  document.getElementById("tab-left").textContent = state.config.left.name;
  document.getElementById("tab-right").textContent = state.config.right.name;
}

function render() {
  if (!state) return;
  renderHeader();
  if (activeView === "bedside") {
    if (draggingSide !== "left") renderZoneCard("left");
    if (draggingSide !== "right") renderZoneCard("right");
  } else if (activeView === "schedules") {
    if (!schedDraft) renderScheduleView();
  } else if (activeView === "hardware") {
    renderHardwareView();
  }
}

// Global delegated click handlers
document.addEventListener("click", (e) => {
  const btn = e.target.closest("button");
  if (!btn) return;

  if (btn.classList.contains("nav-btn")) {
    activeView = btn.dataset.view;
    document.querySelectorAll(".nav-btn").forEach((b) => b.classList.toggle("active", b === btn));
    document.querySelectorAll(".view").forEach((v) => v.classList.toggle("active", v.id === `view-${activeView}`));
    if (activeView === "schedules") {
      schedDraft = null;
      renderScheduleView();
    } else {
      render();
    }
    return;
  }

  if (btn.classList.contains("side-tab")) {
    mobileSide = btn.dataset.side;
    document.querySelectorAll(".side-tab").forEach((b) => b.classList.toggle("active", b === btn));
    render();
    return;
  }

  if (btn.id === "btn-unit" && state) {
    const next = state.config.temperature_unit === "fahrenheit" ? "celsius" : "fahrenheit";
    api("/api/unit", "POST", { unit: next });
    return;
  }

  if (btn.closest("#sched-side-seg")) {
    schedSide = btn.dataset.side;
    schedDraft = null;
    renderScheduleView();
    return;
  }

  if (btn.classList.contains("day-pill")) {
    schedDay = btn.dataset.day;
    schedDraft = null;
    renderScheduleView();
    return;
  }

  if (btn.id === "btn-save-sched" && schedDraft) {
    api(`/api/side/${schedSide}/schedule/${schedDay}`, "PUT", schedDraft)
      .then(() => toast(`Saved ${DAY_SHORT[schedDay]} schedule`));
    return;
  }

  if (btn.id === "btn-copy-weekdays" && schedDraft) {
    api(`/api/side/${schedSide}/schedule/${schedDay}`, "PUT", schedDraft)
      .then(() => api(`/api/side/${schedSide}/schedule/copy`, "POST", {
        source_day: schedDay,
        target_days: ["monday", "tuesday", "wednesday", "thursday", "friday"],
      }))
      .then(() => toast("Copied to Mon–Fri"));
    return;
  }

  if (btn.id === "btn-copy-all" && schedDraft) {
    api(`/api/side/${schedSide}/schedule/${schedDay}`, "PUT", schedDraft)
      .then(() => api(`/api/side/${schedSide}/schedule/copy`, "POST", {
        source_day: schedDay,
        target_days: DAYS,
      }))
      .then(() => toast("Copied to all 7 days"));
    return;
  }

  const act = btn.dataset.act;
  const side = btn.dataset.side;
  if (!act || !side || !state) return;

  if (navigator.vibrate) navigator.vibrate(8);

  if (act === "step") {
    const delta = Number(btn.dataset.delta);
    const next = Math.max(MIN_F, Math.min(MAX_F, Math.round(state[side].target_temp_f + delta)));
    state[side].target_temp_f = next;
    state[side].is_on = true;
    renderZoneCard(side);
    api(`/api/side/${side}/thermal`, "POST", { is_on: true, target_temp_f: next });
  } else if (act === "power") {
    const next = !state[side].is_on;
    state[side].is_on = next;
    renderZoneCard(side);
    api(`/api/side/${side}/thermal`, "POST", { is_on: next });
  } else if (act === "preset") {
    const t = Number(btn.dataset.temp);
    state[side].target_temp_f = t;
    state[side].is_on = true;
    renderZoneCard(side);
    api(`/api/side/${side}/thermal`, "POST", { is_on: true, target_temp_f: t });
  } else if (act === "away") {
    const next = !state.config[side].away;
    api(`/api/side/${side}/away`, "POST", { away: next }).then(() => toast(next ? "Away mode on" : "Welcome back"));
  } else if (act === "vibrate") {
    api(`/api/side/${side}/vibrate`, "POST", { intensity: 70, pattern: "double", duration_secs: 2 })
      .then(() => toast(`Pulsed ${state.config[side].name}'s side`));
  } else if (act === "dismiss") {
    api(`/api/side/${side}/alarm/dismiss`, "POST").then(() => toast("Alarm dismissed"));
  } else if (act === "mock-tap") {
    const taps = Number(btn.dataset.taps);
    api("/api/mock/tap", "POST", { side, taps }).then(() => toast(`Simulated ${taps}× tap on ${side}`));
  } else if (act === "mock-pres") {
    const next = !state[side].present;
    api("/api/mock/presence", "POST", { side, present: next });
  }
});

// Live WebSocket with auto-reconnect
function connectWs() {
  const proto = location.protocol === "https:" ? "wss:" : "ws:";
  const ws = new WebSocket(`${proto}//${location.host}/ws`);
  ws.onmessage = (ev) => {
    try {
      state = JSON.parse(ev.data);
      render();
    } catch (_) {}
  };
  ws.onclose = () => setTimeout(connectWs, 2000);
  ws.onerror = () => ws.close();
}

fetch("/api/state")
  .then((r) => r.json())
  .then((d) => {
    state = d;
    render();
    connectWs();
  })
  .catch(() => connectWs());
