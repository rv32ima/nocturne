import { useState } from "preact/hooks";
import type { BenchmarkSample, StateSnapshot, TempUnit } from "../types";
import { cToF, fmtTemp, unitLabel } from "../thermal";

interface BenchmarkPanelProps {
  state: StateSnapshot;
  onApi: (path: string, method?: string, body?: unknown) => Promise<unknown>;
  onToast: (msg: string) => void;
}

function fmtMMSS(s: number): string {
  const n = Math.max(0, Math.floor(s || 0));
  return `${Math.floor(n / 60)}:${String(n % 60).padStart(2, "0")}`;
}

interface BenchChartProps {
  samples: BenchmarkSample[];
  totalSecs: number;
  heatSecs: number;
  ambientF?: number | null;
  live: boolean;
  unit: TempUnit;
}

function BenchChart({ samples, totalSecs, heatSecs, ambientF, live, unit }: BenchChartProps) {
  const W = 460;
  const H = 166;
  const padL = 38;
  const padR = 14;
  const padT = 18;
  const padB = 22;
  const plotW = W - padL - padR;
  const plotH = H - padT - padB;
  const pts = samples || [];
  const lastT = pts.length ? pts[pts.length - 1].t_s || 0 : 0;
  const spanSecs = Math.max(totalSecs || 1080, lastT, 60);
  const clampedHeat = Math.min(spanSecs, Math.max(0, heatSecs));

  const vals: number[] = [];
  pts.forEach((p) => {
    if (p.l_f != null) vals.push(p.l_f);
    if (p.r_f != null) vals.push(p.r_f);
  });
  if (ambientF != null) vals.push(ambientF);

  const minY = Math.min(54, ...vals) - 2;
  const maxY = Math.max(112, ...vals) + 2;
  const xOf = (t: number) => padL + (Math.min(spanSecs, Math.max(0, t)) / spanSecs) * plotW;
  const yOf = (v: number) => padT + (1 - (v - minY) / Math.max(1, maxY - minY)) * plotH;
  const splitX = xOf(clampedHeat);
  const hasHeat = clampedHeat > 0;

  const yTicks = [60, 75, 90, 110].filter((f) => f >= minY && f <= maxY);
  const totalMin = Math.round(spanSecs / 60);
  const stepMin = totalMin <= 6 ? 2 : totalMin <= 18 ? 6 : totalMin <= 30 ? 10 : 15;
  const xTickMins: number[] = [];
  for (let m = 0; m <= totalMin; m += stepMin) xTickMins.push(m);
  if (xTickMins[xTickMins.length - 1] !== totalMin) xTickMins.push(totalMin);

  const lPts = pts.filter((p) => p.l_f != null);
  const rPts = pts.filter((p) => p.r_f != null);
  const toPoly = (arr: BenchmarkSample[], key: "l_f" | "r_f") =>
    arr.map((p) => `${xOf(p.t_s).toFixed(1)},${yOf(p[key]!).toFixed(1)}`).join(" ");

  const lLast = live && lPts.length ? lPts[lPts.length - 1] : null;
  const rLast = live && rPts.length ? rPts[rPts.length - 1] : null;

  return (
    <svg viewBox={`0 0 ${W} ${H}`} preserveAspectRatio="xMidYMid meet">
      {hasHeat && (
        <rect
          x={padL}
          y={padT}
          width={Math.max(0, splitX - padL).toFixed(1)}
          height={plotH}
          fill="rgba(242,166,90,0.045)"
        />
      )}
      <rect
        x={(hasHeat ? splitX : padL).toFixed(1)}
        y={padT}
        width={Math.max(0, W - padR - (hasHeat ? splitX : padL)).toFixed(1)}
        height={plotH}
        fill="rgba(110,181,255,0.04)"
      />
      {hasHeat && (
        <text x={padL + 6} y={padT - 5} fill="rgba(242,166,90,0.68)" font-size="9.5" font-weight="500">
          Heat {fmtTemp(110, unit, 0)}
        </text>
      )}
      <text
        x={((hasHeat ? splitX : padL) + 6).toFixed(1)}
        y={padT - 5}
        fill="rgba(110,181,255,0.72)"
        font-size="9.5"
        font-weight="500"
      >
        Cool {fmtTemp(55, unit, 0)}
      </text>

      {yTicks.map((f) => {
        const y = yOf(f);
        return (
          <g key={`yt-${f}`}>
            <line
              x1={padL}
              y1={y.toFixed(1)}
              x2={W - padR}
              y2={y.toFixed(1)}
              stroke="rgba(255,255,255,0.06)"
              stroke-width="1"
            />
            <text
              x={padL - 7}
              y={(y + 3.5).toFixed(1)}
              text-anchor="end"
              fill="rgba(228,233,240,0.42)"
              font-size="10.5"
            >
              {fmtTemp(f, unit, 0)}
            </text>
          </g>
        );
      })}

      {ambientF != null && (() => {
        const ay = yOf(ambientF);
        return (
          <g>
            <line
              x1={padL}
              y1={ay.toFixed(1)}
              x2={W - padR}
              y2={ay.toFixed(1)}
              stroke="rgba(255,255,255,0.22)"
              stroke-width="1"
              stroke-dasharray="3 4"
            />
            <text
              x={W - padR - 3}
              y={(ay - 4).toFixed(1)}
              text-anchor="end"
              fill="rgba(228,233,240,0.46)"
              font-size="9.5"
            >
              Room {fmtTemp(ambientF, unit, 0)}
            </text>
          </g>
        );
      })()}

      {hasHeat && (
        <line
          x1={splitX.toFixed(1)}
          y1={padT}
          x2={splitX.toFixed(1)}
          y2={padT + plotH}
          stroke="rgba(255,255,255,0.16)"
          stroke-width="1"
          stroke-dasharray="3 3"
        />
      )}

      {lPts.length >= 2 && (
        <polyline
          fill="none"
          stroke="#6eb5ff"
          stroke-width="2.1"
          stroke-linecap="round"
          stroke-linejoin="round"
          points={toPoly(lPts, "l_f")}
        />
      )}
      {rPts.length >= 2 && (
        <polyline
          fill="none"
          stroke="#f2a65a"
          stroke-width="2.1"
          stroke-linecap="round"
          stroke-linejoin="round"
          points={toPoly(rPts, "r_f")}
        />
      )}

      {lLast && (
        <g>
          <circle cx={xOf(lLast.t_s).toFixed(1)} cy={yOf(lLast.l_f!).toFixed(1)} r="6.5" fill="#6eb5ff" opacity="0.22" />
          <circle cx={xOf(lLast.t_s).toFixed(1)} cy={yOf(lLast.l_f!).toFixed(1)} r="3.2" fill="#6eb5ff" />
        </g>
      )}
      {rLast && (
        <g>
          <circle cx={xOf(rLast.t_s).toFixed(1)} cy={yOf(rLast.r_f!).toFixed(1)} r="6.5" fill="#f2a65a" opacity="0.22" />
          <circle cx={xOf(rLast.t_s).toFixed(1)} cy={yOf(rLast.r_f!).toFixed(1)} r="3.2" fill="#f2a65a" />
        </g>
      )}

      {pts.length < 2 && (
        <text
          x={(padL + plotW / 2).toFixed(1)}
          y={(padT + plotH / 2 + 4).toFixed(1)}
          text-anchor="middle"
          fill="rgba(228,233,240,0.38)"
          font-size="11"
        >
          Collecting first samples…
        </text>
      )}

      {xTickMins.map((m) => {
        const x = xOf(m * 60);
        const anchor = m === 0 ? "start" : m === totalMin ? "end" : "middle";
        return (
          <text
            key={`xt-${m}`}
            x={x.toFixed(1)}
            y={H - 5}
            text-anchor={anchor}
            fill="rgba(228,233,240,0.40)"
            font-size="10"
          >
            {m}m
          </text>
        );
      })}
    </svg>
  );
}

export function BenchmarkPanel({ state, onApi, onToast }: BenchmarkPanelProps) {
  const [historyIdx, setHistoryIdx] = useState(0);
  const hw = state.hardware;
  const unit = state.config.temperature_unit;
  const unitScale = unit === "celsius" ? 5 / 9 : 1;
  const leftName = state.config.left.name || "Left";
  const rightName = state.config.right.name || "Right";
  const bm = state.benchmark || {
    active: false,
    elapsed_secs: 0,
    total_secs: 0,
    phase_elapsed_secs: 0,
    phase_total_secs: 0,
    live_samples: [],
    history: [],
  };

  const fmtRate = (fPerMin?: number | null) =>
    fPerMin == null ? "—" : `${(fPerMin * unitScale).toFixed(1)}`;
  const fmtDrop = (df?: number | null) => {
    if (df == null) return "—";
    const scaled = Math.abs(df) * unitScale;
    return df >= 0 ? `−${scaled.toFixed(1)}°` : `+${scaled.toFixed(1)}°`;
  };

  const startBench = async (preset: "cool" | "soak") => {
    const isCoolOnly = preset === "cool";
    const payload = isCoolOnly
      ? { heat_secs: 0, cool_secs: 1800 }
      : { heat_secs: 900, cool_secs: 1800 };
    try {
      await onApi("/api/benchmark/start", "POST", payload);
      setHistoryIdx(0);
      onToast(
        isCoolOnly
          ? "Cool test started (30m @ 55°F)"
          : "Full soak started (15m heat → 30m cool)",
      );
    } catch (err) {
      onToast(err instanceof Error ? err.message : "Could not start benchmark");
    }
  };

  if (bm.active) {
    const isCool = bm.phase === "cooling";
    const pct =
      bm.total_secs > 0 ? Math.min(100, Math.max(1.5, (bm.elapsed_secs / bm.total_secs) * 100)) : 0;
    const heatSecs = isCool ? Math.max(0, bm.total_secs - bm.phase_total_secs) : bm.phase_total_secs;
    const splitPct =
      bm.total_secs > 0 && heatSecs > 0
        ? Math.min(95, Math.max(5, (heatSecs / bm.total_secs) * 100))
        : 0;
    const remainSecs = Math.max(0, bm.total_secs - bm.elapsed_secs);
    const phaseClass = isCool ? "cooling" : "heating";
    const phaseLabel = isCool
      ? `Cooling · ${fmtTemp(55, unit, 0)}`
      : `Heating · ${fmtTemp(110, unit, 0)}`;
    const ambF = hw.ambient ? hw.ambient.temp_f : null;
    const lSup =
      state.left.supply_temp_c != null
        ? `TEC ${fmtTemp(cToF(state.left.supply_temp_c), unit, 0)}`
        : "Loop return";
    const rSup =
      state.right.supply_temp_c != null
        ? `TEC ${fmtTemp(cToF(state.right.supply_temp_c), unit, 0)}`
        : "Loop return";
    const fanSub = hw.top_fan_rpm != null ? `Fan ${hw.top_fan_rpm} rpm` : "Hub sink";

    return (
      <div class="panel panel-compact">
        <div class="panel-title">
          <span>Thermal Benchmark</span>
          <span class={`bench-pill ${phaseClass}`}>
            <span class="bench-dot" />
            {phaseLabel}
          </span>
        </div>
        <div class="bench-progress-wrap">
          <div class="bench-progress-head">
            <span>
              {isCool ? "Cool pull-down" : "Heat soak"} · {fmtMMSS(bm.phase_elapsed_secs)} /{" "}
              {fmtMMSS(bm.phase_total_secs)}
            </span>
            <span class="bench-eta">{fmtMMSS(remainSecs)} left</span>
          </div>
          <div class="bench-progress-track">
            <div class={`bench-progress-fill ${phaseClass}`} style={{ width: `${pct.toFixed(1)}%` }} />
            {splitPct > 0 && (
              <div class="bench-progress-split" style={{ left: `${splitPct.toFixed(1)}%` }} />
            )}
          </div>
        </div>
        <div class="bench-stage">
          <div class="bench-legend">
            <div class="bench-legend-items">
              <span class="bench-legend-item">
                <span class="bench-swatch" style={{ background: "#6eb5ff" }} />
                {leftName}
              </span>
              <span class="bench-legend-item">
                <span class="bench-swatch" style={{ background: "#f2a65a" }} />
                {rightName}
              </span>
              {ambF != null && (
                <span class="bench-legend-item">
                  <span class="bench-swatch-dash" />
                  Room
                </span>
              )}
            </div>
            <span style={{ color: "var(--ink-dim)" }}>{bm.live_samples.length} pts</span>
          </div>
          <BenchChart
            samples={bm.live_samples}
            totalSecs={bm.total_secs}
            heatSecs={heatSecs}
            ambientF={ambF}
            live
            unit={unit}
          />
        </div>
        <div class="bench-stats-3">
          <div class="bench-stat">
            <div class="bench-stat-label">{leftName} water</div>
            <div class="bench-stat-val" style={{ color: "var(--cool)" }}>
              {state.left.current_temp_f != null ? fmtTemp(state.left.current_temp_f, unit, 1) : "—"}
            </div>
            <div class="bench-stat-sub">{lSup}</div>
          </div>
          <div class="bench-stat">
            <div class="bench-stat-label">{rightName} water</div>
            <div class="bench-stat-val" style={{ color: "var(--warm)" }}>
              {state.right.current_temp_f != null
                ? fmtTemp(state.right.current_temp_f, unit, 1)
                : "—"}
            </div>
            <div class="bench-stat-sub">{rSup}</div>
          </div>
          <div class="bench-stat">
            <div class="bench-stat-label">Heatsink</div>
            <div class="bench-stat-val">
              {hw.heatsink_c != null ? `${hw.heatsink_c.toFixed(1)}°C` : "—"}
            </div>
            <div class="bench-stat-sub">{fanSub}</div>
          </div>
        </div>
        <button
          class="btn btn-danger-quiet"
          onClick={() =>
            onApi("/api/benchmark/stop", "POST")
              .then(() => onToast("Thermal benchmark stopped"))
              .catch(() => {})
          }
        >
          Stop benchmark
        </button>
      </div>
    );
  }

  const hist = bm.history || [];
  const safeIdx = historyIdx < hist.length ? historyIdx : 0;
  const run = hist.length ? hist[safeIdx] : null;
  const gradeCls = run
    ? ["healthy", "fair", "degraded"].includes(run.grade)
      ? run.grade
      : "idle"
    : "idle";
  const gradeText = run ? run.grade.charAt(0).toUpperCase() + run.grade.slice(1) : "Ready";
  const benchBlocked = state.left.present || state.right.present || hw.priming;
  const blockedLabel =
    state.left.present || state.right.present ? "Bed must be empty" : "Priming…";

  return (
    <div class="panel panel-compact">
      <div class="panel-title">
        <span>Thermal Benchmark</span>
        <span class={`bench-pill ${gradeCls}`}>{gradeText}</span>
      </div>

      {run ? (
        <>
          <div class="bench-hist-row">
            <span style={{ fontSize: "12px", color: "var(--ink-dim)" }}>
              {new Date(run.started_at).toLocaleString([], {
                month: "short",
                day: "numeric",
                hour: "numeric",
                minute: "2-digit",
              })}
              {run.status && run.status !== "completed" ? ` · ${run.status}` : ""}
            </span>
            {hist.length > 1 && (
              <div class="bench-hist-pills">
                {hist.slice(0, 5).map((h, i) => {
                  const lbl =
                    i === 0
                      ? "Latest"
                      : new Date(h.started_at).toLocaleDateString([], {
                          month: "short",
                          day: "numeric",
                        });
                  return (
                    <button
                      key={`${h.started_at}-${i}`}
                      class={`bench-hist-pill ${i === safeIdx ? "active" : ""}`}
                      onClick={() => setHistoryIdx(i)}
                    >
                      {lbl}
                    </button>
                  );
                })}
              </div>
            )}
          </div>

          <div class="bench-stage">
            <div class="bench-legend">
              <div class="bench-legend-items">
                <span class="bench-legend-item">
                  <span class="bench-swatch" style={{ background: "#6eb5ff" }} />
                  {leftName}
                </span>
                <span class="bench-legend-item">
                  <span class="bench-swatch" style={{ background: "#f2a65a" }} />
                  {rightName}
                </span>
                {run.ambient_f != null && (
                  <span class="bench-legend-item">
                    <span class="bench-swatch-dash" />
                    Room
                  </span>
                )}
              </div>
              <span style={{ color: "var(--ink-dim)" }}>
                {Math.round((run.heat_secs + run.cool_secs) / 60)}m run
              </span>
            </div>
            <BenchChart
              samples={run.samples}
              totalSecs={run.heat_secs + run.cool_secs}
              heatSecs={run.heat_secs}
              ambientF={run.ambient_f}
              live={false}
              unit={unit}
            />
          </div>

          <div class="bench-stats-3 bench-metrics-grid">
            <div class="bench-stat">
              <div class="bench-stat-label">Cool vs Room</div>
              <div class="bench-stat-val">
                {run.delta_below_ambient_left_f != null
                  ? `${fmtDrop(run.delta_below_ambient_left_f)} / ${fmtDrop(run.delta_below_ambient_right_f)}`
                  : "—"}
              </div>
              <div class="bench-stat-sub">
                {run.ambient_f != null ? `Room ${fmtTemp(run.ambient_f, unit, 1)}` : "Ambient —"}
              </div>
            </div>
            <div class="bench-stat">
              <div class="bench-stat-label">Cool Rate</div>
              <div class="bench-stat-val">
                {run.cool_rate_left_f_per_min != null
                  ? `${fmtRate(run.cool_rate_left_f_per_min)} / ${fmtRate(run.cool_rate_right_f_per_min)}`
                  : "—"}
              </div>
              <div class="bench-stat-sub">{unitLabel(unit)}/min pull-down</div>
            </div>
            <div class="bench-stat">
              <div class="bench-stat-label">Peak Heatsink</div>
              <div class="bench-stat-val">
                {run.peak_heatsink_c != null ? `${run.peak_heatsink_c.toFixed(1)}°C` : "—"}
              </div>
              <div class="bench-stat-sub">
                {run.peak_top_fan_rpm ? `Fan ${run.peak_top_fan_rpm} rpm` : "Hub sink"}
              </div>
            </div>
            <div class="bench-stat">
              <div class="bench-stat-label">{leftName} Peak / Min</div>
              <div class="bench-stat-val">
                {run.peak_left_f != null ? fmtTemp(run.peak_left_f, unit, 0) : "—"} /{" "}
                {run.min_left_f != null ? fmtTemp(run.min_left_f, unit, 0) : "—"}
              </div>
              <div class="bench-stat-sub">
                {run.heat_rate_left_f_per_min != null
                  ? `+${fmtRate(run.heat_rate_left_f_per_min)} ${unitLabel(unit)}/m heat`
                  : "Left loop"}
              </div>
            </div>
            <div class="bench-stat">
              <div class="bench-stat-label">{rightName} Peak / Min</div>
              <div class="bench-stat-val">
                {run.peak_right_f != null ? fmtTemp(run.peak_right_f, unit, 0) : "—"} /{" "}
                {run.min_right_f != null ? fmtTemp(run.min_right_f, unit, 0) : "—"}
              </div>
              <div class="bench-stat-sub">
                {run.heat_rate_right_f_per_min != null
                  ? `+${fmtRate(run.heat_rate_right_f_per_min)} ${unitLabel(unit)}/m heat`
                  : "Right loop"}
              </div>
            </div>
            <div class="bench-stat">
              <div class="bench-stat-label">L/R Balance</div>
              <div class="bench-stat-val">
                {run.asymmetry_f != null
                  ? `${(run.asymmetry_f * unitScale).toFixed(1)}${unitLabel(unit)}`
                  : "—"}
              </div>
              <div class="bench-stat-sub">End cool delta</div>
            </div>
          </div>

          {run.notes && run.notes.length > 0 && (
            <div class="bench-notes">
              {run.notes.map((n, i) => (
                <div key={i}>{n}</div>
              ))}
            </div>
          )}
        </>
      ) : (
        <div class="bench-empty">
          Runs a dual-side stress test in Frozen fast mode to measure cooling headroom, heatsink
          dissipation, and L/R loop balance. Bed must be empty.
        </div>
      )}

      <div class="bench-btn-row">
        <button
          class="btn btn-primary"
          disabled={benchBlocked}
          onClick={() => void startBench("cool")}
        >
          {benchBlocked ? blockedLabel : "Cool test (30m)"}
        </button>
        <button
          class="btn btn-quiet"
          disabled={benchBlocked}
          onClick={() => void startBench("soak")}
        >
          {benchBlocked ? blockedLabel : "Full soak (45m)"}
        </button>
      </div>
    </div>
  );
}
