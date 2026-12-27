import type { AdaptiveConfig, DayKey, DaySchedule, TempUnit } from "./types";

export const MIN_F = 55;
export const MAX_F = 110;
export const ARC_START_DEG = 140;
export const ARC_SWEEP_DEG = 260;

export function currentWeekdayKey(): DayKey {
  const map: DayKey[] = [
    "sunday",
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
  ];
  return map[new Date().getDay()];
}

export function fToC(f: number): number {
  return ((f - 32) * 5) / 9;
}

export function cToF(c: number): number {
  return (c * 9) / 5 + 32;
}

export function fmtTemp(
  f: number | null | undefined,
  unit: TempUnit,
  decimals = 0,
): string {
  if (f == null || Number.isNaN(f)) return "—";
  const val = unit === "celsius" ? fToC(f) : f;
  return `${val.toFixed(decimals)}°`;
}

export function fmtDelta(df: number, unit: TempUnit): string {
  const val = unit === "celsius" ? (df * 5) / 9 : df;
  const sign = val < 0 ? "−" : "+";
  return `${sign}${Math.abs(val).toFixed(1)}°`;
}

export function unitLabel(unit: TempUnit): string {
  return unit === "celsius" ? "°C" : "°F";
}

export function thermalColors(tempF: number): {
  accent: string;
  aura: string;
  stroke: string;
} {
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

export function polar(
  cx: number,
  cy: number,
  r: number,
  deg: number,
): { x: number; y: number } {
  const rad = (deg * Math.PI) / 180;
  return { x: cx + r * Math.cos(rad), y: cy + r * Math.sin(rad) };
}

export function arcPath(
  cx: number,
  cy: number,
  r: number,
  startDeg: number,
  endDeg: number,
): string {
  const s = polar(cx, cy, r, startDeg);
  const e = polar(cx, cy, r, endDeg);
  const large = endDeg - startDeg > 180 ? 1 : 0;
  return `M ${s.x.toFixed(2)} ${s.y.toFixed(2)} A ${r} ${r} 0 ${large} 1 ${e.x.toFixed(2)} ${e.y.toFixed(2)}`;
}

export function tempToAngle(tempF: number): number {
  const t = Math.max(0, Math.min(1, (tempF - MIN_F) / (MAX_F - MIN_F)));
  return ARC_START_DEG + t * ARC_SWEEP_DEG;
}

export function angleToTemp(deg: number): number {
  let rel = (deg - ARC_START_DEG + 360) % 360;
  if (rel > ARC_SWEEP_DEG + 50) rel = 0;
  if (rel > ARC_SWEEP_DEG) rel = ARC_SWEEP_DEG;
  return Math.round(MIN_F + (rel / ARC_SWEEP_DEG) * (MAX_F - MIN_F));
}

// Overnight axis: 20:00 (0m) -> 12:00 next day (960m)
export function hhmmToNightMin(hhmm: string | undefined | null): number {
  const [h, m] = (hhmm || "22:00").split(":").map(Number);
  const mins = h * 60 + m;
  return mins > 12 * 60 ? mins - 20 * 60 : mins + 4 * 60;
}

export function nightMinToHhmm(nightMin: number): string {
  const clamped = Math.max(0, Math.min(960, Math.round(nightMin / 15) * 15));
  const total = (20 * 60 + clamped) % (24 * 60);
  const h = Math.floor(total / 60);
  const m = total % 60;
  return `${String(h).padStart(2, "0")}:${String(m).padStart(2, "0")}`;
}

export function isoToNightMin(iso: string | null | undefined): number | null {
  if (!iso) return null;
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return null;
  const hhmm = `${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}`;
  return hhmmToNightMin(hhmm);
}

export interface CurveNode {
  time: string;
  nightMin: number;
  temp_f: number;
  kind: "on" | "pt" | "off" | "ad-prep" | "ad-deep" | "ad-late" | "join";
  ptIdx?: number;
  tag?: string;
  place?: "above" | "below";
}

export function buildOvernightPoints(sched: DaySchedule | null | undefined): CurveNode[] {
  if (!sched) return [];
  const pts: CurveNode[] = [
    {
      time: sched.power_on,
      nightMin: hhmmToNightMin(sched.power_on),
      temp_f: sched.on_temp_f,
      kind: "on",
    },
  ];
  (sched.points || []).forEach((p, idx) => {
    pts.push({
      time: p.time,
      nightMin: hhmmToNightMin(p.time),
      temp_f: p.temp_f,
      kind: "pt",
      ptIdx: idx,
    });
  });
  pts.sort((a, b) => a.nightMin - b.nightMin);
  const lastTemp = pts.length ? pts[pts.length - 1].temp_f : sched.on_temp_f;
  pts.push({
    time: sched.power_off,
    nightMin: hhmmToNightMin(sched.power_off),
    temp_f: lastTemp,
    kind: "off",
  });
  return pts;
}

export interface AdaptiveArcPoint {
  nightMin: number;
  temp_f: number;
  lo_f: number;
  hi_f: number;
}

const DEEP_RAMP_MINS = 45;
const LATE_RAMP_START_MINS = 240;
const LATE_RAMP_END_MINS = 420;

export function computeAdaptiveMacroTemp(
  entryF: number,
  deepF: number,
  remF: number,
  asleepMin: number,
): number {
  if (asleepMin <= 0) return entryF;
  if (asleepMin < DEEP_RAMP_MINS) {
    return entryF + (asleepMin / DEEP_RAMP_MINS) * (deepF - entryF);
  }
  if (asleepMin <= LATE_RAMP_START_MINS) {
    return deepF;
  }
  if (asleepMin < LATE_RAMP_END_MINS) {
    const frac = (asleepMin - LATE_RAMP_START_MINS) / (LATE_RAMP_END_MINS - LATE_RAMP_START_MINS);
    return deepF + frac * (remF - deepF);
  }
  return remF;
}

export function buildAdaptiveBand(
  adaptive: AdaptiveConfig,
  powerOffHhmm: string,
  bedEntryAt: string | null | undefined,
  hasTw: boolean,
  rStart: number | null,
) {
  const prepMin = hhmmToNightMin(adaptive.prep_time || "22:00");
  const liveEntry = isoToNightMin(bedEntryAt);
  const offMin = Math.max(prepMin + 90, Math.min(960, hhmmToNightMin(powerOffHhmm || "10:00")));
  const bandEnd = hasTw && rStart != null && rStart > prepMin + 45 ? Math.min(offMin, rStart) : offMin;
  const span = Math.max(60, bandEnd - prepMin);

  const entryF = Number(adaptive.entry_temp_f ?? 70);
  const deepF = Number(adaptive.deep_temp_f ?? 67);
  const remF = Number(adaptive.late_temp_f ?? 73);
  const minF = Math.min(entryF, deepF, remF);
  const maxF = Math.max(entryF, deepF, remF);

  const anchorMin =
    liveEntry != null && liveEntry >= prepMin && liveEntry < bandEnd - 30 ? liveEntry : prepMin;

  const deepTrim = Math.max(-1.0, Math.min(1.0, deepF - entryF));
  const remTrim = Math.max(-1.5, Math.min(1.5, remF - entryF));
  const negTrim = Math.min(0, deepTrim, remTrim);
  const posTrim = Math.max(0, deepTrim, remTrim);

  // Sample exact macro curve breakpoints plus 15m grid so the rendered arc matches src/adaptive.rs.
  const rawMins = new Set<number>([prepMin, anchorMin, bandEnd]);
  for (const offset of [DEEP_RAMP_MINS, LATE_RAMP_START_MINS, LATE_RAMP_END_MINS]) {
    const t = anchorMin + offset;
    if (t > prepMin && t < bandEnd) rawMins.add(t);
  }
  for (let t = prepMin + 15; t < bandEnd; t += 15) {
    rawMins.add(t);
  }
  const sortedMins = Array.from(rawMins).sort((a, b) => a - b);
  const arcPts: AdaptiveArcPoint[] = sortedMins.map((nm) => {
    const asleepMin = Math.max(0, nm - anchorMin);
    const temp = computeAdaptiveMacroTemp(entryF, deepF, remF, asleepMin);
    const activeStage = asleepMin > 0;
    const lo = activeStage ? Math.max(minF, Math.min(maxF, temp + negTrim)) : temp;
    const hi = activeStage ? Math.max(minF, Math.min(maxF, temp + posTrim)) : temp;
    return { nightMin: nm, temp_f: temp, lo_f: lo, hi_f: hi };
  });

  const endTempF = arcPts.length ? arcPts[arcPts.length - 1].temp_f : entryF;

  // Place Deep handle right on the cool trough and REM handle right on the morning plateau.
  const deepTroughMid = anchorMin + (DEEP_RAMP_MINS + LATE_RAMP_START_MINS) / 2;
  const deepMin = Math.max(
    prepMin + Math.min(45, span * 0.25),
    Math.min(bandEnd - Math.min(90, span * 0.35), deepTroughMid),
  );
  const remAnchor = anchorMin + LATE_RAMP_END_MINS;
  const remMin = Math.max(
    deepMin + Math.min(60, span * 0.25),
    Math.min(bandEnd - Math.min(35, span * 0.12), remAnchor < bandEnd ? remAnchor : prepMin + span * 0.8),
  );

  const nodes: CurveNode[] = [
    {
      time: adaptive.prep_time || "22:00",
      nightMin: prepMin,
      temp_f: entryF,
      kind: "ad-prep",
      tag: "Bedtime",
      place: entryF >= deepF ? "above" : "below",
    },
    {
      time: nightMinToHhmm(deepMin),
      nightMin: deepMin,
      temp_f: deepF,
      kind: "ad-deep",
      tag: "Deep",
      place: deepF <= remF ? "below" : "above",
    },
    {
      time: nightMinToHhmm(remMin),
      nightMin: remMin,
      temp_f: remF,
      kind: "ad-late",
      tag: "REM",
      place: remF >= deepF ? "above" : "below",
    },
    {
      time: powerOffHhmm || "10:00",
      nightMin: offMin,
      temp_f: endTempF,
      kind: "off",
      place: "below",
    },
  ];

  return {
    prepMin,
    anchorMin,
    liveEntry,
    offMin,
    bandEnd,
    entryF,
    deepF,
    remF,
    minF,
    maxF,
    endTempF,
    arcPts,
    nodes,
  };
}

export function scheduleTempAtNightMin(pts: CurveNode[], nightMin: number): number {
  if (!pts.length) return 72;
  let temp = pts[0].temp_f;
  for (let i = 0; i < pts.length; i++) {
    if (pts[i].nightMin <= nightMin) {
      temp = pts[i].temp_f;
    } else {
      break;
    }
  }
  return temp;
}

export interface CurveMetrics {
  w: number;
  h: number;
  padL: number;
  padR: number;
  padT: number;
  padB: number;
  compact: boolean;
}

export function getCurveMetrics(viewportWidth: number): CurveMetrics {
  const compact = viewportWidth <= 760;
  return compact
    ? { w: 400, h: 222, padL: 36, padR: 22, padT: 48, padB: 28, compact: true }
    : { w: 680, h: 218, padL: 46, padR: 26, padT: 46, padB: 28, compact: false };
}

export function curveMapMinX(nightMin: number, m: CurveMetrics): number {
  return m.padL + (Math.max(0, Math.min(960, nightMin)) / 960) * (m.w - m.padL - m.padR);
}

export function curveMapX(hhmm: string, m: CurveMetrics): number {
  return curveMapMinX(hhmmToNightMin(hhmm), m);
}

export function curveMapY(f: number, m: CurveMetrics): number {
  return (
    m.h -
    m.padB -
    ((Math.max(MIN_F, Math.min(MAX_F, f)) - MIN_F) / (MAX_F - MIN_F)) *
      (m.h - m.padT - m.padB)
  );
}

export function curveUnmap(svgX: number, svgY: number, m: CurveMetrics) {
  const fracX = Math.max(0, Math.min(1, (svgX - m.padL) / (m.w - m.padL - m.padR)));
  const fracY = Math.max(0, Math.min(1, (m.h - m.padB - svgY) / (m.h - m.padT - m.padB)));
  return {
    nightMin: Math.max(0, Math.min(960, Math.round((fracX * 960) / 15) * 15)),
    time: nightMinToHhmm(fracX * 960),
    temp_f: Math.round(MIN_F + fracY * (MAX_F - MIN_F)),
  };
}

export function buildSmoothCurvePaths(
  segPts: Array<{ nightMin: number; temp_f: number }>,
  m: CurveMetrics,
): { lineD: string; fillD: string } {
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
      const seg = ` L ${(x - bend).toFixed(1)} ${py.toFixed(1)} C ${(x - bend * 0.3).toFixed(1)} ${py.toFixed(1)}, ${(x - bend * 0.2).toFixed(1)} ${y.toFixed(1)}, ${x.toFixed(1)} ${y.toFixed(1)}`;
      lineD += seg;
      fillD += seg;
    }
    if (i === segPts.length - 1) {
      fillD += ` L ${x.toFixed(1)} ${baseBottom.toFixed(1)} Z`;
    }
  });
  return { lineD, fillD };
}
