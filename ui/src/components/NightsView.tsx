import { useCallback, useEffect, useRef, useState } from "preact/hooks";
import { fmtTemp } from "../thermal";
import type {
  BrainStatus,
  SessionTracePoint,
  Side,
  SleepScore,
  SleepSessionSummary,
  StateSnapshot,
  TempUnit,
  ThermalDiagnostic,
} from "../types";

interface NightsViewProps {
  state: StateSnapshot;
}

type StageKey = "deep" | "light" | "rem" | "awake" | "wake";

interface StageMeta {
  key: StageKey;
  label: string;
  color: string;
  band: string;
}

const STAGE_META: Record<StageKey, StageMeta> = {
  deep: {
    key: "deep",
    label: "Deep",
    color: "#6eb5ff",
    band: "rgba(110, 181, 255, 0.08)",
  },
  light: {
    key: "light",
    label: "Light",
    color: "#8ecae6",
    band: "rgba(142, 202, 230, 0.05)",
  },
  rem: {
    key: "rem",
    label: "REM",
    color: "#b69df8",
    band: "rgba(182, 157, 248, 0.08)",
  },
  awake: {
    key: "awake",
    label: "Awake",
    color: "#eab65d",
    band: "rgba(234, 182, 93, 0.08)",
  },
  wake: {
    key: "wake",
    label: "Wake",
    color: "#f2a65a",
    band: "rgba(242, 166, 90, 0.09)",
  },
};

const STAGE_ORDER: StageKey[] = ["deep", "light", "rem", "awake", "wake"];

function normalizePhase(phase?: string | null): StageMeta | null {
  if (!phase) return null;
  const p = phase.toLowerCase();
  if (p === "deep") return STAGE_META.deep;
  if (p === "light") return STAGE_META.light;
  if (p === "rem" || p === "late") return STAGE_META.rem;
  if (p === "wake") return STAGE_META.wake;
  if (p === "awake" || p === "onset" || p === "prep") return STAGE_META.awake;
  return null;
}

function fmtDur(m: number): string {
  const mins = Math.max(0, Math.round(m));
  const h = Math.floor(mins / 60);
  const rem = mins % 60;
  return h > 0 ? `${h}h ${rem}m` : `${rem}m`;
}

function fmtLocalClock(iso?: string): string {
  if (!iso) return "";
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return "";
  return d.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
}

function fmtTraceTime(t?: string): string {
  if (!t) return "";
  const parts = t.split(":");
  if (parts.length !== 2) return t;
  const h = Number(parts[0]);
  const m = Number(parts[1]);
  if (!Number.isFinite(h) || !Number.isFinite(m)) return t;
  const suffix = h >= 12 ? "p" : "a";
  const h12 = h % 12 === 0 ? 12 : h % 12;
  return `${h12}:${String(m).padStart(2, "0")}${suffix}`;
}

function pickTickIndices(n: number, maxTicks = 6): number[] {
  if (n <= 0) return [];
  if (n <= maxTicks) return Array.from({ length: n }, (_, i) => i);
  const out = new Set<number>([0, n - 1]);
  const step = (n - 1) / (maxTicks - 1);
  for (let k = 1; k < maxTicks - 1; k++) {
    out.add(Math.round(k * step));
  }
  return Array.from(out).sort((a, b) => a - b);
}

function buildSegmentedPath(
  points: Array<{ x: number; y: number | null }>,
): string {
  let d = "";
  let inSeg = false;
  for (const pt of points) {
    if (pt.y == null || !Number.isFinite(pt.y)) {
      inSeg = false;
      continue;
    }
    d += `${inSeg ? "L" : "M"} ${pt.x.toFixed(1)} ${pt.y.toFixed(1)} `;
    inSeg = true;
  }
  return d.trim();
}

function SessionSparkline({ trace }: { trace?: SessionTracePoint[] }) {
  if (!Array.isArray(trace) || trace.length < 2) return null;
  const temps = trace
    .flatMap((p) => [Number(p.target_f), p.water_f != null ? Number(p.water_f) : NaN])
    .filter((v) => Number.isFinite(v));
  if (temps.length < 2) return null;
  const w = 132;
  const h = 28;
  const lo = Math.min(...temps, 64);
  const hi = Math.max(...temps, lo + 6);
  const span = Math.max(hi - lo, 1);
  const mapX = (i: number) => (i / (trace.length - 1)) * (w - 4) + 2;
  const mapY = (v: number) => h - 3 - ((v - lo) / span) * (h - 6);

  const targetPts = trace
    .map((p, i) => `${mapX(i).toFixed(1)},${mapY(Number(p.target_f)).toFixed(1)}`)
    .join(" ");
  const hasWater = trace.some((p) => p.water_f != null && Number.isFinite(Number(p.water_f)));
  const waterPath = hasWater
    ? buildSegmentedPath(
        trace.map((p, i) => ({
          x: mapX(i),
          y: p.water_f != null && Number.isFinite(Number(p.water_f)) ? mapY(Number(p.water_f)) : null,
        })),
      )
    : "";

  return (
    <svg
      class="session-spark"
      viewBox={`0 0 ${w} ${h}`}
      width={w}
      height={h}
      aria-label="Overnight temperature curve"
    >
      <polyline
        fill="none"
        stroke={hasWater ? "rgba(226,232,240,0.36)" : "rgba(142,202,230,0.85)"}
        stroke-width={hasWater ? "1.25" : "1.75"}
        stroke-dasharray={hasWater ? "2.5 2" : undefined}
        stroke-linecap="round"
        stroke-linejoin="round"
        points={targetPts}
      />
      {waterPath && (
        <path
          fill="none"
          stroke="rgba(110,181,255,0.9)"
          stroke-width="1.75"
          stroke-linecap="round"
          stroke-linejoin="round"
          d={waterPath}
        />
      )}
    </svg>
  );
}

function useIsMobile(): boolean {
  const [mobile, setMobile] = useState(() =>
    typeof window !== "undefined" && window.matchMedia("(max-width: 760px)").matches,
  );
  useEffect(() => {
    if (typeof window === "undefined") return;
    const mq = window.matchMedia("(max-width: 760px)");
    const onChange = (e: MediaQueryListEvent) => setMobile(e.matches);
    setMobile(mq.matches);
    mq.addEventListener("change", onChange);
    return () => mq.removeEventListener("change", onChange);
  }, []);
  return mobile;
}

interface ChartProps {
  trace: SessionTracePoint[];
  unit: TempUnit;
  activeIdx: number | null;
  onHover: (idx: number | null) => void;
  gradId: string;
  diagnostic?: ThermalDiagnostic | null;
  compact?: boolean;
}

function pointerToIdx(
  e: PointerEvent,
  n: number,
  w: number,
  padL: number,
  padR: number,
): number {
  const el = e.currentTarget as SVGSVGElement;
  const rect = el.getBoundingClientRect();
  if (rect.width <= 0 || n <= 1) return 0;
  const svgX = ((e.clientX - rect.left) / rect.width) * w;
  const frac = Math.max(0, Math.min(1, (svgX - padL) / (w - padL - padR)));
  return Math.round(frac * (n - 1));
}

function ThermalChart({ trace, unit, activeIdx, onHover, gradId, diagnostic, compact }: ChartProps) {
  const w = compact ? 360 : 640;
  const h = compact ? 166 : 166;
  const padL = compact ? 34 : 42;
  const padR = compact ? 10 : 16;
  const padT = 12;
  const padB = 24;
  const plotW = w - padL - padR;
  const plotH = h - padT - padB;

  const vals: number[] = [];
  for (const p of trace) {
    if (Number.isFinite(p.target_f)) vals.push(p.target_f);
    if (p.water_f != null && Number.isFinite(p.water_f)) vals.push(p.water_f);
  }
  const rawLo = vals.length ? Math.min(...vals) : 64;
  const rawHi = vals.length ? Math.max(...vals) : 78;
  const lo = Math.floor(rawLo - 2);
  const hi = Math.max(Math.ceil(rawHi + 2), lo + 8);
  const span = Math.max(hi - lo, 1);

  const mapX = (i: number) =>
    trace.length > 1 ? padL + (i / (trace.length - 1)) * plotW : padL + plotW / 2;
  const mapY = (f: number) => padT + plotH - ((f - lo) / span) * plotH;

  const yTicks = [0, 1, 2, 3].map((k) => lo + (span * k) / 3);
  const xTicks = pickTickIndices(trace.length, compact ? 4 : 6);

  const hasWater = trace.some((p) => p.water_f != null && Number.isFinite(p.water_f));
  const targetPath = buildSegmentedPath(
    trace.map((p, i) => ({ x: mapX(i), y: Number.isFinite(p.target_f) ? mapY(p.target_f) : null })),
  );
  const waterPts = trace.map((p, i) => ({
    x: mapX(i),
    y: p.water_f != null && Number.isFinite(p.water_f) ? mapY(p.water_f) : null,
  }));
  const waterPath = hasWater ? buildSegmentedPath(waterPts) : "";

  const validWater = waterPts.filter((p): p is { x: number; y: number } => p.y != null);
  const waterFill =
    validWater.length >= 2
      ? `${waterPath} L ${validWater[validWater.length - 1].x.toFixed(1)} ${(padT + plotH).toFixed(1)} L ${validWater[0].x.toFixed(1)} ${(padT + plotH).toFixed(1)} Z`
      : "";

  const active = activeIdx != null ? trace[activeIdx] : null;
  const activeX = activeIdx != null ? mapX(activeIdx) : null;
  const bucketW = trace.length > 1 ? plotW / (trace.length - 1) : plotW;

  return (
    <div class="bench-stage night-chart-stage">
      <div class="bench-legend">
        <span>Overnight Thermal</span>
        <span class="bench-legend-items">
          {hasWater && (
            <span class="bench-legend-item">
              <span class="bench-swatch" style="background:#6eb5ff" />
              Water
            </span>
          )}
          <span class="bench-legend-item">
            <span class="bench-swatch-dash" />
            Target
          </span>
        </span>
      </div>
      <svg
        class="night-chart-svg"
        viewBox={`0 0 ${w} ${h}`}
        role="img"
        aria-label="Overnight target and water temperature chart"
        onPointerMove={(e) => onHover(pointerToIdx(e, trace.length, w, padL, padR))}
        onPointerDown={(e) => onHover(pointerToIdx(e, trace.length, w, padL, padR))}
        onPointerLeave={() => onHover(null)}
      >
        <defs>
          <linearGradient id={gradId} x1="0" y1="0" x2="0" y2="1">
            <stop offset="0%" stop-color="#6eb5ff" stop-opacity="0.22" />
            <stop offset="100%" stop-color="#6eb5ff" stop-opacity="0.01" />
          </linearGradient>
        </defs>

        {/* Subtle sleep-stage vertical tint bands */}
        {trace.map((p, i) => {
          const st = normalizePhase(p.phase);
          if (!st) return null;
          const x0 = Math.max(padL, mapX(i) - bucketW / 2);
          const x1 = Math.min(padL + plotW, mapX(i) + bucketW / 2);
          return (
            <rect
              key={i}
              x={x0.toFixed(1)}
              y={padT}
              width={Math.max(1, x1 - x0).toFixed(1)}
              height={plotH}
              fill={st.band}
            />
          );
        })}

        {/* Horizontal gridlines + Y labels */}
        {yTicks.map((v, i) => {
          const y = mapY(v);
          return (
            <g key={i}>
              <line
                x1={padL}
                x2={w - padR}
                y1={y.toFixed(1)}
                y2={y.toFixed(1)}
                stroke="rgba(255,255,255,0.06)"
                stroke-width="1"
              />
              <text
                x={padL - 7}
                y={(y + 3.5).toFixed(1)}
                text-anchor="end"
                fill="rgba(151,161,176,0.75)"
                font-size="10.5"
              >
                {fmtTemp(v, unit, 0)}
              </text>
            </g>
          );
        })}

        {/* Water area fill */}
        {waterFill && <path d={waterFill} fill={`url(#${gradId})`} />}

        {/* Target temperature (dashed) */}
        {targetPath && (
          <path
            d={targetPath}
            fill="none"
            stroke="rgba(226,232,240,0.58)"
            stroke-width="1.6"
            stroke-dasharray="4 3"
            stroke-linecap="round"
            stroke-linejoin="round"
          />
        )}

        {/* Measured water temperature (solid) */}
        {waterPath && (
          <path
            d={waterPath}
            fill="none"
            stroke="#6eb5ff"
            stroke-width="2.2"
            stroke-linecap="round"
            stroke-linejoin="round"
          />
        )}

        {/* Hover crosshair & markers */}
        {active && activeX != null && (
          <g>
            <line
              x1={activeX.toFixed(1)}
              x2={activeX.toFixed(1)}
              y1={padT}
              y2={padT + plotH}
              stroke="rgba(255,255,255,0.28)"
              stroke-width="1"
              stroke-dasharray="2 2"
            />
            <circle
              cx={activeX.toFixed(1)}
              cy={mapY(active.target_f).toFixed(1)}
              r="3.2"
              fill="#0b0c0f"
              stroke="rgba(226,232,240,0.9)"
              stroke-width="1.6"
            />
            {active.water_f != null && (
              <circle
                cx={activeX.toFixed(1)}
                cy={mapY(active.water_f).toFixed(1)}
                r="4"
                fill="#6eb5ff"
                stroke="#07080b"
                stroke-width="1.5"
              />
            )}
          </g>
        )}

        {/* X-axis clock ticks */}
        {xTicks.map((idx) => (
          <text
            key={idx}
            x={mapX(idx).toFixed(1)}
            y={h - 6}
            text-anchor={idx === 0 ? "start" : idx === trace.length - 1 ? "end" : "middle"}
            fill="rgba(151,161,176,0.72)"
            font-size="10.5"
          >
            {fmtTraceTime(trace[idx].t)}
          </text>
        ))}
      </svg>
      {diagnostic && <div class="night-thermal-note">{diagnostic.message}</div>}
    </div>
  );
}

interface VitalsChartProps {
  trace: SessionTracePoint[];
  activeIdx: number | null;
  onHover: (idx: number | null) => void;
  compact?: boolean;
}

function VitalsChart({ trace, activeIdx, onHover, compact }: VitalsChartProps) {
  const hrVals = trace
    .map((p) => p.hr_bpm)
    .filter((v): v is number => v != null && Number.isFinite(v));
  const brVals = trace
    .map((p) => p.br_rpm)
    .filter((v): v is number => v != null && Number.isFinite(v));
  const motVals = trace
    .map((p) => p.motion)
    .filter((v): v is number => v != null && Number.isFinite(v));

  if (hrVals.length < 2 && brVals.length < 2) {
    return (
      <div class="night-vitals-note">
        Per-interval HR, breathing &amp; motion curves appear on nights recorded with trace vitals
        (nightly summary averages are shown above).
      </div>
    );
  }

  const w = compact ? 360 : 640;
  const h = compact ? 160 : 148;
  const padL = compact ? 28 : 42;
  const padR = compact ? 24 : 38;
  const padT = 12;
  const padB = 24;
  const plotW = w - padL - padR;
  const plotH = h - padT - padB;

  const hrLo = hrVals.length ? Math.floor(Math.min(...hrVals) - 4) : 45;
  const hrHi = hrVals.length ? Math.max(Math.ceil(Math.max(...hrVals) + 4), hrLo + 12) : 90;
  const brLo = brVals.length ? Math.floor(Math.min(...brVals) - 1.5) : 10;
  const brHi = brVals.length ? Math.max(Math.ceil(Math.max(...brVals) + 1.5), brLo + 4) : 20;
  const motMax = motVals.length ? Math.max(30, ...motVals) : 30;

  const mapX = (i: number) =>
    trace.length > 1 ? padL + (i / (trace.length - 1)) * plotW : padL + plotW / 2;
  const mapHrY = (v: number) => padT + plotH - ((v - hrLo) / Math.max(hrHi - hrLo, 1)) * plotH;
  const mapBrY = (v: number) => padT + plotH - ((v - brLo) / Math.max(brHi - brLo, 1)) * plotH;

  const hrPath =
    hrVals.length >= 2
      ? buildSegmentedPath(
          trace.map((p, i) => ({ x: mapX(i), y: p.hr_bpm != null ? mapHrY(p.hr_bpm) : null })),
        )
      : "";
  const brPath =
    brVals.length >= 2
      ? buildSegmentedPath(
          trace.map((p, i) => ({ x: mapX(i), y: p.br_rpm != null ? mapBrY(p.br_rpm) : null })),
        )
      : "";

  const xTicks = pickTickIndices(trace.length, compact ? 4 : 6);
  const active = activeIdx != null ? trace[activeIdx] : null;
  const activeX = activeIdx != null ? mapX(activeIdx) : null;
  const barW = Math.max(3, Math.min(10, (plotW / Math.max(trace.length, 1)) * 0.45));

  return (
    <div class="bench-stage night-chart-stage">
      <div class="bench-legend">
        <span>Overnight Vitals</span>
        <span class="bench-legend-items">
          {hrVals.length >= 2 && (
            <span class="bench-legend-item">
              <span class="bench-swatch" style="background:#f3a6c2" />
              HR (bpm)
            </span>
          )}
          {brVals.length >= 2 && (
            <span class="bench-legend-item">
              <span class="bench-swatch" style="background:#8ecae6" />
              Breathing (br/m)
            </span>
          )}
          {motVals.length > 0 && (
            <span class="bench-legend-item">
              <span class="bench-swatch" style="background:rgba(234,182,93,0.55)" />
              Motion
            </span>
          )}
        </span>
      </div>
      <svg
        class="night-chart-svg"
        viewBox={`0 0 ${w} ${h}`}
        role="img"
        aria-label="Overnight heart rate, breathing, and motion chart"
        onPointerMove={(e) => onHover(pointerToIdx(e, trace.length, w, padL, padR))}
        onPointerDown={(e) => onHover(pointerToIdx(e, trace.length, w, padL, padR))}
        onPointerLeave={() => onHover(null)}
      >
        {[0, 0.5, 1].map((frac, idx) => {
          const y = padT + plotH * (1 - frac);
          const hrTick = Math.round(hrLo + (hrHi - hrLo) * frac);
          const brTick = (brLo + (brHi - brLo) * frac).toFixed(0);
          return (
            <g key={idx}>
              <line
                x1={padL}
                x2={w - padR}
                y1={y.toFixed(1)}
                y2={y.toFixed(1)}
                stroke="rgba(255,255,255,0.06)"
                stroke-width="1"
              />
              {hrVals.length >= 2 && (
                <text
                  x={padL - 7}
                  y={(y + 3.5).toFixed(1)}
                  text-anchor="end"
                  fill="rgba(243,166,194,0.8)"
                  font-size="10.5"
                >
                  {hrTick}
                </text>
              )}
              {brVals.length >= 2 && (
                <text
                  x={w - padR + 7}
                  y={(y + 3.5).toFixed(1)}
                  text-anchor="start"
                  fill="rgba(142,202,230,0.8)"
                  font-size="10.5"
                >
                  {brTick}
                </text>
              )}
            </g>
          );
        })}

        {/* Motion bars along baseline */}
        {motVals.length > 0 &&
          trace.map((p, i) => {
            if (p.motion == null || p.motion <= 0) return null;
            const bh = Math.max(2, Math.min(plotH * 0.32, (p.motion / motMax) * plotH * 0.32));
            return (
              <rect
                key={i}
                x={(mapX(i) - barW / 2).toFixed(1)}
                y={(padT + plotH - bh).toFixed(1)}
                width={barW.toFixed(1)}
                height={bh.toFixed(1)}
                rx="1.5"
                fill="rgba(234,182,93,0.34)"
              />
            );
          })}

        {brPath && (
          <path
            d={brPath}
            fill="none"
            stroke="#8ecae6"
            stroke-width="1.8"
            stroke-linecap="round"
            stroke-linejoin="round"
          />
        )}

        {hrPath && (
          <path
            d={hrPath}
            fill="none"
            stroke="#f3a6c2"
            stroke-width="2.1"
            stroke-linecap="round"
            stroke-linejoin="round"
          />
        )}

        {active && activeX != null && (
          <g>
            <line
              x1={activeX.toFixed(1)}
              x2={activeX.toFixed(1)}
              y1={padT}
              y2={padT + plotH}
              stroke="rgba(255,255,255,0.28)"
              stroke-width="1"
              stroke-dasharray="2 2"
            />
            {active.br_rpm != null && (
              <circle
                cx={activeX.toFixed(1)}
                cy={mapBrY(active.br_rpm).toFixed(1)}
                r="3.5"
                fill="#8ecae6"
                stroke="#07080b"
                stroke-width="1.4"
              />
            )}
            {active.hr_bpm != null && (
              <circle
                cx={activeX.toFixed(1)}
                cy={mapHrY(active.hr_bpm).toFixed(1)}
                r="4"
                fill="#f3a6c2"
                stroke="#07080b"
                stroke-width="1.4"
              />
            )}
          </g>
        )}

        {xTicks.map((idx) => (
          <text
            key={idx}
            x={mapX(idx).toFixed(1)}
            y={h - 6}
            text-anchor={idx === 0 ? "start" : idx === trace.length - 1 ? "end" : "middle"}
            fill="rgba(151,161,176,0.72)"
            font-size="10.5"
          >
            {fmtTraceTime(trace[idx].t)}
          </text>
        ))}
      </svg>
    </div>
  );
}

function StageStrip({
  trace,
  inBedMinutes,
  unit,
  activeIdx,
  onHover,
}: {
  trace: SessionTracePoint[];
  inBedMinutes: number;
  unit: TempUnit;
  activeIdx: number | null;
  onHover: (idx: number | null) => void;
}) {
  const mapped = trace.map((p) => normalizePhase(p.phase));
  const counts: Record<StageKey, number> = { deep: 0, light: 0, rem: 0, awake: 0, wake: 0 };
  let totalTagged = 0;
  for (const st of mapped) {
    if (st) {
      counts[st.key] += 1;
      totalTagged += 1;
    }
  }
  if (totalTagged === 0) return null;

  const active = activeIdx != null && activeIdx < trace.length ? trace[activeIdx] : null;
  const activeStage = active ? normalizePhase(active.phase) : null;

  return (
    <div class="night-stages">
      <div class={`night-stages-head ${active ? "scrubbing" : ""}`}>
        <span class="night-stages-title">Sleep Stages</span>
        {active ? (
          <span class="night-scrub-inline">
            <span class="night-scrub-time">{fmtTraceTime(active.t)}</span>
            {activeStage && (
              <span class="night-scrub-pill" style={`color:${activeStage.color}`}>
                {activeStage.label}
              </span>
            )}
            <span>
              {active.water_f != null
                ? `${fmtTemp(active.water_f, unit, 1)} / ${fmtTemp(active.target_f, unit, 0)}`
                : fmtTemp(active.target_f, unit, 0)}
            </span>
            {active.hr_bpm != null && (
              <span class="hr-readout">{Math.round(active.hr_bpm)} bpm</span>
            )}
            {active.br_rpm != null && (
              <span class="br-readout">{active.br_rpm.toFixed(1)} br/m</span>
            )}
            {active.motion != null && <span>Mot {Math.round(active.motion)}</span>}
          </span>
        ) : (
          <span class="night-stages-sub">15m intervals</span>
        )}
      </div>
      <div class="stage-bar" onPointerLeave={() => onHover(null)}>
        {mapped.map((st, i) => (
          <div
            key={i}
            class={`stage-seg ${activeIdx === i ? "active" : ""}`}
            style={`background:${st ? st.color : "rgba(255,255,255,0.12)"}`}
            title={`${fmtTraceTime(trace[i].t)} · ${st ? st.label : "Unknown"}`}
            onPointerEnter={() => onHover(i)}
            onClick={() => onHover(activeIdx === i ? null : i)}
          />
        ))}
      </div>
      <div class="stage-legend">
        {STAGE_ORDER.filter((k) => counts[k] > 0).map((k) => {
          const meta = STAGE_META[k];
          const pct = Math.round((counts[k] / totalTagged) * 100);
          const estMin = Math.round((counts[k] / totalTagged) * inBedMinutes);
          return (
            <span class="stage-legend-item" key={k}>
              <span class="bench-swatch" style={`background:${meta.color}`} />
              <span class="stage-legend-name">{meta.label}</span>
              <span class="stage-legend-val">
                {fmtDur(estMin)} ({pct}%)
              </span>
            </span>
          );
        })}
      </div>
    </div>
  );
}

function scoreTierColor(tier: SleepScore["tier"]): string {
  if (tier === "great") return "#5cd6a0";
  if (tier === "good") return "#6eb5ff";
  return "#eab65d";
}

function ScoreRing({ score }: { score: SleepScore }) {
  const r = 14;
  const c = 2 * Math.PI * r;
  const pct = Math.max(0, Math.min(100, score.total)) / 100;
  const dashOffset = c * (1 - pct);
  const color = scoreTierColor(score.tier);

  return (
    <div
      class={`score-ring score-tier-${score.tier}`}
      title={`Sleep score ${score.total}/100 (${score.label})`}
      aria-label={`Sleep score ${score.total} out of 100, ${score.label}`}
    >
      <svg viewBox="0 0 36 36" width="36" height="36" aria-hidden="true">
        <circle
          cx="18"
          cy="18"
          r={r}
          fill="none"
          stroke="rgba(255, 255, 255, 0.08)"
          stroke-width="2.75"
        />
        <circle
          cx="18"
          cy="18"
          r={r}
          fill="none"
          stroke={color}
          stroke-width="2.75"
          stroke-linecap="round"
          stroke-dasharray={`${c.toFixed(2)} ${c.toFixed(2)}`}
          stroke-dashoffset={dashOffset.toFixed(2)}
          transform="rotate(-90 18 18)"
        />
      </svg>
      <span class="score-ring-val" style={`color:${color}`}>
        {score.total}
      </span>
    </div>
  );
}

function SleepScoreBreakdown({
  score,
  meta,
}: {
  score: SleepScore;
  meta: string | null;
}) {
  const color = scoreTierColor(score.tier);
  const rows = [
    { key: "duration", title: "Duration", part: score.duration },
    { key: "stillness", title: "Stillness", part: score.stillness },
    { key: "stages", title: "Stages", part: score.stages },
    { key: "recovery", title: "Recovery", part: score.recovery },
  ];

  return (
    <div class="night-score-strip">
      <div class="night-score-head">
        <span class={`night-score-label score-tier-${score.tier}`}>{score.label}</span>
        {meta && <span class="night-score-sub">{meta}</span>}
      </div>
      <div class="night-score-grid">
        {rows.map(({ key, title, part }) => {
          const pct = part.max > 0 ? Math.max(0, Math.min(100, (part.score / part.max) * 100)) : 0;
          return (
            <div class="night-score-item" key={key}>
              <div class="night-score-item-top">
                <span class="night-score-item-name">{title}</span>
                <span class="night-score-item-pts">
                  {part.score}
                  <span class="night-score-item-max">/{part.max}</span>
                </span>
              </div>
              <div class="night-score-track">
                <div
                  class="night-score-fill"
                  style={`width:${pct.toFixed(1)}%;background:${color}`}
                />
              </div>
              <div class="night-score-detail">{part.detail}</div>
            </div>
          );
        })}
      </div>
    </div>
  );
}

function NightDetail({
  session,
  unit,
  gradId,
}: {
  session: SleepSessionSummary;
  unit: TempUnit;
  gradId: string;
}) {
  const [activeIdx, setActiveIdx] = useState<number | null>(null);
  const isMobile = useIsMobile();
  const trace = Array.isArray(session.trace) ? session.trace : [];

  const eff =
    session.duration_minutes && session.duration_minutes > 0
      ? Math.min(100, Math.round((session.in_bed_minutes / session.duration_minutes) * 100))
      : null;

  const tempVals = trace
    .map((p) => (p.water_f != null ? p.water_f : p.target_f))
    .filter((v) => Number.isFinite(v));
  const minTemp = tempVals.length ? Math.min(...tempVals) : null;
  const maxTemp = tempVals.length ? Math.max(...tempVals) : null;

  const metaParts: string[] = [];
  if (session.duration_minutes && session.duration_minutes > session.in_bed_minutes && eff != null) {
    metaParts.push(`${fmtDur(session.duration_minutes)} span (${eff}%)`);
  }
  if (session.hr_min_bpm != null && session.hr_max_bpm != null) {
    metaParts.push(`${Math.round(session.hr_min_bpm)}–${Math.round(session.hr_max_bpm)} bpm`);
  }
  if (minTemp != null && maxTemp != null) {
    const lo = fmtTemp(minTemp, unit, 0);
    const hi = fmtTemp(maxTemp, unit, 0);
    metaParts.push(lo === hi ? lo : `${lo}–${hi}`);
  }
  const metaLine = metaParts.length ? metaParts.join(" · ") : null;

  return (
    <div class="night-detail">
      {session.sleep_score && (
        <SleepScoreBreakdown score={session.sleep_score} meta={metaLine} />
      )}

      {trace.length >= 2 && (
        <>
          <StageStrip
            trace={trace}
            inBedMinutes={session.in_bed_minutes}
            unit={unit}
            activeIdx={activeIdx}
            onHover={setActiveIdx}
          />

          <ThermalChart
            trace={trace}
            unit={unit}
            activeIdx={activeIdx}
            onHover={setActiveIdx}
            gradId={gradId}
            diagnostic={session.thermal_diagnostic}
            compact={isMobile}
          />

          <VitalsChart
            trace={trace}
            activeIdx={activeIdx}
            onHover={setActiveIdx}
            compact={isMobile}
          />
        </>
      )}
    </div>
  );
}

const BRAIN_NIGHT_STATUS: Record<string, { label: string; cls: string }> = {
  ready: { label: "ready", cls: "brain-pill-ok" },
  legacy_0x35: { label: "low-res", cls: "brain-pill-warn" },
  unlabeled: { label: "no watch labels", cls: "brain-pill-dim" },
  too_short: { label: "too short", cls: "brain-pill-dim" },
};

function CompanionBrainCard({
  podBrain,
  sideNames,
  filterSide,
}: {
  podBrain: BrainStatus;
  sideNames: { left: string; right: string };
  filterSide: "all" | Side;
}) {
  const [liveBrain, setLiveBrain] = useState<BrainStatus | null>(null);
  const [directReachable, setDirectReachable] = useState<boolean | null>(null);
  const [busyBySide, setBusyBySide] = useState<Partial<Record<Side, string>>>({});
  const [showNights, setShowNights] = useState(false);
  const [selectedSide, setSelectedSide] = useState<Side>(podBrain.default_side ?? "right");

  useEffect(() => {
    if (filterSide === "left" || filterSide === "right") {
      setSelectedSide(filterSide);
    }
  }, [filterSide]);

  const brain = liveBrain ?? podBrain;
  const baseUrl = (brain.public_url || podBrain.public_url || "").replace(/\/+$/, "");

  const fetchLive = useCallback(() => {
    if (!baseUrl) return;
    fetch(`${baseUrl}/api/status`, { headers: { Accept: "application/json" } })
      .then((r) => (r.ok ? r.json() : Promise.reject(new Error(`HTTP ${r.status}`))))
      .then((d: BrainStatus) => {
        setLiveBrain(d);
        setDirectReachable(true);
      })
      .catch(() => {
        setDirectReachable(false);
      });
  }, [baseUrl]);

  useEffect(() => {
    fetchLive();
  }, [fetchLive]);

  const hasPerSide = Boolean(brain.sides?.left?.stager || brain.sides?.right?.stager || brain.sides?.left?.health || brain.sides?.right?.health);
  const sideObj = brain.sides?.[selectedSide];
  const stager = hasPerSide ? sideObj?.stager : brain.stager;
  const health = hasPerSide ? sideObj?.health : brain.health;
  const activeSide: Side = hasPerSide ? selectedSide : (stager?.side ?? health?.side ?? "right");

  const [pollUntil, setPollUntil] = useState<number>(0);
  const [syncDoneBySide, setSyncDoneBySide] = useState<Record<Side, number>>({ left: 0, right: 0 });
  const prevSyncingRef = useRef<Record<Side, boolean>>({ left: false, right: false });
  const syncTimersRef = useRef<Record<Side, number>>({ left: 0, right: 0 });

  const leftSyncing = Boolean(
    hasPerSide ? brain.sides?.left?.health?.syncing : activeSide === "left" && brain.health?.syncing,
  );
  const rightSyncing = Boolean(
    hasPerSide ? brain.sides?.right?.health?.syncing : activeSide === "right" && brain.health?.syncing,
  );
  const anySideActive = Boolean(
    leftSyncing ||
      rightSyncing ||
      brain.sides?.left?.stager?.scanning ||
      brain.sides?.left?.stager?.training ||
      brain.sides?.right?.stager?.scanning ||
      brain.sides?.right?.stager?.training ||
      stager?.scanning ||
      stager?.training,
  );

  useEffect(() => {
    const current: Record<Side, boolean> = { left: leftSyncing, right: rightSyncing };
    for (const s of ["left", "right"] as const) {
      if (current[s]) {
        prevSyncingRef.current[s] = true;
      } else if (prevSyncingRef.current[s]) {
        prevSyncingRef.current[s] = false;
        if (syncTimersRef.current[s]) {
          window.clearTimeout(syncTimersRef.current[s]);
        }
        setSyncDoneBySide((prev) => ({ ...prev, [s]: Date.now() }));
        syncTimersRef.current[s] = window.setTimeout(() => {
          syncTimersRef.current[s] = 0;
          setSyncDoneBySide((prev) => ({ ...prev, [s]: 0 }));
        }, 3000);
      }
    }
  }, [leftSyncing, rightSyncing]);

  useEffect(() => {
    return () => {
      for (const s of ["left", "right"] as const) {
        if (syncTimersRef.current[s]) window.clearTimeout(syncTimersRef.current[s]);
      }
    };
  }, []);

  useEffect(() => {
    if (!baseUrl || !directReachable) return;
    const forcePoll = pollUntil > Date.now();
    if (!anySideActive && !forcePoll) return;
    const id = window.setInterval(() => {
      fetchLive();
      if (pollUntil > 0 && Date.now() >= pollUntil) {
        setPollUntil(0);
      }
    }, 2000);
    return () => window.clearInterval(id);
  }, [baseUrl, directReachable, anySideActive, pollUntil, fetchLive]);

  const busyAction = busyBySide[activeSide] ?? null;
  const syncDoneAt = syncDoneBySide[activeSide];

  const postAction = useCallback(
    (actionPath: string, label: string) => {
      if (!baseUrl) return;
      const side = activeSide;
      setBusyBySide((prev) => ({ ...prev, [side]: label }));
      const url = hasPerSide
        ? `${baseUrl}/api/side/${side}${actionPath}`
        : `${baseUrl}${actionPath}`;
      fetch(url, {
        method: "POST",
        headers: { Accept: "application/json" },
      })
        .then((r) => (r.ok ? r.json() : Promise.reject(new Error(`HTTP ${r.status}`))))
        .then((d: Record<string, unknown>) => {
          // Only overwrite liveBrain if the endpoint returned a full BrainStatus;
          // action endpoints return { ok, started, ... } so always refresh /api/status!
          if (d && typeof d === "object" && ("sides" in d || ("stager" in d && "health" in d))) {
            setLiveBrain(d as BrainStatus);
          }
          setDirectReachable(true);
          fetchLive();
          // Keep polling for at least 12s after kicking off async train/scan/sync jobs
          // so the UI immediately reflects "Training…" / "Scanning…" and new results without reload.
          if (label === "train" || label === "scan" || label === "sync") {
            setPollUntil(Date.now() + 12_000);
            window.setTimeout(fetchLive, 450);
          }
        })
        .catch(() => setDirectReachable(false))
        .finally(() =>
          setBusyBySide((prev) => {
            const next = { ...prev };
            delete next[side];
            return next;
          }),
        );
    },
    [baseUrl, hasPerSide, activeSide, fetchLive],
  );

  if (!stager && !health) return null;

  const inv = stager?.inventory;
  const ready = inv?.ready_count ?? 0;
  const target = stager?.target_nights ?? inv?.target_nights ?? 7;
  const pct = Math.min(100, Math.round((100 * ready) / Math.max(1, target)));
  const active = stager?.active_model;
  const lastRun = stager?.last_run;
  const shownRun = active ?? lastRun;
  const sideLabel = sideNames[activeSide];

  let statusText = `Enrolling ${ready}/${target}`;
  let statusCls = "brain-pill-dim";
  if (stager?.training) {
    statusText = "Training…";
    statusCls = "brain-pill-cool";
  } else if (stager?.scanning) {
    statusText = "Scanning…";
    statusCls = "brain-pill-cool";
  } else if (active && stager?.enabled && stager?.model_loaded) {
    statusText = `Active · ${active.nights_used}n TCN`;
    statusCls = "brain-pill-ok";
  } else if (active && !stager?.enabled) {
    statusText = "Paused";
    statusCls = "brain-pill-warn";
  } else if (ready >= target) {
    statusText = `Ready · ${ready}/${target}`;
    statusCls = "brain-pill-ok";
  }

  const nights = inv?.nights ?? [];
  const act = health?.activity;

  return (
    <div class="panel panel-compact brain-panel">
      <div class="brain-head">
        <div class="brain-title-wrap">
          <span class="panel-title">Companion Brain</span>
          {hasPerSide ? (
            <div class="mode-seg brain-side-seg">
              <button
                type="button"
                class={activeSide === "left" ? "active" : ""}
                onClick={() => setSelectedSide("left")}
              >
                {sideNames.left}
              </button>
              <button
                type="button"
                class={activeSide === "right" ? "active" : ""}
                onClick={() => setSelectedSide("right")}
              >
                {sideNames.right}
              </button>
            </div>
          ) : (
            sideLabel && <span class="badge">{sideLabel}</span>
          )}
          <span class={`brain-pill ${statusCls}`}>{statusText}</span>
        </div>
        {baseUrl && (
          <a
            class="brain-ext-link"
            href={baseUrl}
            target="_blank"
            rel="noopener noreferrer"
          >
            Open Brain ↗
          </a>
        )}
      </div>

      {stager && (
        <div class="brain-enroll">
          <div class="brain-enroll-row">
            <span class="brain-enroll-label">
              Sleep-stage classifier · {ready} of {target} nights with cardiac BCG
            </span>
            {stager.live_prediction && active && stager.enabled && (
              <span class="brain-live-chip">
                Live {stager.live_prediction.stage} · {Math.round(stager.live_prediction.confidence * 100)}%
              </span>
            )}
          </div>
          <div class="brain-progress-track">
            <div
              class={`brain-progress-fill ${ready >= target ? "complete" : ""}`}
              style={{ width: `${pct}%` }}
            />
          </div>

          {shownRun?.cv_metrics && (
            <div class="brain-metrics-row">
              <span>
                {active ? "Active LOO-CV" : "Last run"}:{" "}
                <span
                  class="brain-tip"
                  tabIndex={0}
                  aria-label="Equal-weighted average F1 across Awake, Light, Deep, and REM (0 to 1). Unlike raw accuracy, rare stages like Deep and REM count just as much as Light."
                  data-tip="Equal-weighted average F1 across Awake, Light, Deep, and REM (0–1). Unlike raw accuracy, rare stages like Deep and REM count just as much as Light."
                >
                  macro-F1
                </span>{" "}
                <strong>{shownRun.cv_metrics.macro_f1.toFixed(3)}</strong>
                {shownRun.heuristic_metrics && (
                  <> (Pod {shownRun.heuristic_metrics.macro_f1.toFixed(3)})</>
                )}
              </span>
              <span>·</span>
              <span>4-class {(shownRun.cv_metrics.acc_4class * 100).toFixed(1)}%</span>
              <span>·</span>
              <span>Sleep/Wake {(shownRun.cv_metrics.acc_sleep_wake * 100).toFixed(1)}%</span>
            </div>
          )}

          {stager.last_error && <div class="brain-err">{stager.last_error}</div>}
        </div>
      )}

      {health && (
        <div class="brain-health-strip">
          <span class={`brain-health-dot ${health.connected ? "ok" : ""}`} />
          <span>
            Google Health {health.connected ? "connected" : health.has_token ? "error" : "not linked"}
          </span>
          {health.connected && act && (
            <>
              <span>·</span>
              <span>Strain {Number(act.day_strain ?? 0).toFixed(2)}</span>
              <span>·</span>
              <span>{Math.round(Number(act.active_zone_mins_24h ?? 0))} AZM</span>
              <span>·</span>
              <span>{health.sleep_segments} stage segs</span>
            </>
          )}
          {!health.has_token && baseUrl && (
            <a
              class="brain-ext-link"
              href={`${baseUrl}/auth/start?side=${activeSide}`}
              target="_blank"
              rel="noopener noreferrer"
            >
              Connect Google Health →
            </a>
          )}
        </div>
      )}

      <div class="brain-actions">
        {directReachable && baseUrl ? (
          <>
            <button
              class="btn btn-quiet btn-sm"
              disabled={busyAction != null || stager?.scanning}
              onClick={() => postAction("/stager/scan", "scan")}
            >
              {busyAction === "scan" || stager?.scanning ? "Scanning…" : "Rescan Nights"}
            </button>
            <button
              class="btn btn-quiet btn-sm"
              disabled={busyAction != null || ready === 0 || stager?.training}
              onClick={() => postAction("/stager/train", "train")}
            >
              {busyAction === "train" || stager?.training
                ? "Training…"
                : ready >= target
                  ? "Train Now"
                  : `Dry-Run (${ready}/${target})`}
            </button>
            {active && (
              <button
                class="btn btn-quiet btn-sm"
                disabled={busyAction != null}
                onClick={() => postAction("/stager/toggle", "toggle")}
              >
                {stager?.enabled ? "Pause Model" : "Resume Model"}
              </button>
            )}
            {stager?.previous_model && (
              <button
                class="btn btn-quiet btn-sm"
                disabled={busyAction != null}
                onClick={() => postAction("/stager/rollback", "rollback")}
              >
                Rollback
              </button>
            )}
            {health?.has_token && (
              <button
                class="btn btn-quiet btn-sm"
                disabled={busyAction != null || Boolean(health?.syncing)}
                onClick={() => {
                  setSyncDoneBySide((prev) => ({ ...prev, [activeSide]: 0 }));
                  postAction("/health/sync", "sync");
                }}
              >
                {busyAction === "sync" || health?.syncing
                  ? "Syncing…"
                  : syncDoneAt > 0
                    ? "Synced"
                    : "Sync Health"}
              </button>
            )}
          </>
        ) : (
          directReachable === false && (
            <span class="brain-hint">Read-only snapshot (connect via Tailscale for live controls)</span>
          )
        )}
        {nights.length > 0 && (
          <button
            class="btn btn-quiet btn-sm brain-nights-toggle"
            onClick={() => setShowNights((v) => !v)}
          >
            {showNights ? "Hide Nights" : `Paired Nights (${nights.length})`}
          </button>
        )}
      </div>

      {showNights && nights.length > 0 && (
        <div class="brain-nights-list">
          {nights.slice(-8).map((n) => {
            const meta = BRAIN_NIGHT_STATUS[n.status] ?? { label: n.status, cls: "brain-pill-dim" };
            return (
              <div class="brain-night-row" key={`${activeSide}-${n.date}-${n.occupied_hours}`}>
                <span>
                  {n.date} · {n.labeled_hours}h labeled · {n.piezo34_pct}% BCG
                </span>
                <span class={`brain-pill ${meta.cls}`}>{meta.label}</span>
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
}

export function NightsView({ state }: NightsViewProps) {
  const [sessions, setSessions] = useState<SleepSessionSummary[]>([]);
  const [loading, setLoading] = useState(false);
  const [filter, setFilter] = useState<"all" | Side>("all");
  const [expandedKey, setExpandedKey] = useState<string | null>(null);

  const load = useCallback(() => {
    setLoading(true);
    fetch("/api/sessions")
      .then((r) => r.json())
      .then((d: { sessions?: SleepSessionSummary[] }) => {
        setSessions(Array.isArray(d.sessions) ? d.sessions : []);
      })
      .catch(() => {})
      .finally(() => setLoading(false));
  }, []);

  useEffect(() => {
    load();
  }, [load]);

  const list = filter === "all" ? sessions : sessions.filter((s) => s.side === filter);
  const unit = state.config.temperature_unit;

  return (
    <section id="view-nights" class="view active">
      {state.brain && (
        <CompanionBrainCard
          podBrain={state.brain}
          sideNames={{ left: state.config.left.name, right: state.config.right.name }}
          filterSide={filter}
        />
      )}
      <div class="panel">
        <div class="panel-head nights-head">
          <div class="seg-group">
            <button class={`seg ${filter === "all" ? "active" : ""}`} onClick={() => setFilter("all")}>
              All
            </button>
            <button
              class={`seg ${filter === "left" ? "active" : ""}`}
              onClick={() => setFilter("left")}
            >
              {state.config.left.name}
            </button>
            <button
              class={`seg ${filter === "right" ? "active" : ""}`}
              onClick={() => setFilter("right")}
            >
              {state.config.right.name}
            </button>
          </div>
          <button class="btn btn-quiet btn-sm" onClick={load}>
            {loading ? "Refreshing…" : "Refresh"}
          </button>
        </div>

        {list.length ? (
          <div class="session-list">
            {list.map((s, idx) => {
              const rowKey = `${s.date}-${s.side}-${s.started_at ?? idx}`;
              const isOpen = expandedKey === rowKey;
              return (
                <div class={`session-card ${isOpen ? "open" : ""}`} key={rowKey}>
                  <button
                    type="button"
                    class="session-row"
                    aria-expanded={isOpen}
                    onClick={() => setExpandedKey(isOpen ? null : rowKey)}
                  >
                    <div class="session-left">
                      <div class="session-main">
                        <span class="session-date">{s.date}</span>
                        {s.started_at && s.ended_at && (
                          <span class="session-span">
                            {fmtLocalClock(s.started_at)} – {fmtLocalClock(s.ended_at)}
                          </span>
                        )}
                        <span class="badge">{s.name}</span>
                        <span class="badge">{s.schedule_mode}</span>
                      </div>
                      <div class="session-stats">
                        <span>{fmtDur(s.in_bed_minutes)} in bed</span>
                        {s.hr_avg_bpm != null && (
                          <>
                            <span>·</span>
                            <span class="hr-readout">
                              {Math.round(s.hr_avg_bpm)} bpm
                              {s.hr_min_bpm != null ? ` (min ${Math.round(s.hr_min_bpm)})` : ""}
                            </span>
                          </>
                        )}
                        {s.hrv_avg_ms != null && (
                          <>
                            <span>·</span>
                            <span>HRV {Math.round(s.hrv_avg_ms)} ms</span>
                          </>
                        )}
                        {s.breathing_avg_rpm != null && (
                          <>
                            <span>·</span>
                            <span class="br-readout">{s.breathing_avg_rpm.toFixed(1)} br/m</span>
                          </>
                        )}
                        {s.motion_avg != null && (
                          <>
                            <span>·</span>
                            <span>Motion {Math.round(s.motion_avg)}</span>
                          </>
                        )}
                      </div>
                    </div>
                    <div class="session-right">
                      {s.sleep_score && <ScoreRing score={s.sleep_score} />}
                      <SessionSparkline trace={s.trace} />
                      <svg
                        class="session-chev"
                        viewBox="0 0 16 16"
                        width="14"
                        height="14"
                        aria-hidden="true"
                      >
                        <path
                          d="M4 6l4 4 4-4"
                          fill="none"
                          stroke="currentColor"
                          stroke-width="1.6"
                          stroke-linecap="round"
                          stroke-linejoin="round"
                        />
                      </svg>
                    </div>
                  </button>
                  {isOpen && (
                    <NightDetail
                      session={s}
                      unit={unit}
                      gradId={`night-water-grad-${idx}`}
                    />
                  )}
                </div>
              );
            })}
          </div>
        ) : (
          <div class="nights-empty">
            No saved nights{filter !== "all" ? " for this side" : ""} yet — summaries flush once on
            morning exit after ≥45m in bed (zero continuous flash wear).
          </div>
        )}
      </div>
    </section>
  );
}
