const DAYS = ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"];
const DAY_SHORT = { monday: "Mon", tuesday: "Tue", wednesday: "Wed", thursday: "Thu", friday: "Fri", saturday: "Sat", sunday: "Sun" };

const MIN_F = 55;
const MAX_F = 110;
const ARC_START_DEG = 140;
const ARC_SWEEP_DEG = 260;

// Schedule curve SVG geometry (responsive viewBox so mobile labels stay crisp & readable)
function curveMetrics() {
  const compact = window.innerWidth <= 760;
  return compact
    ? { w: 400, h: 222, padL: 36, padR: 22, padT: 48, padB: 28, compact: true }
    : { w: 680, h: 218, padL: 46, padR: 26, padT: 46, padB: 28, compact: false };
}

let state = null;
let activeView = "bedside";
let mobileSide = "left";
let schedSide = "left";
let schedDay = currentWeekdayKey();
let schedMobileTab = "thermal"; // "thermal" | "alarm" on <=760px
let schedDraft = null;
let adaptiveDraft = null;
let schedModeDraft = "fixed";
let draggingSide = null;
let draggingNode = null; // { kind: "on" | "pt" | "off" | "ad-prep" | "ad-deep" | "ad-late", ptIdx?: number, startX, startY, moved, before, beforeAdaptive }
let schedSaveTimer = null;
let adaptiveSaveTimer = null;
let schedUndoStack = { left: [], right: [] };
let schedInputBurstTimer = null;
let schedInputBurstOpen = false;
let toastTimer = null;
let recentSessions = null;
let sessionsLoading = false;
let nightsSideFilter = "all";
let benchHistoryIdx = 0;
let lastRenderedLogSeq = 0;

function pushScheduleUndo(side, daysMap, label) {
  const stack = schedUndoStack[side];
  if (!stack) return;
  stack.push({ days: structuredClone(daysMap), label });
  if (stack.length > 25) stack.shift();
  updateScheduleUndoButton();
}

function pushAdaptiveUndo(side, mode, adaptive, label) {
  const stack = schedUndoStack[side];
  if (!stack || !adaptive) return;
  stack.push({
    adaptive: { schedule_mode: mode, adaptive: structuredClone(adaptive) },
    label,
  });
  if (stack.length > 25) stack.shift();
  updateScheduleUndoButton();
}

function updateScheduleUndoButton() {
  const btn = document.getElementById("btn-sched-undo");
  if (!btn) return;
  const stack = schedUndoStack[schedSide] || [];
  btn.disabled = stack.length === 0;
  btn.textContent = stack.length > 1 ? `Undo (${stack.length})` : "Undo";
}

function resetInputUndoBurst() {
  clearTimeout(schedInputBurstTimer);
  schedInputBurstOpen = false;
}

async function undoScheduleChange() {
  const stack = schedUndoStack[schedSide];
  if (!stack || stack.length === 0 || !state) return;
  const entry = stack.pop();
  resetInputUndoBurst();
  clearTimeout(schedSaveTimer);
  clearTimeout(adaptiveSaveTimer);
  updateScheduleUndoButton();

  const side = schedSide;
  const reqs = [];
  if (entry.adaptive) {
    state.config[side].schedule_mode = entry.adaptive.schedule_mode;
    state.config[side].adaptive = structuredClone(entry.adaptive.adaptive);
    schedModeDraft = entry.adaptive.schedule_mode;
    adaptiveDraft = structuredClone(entry.adaptive.adaptive);
    reqs.push(api(`/api/side/${side}/adaptive`, "PUT", entry.adaptive));
  }
  if (entry.days) {
    const entries = Object.entries(entry.days);
    if (!entry.days[schedDay] && entries.length === 1) {
      schedDay = entries[0][0];
    }
    for (const [day, sched] of entries) {
      state.config[side].schedules[day] = structuredClone(sched);
      reqs.push(api(`/api/side/${side}/schedule/${day}`, "PUT", sched));
    }
    schedDraft = structuredClone(state.config[side].schedules[schedDay]);
  }
  renderScheduleView();

  const statusEl = document.getElementById("sched-save-status");
  if (statusEl) {
    statusEl.textContent = "Restoring…";
    statusEl.classList.remove("saved");
  }
  try {
    await Promise.all(reqs);
    if (statusEl) {
      statusEl.textContent = `Undid ${entry.label}`;
      statusEl.classList.add("saved");
    }
    toast(`Undid ${entry.label}`);
  } catch (_) {
    if (statusEl) statusEl.textContent = "Undo failed";
    toast("Undo save failed");
  }
}

function persistScheduleDraft(immediate = false) {
  if (!schedDraft) return;
  const side = schedSide;
  const day = schedDay;
  const payload = structuredClone(schedDraft);
  const statusEl = document.getElementById("sched-save-status");
  if (statusEl) {
    statusEl.textContent = "Saving…";
    statusEl.classList.remove("saved");
  }
  clearTimeout(schedSaveTimer);
  const run = () => {
    api(`/api/side/${side}/schedule/${day}`, "PUT", payload)
      .then(() => {
        const el = document.getElementById("sched-save-status");
        if (el) {
          el.textContent = `Saved ${DAY_SHORT[day]}`;
          el.classList.add("saved");
        }
      })
      .catch(() => {
        const el = document.getElementById("sched-save-status");
        if (el) el.textContent = "Save failed";
      });
  };
  if (immediate) run();
  else schedSaveTimer = setTimeout(run, 380);
}

function persistAdaptiveDraft(immediate = false) {
  if (!adaptiveDraft) return;
  const side = schedSide;
  const payload = {
    schedule_mode: schedModeDraft,
    adaptive: structuredClone(adaptiveDraft),
  };
  const statusEl = document.getElementById("sched-save-status");
  if (statusEl) {
    statusEl.textContent = "Saving…";
    statusEl.classList.remove("saved");
  }
  clearTimeout(adaptiveSaveTimer);
  const run = () => {
    api(`/api/side/${side}/adaptive`, "PUT", payload)
      .then(() => {
        const el = document.getElementById("sched-save-status");
        if (el) {
          el.textContent = schedModeDraft === "adaptive" ? "Saved Adaptive" : "Saved Fixed";
          el.classList.add("saved");
        }
      })
      .catch(() => {
        const el = document.getElementById("sched-save-status");
        if (el) el.textContent = "Save failed";
      });
  };
  if (immediate) run();
  else adaptiveSaveTimer = setTimeout(run, 380);
}

function currentWeekdayKey() {
  const map = ["sunday", "monday", "tuesday", "wednesday", "thursday", "friday", "saturday"];
  return map[new Date().getDay()];
}

function fToC(f) { return (f - 32) * 5 / 9; }
function fmtTemp(f, decimals = 0) {
  if (f == null || Number.isNaN(f)) return "—";
  const unit = state?.config?.temperature_unit || "fahrenheit";
  const val = unit === "celsius" ? fToC(f) : f;
  return `${val.toFixed(decimals)}°`;
}
function fmtDelta(df) {
  const unit = state?.config?.temperature_unit || "fahrenheit";
  const val = unit === "celsius" ? (df * 5) / 9 : df;
  const sign = val < 0 ? "−" : "+";
  return `${sign}${Math.abs(val).toFixed(1)}°`;
}
function unitLabel() {
  return (state?.config?.temperature_unit || "fahrenheit") === "celsius" ? "°C" : "°F";
}

function thermalColors(tempF) {
  const t = Math.max(0, Math.min(1, (tempF - MIN_F) / (MAX_F - MIN_F)));
  if (t < 0.42) {
    return { accent: "#6eb5ff", aura: "rgba(110, 181, 255, 0.20)", stroke: "#6eb5ff" };
  }
  if (t < 0.56) {
    return { accent: "#b7c2d0", aura: "rgba(183, 194, 208, 0.14)", stroke: "#cfd7e3" };
  }
  if (t < 0.85) {
    return { accent: "#f2a65a", aura: "rgba(242, 166, 90, 0.21)", stroke: "#f2a65a" };
  }
  return { accent: "#e87a64", aura: "rgba(232, 122, 100, 0.22)", stroke: "#e87a64" };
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

// Overnight axis: 20:00 (0m) -> 12:00 next day (960m)
function hhmmToNightMin(hhmm) {
  const [h, m] = (hhmm || "22:00").split(":").map(Number);
  const mins = h * 60 + m;
  return mins > 12 * 60 ? mins - 20 * 60 : mins + 4 * 60;
}

function nightMinToHhmm(nightMin) {
  const clamped = Math.max(0, Math.min(960, Math.round(nightMin / 15) * 15));
  const total = (20 * 60 + clamped) % (24 * 60);
  const h = Math.floor(total / 60);
  const m = total % 60;
  return `${String(h).padStart(2, "0")}:${String(m).padStart(2, "0")}`;
}

function isoToNightMin(iso) {
  if (!iso) return null;
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return null;
  const hhmm = `${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}`;
  return hhmmToNightMin(hhmm);
}

function buildOvernightPoints(sched) {
  if (!sched) return [];
  const pts = [{ time: sched.power_on, nightMin: hhmmToNightMin(sched.power_on), temp_f: sched.on_temp_f, kind: "on" }];
  (sched.points || []).forEach((p, idx) => {
    pts.push({ time: p.time, nightMin: hhmmToNightMin(p.time), temp_f: p.temp_f, kind: "pt", ptIdx: idx });
  });
  pts.sort((a, b) => a.nightMin - b.nightMin);
  const lastTemp = pts.length ? pts[pts.length - 1].temp_f : sched.on_temp_f;
  pts.push({ time: sched.power_off, nightMin: hhmmToNightMin(sched.power_off), temp_f: lastTemp, kind: "off" });
  return pts;
}

function buildAdaptiveBand(adaptive, powerOffHhmm, bedEntryAt, hasTw, rStart) {
  const prepMin = hhmmToNightMin(adaptive.prep_time || "22:00");
  const liveEntry = isoToNightMin(bedEntryAt);
  const offMin = Math.max(prepMin + 90, Math.min(960, hhmmToNightMin(powerOffHhmm || "10:00")));
  const bandEnd = hasTw && rStart > prepMin + 45 ? Math.min(offMin, rStart) : offMin;
  const span = Math.max(60, bandEnd - prepMin);

  const entryF = Number(adaptive.entry_temp_f ?? 70);
  const deepF = Number(adaptive.deep_temp_f ?? 67);
  const remF = Number(adaptive.late_temp_f ?? 73);
  const minF = Math.min(entryF, deepF, remF);
  const maxF = Math.max(entryF, deepF, remF);

  const deepMin = prepMin + span * 0.36;
  const remMin = prepMin + span * 0.68;

  const nodes = [
    { time: adaptive.prep_time || "22:00", nightMin: prepMin, temp_f: entryF, kind: "ad-prep", tag: "Bedtime", place: "above" },
    { time: nightMinToHhmm(deepMin), nightMin: deepMin, temp_f: deepF, kind: "ad-deep", tag: "Deep", place: deepF <= remF ? "below" : "above" },
    { time: nightMinToHhmm(remMin), nightMin: remMin, temp_f: remF, kind: "ad-late", tag: "REM", place: remF >= deepF ? "above" : "below" },
    { time: powerOffHhmm || "10:00", nightMin: offMin, temp_f: entryF, kind: "off", place: "below" },
  ];

  return { prepMin, liveEntry, offMin, bandEnd, entryF, deepF, remF, minF, maxF, nodes };
}

function scheduleTempAtNightMin(pts, nightMin) {
  if (!pts.length) return 72;
  let temp = pts[0].temp_f;
  for (let i = 0; i < pts.length; i++) {
    const nm = pts[i].nightMin ?? hhmmToNightMin(pts[i].time);
    if (nm <= nightMin) {
      temp = pts[i].temp_f;
    } else {
      break;
    }
  }
  return temp;
}

function renderMiniCurveSvg(sched, accent, mode = "fixed", adaptive = null, bedEntryAt = null) {
  const w = 320, h = 54, padX = 8, padY = 8;
  const mapMinX = (nm) => padX + (Math.max(0, Math.min(960, nm)) / 960) * (w - padX * 2);
  const mapY = (f) => (h - padY) - (Math.max(0, Math.min(1, (f - MIN_F) / (MAX_F - MIN_F)))) * (h - padY * 2);

  const hasTw = Boolean(sched?.alarm?.enabled && sched?.alarm?.thermal_wake);
  const aMin = hasTw ? hhmmToNightMin(sched.alarm.time) : null;
  const rStart = hasTw ? Math.max(0, aMin - Math.max(0, Number(sched.alarm.ramp_minutes ?? 30))) : null;
  const hEnd = hasTw ? Math.min(960, aMin + Math.max(0, Number(sched.alarm.hold_minutes ?? 15))) : null;

  const now = new Date();
  const nowStr = `${String(now.getHours()).padStart(2, "0")}:${String(now.getMinutes()).padStart(2, "0")}`;
  const nowMin = hhmmToNightMin(nowStr);
  const nowLine = nowMin >= 0 && nowMin <= 960
    ? `<line x1="${mapMinX(nowMin).toFixed(1)}" y1="2" x2="${mapMinX(nowMin).toFixed(1)}" y2="${h - 2}" stroke="rgba(255,255,255,0.4)" stroke-dasharray="2 3" stroke-width="1"/>`
    : "";

  if (mode === "adaptive" && adaptive) {
    const b = buildAdaptiveBand(adaptive, sched?.power_off || "10:00", bedEntryAt, hasTw, rStart);
    const x0 = mapMinX(b.prepMin);
    const x1 = mapMinX(b.bandEnd);
    const yTop = mapY(b.maxF);
    const yBot = mapY(b.minF);
    const bandH = Math.max(4, yBot - yTop);
    const yMid = mapY(b.entryF);

    let alarmMark = "";
    let postD = "";
    if (sched?.alarm?.enabled) {
      if (hasTw) {
        const peakF = Number(sched.alarm.temp_f ?? 105);
        const ax = mapMinX(aMin).toFixed(1);
        const rx = mapMinX(rStart).toFixed(1);
        const hx = mapMinX(hEnd).toFixed(1);
        const yp = mapY(peakF).toFixed(1);
        alarmMark = `
          <path d="M ${rx} ${yMid.toFixed(1)} L ${ax} ${yp} L ${hx} ${yp}" fill="none" stroke="#eab65d" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"/>
          <circle cx="${ax}" cy="${yp}" r="3.4" fill="#eab65d"/>
        `;
        if (b.offMin > hEnd) {
          postD = `<path d="M ${hx} ${yp} L ${hx} ${yMid.toFixed(1)} L ${mapMinX(b.offMin).toFixed(1)} ${yMid.toFixed(1)}" fill="none" stroke="${accent}" stroke-width="1.5" stroke-dasharray="3 3" opacity="0.35"/>`;
        }
      } else {
        const am = hhmmToNightMin(sched.alarm.time);
        alarmMark = `<circle cx="${mapMinX(am).toFixed(1)}" cy="${yMid.toFixed(1)}" r="3.2" fill="#eab65d"/>`;
      }
    }

    return `
      <svg viewBox="0 0 ${w} ${h}" preserveAspectRatio="none">
        <line x1="${padX}" y1="${mapY(82.5).toFixed(1)}" x2="${w - padX}" y2="${mapY(82.5).toFixed(1)}" stroke="rgba(255,255,255,0.06)" stroke-dasharray="3 4"/>
        <rect x="${x0.toFixed(1)}" y="${yTop.toFixed(1)}" width="${Math.max(4, x1 - x0).toFixed(1)}" height="${bandH.toFixed(1)}" rx="3" fill="${accent}" opacity="0.16"/>
        <line x1="${x0.toFixed(1)}" y1="${yMid.toFixed(1)}" x2="${x1.toFixed(1)}" y2="${yMid.toFixed(1)}" stroke="${accent}" stroke-width="2" stroke-linecap="round" opacity="0.88"/>
        <circle cx="${x0.toFixed(1)}" cy="${yMid.toFixed(1)}" r="2.5" fill="${accent}"/>
        ${postD}
        ${alarmMark}
        ${nowLine}
      </svg>
    `;
  }

  const pts = buildOvernightPoints(sched);
  if (!pts.length) return "";
  const offMin = pts[pts.length - 1].nightMin;

  const prePts = hasTw
    ? [
        ...pts.filter((p) => p.nightMin < rStart),
        { nightMin: rStart, temp_f: scheduleTempAtNightMin(pts, rStart), kind: "join" },
      ]
    : pts;

  let d = "";
  prePts.forEach((p, i) => {
    const x = mapMinX(p.nightMin);
    const y = mapY(p.temp_f);
    if (i === 0) d += `M ${x.toFixed(1)} ${y.toFixed(1)}`;
    else d += ` L ${x.toFixed(1)} ${mapY(prePts[i - 1].temp_f).toFixed(1)} L ${x.toFixed(1)} ${y.toFixed(1)}`;
  });

  let postD = "";
  if (hasTw && offMin > hEnd) {
    const peakF = Number(sched.alarm.temp_f ?? 105);
    const afterF = scheduleTempAtNightMin(pts, hEnd);
    const afterPts = [
      { nightMin: hEnd, temp_f: peakF },
      { nightMin: hEnd, temp_f: afterF },
      ...pts.filter((p) => p.nightMin > hEnd),
    ];
    afterPts.forEach((p, i) => {
      const x = mapMinX(p.nightMin);
      const y = mapY(p.temp_f);
      if (i === 0) postD += `M ${x.toFixed(1)} ${y.toFixed(1)}`;
      else postD += ` L ${x.toFixed(1)} ${mapY(afterPts[i - 1].temp_f).toFixed(1)} L ${x.toFixed(1)} ${y.toFixed(1)}`;
    });
  }

  let alarmMark = "";
  if (sched?.alarm?.enabled) {
    if (hasTw) {
      const startF = scheduleTempAtNightMin(pts, rStart);
      const peakF = Number(sched.alarm.temp_f ?? 105);
      const x0 = mapMinX(rStart).toFixed(1);
      const y0 = mapY(startF).toFixed(1);
      const x1 = mapMinX(aMin).toFixed(1);
      const y1 = mapY(peakF).toFixed(1);
      const x2 = mapMinX(hEnd).toFixed(1);
      alarmMark = `
        <path d="M ${x0} ${y0} L ${x1} ${y1} L ${x2} ${y1}" fill="none" stroke="#eab65d" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"/>
        <circle cx="${x1}" cy="${y1}" r="3.4" fill="#eab65d"/>
      `;
    } else {
      const am = hhmmToNightMin(sched.alarm.time);
      alarmMark = `<circle cx="${mapMinX(am).toFixed(1)}" cy="${mapY(scheduleTempAtNightMin(pts, am)).toFixed(1)}" r="3.2" fill="#eab65d"/>`;
    }
  }

  const dots = pts.slice(0, -1)
    .filter((p) => !hasTw || p.nightMin < rStart || p.nightMin > hEnd)
    .map((p) =>
      `<circle cx="${mapMinX(p.nightMin).toFixed(1)}" cy="${mapY(p.temp_f).toFixed(1)}" r="2.5" fill="${accent}"/>`
    ).join("");

  return `
    <svg viewBox="0 0 ${w} ${h}" preserveAspectRatio="none">
      <line x1="${padX}" y1="${mapY(82.5).toFixed(1)}" x2="${w - padX}" y2="${mapY(82.5).toFixed(1)}" stroke="rgba(255,255,255,0.06)" stroke-dasharray="3 4"/>
      ${postD ? `<path d="${postD}" fill="none" stroke="${accent}" stroke-width="1.6" stroke-dasharray="3 3" opacity="0.35"/>` : ""}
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

  const cx = 128, cy = 128, r = 102;
  const targetAng = tempToAngle(rt.target_temp_f);
  const knob = polar(cx, cy, r, targetAng);
  const trackD = arcPath(cx, cy, r, ARC_START_DEG, ARC_START_DEG + ARC_SWEEP_DEG);
  const activeD = arcPath(cx, cy, r, ARC_START_DEG, Math.max(ARC_START_DEG + 1, targetAng));

  let currMarker = "";
  if (rt.current_temp_f != null) {
    const cAng = tempToAngle(rt.current_temp_f);
    const p1 = polar(cx, cy, r - 10, cAng);
    const p2 = polar(cx, cy, r + 10, cAng);
    currMarker = `<line x1="${p1.x.toFixed(1)}" y1="${p1.y.toFixed(1)}" x2="${p2.x.toFixed(1)}" y2="${p2.y.toFixed(1)}" stroke="rgba(228,233,240,0.6)" stroke-width="2" stroke-linecap="round"/>`;
  }

  let ticks = "";
  for (let f = MIN_F; f <= MAX_F; f += 5) {
    const a = tempToAngle(f);
    const major = f % 10 === 0;
    const p1 = polar(cx, cy, r - (major ? 16 : 13), a);
    const p2 = polar(cx, cy, r - 10, a);
    ticks += `<line x1="${p1.x.toFixed(1)}" y1="${p1.y.toFixed(1)}" x2="${p2.x.toFixed(1)}" y2="${p2.y.toFixed(1)}" stroke="rgba(255,255,255,${major ? 0.16 : 0.06})" stroke-width="1"/>`;
  }

  let statusWord = "Off";
  if (rt.thermal_wake_active) {
    statusWord = rt.thermal_wake_phase === "ramp" ? "Wake ramp" : "Wake hold";
  } else if (rt.is_on) {
    if (rt.current_temp_f != null) {
      const diff = rt.target_temp_f - rt.current_temp_f;
      statusWord = diff > 1.2 ? "Warming" : diff < -1.2 ? "Cooling" : "Holding";
    } else {
      statusWord = "On";
    }
  }

  const piTrim =
    rt.is_on && rt.wire_target_f != null && Math.abs(rt.wire_target_f - rt.target_temp_f) >= 0.3
      ? ` · ${rt.heatsink_yielding ? "Sink yield" : "PI"} ${fmtDelta(rt.wire_target_f - rt.target_temp_f)}`
      : "";
  const waterSub = rt.current_temp_f != null
    ? `Water ${fmtTemp(rt.current_temp_f, 1)}${piTrim}`
    : "Water —";

  const dayKey = currentWeekdayKey();
  const todaySched = cfg.schedules?.[dayKey];
  const alarmSkipped = cfg.overrides?.skip_alarm_until && Date.parse(cfg.overrides.skip_alarm_until) > Date.now();
  const alarmStr = !todaySched?.alarm?.enabled
    ? "No alarm"
    : alarmSkipped
      ? "Alarm skipped"
      : todaySched.alarm.thermal_wake
        ? `Wake ${todaySched.alarm.time} · ${fmtTemp(todaySched.alarm.temp_f ?? 105)}`
        : `Alarm ${todaySched.alarm.time}`;
  const hrHtml = rt.present && rt.heart_rate_bpm
    ? `<span class="hr-readout">${Math.round(rt.heart_rate_bpm)} bpm</span>`
    : "";
  const brHtml = rt.present && rt.breathing_rate_rpm
    ? `<span class="br-readout">${Math.round(rt.breathing_rate_rpm)} br/m</span>`
    : "";
  const vitalsHtml = hrHtml && brHtml
    ? `${hrHtml}<span>·</span>${brHtml}`
    : `${hrHtml}${brHtml}`;

  const ext = rt.external_autopilot;
  const extRemMin = ext?.expires_at ? Math.ceil((Date.parse(ext.expires_at) - Date.now()) / 60000) : 0;
  const brainHtml = ext && extRemMin > 0
    ? (() => {
        const off = Number(ext.offset_f || 0);
        const offStr = Math.abs(off) < 0.05 ? "+0°" : `${off > 0 ? "+" : "−"}${Math.abs(off).toFixed(1).replace(/\.0$/, "")}°`;
        const parts = [];
        if (ext.stage) parts.push(ext.stage);
        if (ext.reason) parts.push(ext.reason);
        if (ext.confidence != null) parts.push(`${Math.round(ext.confidence * 100)}%`);
        parts.push(`${extRemMin}m`);
        return `
          <div class="brain-bar">
            <div class="brain-bar-text">
              <span class="brain-tag">Brain ${offStr}</span>
              <span>· ${escapeHtml(parts.join(" · "))}</span>
            </div>
            <button class="brain-clear" data-act="clear-brain" data-side="${side}">Clear</button>
          </div>`;
      })()
    : "";

  const mockHtml = state.mock_mode ? `
    <div class="mock-bar">
      <button class="pill-btn" data-act="mock-pres" data-side="${side}">${rt.present ? "Leave bed" : "Get in bed"}</button>
      <button class="pill-btn" data-act="mock-tap" data-side="${side}" data-taps="2">2× tap</button>
      <button class="pill-btn" data-act="mock-tap" data-side="${side}" data-taps="3">3× tap</button>
      <button class="pill-btn" data-act="mock-tap" data-side="${side}" data-taps="4">4× tap</button>
    </div>` : "";

  card.innerHTML = `
    <div class="zone-head">
      <div class="zone-title-wrap">
        <span class="zone-name">${cfg.name}</span>
        <span class="presence-badge ${rt.present ? "occupied" : ""}">
          <span class="pulse-dot"></span>
          <span>${rt.present ? "In bed" : "Empty"}</span>
          ${vitalsHtml}
        </span>
      </div>
      <button class="pill-btn ${cfg.away ? "active" : ""}" data-act="away" data-side="${side}">
        ${cfg.away ? "Away" : "Home"}
      </button>
    </div>

    <div class="dial-wrap" data-dial-side="${side}">
      <svg class="dial-svg" viewBox="0 0 256 256">
        ${ticks}
        <path d="${trackD}" fill="none" stroke="rgba(255,255,255,0.075)" stroke-width="9" stroke-linecap="round"/>
        <path d="${activeD}" fill="none" stroke="${rt.is_on ? colors.stroke : "rgba(151,161,176,0.24)"}" stroke-width="9" stroke-linecap="round"/>
        ${currMarker}
        <circle cx="${knob.x.toFixed(1)}" cy="${knob.y.toFixed(1)}" r="12" fill="#0b0c0f" stroke="${rt.is_on ? colors.stroke : "#5c6573"}" stroke-width="3"/>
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
        <svg viewBox="0 0 24 24" width="23" height="23" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round">
          <path d="M12 3v9"/><path d="M18.36 6.64a9 9 0 1 1-12.73 0"/>
        </svg>
      </button>
      <button class="step-btn" data-act="step" data-side="${side}" data-delta="1" aria-label="Warmer">+</button>
    </div>

    <div class="preset-row">
      <button class="pill-btn" data-act="preset" data-side="${side}" data-temp="66">Cool ${fmtTemp(66)}</button>
      <button class="pill-btn" data-act="preset" data-side="${side}" data-temp="82">Neutral ${fmtTemp(82)}</button>
      <button class="pill-btn" data-act="preset" data-side="${side}" data-temp="108">Warm ${fmtTemp(108)}</button>
      ${rt.alarm_ringing || rt.thermal_wake_active
        ? `<button class="pill-btn alarm-hot" data-act="dismiss" data-side="${side}">${rt.alarm_ringing ? "Dismiss alarm" : "Stop wake"}</button>`
        : `<button class="pill-btn" data-act="vibrate" data-side="${side}">Pulse</button>`
      }
    </div>

    <div class="mini-curve">
      <div class="mini-curve-head">
        ${cfg.schedule_mode === "adaptive"
          ? `<span class="autopilot-reason">${escapeHtml(rt.adaptive_reason || `Adaptive · prep ${cfg.adaptive?.prep_time || "22:00"}`)}</span>`
          : `<span>Tonight · ${todaySched?.enabled ? `${todaySched.power_on} – ${todaySched.power_off}` : "Schedule off"}</span>`
        }
        <span>${alarmStr}</span>
      </div>
      ${renderMiniCurveSvg(todaySched, colors.stroke, cfg.schedule_mode || "fixed", cfg.adaptive, rt.bed_entry_at)}
    </div>

    ${brainHtml}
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

function defaultCurveHint() {
  if (schedModeDraft === "adaptive") {
    const rt = state?.[schedSide];
    if (rt?.bed_entry_at) {
      const d = new Date(rt.bed_entry_at);
      const hhmm = `${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}`;
      return rt.adaptive_reason
        ? `In bed ${hhmm} · ${rt.adaptive_reason}`
        : `In bed ${hhmm} · auto-detecting deep & REM cycles live`;
    }
    return "Auto-detects sleep onset, deep & REM cycles live · drag handles to tune temps";
  }
  return "Drag any point to adjust time or temperature";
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
  if (!adaptiveDraft) {
    adaptiveDraft = structuredClone(state.config[schedSide].adaptive || {
      prep_time: "22:00",
      prep_timeout_minutes: 120,
      entry_temp_f: 70,
      deep_temp_f: 67,
      late_temp_f: 73,
      empty_off_minutes: 20,
      min_sleep_minutes: 180,
      ambient_comp: true,
      restlessness_guard: true,
    });
    schedModeDraft = state.config[schedSide].schedule_mode || "fixed";
  }
  const hint = document.getElementById("curve-hint");
  if (hint && !draggingNode) hint.textContent = defaultCurveHint();
  updateScheduleUndoButton();
  renderScheduleCurveSvg(schedDraft);

  const ed = document.getElementById("sched-editor");
  const isAdaptive = schedModeDraft === "adaptive";
  const ptsHtml = (schedDraft.points || []).map((p, idx) => `
    <div class="point-row">
      <input type="time" value="${p.time}" data-pt-time="${idx}" />
      <input type="number" min="55" max="110" step="1" value="${Math.round(p.temp_f)}" data-pt-temp="${idx}" />
      <span style="color:var(--ink-dim);font-size:12.5px;">°F</span>
      <button class="btn btn-quiet btn-sm" data-del-pt="${idx}" aria-label="Remove step">×</button>
    </div>
  `).join("");

  const alarmLabel = schedDraft.alarm.enabled ? `Alarm · ${schedDraft.alarm.time}` : "Wake Alarm";

  const ADAPTIVE_PRESETS = [
    { key: "cool", name: "Cool", entry: 70, deep: 67, rem: 75 },
    { key: "balanced", name: "Balanced", entry: 76, deep: 73, rem: 81 },
    { key: "warm", name: "Warm", entry: 84, deep: 80, rem: 88 },
  ];
  const adaptivePresetsHtml = ADAPTIVE_PRESETS.map((p) => {
    const active = Math.round(adaptiveDraft.entry_temp_f) === p.entry
      && Math.round(adaptiveDraft.deep_temp_f) === p.deep
      && Math.round(adaptiveDraft.late_temp_f) === p.rem;
    return `
      <button type="button" class="adaptive-preset-btn ${active ? "active" : ""}" data-ad-preset="${p.key}">
        <span class="adaptive-preset-name">${p.name}</span>
        <span class="adaptive-preset-vals">${fmtTemp(p.entry)} · ${fmtTemp(p.deep)} · ${fmtTemp(p.rem)}</span>
      </button>
    `;
  }).join("");

  const thermalBodyHtml = isAdaptive
    ? `
      <div class="adaptive-presets">${adaptivePresetsHtml}</div>
      <div class="field-row"><label>Bedtime prep</label><input type="time" id="ad-prep-time" value="${adaptiveDraft.prep_time}"/></div>
      <div class="field-row"><label>Bedtime & light (°F)</label><input type="number" id="ad-entry-temp" min="55" max="110" value="${Math.round(adaptiveDraft.entry_temp_f)}"/></div>
      <div class="field-row"><label>Deep sleep (°F)</label><input type="number" id="ad-deep-temp" min="55" max="110" value="${Math.round(adaptiveDraft.deep_temp_f)}"/></div>
      <div class="field-row"><label>REM sleep (°F)</label><input type="number" id="ad-late-temp" min="55" max="110" value="${Math.round(adaptiveDraft.late_temp_f)}"/></div>
      <div class="subcard-sub" style="margin-top:4px;"><span>Automatic transitions · BCG + motion</span></div>
      <div class="field-row"><label>Prep timeout (min)</label><input type="number" id="ad-prep-to" min="15" max="360" step="15" value="${adaptiveDraft.prep_timeout_minutes}"/></div>
      <div class="field-row"><label>Empty-bed auto-off (min)</label><input type="number" id="ad-empty-off" min="5" max="120" step="5" value="${adaptiveDraft.empty_off_minutes}"/></div>
      <div class="field-row"><label>Morning cutoff</label><input type="time" id="ed-off" value="${schedDraft.power_off}"/></div>
      <div class="subcard-sub" style="margin-top:4px;">
        <span>Room ambient comp (±2°)</span>
        <input type="checkbox" id="ad-ambient" ${adaptiveDraft.ambient_comp ? "checked" : ""}/>
      </div>
      <div class="subcard-sub">
        <span>Restlessness guard (±2°)</span>
        <input type="checkbox" id="ad-restless" ${adaptiveDraft.restlessness_guard ? "checked" : ""}/>
      </div>
    `
    : `
      <div class="field-row"><label>Bedtime on</label><input type="time" id="ed-on" value="${schedDraft.power_on}"/></div>
      <div class="field-row"><label>Bedtime temp (°F)</label><input type="number" id="ed-on-temp" min="55" max="110" value="${Math.round(schedDraft.on_temp_f)}"/></div>
      <div class="field-row"><label>Morning off</label><input type="time" id="ed-off" value="${schedDraft.power_off}"/></div>
      <div class="subcard-sub">
        <span>Overnight steps</span>
        <button class="btn btn-quiet btn-sm" id="btn-add-pt">+ Add step</button>
      </div>
      ${ptsHtml || `<div style="color:var(--ink-dim);font-size:12.5px;">No intermediate steps</div>`}
    `;

  ed.innerHTML = `
    <div class="mobile-sched-tabs">
      <button class="side-tab ${schedMobileTab === "thermal" ? "active" : ""}" data-sched-tab="thermal">Thermal</button>
      <button class="side-tab ${schedMobileTab === "alarm" ? "active" : ""}" data-sched-tab="alarm">${alarmLabel}</button>
    </div>

    <div class="subcard ${schedMobileTab !== "thermal" ? "mobile-tab-hidden" : ""}">
      <div class="subcard-title">
        <div style="display:flex;align-items:center;gap:10px;flex-wrap:wrap;">
          <span>Thermal</span>
          <div class="mode-seg" id="sched-mode-seg">
            <button type="button" class="${!isAdaptive ? "active" : ""}" data-sched-mode="fixed">Fixed</button>
            <button type="button" class="${isAdaptive ? "active" : ""}" data-sched-mode="adaptive">Adaptive</button>
          </div>
        </div>
        <label class="toggle-label">
          <input type="checkbox" id="ed-enabled" ${schedDraft.enabled ? "checked" : ""}/> Active
        </label>
      </div>
      ${thermalBodyHtml}
    </div>

    <div class="subcard ${schedMobileTab !== "alarm" ? "mobile-tab-hidden" : ""}">
      <div class="subcard-title">
        <span>Wake Alarm</span>
        <label class="toggle-label">
          <input type="checkbox" id="ed-alarm-en" ${schedDraft.alarm.enabled ? "checked" : ""}/> Active
        </label>
      </div>
      <div class="field-row"><label>Alarm time</label><input type="time" id="ed-alarm-time" value="${schedDraft.alarm.time}"/></div>
      <div class="field-row">
        <label>Vibration · <span id="ed-int-val">${schedDraft.alarm.intensity > 0 ? `${schedDraft.alarm.intensity}%` : "Off"}</span></label>
        <input type="range" id="ed-alarm-int" min="0" max="100" step="5" value="${schedDraft.alarm.intensity}"/>
      </div>
      <div class="field-row">
        <label>Pattern</label>
        <select id="ed-alarm-pat">
          <option value="single" ${schedDraft.alarm.pattern === "single" ? "selected" : ""}>Single pulse</option>
          <option value="double" ${schedDraft.alarm.pattern === "double" ? "selected" : ""}>Double pulse</option>
        </select>
      </div>
      <div class="field-row"><label>Duration (sec)</label><input type="number" id="ed-alarm-dur" min="5" max="300" value="${schedDraft.alarm.duration_secs}"/></div>
      <div class="field-row"><label>Repeat buzzes</label><input type="number" id="ed-alarm-rep" min="1" max="8" value="${schedDraft.alarm.repeat_count ?? 3}"/></div>
      ${(schedDraft.alarm.repeat_count ?? 3) > 1 ? `
        <div class="field-row"><label>Repeat every (min)</label><input type="number" id="ed-alarm-rep-int" min="1" max="30" value="${schedDraft.alarm.repeat_interval_minutes ?? 5}"/></div>
      ` : ""}
      <div class="subcard-sub" style="margin-top:6px;">
        <span>Thermal Wake</span>
        <label class="toggle-label">
          <input type="checkbox" id="ed-alarm-tw" ${schedDraft.alarm.thermal_wake ? "checked" : ""}/> Ramp heat
        </label>
      </div>
      ${schedDraft.alarm.thermal_wake ? `
        <div class="field-row"><label>Peak wake temp (°F)</label><input type="number" id="ed-alarm-temp" min="55" max="110" value="${Math.round(schedDraft.alarm.temp_f ?? 108)}"/></div>
        <div class="field-row"><label>Ramp lead-in (min)</label><input type="number" id="ed-alarm-ramp" min="0" max="120" step="5" value="${schedDraft.alarm.ramp_minutes ?? 30}"/></div>
        <div class="field-row"><label>Hold after wake (min)</label><input type="number" id="ed-alarm-hold" min="0" max="120" step="5" value="${schedDraft.alarm.hold_minutes ?? 15}"/></div>
      ` : ""}
      <div style="display:flex;gap:8px;margin-top:6px;flex-wrap:wrap;">
        <button class="btn btn-quiet btn-sm" id="btn-test-alarm">Test alarm (10s)</button>
        <button class="btn btn-quiet btn-sm" id="btn-stop-alarm">Stop</button>
        <button class="btn btn-quiet btn-sm ${(state.config[schedSide].overrides?.skip_alarm_until && Date.parse(state.config[schedSide].overrides.skip_alarm_until) > Date.now()) ? "alarm-hot" : ""}" id="btn-skip-alarm">${(state.config[schedSide].overrides?.skip_alarm_until && Date.parse(state.config[schedSide].overrides.skip_alarm_until) > Date.now()) ? "Alarm skipped" : "Skip next"}</button>
      </div>
    </div>
  `;

  ed.querySelectorAll("[data-ad-preset]").forEach((btn) => {
    btn.onclick = () => {
      const preset = ADAPTIVE_PRESETS.find((p) => p.key === btn.dataset.adPreset);
      if (!preset || !adaptiveDraft) return;
      resetInputUndoBurst();
      pushAdaptiveUndo(schedSide, schedModeDraft, adaptiveDraft, `${preset.name.toLowerCase()} preset`);
      adaptiveDraft.entry_temp_f = preset.entry;
      adaptiveDraft.deep_temp_f = preset.deep;
      adaptiveDraft.late_temp_f = preset.rem;
      state.config[schedSide].adaptive = structuredClone(adaptiveDraft);
      renderScheduleView();
      persistAdaptiveDraft(true);
      toast(`${preset.name} baseline applied (${fmtTemp(preset.entry)} / ${fmtTemp(preset.deep)} / ${fmtTemp(preset.rem)})`);
    };
  });

  ed.querySelectorAll("[data-sched-mode]").forEach((btn) => {
    btn.onclick = () => {
      const next = btn.dataset.schedMode;
      if (next === schedModeDraft) return;
      resetInputUndoBurst();
      pushAdaptiveUndo(schedSide, schedModeDraft, adaptiveDraft, "mode switch");
      schedModeDraft = next;
      state.config[schedSide].schedule_mode = next;
      renderScheduleView();
      persistAdaptiveDraft(true);
      toast(next === "adaptive" ? "Adaptive Autopilot enabled" : "Fixed wall-clock schedule enabled");
    };
  });

  const sync = (e) => {
    const targetId = e?.target?.id || "";
    if (targetId.startsWith("ad-")) {
      if (!schedInputBurstOpen) {
        pushAdaptiveUndo(schedSide, schedModeDraft, adaptiveDraft, "adaptive edit");
        schedInputBurstOpen = true;
      }
      clearTimeout(schedInputBurstTimer);
      schedInputBurstTimer = setTimeout(() => { schedInputBurstOpen = false; }, 1200);

      adaptiveDraft.prep_time = document.getElementById("ad-prep-time").value || "22:00";
      adaptiveDraft.prep_timeout_minutes = Math.max(15, Math.min(360, Number(document.getElementById("ad-prep-to").value) || 120));
      adaptiveDraft.entry_temp_f = Math.max(55, Math.min(110, Number(document.getElementById("ad-entry-temp").value) || 70));
      adaptiveDraft.deep_temp_f = Math.max(55, Math.min(110, Number(document.getElementById("ad-deep-temp").value) || 67));
      adaptiveDraft.late_temp_f = Math.max(55, Math.min(110, Number(document.getElementById("ad-late-temp").value) || 73));
      adaptiveDraft.empty_off_minutes = Math.max(5, Math.min(120, Number(document.getElementById("ad-empty-off").value) || 20));
      adaptiveDraft.ambient_comp = document.getElementById("ad-ambient").checked;
      adaptiveDraft.restlessness_guard = document.getElementById("ad-restless").checked;
      state.config[schedSide].adaptive = structuredClone(adaptiveDraft);
      renderScheduleCurveSvg(schedDraft);
      persistAdaptiveDraft(false);
      return;
    }

    if (!schedInputBurstOpen) {
      pushScheduleUndo(schedSide, { [schedDay]: schedDraft }, "edit");
      schedInputBurstOpen = true;
    }
    clearTimeout(schedInputBurstTimer);
    schedInputBurstTimer = setTimeout(() => { schedInputBurstOpen = false; }, 1200);

    const prevTw = Boolean(schedDraft.alarm.thermal_wake);
    schedDraft.enabled = document.getElementById("ed-enabled").checked;
    const onEl = document.getElementById("ed-on");
    if (onEl) schedDraft.power_on = onEl.value;
    const onTempEl = document.getElementById("ed-on-temp");
    if (onTempEl) schedDraft.on_temp_f = Number(onTempEl.value) || 70;
    const offEl = document.getElementById("ed-off");
    if (offEl) schedDraft.power_off = offEl.value;
    schedDraft.alarm.enabled = document.getElementById("ed-alarm-en").checked;
    schedDraft.alarm.time = document.getElementById("ed-alarm-time").value;
    schedDraft.alarm.intensity = Number(document.getElementById("ed-alarm-int").value);
    document.getElementById("ed-int-val").textContent = schedDraft.alarm.intensity > 0 ? `${schedDraft.alarm.intensity}%` : "Off";
    schedDraft.alarm.pattern = document.getElementById("ed-alarm-pat").value;
    schedDraft.alarm.duration_secs = Number(document.getElementById("ed-alarm-dur").value) || 60;
    const prevRep = schedDraft.alarm.repeat_count ?? 3;
    const repEl = document.getElementById("ed-alarm-rep");
    if (repEl) schedDraft.alarm.repeat_count = Math.max(1, Math.min(8, Number(repEl.value) || 1));
    const repIntEl = document.getElementById("ed-alarm-rep-int");
    if (repIntEl) schedDraft.alarm.repeat_interval_minutes = Math.max(1, Math.min(30, Number(repIntEl.value) || 5));
    schedDraft.alarm.thermal_wake = document.getElementById("ed-alarm-tw").checked;
    const tempEl = document.getElementById("ed-alarm-temp");
    if (tempEl) schedDraft.alarm.temp_f = Number(tempEl.value) || 108;
    const rampEl = document.getElementById("ed-alarm-ramp");
    if (rampEl) schedDraft.alarm.ramp_minutes = Math.max(0, Math.min(120, Number(rampEl.value) || 0));
    const holdEl = document.getElementById("ed-alarm-hold");
    if (holdEl) schedDraft.alarm.hold_minutes = Math.max(0, Math.min(120, Number(holdEl.value) || 0));
    if (schedDraft.alarm.thermal_wake && !prevTw) {
      if (schedDraft.alarm.temp_f == null || schedDraft.alarm.temp_f <= 85) schedDraft.alarm.temp_f = 108;
      if (schedDraft.alarm.ramp_minutes == null) schedDraft.alarm.ramp_minutes = 30;
      if (schedDraft.alarm.hold_minutes == null) schedDraft.alarm.hold_minutes = 15;
    }
    ed.querySelectorAll("[data-pt-time]").forEach((inp) => {
      schedDraft.points[Number(inp.dataset.ptTime)].time = inp.value;
    });
    ed.querySelectorAll("[data-pt-temp]").forEach((inp) => {
      schedDraft.points[Number(inp.dataset.ptTemp)].temp_f = Number(inp.value) || 82;
    });
    if (targetId === "ed-alarm-tw" || (targetId === "ed-alarm-rep" && ((prevRep > 1) !== ((schedDraft.alarm.repeat_count ?? 3) > 1)))) {
      resetInputUndoBurst();
      renderScheduleView();
      persistScheduleDraft(true);
      return;
    }
    renderScheduleCurveSvg(schedDraft);
    persistScheduleDraft(false);
  };
  ed.querySelectorAll("input, select").forEach((el) => el.addEventListener("input", sync));
  const addBtn = document.getElementById("btn-add-pt");
  if (addBtn) {
    addBtn.onclick = () => {
      resetInputUndoBurst();
      pushScheduleUndo(schedSide, { [schedDay]: schedDraft }, "add step");
      schedDraft.points.push({ time: "04:00", temp_f: 76 });
      renderScheduleView();
      persistScheduleDraft(true);
    };
  }
  ed.querySelectorAll("[data-del-pt]").forEach((btn) => {
    btn.onclick = () => {
      resetInputUndoBurst();
      pushScheduleUndo(schedSide, { [schedDay]: schedDraft }, "remove step");
      schedDraft.points.splice(Number(btn.dataset.delPt), 1);
      renderScheduleView();
      persistScheduleDraft(true);
    };
  });
  document.getElementById("btn-test-alarm").onclick = () => {
    api(`/api/side/${schedSide}/vibrate`, "POST", {
      intensity: Math.max(10, schedDraft.alarm.intensity || 80),
      pattern: schedDraft.alarm.pattern,
      duration_secs: 10,
    }).then(() => toast("Testing wake alarm (ramps in ~2.5s)"));
  };
  document.getElementById("btn-stop-alarm").onclick = () => {
    api(`/api/side/${schedSide}/alarm/dismiss`, "POST").then(() => toast("Alarm stopped"));
  };
  document.getElementById("btn-skip-alarm").onclick = () => {
    const ov = structuredClone(state.config[schedSide].overrides || {});
    const isSkipped = ov.skip_alarm_until && Date.parse(ov.skip_alarm_until) > Date.now();
    ov.skip_alarm_until = isSkipped ? null : new Date(Date.now() + 24 * 3600 * 1000).toISOString();
    api(`/api/side/${schedSide}/override`, "PUT", ov).then(() => {
      toast(isSkipped ? "Next alarm restored" : "Skipping next alarm + heat ramp");
    });
  };
}

function curveMapMinX(nightMin, m) {
  return m.padL + (Math.max(0, Math.min(960, nightMin)) / 960) * (m.w - m.padL - m.padR);
}

function curveMapX(hhmm, m) {
  return curveMapMinX(hhmmToNightMin(hhmm), m);
}

function curveMapY(f, m) {
  return (m.h - m.padB) - ((Math.max(MIN_F, Math.min(MAX_F, f)) - MIN_F) / (MAX_F - MIN_F)) * (m.h - m.padT - m.padB);
}

function curveUnmap(svgX, svgY, m) {
  const fracX = Math.max(0, Math.min(1, (svgX - m.padL) / (m.w - m.padL - m.padR)));
  const fracY = Math.max(0, Math.min(1, ((m.h - m.padB) - svgY) / (m.h - m.padT - m.padB)));
  return {
    nightMin: Math.max(0, Math.min(960, Math.round((fracX * 960) / 15) * 15)),
    time: nightMinToHhmm(fracX * 960),
    temp_f: Math.round(MIN_F + fracY * (MAX_F - MIN_F)),
  };
}

function buildSmoothCurvePaths(segPts, m) {
  if (!segPts.length) return { lineD: "", fillD: "" };
  const baseBottom = m.h - m.padB;
  let lineD = "";
  let fillD = "";
  segPts.forEach((p, i) => {
    const x = curveMapMinX(p.nightMin, m);
    const y = curveMapY(p.temp_f, m);
    if (i === 0) {
      lineD += `M ${x.toFixed(1)} ${y.toFixed(1)}`;
      fillD += `M ${x.toFixed(1)} ${baseBottom.toFixed(1)} L ${x.toFixed(1)} ${y.toFixed(1)}`;
    } else {
      const px = curveMapMinX(segPts[i - 1].nightMin, m);
      const py = curveMapY(segPts[i - 1].temp_f, m);
      const span = Math.max(0, x - px);
      const bend = Math.min(18, span * 0.25);
      lineD += ` L ${(x - bend).toFixed(1)} ${py.toFixed(1)} C ${(x - bend * 0.3).toFixed(1)} ${py.toFixed(1)}, ${(x - bend * 0.2).toFixed(1)} ${y.toFixed(1)}, ${x.toFixed(1)} ${y.toFixed(1)}`;
      fillD += ` L ${(x - bend).toFixed(1)} ${py.toFixed(1)} C ${(x - bend * 0.3).toFixed(1)} ${py.toFixed(1)}, ${(x - bend * 0.2).toFixed(1)} ${y.toFixed(1)}, ${x.toFixed(1)} ${y.toFixed(1)}`;
    }
    if (i === segPts.length - 1) {
      fillD += ` L ${x.toFixed(1)} ${baseBottom.toFixed(1)} Z`;
    }
  });
  return { lineD, fillD };
}

function renderScheduleCurveSvg(sched) {
  const svg = document.getElementById("sched-curve-svg");
  const m = curveMetrics();
  svg.setAttribute("viewBox", `0 0 ${m.w} ${m.h}`);
  const isAdaptive = schedModeDraft === "adaptive" && Boolean(adaptiveDraft);

  const axisFont = m.compact ? 11.5 : 11;
  const nodeFont = m.compact ? 12.5 : 11.5;

  const gridTemps = [60, 75, 90, 105];
  const hGrid = gridTemps.map((f) => {
    const y = curveMapY(f, m).toFixed(1);
    return `
      <line x1="${m.padL}" y1="${y}" x2="${m.w - m.padR}" y2="${y}" stroke="rgba(255,255,255,0.055)"/>
      <text x="${m.padL - 8}" y="${(Number(y) + 4).toFixed(1)}" text-anchor="end" fill="#5c6573" font-size="${axisFont}">${fmtTemp(f)}</text>
    `;
  }).join("");

  const gridTimes = m.compact
    ? [["20:00", "8 PM"], ["00:00", "12 AM"], ["04:00", "4 AM"], ["08:00", "8 AM"], ["12:00", "12 PM"]]
    : [
        ["20:00", "8 PM"], ["22:00", "10 PM"], ["00:00", "12 AM"], ["02:00", "2 AM"],
        ["04:00", "4 AM"], ["06:00", "6 AM"], ["08:00", "8 AM"], ["10:00", "10 AM"], ["12:00", "12 PM"],
      ];
  const vGrid = gridTimes.map(([t, lbl]) => {
    const x = curveMapX(t, m).toFixed(1);
    return `
      <line x1="${x}" y1="${m.padT}" x2="${x}" y2="${m.h - m.padB}" stroke="rgba(255,255,255,0.035)"/>
      <text x="${x}" y="${m.h - 8}" text-anchor="middle" fill="#5c6573" font-size="${axisFont}">${lbl}</text>
    `;
  }).join("");

  const hasTw = Boolean(sched.alarm?.enabled && sched.alarm?.thermal_wake);
  const aMin = sched.alarm?.enabled ? hhmmToNightMin(sched.alarm.time) : null;
  const rampMin = hasTw ? Math.max(0, Number(sched.alarm.ramp_minutes ?? 30)) : 0;
  const holdMin = hasTw ? Math.max(0, Number(sched.alarm.hold_minutes ?? 15)) : 0;
  const rStart = hasTw ? Math.max(0, aMin - rampMin) : null;
  const hEnd = hasTw ? Math.min(960, aMin + holdMin) : null;
  const peakF = Number(sched.alarm?.temp_f ?? 108);

  let bodySvg = "";
  let postLineD = "";
  let wakeStartF = 70;
  let visibleNodes = [];

  if (isAdaptive) {
    const b = buildAdaptiveBand(adaptiveDraft, sched.power_off, state?.[schedSide]?.bed_entry_at, hasTw, rStart);
    const x0 = curveMapMinX(b.prepMin, m);
    const x1 = curveMapMinX(b.bandEnd, m);
    const yTop = curveMapY(b.maxF, m);
    const yBot = curveMapY(b.minF, m);
    const bandH = Math.max(6, yBot - yTop);
    const yMid = curveMapY(b.entryF, m);
    const yDeep = curveMapY(b.deepF, m);
    const yRem = curveMapY(b.remF, m);
    const baseBottom = m.h - m.padB;

    const liveLine = b.liveEntry != null && b.liveEntry >= b.prepMin && b.liveEntry <= b.bandEnd
      ? (() => {
          const lx = curveMapMinX(b.liveEntry, m).toFixed(1);
          return `<line x1="${lx}" y1="${m.padT + 6}" x2="${lx}" y2="${baseBottom}" stroke="rgba(92,214,160,0.45)" stroke-dasharray="3 4" stroke-width="1.2"/>`;
        })()
      : "";

    bodySvg = `
      <rect x="${x0.toFixed(1)}" y="${yMid.toFixed(1)}" width="${Math.max(4, x1 - x0).toFixed(1)}" height="${Math.max(0, baseBottom - yMid).toFixed(1)}" fill="url(#curveFill)" opacity="0.65"/>
      <rect x="${x0.toFixed(1)}" y="${yTop.toFixed(1)}" width="${Math.max(4, x1 - x0).toFixed(1)}" height="${bandH.toFixed(1)}" rx="6" fill="url(#adaptiveBand)"/>
      <line x1="${x0.toFixed(1)}" y1="${yRem.toFixed(1)}" x2="${x1.toFixed(1)}" y2="${yRem.toFixed(1)}" stroke="${thermalColors(b.remF).stroke}" stroke-width="1.25" stroke-dasharray="4 4" opacity="0.5"/>
      <line x1="${x0.toFixed(1)}" y1="${yDeep.toFixed(1)}" x2="${x1.toFixed(1)}" y2="${yDeep.toFixed(1)}" stroke="${thermalColors(b.deepF).stroke}" stroke-width="1.25" stroke-dasharray="4 4" opacity="0.5"/>
      <line x1="${x0.toFixed(1)}" y1="${yMid.toFixed(1)}" x2="${x1.toFixed(1)}" y2="${yMid.toFixed(1)}" stroke="url(#curveGrad)" stroke-width="2.5" stroke-linecap="round"/>
      ${liveLine}
    `;

    wakeStartF = b.entryF;
    if (hasTw && b.offMin > hEnd) {
      const x2 = curveMapMinX(hEnd, m);
      const yPeak = curveMapY(peakF, m);
      const xOff = curveMapMinX(b.offMin, m);
      const dropSpan = Math.min(18, Math.max(8, (xOff - x2) * 0.22));
      postLineD = `M ${x2.toFixed(1)} ${yPeak.toFixed(1)} C ${(x2 + dropSpan * 0.4).toFixed(1)} ${yPeak.toFixed(1)}, ${(x2 + dropSpan * 0.6).toFixed(1)} ${yMid.toFixed(1)}, ${(x2 + dropSpan).toFixed(1)} ${yMid.toFixed(1)} L ${xOff.toFixed(1)} ${yMid.toFixed(1)}`;
    }
    visibleNodes = b.nodes;
  } else {
    const pts = buildOvernightPoints(sched);
    const offMin = pts.length ? pts[pts.length - 1].nightMin : 960;
    const prePts = hasTw
      ? (pts.length && pts[0].nightMin < rStart
          ? [
              ...pts.filter((p) => p.nightMin < rStart),
              { nightMin: rStart, temp_f: scheduleTempAtNightMin(pts, rStart), kind: "join" },
            ]
          : [])
      : pts;
    const { lineD, fillD } = buildSmoothCurvePaths(prePts, m);
    bodySvg = `
      ${fillD ? `<path d="${fillD}" fill="url(#curveFill)"/>` : ""}
      ${lineD ? `<path d="${lineD}" fill="none" stroke="url(#curveGrad)" stroke-width="2.6" stroke-linecap="round" stroke-linejoin="round"/>` : ""}
    `;
    wakeStartF = scheduleTempAtNightMin(pts, rStart ?? 0);
    if (hasTw && offMin > hEnd) {
      const afterF = scheduleTempAtNightMin(pts, hEnd);
      const x2 = curveMapMinX(hEnd, m);
      const yPeak = curveMapY(peakF, m);
      const yAfter = curveMapY(afterF, m);
      const tailPts = pts.filter((p) => p.nightMin > hEnd);
      const nextX = tailPts.length ? curveMapMinX(tailPts[0].nightMin, m) : x2;
      const dropSpan = Math.min(18, Math.max(8, (nextX - x2) * 0.22));
      postLineD = `M ${x2.toFixed(1)} ${yPeak.toFixed(1)} C ${(x2 + dropSpan * 0.4).toFixed(1)} ${yPeak.toFixed(1)}, ${(x2 + dropSpan * 0.6).toFixed(1)} ${yAfter.toFixed(1)}, ${(x2 + dropSpan).toFixed(1)} ${yAfter.toFixed(1)}`;
      let prevTemp = afterF;
      let prevX = x2 + dropSpan;
      tailPts.forEach((p) => {
        const tx = curveMapMinX(p.nightMin, m);
        const ty = curveMapY(p.temp_f, m);
        const span = Math.max(0, tx - prevX);
        const bend = Math.min(18, span * 0.25);
        const py = curveMapY(prevTemp, m);
        postLineD += ` L ${(tx - bend).toFixed(1)} ${py.toFixed(1)} C ${(tx - bend * 0.3).toFixed(1)} ${py.toFixed(1)}, ${(tx - bend * 0.2).toFixed(1)} ${ty.toFixed(1)}, ${tx.toFixed(1)} ${ty.toFixed(1)}`;
        prevTemp = p.temp_f;
        prevX = tx;
      });
    }
    visibleNodes = pts.filter((p) => !hasTw || p.kind === "off" || p.nightMin < rStart || p.nightMin > hEnd);
  }

  // Dedicated top alarm lane + integrated thermal wake ramp preview
  const alarmEl = sched.alarm?.enabled ? (() => {
    const ax = curveMapMinX(aMin, m);
    const pillText = hasTw ? `Wake ${sched.alarm.time} · ${fmtTemp(peakF)}` : `Alarm ${sched.alarm.time}`;
    const pillW = hasTw ? (m.compact ? 120 : 118) : (m.compact ? 94 : 92);
    const pillX = Math.max(m.padL, Math.min(m.w - m.padR - pillW, ax - pillW / 2));

    let rampSvg = "";
    if (hasTw) {
      const x0 = curveMapMinX(rStart, m);
      const y0 = curveMapY(wakeStartF, m);
      const x1 = ax;
      const y1 = curveMapY(peakF, m);
      const x2 = curveMapMinX(hEnd, m);
      const baseBottom = m.h - m.padB;
      const cx1 = (x0 + (x1 - x0) * 0.45).toFixed(1);
      const cx2 = (x0 + (x1 - x0) * 0.65).toFixed(1);
      const rampPath = rampMin > 0
        ? `M ${x0.toFixed(1)} ${y0.toFixed(1)} C ${cx1} ${y0.toFixed(1)}, ${cx2} ${y1.toFixed(1)}, ${x1.toFixed(1)} ${y1.toFixed(1)} L ${x2.toFixed(1)} ${y1.toFixed(1)}`
        : `M ${x1.toFixed(1)} ${y0.toFixed(1)} L ${x1.toFixed(1)} ${y1.toFixed(1)} L ${x2.toFixed(1)} ${y1.toFixed(1)}`;
      const rampFill = `${rampPath} L ${x2.toFixed(1)} ${baseBottom.toFixed(1)} L ${x0.toFixed(1)} ${baseBottom.toFixed(1)} Z`;
      rampSvg = `
        <path d="${rampFill}" fill="url(#wakeFill)"/>
        <path d="${rampPath}" fill="none" stroke="#eab65d" stroke-width="2.6" stroke-linecap="round" stroke-linejoin="round"/>
        <circle cx="${x1.toFixed(1)}" cy="${y1.toFixed(1)}" r="5" fill="#050608" stroke="#eab65d" stroke-width="2.4"/>
        ${holdMin > 0 ? `<circle cx="${x2.toFixed(1)}" cy="${y1.toFixed(1)}" r="2.8" fill="#eab65d"/>` : ""}
      `;
    }

    return `
      <line x1="${ax.toFixed(1)}" y1="28" x2="${ax.toFixed(1)}" y2="${m.h - m.padB}" stroke="rgba(234,182,93,0.45)" stroke-dasharray="3 4" stroke-width="1.2"/>
      ${rampSvg}
      <rect x="${pillX.toFixed(1)}" y="5" width="${pillW}" height="21" rx="10.5" fill="rgba(234,182,93,0.16)" stroke="rgba(234,182,93,0.45)" stroke-width="1"/>
      <text x="${(pillX + pillW / 2).toFixed(1)}" y="19" text-anchor="middle" fill="#f3cd85" font-size="${axisFont}" font-weight="500">${pillText}</text>
    `;
  })() : "";

  // Interactive draggable nodes with collision-safe placement + background halo
  const nodes = visibleNodes.map((p) => {
    const x = curveMapMinX(p.nightMin, m);
    const y = curveMapY(p.temp_f, m);
    const col = p.kind === "off" ? "#6e7785" : thermalColors(p.temp_f).stroke;
    let labelX = x;
    let labelY = p.place === "below" ? y + 21 : y - 14;
    let anchor = "middle";
    if (p.kind === "off") {
      labelY = y + 20;
      if (x > m.w - 62) anchor = "end";
    } else if (p.kind === "ad-prep" && x < m.padL + 42) {
      anchor = "start";
    } else if (p.temp_f >= 98) {
      labelX = x - 13;
      labelY = y + 4;
      anchor = "end";
    }
    const labelText = p.kind === "off"
      ? `Off ${p.time}`
      : p.tag
        ? (m.compact ? `${p.tag} ${fmtTemp(p.temp_f)}` : `${p.tag} ${fmtTemp(p.temp_f)}`)
        : fmtTemp(p.temp_f);
    const dataAttrs = p.kind === "pt"
      ? `data-node-kind="pt" data-pt-idx="${p.ptIdx}"`
      : `data-node-kind="${p.kind}"`;
    return `
      <g class="curve-node" ${dataAttrs}>
        <circle cx="${x.toFixed(1)}" cy="${y.toFixed(1)}" r="18" fill="transparent"/>
        <circle cx="${x.toFixed(1)}" cy="${y.toFixed(1)}" r="6" fill="#050608" stroke="${col}" stroke-width="2.6"/>
        <text class="svg-label-halo" x="${labelX.toFixed(1)}" y="${labelY.toFixed(1)}" text-anchor="${anchor}" fill="${p.kind === "off" ? "#7e8796" : "#e4e9f0"}" font-size="${nodeFont}" font-weight="500">${labelText}</text>
      </g>
    `;
  }).join("");

  svg.innerHTML = `
    <defs>
      <linearGradient id="curveGrad" x1="0" y1="1" x2="0" y2="0">
        <stop offset="0%" stop-color="#6eb5ff"/>
        <stop offset="50%" stop-color="#b7c2d0"/>
        <stop offset="80%" stop-color="#f2a65a"/>
        <stop offset="100%" stop-color="#e87a64"/>
      </linearGradient>
      <linearGradient id="curveFill" x1="0" y1="0" x2="0" y2="1">
        <stop offset="0%" stop-color="rgba(242,166,90,0.14)"/>
        <stop offset="100%" stop-color="rgba(110,181,255,0.015)"/>
      </linearGradient>
      <linearGradient id="adaptiveBand" x1="0" y1="0" x2="0" y2="1">
        <stop offset="0%" stop-color="rgba(242,166,90,0.18)"/>
        <stop offset="100%" stop-color="rgba(110,181,255,0.20)"/>
      </linearGradient>
      <linearGradient id="wakeFill" x1="0" y1="0" x2="0" y2="1">
        <stop offset="0%" stop-color="rgba(234,182,93,0.20)"/>
        <stop offset="100%" stop-color="rgba(234,182,93,0.0)"/>
      </linearGradient>
    </defs>
    ${hGrid}
    ${vGrid}
    ${bodySvg}
    ${postLineD ? `<path d="${postLineD}" fill="none" stroke="url(#curveGrad)" stroke-width="2.2" stroke-dasharray="4 4" stroke-linecap="round" opacity="0.34"/>` : ""}
    ${alarmEl}
    ${nodes}
  `;

  attachCurveDrag(svg);
}

function attachCurveDrag(svg) {
  const toSvgCoords = (e) => {
    const m = curveMetrics();
    const rect = svg.getBoundingClientRect();
    return {
      m,
      x: ((e.clientX - rect.left) / rect.width) * m.w,
      y: ((e.clientY - rect.top) / rect.height) * m.h,
    };
  };

  svg.onpointerdown = (e) => {
    const g = e.target.closest(".curve-node");
    if (!g || !schedDraft) return;
    draggingNode = {
      kind: g.dataset.nodeKind,
      ptIdx: g.dataset.ptIdx != null ? Number(g.dataset.ptIdx) : undefined,
      startX: e.clientX,
      startY: e.clientY,
      moved: false,
      before: structuredClone(schedDraft),
      beforeAdaptive: adaptiveDraft ? structuredClone(adaptiveDraft) : null,
    };
    svg.setPointerCapture(e.pointerId);
  };

  svg.onpointermove = (e) => {
    if (!draggingNode || !schedDraft) return;
    if (!draggingNode.moved) {
      if (Math.hypot(e.clientX - draggingNode.startX, e.clientY - draggingNode.startY) < 6) {
        return;
      }
      draggingNode.moved = true;
    }
    const { m, x, y } = toSvgCoords(e);
    const { nightMin, time, temp_f } = curveUnmap(x, y, m);
    const hint = document.getElementById("curve-hint");

    if (draggingNode.kind.startsWith("ad-") && adaptiveDraft) {
      if (draggingNode.kind === "ad-prep") {
        adaptiveDraft.prep_time = time;
        adaptiveDraft.entry_temp_f = temp_f;
        if (hint) hint.textContent = `Bedtime prep ${time} · ${fmtTemp(temp_f)}`;
      } else if (draggingNode.kind === "ad-deep") {
        adaptiveDraft.deep_temp_f = temp_f;
        if (hint) hint.textContent = `Deep sleep · ${fmtTemp(temp_f)} (auto-detected cycles)`;
      } else if (draggingNode.kind === "ad-late") {
        adaptiveDraft.late_temp_f = temp_f;
        if (hint) hint.textContent = `REM sleep · ${fmtTemp(temp_f)} (auto-detected cycles)`;
      }
      renderScheduleCurveSvg(schedDraft);
      return;
    }

    if (draggingNode.kind === "on") {
      schedDraft.power_on = time;
      schedDraft.on_temp_f = temp_f;
    } else if (draggingNode.kind === "off") {
      schedDraft.power_off = time;
    } else if (draggingNode.kind === "pt" && schedDraft.points[draggingNode.ptIdx]) {
      schedDraft.points[draggingNode.ptIdx].time = time;
      schedDraft.points[draggingNode.ptIdx].temp_f = temp_f;
    }
    if (hint) {
      hint.textContent = draggingNode.kind === "off"
        ? `Morning off · ${time}`
        : `${time} · ${fmtTemp(temp_f)}`;
    }
    renderScheduleCurveSvg(schedDraft);
  };

  const finishDrag = () => {
    if (!draggingNode) return;
    const { kind, moved, before, beforeAdaptive } = draggingNode;
    draggingNode = null;
    const hint = document.getElementById("curve-hint");
    if (hint) hint.textContent = defaultCurveHint();
    if (moved && kind.startsWith("ad-") && adaptiveDraft) {
      if (JSON.stringify(beforeAdaptive) !== JSON.stringify(adaptiveDraft)) {
        resetInputUndoBurst();
        pushAdaptiveUndo(schedSide, schedModeDraft, beforeAdaptive, "adaptive drag");
        state.config[schedSide].adaptive = structuredClone(adaptiveDraft);
        renderScheduleView();
        persistAdaptiveDraft(true);
      }
      return;
    }
    if (moved && JSON.stringify(before) !== JSON.stringify(schedDraft)) {
      resetInputUndoBurst();
      pushScheduleUndo(schedSide, { [schedDay]: before }, "curve drag");
      renderScheduleView();
      persistScheduleDraft(true);
    }
  };
  svg.onpointerup = finishDrag;
  svg.onpointercancel = finishDrag;
}

window.addEventListener("resize", () => {
  if (activeView === "schedules" && schedDraft) {
    renderScheduleCurveSvg(schedDraft);
  }
});

function renderHardwareView() {
  if (!state) return;
  const hw = state.hardware;

  const fmtLoop = (rt) => {
    if (rt.current_temp_c == null) return "—";
    const base = `${rt.current_temp_c.toFixed(2)} °C`;
    const parts = [];
    if (rt.is_on && rt.return_temp_c != null && rt.supply_temp_c != null) {
      parts.push(`TEC ${rt.supply_temp_c.toFixed(1)}°`);
    }
    if (rt.is_on && rt.wire_target_f != null && Math.abs(rt.wire_target_f - rt.target_temp_f) >= 0.3) {
      const df = rt.wire_target_f - rt.target_temp_f;
      parts.push(`PI ${fmtTemp(rt.wire_target_f, 1)} (${fmtDelta(df)})`);
    }
    if (parts.length) {
      return `${base} <span style="font-size:12px;color:var(--ink-dim);font-weight:400;">· ${parts.join(" · ")}</span>`;
    }
    return base;
  };

  document.getElementById("panel-vitals").innerHTML = `
    <div class="panel-title"><span>Thermal & Hub Vitals</span><span class="panel-title-meta">Uptime ${Math.floor(state.uptime_secs / 60)}m</span></div>
    <div class="metrics-grid">
      <div class="metric-box"><div class="metric-label">${state.config.left.name} water loop</div><div class="metric-val">${fmtLoop(state.left)}</div></div>
      <div class="metric-box"><div class="metric-label">${state.config.right.name} water loop</div><div class="metric-val">${fmtLoop(state.right)}</div></div>
      <div class="metric-box"><div class="metric-label">Heatsink</div><div class="metric-val">${hw.heatsink_c != null ? hw.heatsink_c.toFixed(1) + " °C" : "—"}</div></div>
      <div class="metric-box"><div class="metric-label">Hub dew point</div><div class="metric-val">${hw.condensation ? hw.condensation.dew_point_c.toFixed(1) + " °C" : "—"}</div></div>
      <div class="metric-box"><div class="metric-label">Top / bottom fan</div><div class="metric-val">${hw.top_fan_rpm ?? "—"} / ${hw.bottom_fan_rpm ?? "—"} rpm</div></div>
      <div class="metric-box"><div class="metric-label">Solenoid current</div><div class="metric-val">${hw.solenoid_amps != null ? (hw.solenoid_amps * 1000).toFixed(2) + " mA" : "—"}</div></div>
    </div>
  `;

  const cw = hw.capwater;
  let cwPct = 50;
  if (cw && cw.empty != null && cw.full != null && cw.empty !== cw.full) {
    cwPct = Math.max(0, Math.min(100, ((cw.empty - cw.raw) / (cw.empty - cw.full)) * 100));
  }
  let cwAge = "";
  if (cw && cw.updated_at) {
    const mins = Math.max(0, Math.floor((Date.now() - Date.parse(cw.updated_at)) / 60000));
    cwAge = mins < 1 ? " · just now" : mins < 60 ? ` · ${mins}m ago` : ` · ${Math.floor(mins / 60)}h ago`;
  }
  const cwFallback = hw.water_tank_present === true
    ? "Tank full · next sample ≤30m"
    : hw.water_tank_present === false
      ? "Tank low · next sample ≤30m"
      : "Waiting for 30m MCU sample…";
  const bm = state.benchmark || { active: false, history: [], live_samples: [] };
  const fmtMMSS = (s) => {
    const n = Math.max(0, Math.floor(s || 0));
    return `${Math.floor(n / 60)}:${String(n % 60).padStart(2, "0")}`;
  };
  const cToF = (c) => (c * 9) / 5 + 32;
  const unitScale = (state.config.temperature_unit || "fahrenheit") === "celsius" ? 5 / 9 : 1;
  const fmtRate = (fPerMin) => fPerMin == null ? "—" : `${(fPerMin * unitScale).toFixed(1)}`;
  const fmtDrop = (df) => {
    if (df == null) return "—";
    const scaled = Math.abs(df) * unitScale;
    return df >= 0 ? `−${scaled.toFixed(1)}°` : `+${scaled.toFixed(1)}°`;
  };
  const leftName = state.config.left.name || "Left";
  const rightName = state.config.right.name || "Right";

  const renderBenchSvg = (samples, opts = {}) => {
    const W = 460, H = 166, padL = 38, padR = 14, padT = 18, padB = 22;
    const plotW = W - padL - padR;
    const plotH = H - padT - padB;
    const pts = samples || [];
    const lastT = pts.length ? (pts[pts.length - 1].t_s || 0) : 0;
    const totalSecs = Math.max(opts.totalSecs || 1080, lastT, 60);
    const heatSecs = Math.min(totalSecs, Math.max(0, opts.heatSecs ?? 360));
    const vals = [];
    pts.forEach((p) => { if (p.l_f != null) vals.push(p.l_f); if (p.r_f != null) vals.push(p.r_f); });
    if (opts.ambientF != null) vals.push(opts.ambientF);
    const minY = Math.min(54, ...vals) - 2;
    const maxY = Math.max(112, ...vals) + 2;
    const xOf = (t) => padL + (Math.min(totalSecs, Math.max(0, t)) / totalSecs) * plotW;
    const yOf = (v) => padT + (1 - (v - minY) / Math.max(1, maxY - minY)) * plotH;
    const splitX = xOf(heatSecs);

    const yTicks = [60, 75, 90, 110].filter((f) => f >= minY && f <= maxY);
    const yGrid = yTicks.map((f) => {
      const y = yOf(f).toFixed(1);
      return `
        <line x1="${padL}" y1="${y}" x2="${W - padR}" y2="${y}" stroke="rgba(255,255,255,0.06)" stroke-width="1"/>
        <text x="${padL - 7}" y="${(Number(y) + 3.5).toFixed(1)}" text-anchor="end" fill="rgba(228,233,240,0.42)" font-size="10.5">${fmtTemp(f, 0)}</text>`;
    }).join("");

    const hasHeat = heatSecs > 0;
    const totalMin = Math.round(totalSecs / 60);
    const stepMin = totalMin <= 6 ? 2 : totalMin <= 18 ? 6 : totalMin <= 30 ? 10 : 15;
    const xTickMins = [];
    for (let m = 0; m <= totalMin; m += stepMin) xTickMins.push(m);
    if (xTickMins[xTickMins.length - 1] !== totalMin) xTickMins.push(totalMin);
    const xAxis = xTickMins.map((m) => {
      const x = xOf(m * 60).toFixed(1);
      const anchor = m === 0 ? "start" : m === totalMin ? "end" : "middle";
      return `<text x="${x}" y="${H - 5}" text-anchor="${anchor}" fill="rgba(228,233,240,0.40)" font-size="10">${m}m</text>`;
    }).join("");

    const ambLine = opts.ambientF != null ? (() => {
      const ay = yOf(opts.ambientF).toFixed(1);
      return `
        <line x1="${padL}" y1="${ay}" x2="${W - padR}" y2="${ay}" stroke="rgba(255,255,255,0.22)" stroke-width="1" stroke-dasharray="3 4"/>
        <text x="${W - padR - 3}" y="${(Number(ay) - 4).toFixed(1)}" text-anchor="end" fill="rgba(228,233,240,0.46)" font-size="9.5">Room ${fmtTemp(opts.ambientF, 0)}</text>`;
    })() : "";

    const series = (key) => pts.filter((p) => p[key] != null);
    const lPts = series("l_f");
    const rPts = series("r_f");
    const toPoly = (arr, key) => arr.map((p) => `${xOf(p.t_s).toFixed(1)},${yOf(p[key]).toFixed(1)}`).join(" ");
    const liveDot = (arr, key, color) => {
      if (!opts.live || !arr.length) return "";
      const p = arr[arr.length - 1];
      const cx = xOf(p.t_s).toFixed(1), cy = yOf(p[key]).toFixed(1);
      return `<circle cx="${cx}" cy="${cy}" r="6.5" fill="${color}" opacity="0.22"/><circle cx="${cx}" cy="${cy}" r="3.2" fill="${color}"/>`;
    };
    const waitingHint = pts.length < 2
      ? `<text x="${(padL + plotW / 2).toFixed(1)}" y="${(padT + plotH / 2 + 4).toFixed(1)}" text-anchor="middle" fill="rgba(228,233,240,0.38)" font-size="11">Collecting first samples…</text>`
      : "";

    return `
      <svg viewBox="0 0 ${W} ${H}" preserveAspectRatio="xMidYMid meet">
        ${hasHeat ? `<rect x="${padL}" y="${padT}" width="${Math.max(0, splitX - padL).toFixed(1)}" height="${plotH}" fill="rgba(242,166,90,0.045)"/>` : ""}
        <rect x="${(hasHeat ? splitX : padL).toFixed(1)}" y="${padT}" width="${Math.max(0, W - padR - (hasHeat ? splitX : padL)).toFixed(1)}" height="${plotH}" fill="rgba(110,181,255,0.04)"/>
        ${hasHeat ? `<text x="${padL + 6}" y="${padT - 5}" fill="rgba(242,166,90,0.68)" font-size="9.5" font-weight="500">Heat ${fmtTemp(110, 0)}</text>` : ""}
        <text x="${((hasHeat ? splitX : padL) + 6).toFixed(1)}" y="${padT - 5}" fill="rgba(110,181,255,0.72)" font-size="9.5" font-weight="500">Cool ${fmtTemp(55, 0)}</text>
        ${yGrid}
        ${ambLine}
        ${hasHeat ? `<line x1="${splitX.toFixed(1)}" y1="${padT}" x2="${splitX.toFixed(1)}" y2="${padT + plotH}" stroke="rgba(255,255,255,0.16)" stroke-width="1" stroke-dasharray="3 3"/>` : ""}
        ${lPts.length >= 2 ? `<polyline fill="none" stroke="#6eb5ff" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round" points="${toPoly(lPts, "l_f")}"/>` : ""}
        ${rPts.length >= 2 ? `<polyline fill="none" stroke="#f2a65a" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round" points="${toPoly(rPts, "r_f")}"/>` : ""}
        ${liveDot(lPts, "l_f", "#6eb5ff")}
        ${liveDot(rPts, "r_f", "#f2a65a")}
        ${waitingHint}
        ${xAxis}
      </svg>`;
  };

  const bmPanel = document.getElementById("panel-benchmark");
  if (bmPanel) {
    if (bm.active) {
      const isCool = bm.phase === "cooling";
      const pct = bm.total_secs > 0 ? Math.min(100, Math.max(1.5, (bm.elapsed_secs / bm.total_secs) * 100)) : 0;
      const heatSecs = isCool ? Math.max(0, bm.total_secs - bm.phase_total_secs) : bm.phase_total_secs;
      const splitPct = bm.total_secs > 0 && heatSecs > 0 ? Math.min(95, Math.max(5, (heatSecs / bm.total_secs) * 100)) : 0;
      const remainSecs = Math.max(0, bm.total_secs - bm.elapsed_secs);
      const phaseClass = isCool ? "cooling" : "heating";
      const phaseLabel = isCool ? `Cooling · ${fmtTemp(55, 0)}` : `Heating · ${fmtTemp(110, 0)}`;
      const ambF = hw.ambient ? hw.ambient.temp_f : null;
      const lSup = state.left.supply_temp_c != null ? `TEC ${fmtTemp(cToF(state.left.supply_temp_c), 0)}` : "Loop return";
      const rSup = state.right.supply_temp_c != null ? `TEC ${fmtTemp(cToF(state.right.supply_temp_c), 0)}` : "Loop return";
      const fanSub = hw.top_fan_rpm != null ? `Fan ${hw.top_fan_rpm} rpm` : "Hub sink";

      bmPanel.innerHTML = `
        <div class="panel-title">
          <span>Thermal Benchmark</span>
          <span class="bench-pill ${phaseClass}"><span class="bench-dot"></span>${phaseLabel}</span>
        </div>
        <div class="bench-progress-wrap">
          <div class="bench-progress-head">
            <span>${isCool ? "Cool pull-down" : "Heat soak"} · ${fmtMMSS(bm.phase_elapsed_secs)} / ${fmtMMSS(bm.phase_total_secs)}</span>
            <span class="bench-eta">${fmtMMSS(remainSecs)} left</span>
          </div>
          <div class="bench-progress-track">
            <div class="bench-progress-fill ${phaseClass}" style="width:${pct.toFixed(1)}%"></div>
            ${splitPct > 0 ? `<div class="bench-progress-split" style="left:${splitPct.toFixed(1)}%"></div>` : ""}
          </div>
        </div>
        <div class="bench-stage">
          <div class="bench-legend">
            <div class="bench-legend-items">
              <span class="bench-legend-item"><span class="bench-swatch" style="background:#6eb5ff"></span>${escapeHtml(leftName)}</span>
              <span class="bench-legend-item"><span class="bench-swatch" style="background:#f2a65a"></span>${escapeHtml(rightName)}</span>
              ${ambF != null ? `<span class="bench-legend-item"><span class="bench-swatch-dash"></span>Room</span>` : ""}
            </div>
            <span style="color:var(--ink-dim);">${bm.live_samples.length} pts</span>
          </div>
          ${renderBenchSvg(bm.live_samples, { totalSecs: bm.total_secs, heatSecs, ambientF: ambF, live: true })}
        </div>
        <div class="bench-stats-3">
          <div class="bench-stat">
            <div class="bench-stat-label">${escapeHtml(leftName)} water</div>
            <div class="bench-stat-val" style="color:var(--cool);">${state.left.current_temp_f != null ? fmtTemp(state.left.current_temp_f, 1) : "—"}</div>
            <div class="bench-stat-sub">${lSup}</div>
          </div>
          <div class="bench-stat">
            <div class="bench-stat-label">${escapeHtml(rightName)} water</div>
            <div class="bench-stat-val" style="color:var(--warm);">${state.right.current_temp_f != null ? fmtTemp(state.right.current_temp_f, 1) : "—"}</div>
            <div class="bench-stat-sub">${rSup}</div>
          </div>
          <div class="bench-stat">
            <div class="bench-stat-label">Heatsink</div>
            <div class="bench-stat-val">${hw.heatsink_c != null ? `${hw.heatsink_c.toFixed(1)}°C` : "—"}</div>
            <div class="bench-stat-sub">${fanSub}</div>
          </div>
        </div>
        <button class="btn btn-danger-quiet" id="btn-bench-stop">Stop benchmark</button>
      `;
      document.getElementById("btn-bench-stop").onclick = () =>
        api("/api/benchmark/stop", "POST").then(() => toast("Thermal benchmark stopped"));
    } else {
      const hist = bm.history || [];
      if (benchHistoryIdx >= hist.length) benchHistoryIdx = 0;
      const run = hist.length ? hist[benchHistoryIdx] : null;
      const gradeCls = run ? (["healthy", "fair", "degraded"].includes(run.grade) ? run.grade : "idle") : "idle";
      const gradeText = run ? run.grade.charAt(0).toUpperCase() + run.grade.slice(1) : "Ready";
      const histPills = hist.length > 1
        ? `<div class="bench-hist-pills">${hist.slice(0, 5).map((h, i) => {
            const lbl = i === 0 ? "Latest" : new Date(h.started_at).toLocaleDateString([], { month: "short", day: "numeric" });
            return `<button class="bench-hist-pill ${i === benchHistoryIdx ? "active" : ""}" data-bench-idx="${i}">${lbl}</button>`;
          }).join("")}</div>`
        : "";
      const bodyHtml = run ? `
        <div class="bench-hist-row">
          <span style="font-size:12px;color:var(--ink-dim);">${new Date(run.started_at).toLocaleString([], { month: "short", day: "numeric", hour: "numeric", minute: "2-digit" })}${run.status && run.status !== "completed" ? ` · ${escapeHtml(run.status)}` : ""}</span>
          ${histPills}
        </div>
        <div class="bench-stage">
          <div class="bench-legend">
            <div class="bench-legend-items">
              <span class="bench-legend-item"><span class="bench-swatch" style="background:#6eb5ff"></span>${escapeHtml(leftName)}</span>
              <span class="bench-legend-item"><span class="bench-swatch" style="background:#f2a65a"></span>${escapeHtml(rightName)}</span>
              ${run.ambient_f != null ? `<span class="bench-legend-item"><span class="bench-swatch-dash"></span>Room</span>` : ""}
            </div>
            <span style="color:var(--ink-dim);">${Math.round((run.heat_secs + run.cool_secs) / 60)}m run</span>
          </div>
          ${renderBenchSvg(run.samples, { totalSecs: run.heat_secs + run.cool_secs, heatSecs: run.heat_secs, ambientF: run.ambient_f, live: false })}
        </div>
        <div class="bench-stats-3 bench-metrics-grid">
          <div class="bench-stat">
            <div class="bench-stat-label">Cool vs Room</div>
            <div class="bench-stat-val">${run.delta_below_ambient_left_f != null ? `${fmtDrop(run.delta_below_ambient_left_f)} / ${fmtDrop(run.delta_below_ambient_right_f)}` : "—"}</div>
            <div class="bench-stat-sub">${run.ambient_f != null ? `Room ${fmtTemp(run.ambient_f, 1)}` : "Ambient —"}</div>
          </div>
          <div class="bench-stat">
            <div class="bench-stat-label">Cool Rate</div>
            <div class="bench-stat-val">${run.cool_rate_left_f_per_min != null ? `${fmtRate(run.cool_rate_left_f_per_min)} / ${fmtRate(run.cool_rate_right_f_per_min)}` : "—"}</div>
            <div class="bench-stat-sub">${unitLabel()}/min pull-down</div>
          </div>
          <div class="bench-stat">
            <div class="bench-stat-label">Peak Heatsink</div>
            <div class="bench-stat-val">${run.peak_heatsink_c != null ? `${run.peak_heatsink_c.toFixed(1)}°C` : "—"}</div>
            <div class="bench-stat-sub">${run.peak_top_fan_rpm ? `Fan ${run.peak_top_fan_rpm} rpm` : "Hub sink"}</div>
          </div>
          <div class="bench-stat">
            <div class="bench-stat-label">${escapeHtml(leftName)} Peak / Min</div>
            <div class="bench-stat-val">${run.peak_left_f != null ? fmtTemp(run.peak_left_f, 0) : "—"} / ${run.min_left_f != null ? fmtTemp(run.min_left_f, 0) : "—"}</div>
            <div class="bench-stat-sub">${run.heat_rate_left_f_per_min != null ? `+${fmtRate(run.heat_rate_left_f_per_min)} ${unitLabel()}/m heat` : "Left loop"}</div>
          </div>
          <div class="bench-stat">
            <div class="bench-stat-label">${escapeHtml(rightName)} Peak / Min</div>
            <div class="bench-stat-val">${run.peak_right_f != null ? fmtTemp(run.peak_right_f, 0) : "—"} / ${run.min_right_f != null ? fmtTemp(run.min_right_f, 0) : "—"}</div>
            <div class="bench-stat-sub">${run.heat_rate_right_f_per_min != null ? `+${fmtRate(run.heat_rate_right_f_per_min)} ${unitLabel()}/m heat` : "Right loop"}</div>
          </div>
          <div class="bench-stat">
            <div class="bench-stat-label">L/R Balance</div>
            <div class="bench-stat-val">${run.asymmetry_f != null ? `${(run.asymmetry_f * unitScale).toFixed(1)}${unitLabel()}` : "—"}</div>
            <div class="bench-stat-sub">End cool delta</div>
          </div>
        </div>
        ${(run.notes || []).length ? `<div class="bench-notes">${run.notes.map((n) => `<div>${escapeHtml(n)}</div>`).join("")}</div>` : ""}
      ` : `<div class="bench-empty">Runs a dual-side stress test in Frozen fast mode to measure cooling headroom, heatsink dissipation, and L/R loop balance. Bed must be empty.</div>`;

      const benchBlocked = state.left.present || state.right.present || hw.priming;
      const blockedLabel = (state.left.present || state.right.present) ? "Bed must be empty" : "Priming…";
      bmPanel.innerHTML = `
        <div class="panel-title">
          <span>Thermal Benchmark</span>
          <span class="bench-pill ${gradeCls}">${gradeText}</span>
        </div>
        ${bodyHtml}
        <div class="bench-btn-row">
          <button class="btn btn-primary" data-bench-preset="cool" ${benchBlocked ? "disabled" : ""}>
            ${benchBlocked ? blockedLabel : "Cool test (30m)"}
          </button>
          <button class="btn btn-quiet" data-bench-preset="soak" ${benchBlocked ? "disabled" : ""}>
            ${benchBlocked ? blockedLabel : "Full soak (45m)"}
          </button>
        </div>
      `;
      bmPanel.querySelectorAll("[data-bench-idx]").forEach((b) => {
        b.onclick = () => {
          benchHistoryIdx = Number(b.dataset.benchIdx) || 0;
          renderHardwareView();
        };
      });
      bmPanel.querySelectorAll("[data-bench-preset]").forEach((b) => {
        b.onclick = async () => {
          const isCoolOnly = b.dataset.benchPreset === "cool";
          const payload = isCoolOnly ? { heat_secs: 0, cool_secs: 1800 } : { heat_secs: 900, cool_secs: 1800 };
          try {
            const r = await fetch("/api/benchmark/start", {
              method: "POST",
              headers: { "Content-Type": "application/json" },
              body: JSON.stringify(payload),
            });
            const j = await r.json().catch(() => ({}));
            if (!r.ok) {
              toast(j.error || "Could not start benchmark");
            } else {
              benchHistoryIdx = 0;
              toast(isCoolOnly ? "Cool test started (30m @ 55°F)" : "Full soak started (15m heat → 30m cool)");
            }
          } catch (e) {
            toast("Benchmark request failed");
          }
        };
      });
    }
  }

  document.getElementById("panel-water").innerHTML = `
    <div class="panel-title"><span>Water & Priming</span><span class="panel-title-meta">${hw.priming ? "Priming…" : hw.water_tank_present === false ? "Low / removed" : "Ready"}</span></div>
    <div class="metric-box">
      <div class="metric-label">Capacitive water sensor${cwAge}</div>
      <div class="metric-val">${cw ? cw.raw.toFixed(4) : cwFallback}</div>
      ${cw ? `
        <div class="capwater-bar"><div class="capwater-marker" style="left:${cwPct.toFixed(1)}%"></div></div>
        <div style="display:flex;justify-content:space-between;font-size:11.5px;color:var(--ink-dim);">
          <span>Empty ${cw.empty?.toFixed(2) ?? "—"}</span><span>Full ${cw.full?.toFixed(2) ?? "—"}</span>
        </div>` : ""}
    </div>
    <div class="field-row">
      <label>Daily prime</label>
      <div style="display:flex;gap:10px;align-items:center;">
        <input type="checkbox" id="hw-prime-en" ${state.config.prime.enabled ? "checked" : ""}/>
        <input type="time" id="hw-prime-time" value="${state.config.prime.time}"/>
      </div>
    </div>
    <button class="btn btn-primary" id="btn-prime-now" ${hw.priming ? "disabled" : ""}>${hw.priming ? "Priming in progress…" : "Prime pod now"}</button>
  `;
  document.getElementById("btn-prime-now").onclick = () => api("/api/prime").then(() => toast("Priming started"));
  const savePrime = () => {
    api("/api/prime/config", "PUT", {
      enabled: document.getElementById("hw-prime-en").checked,
      time: document.getElementById("hw-prime-time").value,
    }).then(() => toast("Daily prime updated"));
  };
  document.getElementById("hw-prime-en").onchange = savePrime;
  document.getElementById("hw-prime-time").onchange = savePrime;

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
    <div class="panel-title"><span>6-Zone Presence</span><span class="panel-title-meta">${hw.cap_calibrating ? "Calibrating…" : "Live"}</span></div>
    <div class="cap-bars">${bars}</div>
    <button class="btn btn-quiet" id="btn-cal-pres" ${hw.cap_calibrating ? "disabled" : ""}>
      ${hw.cap_calibrating ? "Keep bed empty for 10s…" : "Calibrate empty bed (10s)"}
    </button>
  `;
  document.getElementById("btn-cal-pres").onclick = () => {
    api("/api/calibrate-presence").then(() => toast("Calibrating empty bed for 10s"));
  };

  const rgb = hw.led_rgb || [110, 181, 255];
  const hex = "#" + rgb.map((c) => c.toString(16).padStart(2, "0")).join("");
  document.getElementById("panel-led").innerHTML = `
    <div class="panel-title"><span>Hub Light</span><span class="panel-title-meta">${hw.led_enabled ? "On" : "Off"}</span></div>
    <div class="swatch-row">
      ${[["#6eb5ff", [110, 181, 255]], ["#f2a65a", [242, 166, 90]], ["#b69df8", [182, 157, 248]], ["#5cd6a0", [92, 214, 160]], ["#e87a64", [232, 122, 100]]]
        .map(([c, arr]) => `<button class="swatch" style="background:${c}" data-led-rgb="${arr.join(",")}"></button>`).join("")}
      <input type="color" id="hw-led-color" value="${hex}" style="width:30px;height:30px;border:none;background:none;cursor:pointer;"/>
    </div>
    <div class="field-row">
      <label>Brightness · ${Math.round((hw.led_brightness / 255) * 100)}%</label>
      <input type="range" id="hw-led-br" min="1" max="255" value="${hw.led_brightness}"/>
    </div>
    <button class="btn btn-quiet" id="btn-led-toggle" style="align-self:flex-start;">${hw.led_enabled ? "Turn off" : "Turn on"}</button>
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

  const fmtAct = (a) => {
    if (!a) return "None";
    if (a.action === "temp_delta") return `${a.delta_f > 0 ? "+" : ""}${a.delta_f}°F`;
    if (a.action === "dismiss_or_toggle_power") return "Dismiss / power";
    return a.action;
  };
  document.getElementById("panel-taps").innerHTML = `
    <div class="panel-title"><span>Cover Tap Gestures</span><span class="panel-title-meta">Native haptics</span></div>
    <div class="metrics-grid">
      ${["left", "right"].map((s) => `
        <div class="metric-box">
          <div class="metric-label">${state.config[s].name}</div>
          <div style="font-size:13px;margin-top:6px;line-height:1.75;color:var(--ink);">
            Double · ${fmtAct(state.config[s].taps.double_tap)}<br/>
            Triple · ${fmtAct(state.config[s].taps.triple_tap)}<br/>
            Quad · ${fmtAct(state.config[s].taps.quad_tap)}
          </div>
        </div>
      `).join("")}
    </div>
  `;

  const brainPanel = document.getElementById("panel-brain");
  if (brainPanel) {
    const anyActive = ["left", "right"].some((s) => {
      const e = state[s].external_autopilot;
      return e && Date.parse(e.expires_at) > Date.now();
    });
    brainPanel.innerHTML = `
      <div class="panel-title"><span>Companion Brain</span><span class="panel-title-meta">${anyActive ? "Active nudge" : "Standing by"}</span></div>
      <div class="metrics-grid">
        ${["left", "right"].map((s) => {
          const e = state[s].external_autopilot;
          const rem = e?.expires_at ? Math.ceil((Date.parse(e.expires_at) - Date.now()) / 60000) : 0;
          if (!e || rem <= 0) {
            return `
              <div class="metric-box">
                <div class="metric-label">${escapeHtml(state.config[s].name)}</div>
                <div style="font-size:13px;margin-top:6px;color:var(--ink-dim);">Local autopilot · no active brain nudge</div>
              </div>`;
          }
          const off = Number(e.offset_f || 0);
          const offStr = Math.abs(off) < 0.05 ? "+0°F" : `${off > 0 ? "+" : "−"}${Math.abs(off).toFixed(1).replace(/\.0$/, "")}°F`;
          return `
            <div class="metric-box">
              <div class="metric-label" style="display:flex;justify-content:space-between;align-items:center;">
                <span>${escapeHtml(state.config[s].name)}</span>
                <button class="brain-clear" data-act="clear-brain" data-side="${s}">Clear</button>
              </div>
              <div class="metric-val" style="color:#c7b4ff;">${offStr}${e.stage ? ` · ${escapeHtml(e.stage)}` : ""}</div>
              <div style="font-size:12px;margin-top:4px;color:var(--ink-soft);">${escapeHtml(e.reason || "external nudge")}${e.confidence != null ? ` · ${Math.round(e.confidence * 100)}%` : ""} · ${rem}m TTL</div>
            </div>`;
        }).join("")}
      </div>
    `;
  }

  renderDiagnosticFeed();
}

function makeLogRow(l) {
  const row = document.createElement("div");
  row.className = "log-line";
  const ts = document.createElement("span");
  ts.className = "log-ts";
  ts.textContent = (l.ts || "").slice(11, 19);
  const src = document.createElement("span");
  src.className = "log-src";
  src.textContent = `[${l.source}]`;
  row.appendChild(ts);
  row.appendChild(src);
  row.appendChild(document.createTextNode(l.line || ""));
  return row;
}

function renderDiagnosticFeed() {
  const panel = document.getElementById("panel-logs");
  if (!panel) return;
  let box = panel.querySelector("#log-box");
  let meta = panel.querySelector("#log-count-meta");
  if (!box || !meta) {
    panel.innerHTML = `
      <div class="panel-title"><span>MCU Diagnostic Feed</span><span class="panel-title-meta" id="log-count-meta">0 events</span></div>
      <div class="log-box" id="log-box"></div>
    `;
    box = panel.querySelector("#log-box");
    meta = panel.querySelector("#log-count-meta");
    lastRenderedLogSeq = 0;
    box.addEventListener("scroll", () => {
      if (box.scrollTop <= 8) {
        while (box.children.length > 200) box.removeChild(box.lastChild);
      }
    });
  }

  const logs = state.logs || [];
  const total = Number(state.log_total ?? logs.length);
  meta.textContent = total > logs.length
    ? `${total.toLocaleString()} events · last ${logs.length}`
    : `${total.toLocaleString()} events`;

  if (logs.length === 0) {
    if (lastRenderedLogSeq !== 0 || box.children.length === 0) {
      box.innerHTML = `<div class="log-empty">Waiting for MCU frames…</div>`;
      lastRenderedLogSeq = 0;
    }
    return;
  }

  const newestSeq = Number(logs[logs.length - 1].seq || 0);
  if (newestSeq > 0 && newestSeq === lastRenderedLogSeq) {
    return;
  }

  const wasScrolled = box.scrollTop > 8;
  const prevTop = box.scrollTop;
  const prevHeight = box.scrollHeight;

  if (newestSeq === 0 || lastRenderedLogSeq === 0 || newestSeq < lastRenderedLogSeq) {
    // Initial populate or daemon restart
    const frag = document.createDocumentFragment();
    for (let i = logs.length - 1; i >= 0; i--) {
      frag.appendChild(makeLogRow(logs[i]));
    }
    box.innerHTML = "";
    box.appendChild(frag);
    if (wasScrolled) box.scrollTop = prevTop;
    lastRenderedLogSeq = newestSeq;
    return;
  }

  const emptyEl = box.querySelector(".log-empty");
  if (emptyEl) emptyEl.remove();

  const frag = document.createDocumentFragment();
  for (let i = logs.length - 1; i >= 0; i--) {
    const seq = Number(logs[i].seq || 0);
    if (seq <= lastRenderedLogSeq) break;
    frag.appendChild(makeLogRow(logs[i]));
  }
  box.insertBefore(frag, box.firstChild);

  const maxNodes = wasScrolled ? 500 : 200;
  while (box.children.length > maxNodes) {
    box.removeChild(box.lastChild);
  }

  if (wasScrolled) {
    box.scrollTop = prevTop + (box.scrollHeight - prevHeight);
  }
  lastRenderedLogSeq = newestSeq;
}

function loadRecentSessions(force = false) {
  if (sessionsLoading || (!force && recentSessions !== null)) return;
  sessionsLoading = true;
  fetch("/api/sessions")
    .then((r) => r.json())
    .then((d) => {
      recentSessions = Array.isArray(d.sessions) ? d.sessions : [];
      sessionsLoading = false;
      if (activeView === "nights") renderSessionsPanel();
    })
    .catch(() => {
      sessionsLoading = false;
    });
}

function renderSessionSparkline(trace) {
  if (!Array.isArray(trace) || trace.length < 2) return "";
  const w = 132;
  const h = 28;
  const temps = trace.map((p) => Number(p.target_f)).filter((v) => Number.isFinite(v));
  if (temps.length < 2) return "";
  const lo = Math.min(...temps, 64);
  const hi = Math.max(...temps, lo + 6);
  const span = Math.max(hi - lo, 1);
  const pts = trace
    .map((p, i) => {
      const x = (i / (trace.length - 1)) * (w - 4) + 2;
      const y = h - 3 - ((Number(p.target_f) - lo) / span) * (h - 6);
      return `${x.toFixed(1)},${y.toFixed(1)}`;
    })
    .join(" ");
  return `<svg class="session-spark" viewBox="0 0 ${w} ${h}" width="${w}" height="${h}" aria-label="Overnight temperature curve"><polyline fill="none" stroke="rgba(142,202,230,0.85)" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" points="${pts}"/></svg>`;
}

function fmtLocalClock(iso) {
  if (!iso) return "";
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return "";
  return d.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
}

function renderSessionsPanel() {
  const el = document.getElementById("panel-sessions");
  if (!el) return;
  if (recentSessions === null) {
    loadRecentSessions(false);
  }
  const all = recentSessions || [];
  const list = nightsSideFilter === "all" ? all : all.filter((s) => s.side === nightsSideFilter);
  const leftName = state?.config?.left?.name || "Left";
  const rightName = state?.config?.right?.name || "Right";
  const fmtDur = (m) => {
    const h = Math.floor(m / 60);
    const rem = m % 60;
    return h > 0 ? `${h}h ${rem}m` : `${rem}m`;
  };
  const bodyHtml = list.length
    ? `<div class="session-list">${list.map((s) => {
        const stats = [];
        stats.push(`${fmtDur(s.in_bed_minutes)} in bed`);
        if (s.hr_avg_bpm != null) {
          const range = s.hr_min_bpm != null ? ` (min ${Math.round(s.hr_min_bpm)})` : "";
          stats.push(`<span class="hr-readout">${Math.round(s.hr_avg_bpm)} bpm${range}</span>`);
        }
        if (s.hrv_avg_ms != null) stats.push(`HRV ${Math.round(s.hrv_avg_ms)} ms`);
        if (s.breathing_avg_rpm != null) stats.push(`<span class="br-readout">${s.breathing_avg_rpm.toFixed(1)} br/m</span>`);
        if (s.motion_avg != null) stats.push(`Motion ${Math.round(s.motion_avg)}`);
        const span = s.started_at && s.ended_at
          ? `<span class="session-span">${escapeHtml(fmtLocalClock(s.started_at))} – ${escapeHtml(fmtLocalClock(s.ended_at))}</span>`
          : "";
        return `
          <div class="session-row">
            <div class="session-left">
              <div class="session-main">
                <span class="session-date">${escapeHtml(s.date)}</span>
                ${span}
                <span class="badge">${escapeHtml(s.name)}</span>
                <span class="badge">${escapeHtml(s.schedule_mode)}</span>
              </div>
              <div class="session-stats">${stats.join("<span>·</span>")}</div>
            </div>
            ${renderSessionSparkline(s.trace)}
          </div>
        `;
      }).join("")}</div>`
    : `<div class="nights-empty">No saved nights${nightsSideFilter !== "all" ? " for this side" : ""} yet — summaries flush once on morning exit after ≥45m in bed (zero continuous flash wear).</div>`;

  el.innerHTML = `
    <div class="panel-head nights-head">
      <div class="seg-group" id="nights-side-seg">
        <button class="seg${nightsSideFilter === "all" ? " active" : ""}" data-nights-side="all">All</button>
        <button class="seg${nightsSideFilter === "left" ? " active" : ""}" data-nights-side="left">${escapeHtml(leftName)}</button>
        <button class="seg${nightsSideFilter === "right" ? " active" : ""}" data-nights-side="right">${escapeHtml(rightName)}</button>
      </div>
      <button class="btn btn-quiet btn-sm" id="btn-refresh-sessions">${sessionsLoading ? "Refreshing…" : "Refresh"}</button>
    </div>
    ${bodyHtml}
  `;
  const btn = document.getElementById("btn-refresh-sessions");
  if (btn) btn.onclick = () => loadRecentSessions(true);
  el.querySelectorAll("[data-nights-side]").forEach((b) => {
    b.onclick = () => {
      nightsSideFilter = b.dataset.nightsSide;
      renderSessionsPanel();
    };
  });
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
    water.textContent = "Priming…";
    water.className = "status-pill warn";
  } else if (state.hardware.water_tank_present === false) {
    water.textContent = "Water low";
    water.className = "status-pill err";
  } else if (state.hardware.water_tank_present === true) {
    water.textContent = "Water ok";
    water.className = "status-pill ok";
  } else {
    water.textContent = "Water —";
    water.className = "status-pill";
  }

  const amb = document.getElementById("chip-ambient");
  amb.textContent = state.hardware.ambient ? `Room ${fmtTemp(state.hardware.ambient.temp_f, 0)}` : "Room —";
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
  } else if (activeView === "nights") {
    renderSessionsPanel();
  } else if (activeView === "hardware") {
    renderHardwareView();
  }
}

document.addEventListener("click", (e) => {
  const btn = e.target.closest("button");
  if (!btn) return;

  if (btn.classList.contains("nav-btn")) {
    activeView = btn.dataset.view;
    document.querySelectorAll(".nav-btn").forEach((b) => b.classList.toggle("active", b === btn));
    document.querySelectorAll(".view").forEach((v) => v.classList.toggle("active", v.id === `view-${activeView}`));
    if (activeView === "schedules") {
      schedDraft = null;
      adaptiveDraft = null;
      renderScheduleView();
    } else if (activeView === "nights") {
      loadRecentSessions(true);
      renderSessionsPanel();
    } else {
      render();
    }
    return;
  }

  if (btn.dataset.schedTab) {
    schedMobileTab = btn.dataset.schedTab;
    renderScheduleView();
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
    resetInputUndoBurst();
    schedSide = btn.dataset.side;
    schedDraft = null;
    adaptiveDraft = null;
    renderScheduleView();
    return;
  }

  if (btn.classList.contains("day-pill")) {
    resetInputUndoBurst();
    schedDay = btn.dataset.day;
    schedDraft = null;
    renderScheduleView();
    return;
  }

  if (btn.id === "btn-sched-undo") {
    undoScheduleChange();
    return;
  }

  if (btn.id === "btn-copy-weekdays" && schedDraft) {
    resetInputUndoBurst();
    const targets = ["monday", "tuesday", "wednesday", "thursday", "friday"];
    const snap = {};
    for (const d of targets) snap[d] = state.config[schedSide].schedules[d];
    pushScheduleUndo(schedSide, snap, "copy to weekdays");
    api(`/api/side/${schedSide}/schedule/${schedDay}`, "PUT", schedDraft)
      .then(() => api(`/api/side/${schedSide}/schedule/copy`, "POST", {
        source_day: schedDay,
        target_days: targets,
      }))
      .then(() => toast("Copied to Mon–Fri"));
    return;
  }

  if (btn.id === "btn-copy-weekends" && schedDraft) {
    resetInputUndoBurst();
    const targets = ["saturday", "sunday"];
    const snap = {};
    for (const d of targets) snap[d] = state.config[schedSide].schedules[d];
    pushScheduleUndo(schedSide, snap, "copy to weekends");
    api(`/api/side/${schedSide}/schedule/${schedDay}`, "PUT", schedDraft)
      .then(() => api(`/api/side/${schedSide}/schedule/copy`, "POST", {
        source_day: schedDay,
        target_days: targets,
      }))
      .then(() => toast("Copied to Sat–Sun"));
    return;
  }

  if (btn.id === "btn-copy-all" && schedDraft) {
    resetInputUndoBurst();
    const snap = {};
    for (const d of DAYS) snap[d] = state.config[schedSide].schedules[d];
    pushScheduleUndo(schedSide, snap, "copy to all days");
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
    api(`/api/side/${side}/vibrate`, "POST", { intensity: 85, pattern: "double", duration_secs: 2 })
      .then(() => toast(`Pulsed ${state.config[side].name}'s side`));
  } else if (act === "dismiss") {
    api(`/api/side/${side}/alarm/dismiss`, "POST").then(() => toast("Alarm dismissed"));
  } else if (act === "clear-brain") {
    api(`/api/side/${side}/autopilot`, "DELETE").then(() => toast(`Cleared brain nudge for ${state.config[side].name}`));
  } else if (act === "mock-tap") {
    const taps = Number(btn.dataset.taps);
    api("/api/mock/tap", "POST", { side, taps }).then(() => toast(`Simulated ${taps}× tap on ${side}`));
  } else if (act === "mock-pres") {
    const next = !state[side].present;
    api("/api/mock/presence", "POST", { side, present: next });
  }
});

document.addEventListener("keydown", (e) => {
  if (activeView !== "schedules") return;
  if ((e.metaKey || e.ctrlKey) && !e.shiftKey && e.key.toLowerCase() === "z") {
    const tag = document.activeElement?.tagName;
    if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return;
    e.preventDefault();
    undoScheduleChange();
  }
});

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
