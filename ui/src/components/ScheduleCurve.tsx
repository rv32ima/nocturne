import { useEffect, useRef, useState } from "preact/hooks";
import type { JSX } from "preact";
import type {
  AdaptiveConfig,
  DaySchedule,
  ScheduleMode,
  TempUnit,
} from "../types";
import {
  buildAdaptiveBand,
  buildOvernightPoints,
  buildSmoothCurvePaths,
  curveMapMinX,
  curveMapX,
  curveMapY,
  curveUnmap,
  fmtTemp,
  getCurveMetrics,
  hhmmToNightMin,
  scheduleTempAtNightMin,
  thermalColors,
  type CurveNode,
} from "../thermal";

interface ScheduleCurveProps {
  sched: DaySchedule;
  mode: ScheduleMode;
  adaptive: AdaptiveConfig;
  bedEntryAt?: string | null;
  unit: TempUnit;
  onDragPreview: (nextSched: DaySchedule, nextAdaptive: AdaptiveConfig, hint: string) => void;
  onDragCommit: (
    kind: string,
    beforeSched: DaySchedule,
    beforeAdaptive: AdaptiveConfig,
    afterSched: DaySchedule,
    afterAdaptive: AdaptiveConfig,
  ) => void;
  onDragEnd: () => void;
}

interface DragState {
  kind: string;
  ptIdx?: number;
  startX: number;
  startY: number;
  moved: boolean;
  beforeSched: DaySchedule;
  beforeAdaptive: AdaptiveConfig;
  currentSched: DaySchedule;
  currentAdaptive: AdaptiveConfig;
}

const GRID_TEMPS = [60, 75, 90, 105];
const GRID_TIMES_COMPACT: Array<[string, string]> = [
  ["20:00", "8 PM"],
  ["00:00", "12 AM"],
  ["04:00", "4 AM"],
  ["08:00", "8 AM"],
  ["12:00", "12 PM"],
];
const GRID_TIMES_FULL: Array<[string, string]> = [
  ["20:00", "8 PM"],
  ["22:00", "10 PM"],
  ["00:00", "12 AM"],
  ["02:00", "2 AM"],
  ["04:00", "4 AM"],
  ["06:00", "6 AM"],
  ["08:00", "8 AM"],
  ["10:00", "10 AM"],
  ["12:00", "12 PM"],
];

export function ScheduleCurve({
  sched,
  mode,
  adaptive,
  bedEntryAt,
  unit,
  onDragPreview,
  onDragCommit,
  onDragEnd,
}: ScheduleCurveProps) {
  const svgRef = useRef<SVGSVGElement>(null);
  const dragRef = useRef<DragState | null>(null);
  const [vw, setVw] = useState(() => (typeof window !== "undefined" ? window.innerWidth : 1024));

  useEffect(() => {
    const onResize = () => setVw(window.innerWidth);
    window.addEventListener("resize", onResize);
    return () => window.removeEventListener("resize", onResize);
  }, []);

  const m = getCurveMetrics(vw);
  const isAdaptive = mode === "adaptive";
  const axisFont = m.compact ? 11.5 : 11;
  const nodeFont = m.compact ? 12.5 : 11.5;
  const gridTimes = m.compact ? GRID_TIMES_COMPACT : GRID_TIMES_FULL;

  const hasTw = Boolean(sched.alarm?.enabled && sched.alarm?.thermal_wake);
  const aMin = sched.alarm?.enabled ? hhmmToNightMin(sched.alarm.time) : null;
  const rampMin = hasTw ? Math.max(0, Number(sched.alarm.ramp_minutes ?? 30)) : 0;
  const holdMin = hasTw ? Math.max(0, Number(sched.alarm.hold_minutes ?? 15)) : 0;
  const rStart = hasTw && aMin != null ? Math.max(0, aMin - rampMin) : null;
  const hEnd = hasTw && aMin != null ? Math.min(960, aMin + holdMin) : null;
  const peakF = Number(sched.alarm?.temp_f ?? 108);

  const baseBottom = m.h - m.padB;

  let postLineD = "";
  let wakeStartF = 70;
  let visibleNodes: CurveNode[] = [];
  let fixedPaths: { lineD: string; fillD: string } | null = null;
  let adaptiveGeom: ReturnType<typeof buildAdaptiveBand> | null = null;

  if (isAdaptive) {
    const b = buildAdaptiveBand(adaptive, sched.power_off, bedEntryAt, hasTw, rStart);
    adaptiveGeom = b;
    wakeStartF = b.entryF;
    if (hasTw && hEnd != null && b.offMin > hEnd) {
      const x2 = curveMapMinX(hEnd, m);
      const yPeak = curveMapY(peakF, m);
      const yMid = curveMapY(b.entryF, m);
      const xOff = curveMapMinX(b.offMin, m);
      const dropSpan = Math.min(18, Math.max(8, (xOff - x2) * 0.22));
      postLineD = `M ${x2.toFixed(1)} ${yPeak.toFixed(1)} C ${(x2 + dropSpan * 0.4).toFixed(1)} ${yPeak.toFixed(1)}, ${(x2 + dropSpan * 0.6).toFixed(1)} ${yMid.toFixed(1)}, ${(x2 + dropSpan).toFixed(1)} ${yMid.toFixed(1)} L ${xOff.toFixed(1)} ${yMid.toFixed(1)}`;
    }
    visibleNodes = b.nodes;
  } else {
    const pts = buildOvernightPoints(sched);
    const offMin = pts.length ? pts[pts.length - 1].nightMin : 960;
    const prePts =
      hasTw && rStart != null
        ? pts.length && pts[0].nightMin < rStart
          ? [
              ...pts.filter((p) => p.nightMin < rStart),
              { nightMin: rStart, temp_f: scheduleTempAtNightMin(pts, rStart) },
            ]
          : []
        : pts;
    fixedPaths = buildSmoothCurvePaths(prePts, m);
    wakeStartF = scheduleTempAtNightMin(pts, rStart ?? 0);
    if (hasTw && hEnd != null && offMin > hEnd) {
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
    visibleNodes = pts.filter(
      (p) => !hasTw || p.kind === "off" || (rStart != null && p.nightMin < rStart) || (hEnd != null && p.nightMin > hEnd),
    );
  }

  const toSvgCoords = (e: PointerEvent) => {
    const svg = svgRef.current;
    if (!svg) return { x: 0, y: 0 };
    const rect = svg.getBoundingClientRect();
    return {
      x: ((e.clientX - rect.left) / rect.width) * m.w,
      y: ((e.clientY - rect.top) / rect.height) * m.h,
    };
  };

  const onNodePointerDown = (
    e: JSX.TargetedPointerEvent<SVGGElement>,
    node: CurveNode,
  ) => {
    const svg = svgRef.current;
    if (!svg) return;
    e.stopPropagation();
    dragRef.current = {
      kind: node.kind,
      ptIdx: node.ptIdx,
      startX: e.clientX,
      startY: e.clientY,
      moved: false,
      beforeSched: structuredClone(sched),
      beforeAdaptive: structuredClone(adaptive),
      currentSched: structuredClone(sched),
      currentAdaptive: structuredClone(adaptive),
    };
    svg.setPointerCapture(e.pointerId);
  };

  const onPointerMove = (e: JSX.TargetedPointerEvent<SVGSVGElement>) => {
    const drag = dragRef.current;
    if (!drag) return;
    if (!drag.moved) {
      if (Math.hypot(e.clientX - drag.startX, e.clientY - drag.startY) < 6) return;
      drag.moved = true;
    }
    const { x, y } = toSvgCoords(e);
    const { time, temp_f } = curveUnmap(x, y, m);

    if (drag.kind.startsWith("ad-")) {
      const nextAdaptive = structuredClone(drag.currentAdaptive);
      let hint = "";
      if (drag.kind === "ad-prep") {
        nextAdaptive.prep_time = time;
        nextAdaptive.entry_temp_f = temp_f;
        hint = `Bedtime prep ${time} · ${fmtTemp(temp_f, unit)}`;
      } else if (drag.kind === "ad-deep") {
        nextAdaptive.deep_temp_f = temp_f;
        hint = `Deep sleep · ${fmtTemp(temp_f, unit)} (auto-detected cycles)`;
      } else if (drag.kind === "ad-late") {
        nextAdaptive.late_temp_f = temp_f;
        hint = `REM sleep · ${fmtTemp(temp_f, unit)} (auto-detected cycles)`;
      }
      drag.currentAdaptive = nextAdaptive;
      onDragPreview(drag.currentSched, nextAdaptive, hint);
      return;
    }

    const nextSched = structuredClone(drag.currentSched);
    if (drag.kind === "on") {
      nextSched.power_on = time;
      nextSched.on_temp_f = temp_f;
    } else if (drag.kind === "off") {
      nextSched.power_off = time;
    } else if (drag.kind === "pt" && drag.ptIdx != null && nextSched.points[drag.ptIdx]) {
      nextSched.points[drag.ptIdx].time = time;
      nextSched.points[drag.ptIdx].temp_f = temp_f;
    }
    const hint =
      drag.kind === "off"
        ? `Morning off · ${time}`
        : `${time} · ${fmtTemp(temp_f, unit)}`;
    drag.currentSched = nextSched;
    onDragPreview(nextSched, drag.currentAdaptive, hint);
  };

  const finishDrag = () => {
    const drag = dragRef.current;
    if (!drag) return;
    dragRef.current = null;
    onDragEnd();
    if (drag.moved) {
      onDragCommit(
        drag.kind,
        drag.beforeSched,
        drag.beforeAdaptive,
        drag.currentSched,
        drag.currentAdaptive,
      );
    }
  };

  return (
    <svg
      ref={svgRef}
      viewBox={`0 0 ${m.w} ${m.h}`}
      onPointerMove={onPointerMove}
      onPointerUp={finishDrag}
      onPointerCancel={finishDrag}
    >
      <defs>
        <linearGradient id="curveGrad" x1="0" y1="1" x2="0" y2="0">
          <stop offset="0%" stop-color="#6eb5ff" />
          <stop offset="50%" stop-color="#b7c2d0" />
          <stop offset="80%" stop-color="#f2a65a" />
          <stop offset="100%" stop-color="#e87a64" />
        </linearGradient>
        <linearGradient id="curveFill" x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stop-color="rgba(242,166,90,0.14)" />
          <stop offset="100%" stop-color="rgba(110,181,255,0.015)" />
        </linearGradient>
        <linearGradient id="adaptiveBand" x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stop-color="rgba(242,166,90,0.18)" />
          <stop offset="100%" stop-color="rgba(110,181,255,0.20)" />
        </linearGradient>
        <linearGradient id="wakeFill" x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stop-color="rgba(234,182,93,0.20)" />
          <stop offset="100%" stop-color="rgba(234,182,93,0.0)" />
        </linearGradient>
      </defs>

      {GRID_TEMPS.map((f) => {
        const y = curveMapY(f, m);
        return (
          <g key={`h-${f}`}>
            <line
              x1={m.padL}
              y1={y.toFixed(1)}
              x2={m.w - m.padR}
              y2={y.toFixed(1)}
              stroke="rgba(255,255,255,0.055)"
            />
            <text
              x={m.padL - 8}
              y={(y + 4).toFixed(1)}
              text-anchor="end"
              fill="#5c6573"
              font-size={axisFont}
            >
              {fmtTemp(f, unit)}
            </text>
          </g>
        );
      })}

      {gridTimes.map(([t, lbl]) => {
        const x = curveMapX(t, m);
        return (
          <g key={`v-${t}`}>
            <line
              x1={x.toFixed(1)}
              y1={m.padT}
              x2={x.toFixed(1)}
              y2={baseBottom}
              stroke="rgba(255,255,255,0.035)"
            />
            <text
              x={x.toFixed(1)}
              y={m.h - 8}
              text-anchor="middle"
              fill="#5c6573"
              font-size={axisFont}
            >
              {lbl}
            </text>
          </g>
        );
      })}

      {adaptiveGeom && (() => {
        const b = adaptiveGeom;
        const x0 = curveMapMinX(b.prepMin, m);
        const x1 = curveMapMinX(b.bandEnd, m);
        const yTop = curveMapY(b.maxF, m);
        const yBot = curveMapY(b.minF, m);
        const bandH = Math.max(6, yBot - yTop);
        const yMid = curveMapY(b.entryF, m);
        const yDeep = curveMapY(b.deepF, m);
        const yRem = curveMapY(b.remF, m);
        const w = Math.max(4, x1 - x0);
        return (
          <g>
            <rect
              x={x0.toFixed(1)}
              y={yMid.toFixed(1)}
              width={w.toFixed(1)}
              height={Math.max(0, baseBottom - yMid).toFixed(1)}
              fill="url(#curveFill)"
              opacity="0.65"
            />
            <rect
              x={x0.toFixed(1)}
              y={yTop.toFixed(1)}
              width={w.toFixed(1)}
              height={bandH.toFixed(1)}
              rx="6"
              fill="url(#adaptiveBand)"
            />
            <line
              x1={x0.toFixed(1)}
              y1={yRem.toFixed(1)}
              x2={x1.toFixed(1)}
              y2={yRem.toFixed(1)}
              stroke={thermalColors(b.remF).stroke}
              stroke-width="1.25"
              stroke-dasharray="4 4"
              opacity="0.5"
            />
            <line
              x1={x0.toFixed(1)}
              y1={yDeep.toFixed(1)}
              x2={x1.toFixed(1)}
              y2={yDeep.toFixed(1)}
              stroke={thermalColors(b.deepF).stroke}
              stroke-width="1.25"
              stroke-dasharray="4 4"
              opacity="0.5"
            />
            <line
              x1={x0.toFixed(1)}
              y1={yMid.toFixed(1)}
              x2={x1.toFixed(1)}
              y2={yMid.toFixed(1)}
              stroke="url(#curveGrad)"
              stroke-width="2.5"
              stroke-linecap="round"
            />
            {b.liveEntry != null && b.liveEntry >= b.prepMin && b.liveEntry <= b.bandEnd && (
              <line
                x1={curveMapMinX(b.liveEntry, m).toFixed(1)}
                y1={m.padT + 6}
                x2={curveMapMinX(b.liveEntry, m).toFixed(1)}
                y2={baseBottom}
                stroke="rgba(92,214,160,0.45)"
                stroke-dasharray="3 4"
                stroke-width="1.2"
              />
            )}
          </g>
        );
      })()}

      {fixedPaths && (
        <g>
          {fixedPaths.fillD && <path d={fixedPaths.fillD} fill="url(#curveFill)" />}
          {fixedPaths.lineD && (
            <path
              d={fixedPaths.lineD}
              fill="none"
              stroke="url(#curveGrad)"
              stroke-width="2.6"
              stroke-linecap="round"
              stroke-linejoin="round"
            />
          )}
        </g>
      )}

      {postLineD && (
        <path
          d={postLineD}
          fill="none"
          stroke="url(#curveGrad)"
          stroke-width="2.2"
          stroke-dasharray="4 4"
          stroke-linecap="round"
          opacity="0.34"
        />
      )}

      {sched.alarm?.enabled && aMin != null && (() => {
        const ax = curveMapMinX(aMin, m);
        const pillText = hasTw
          ? `Wake ${sched.alarm.time} · ${fmtTemp(peakF, unit)}`
          : `Alarm ${sched.alarm.time}`;
        const pillW = hasTw ? (m.compact ? 120 : 118) : m.compact ? 94 : 92;
        const pillX = Math.max(m.padL, Math.min(m.w - m.padR - pillW, ax - pillW / 2));

        let rampPath = "";
        let rampFill = "";
        let x1 = ax;
        let y1 = curveMapY(peakF, m);
        let x2 = hEnd != null ? curveMapMinX(hEnd, m) : ax;
        if (hasTw && rStart != null) {
          const x0 = curveMapMinX(rStart, m);
          const y0 = curveMapY(wakeStartF, m);
          const cx1 = (x0 + (x1 - x0) * 0.45).toFixed(1);
          const cx2 = (x0 + (x1 - x0) * 0.65).toFixed(1);
          rampPath =
            rampMin > 0
              ? `M ${x0.toFixed(1)} ${y0.toFixed(1)} C ${cx1} ${y0.toFixed(1)}, ${cx2} ${y1.toFixed(1)}, ${x1.toFixed(1)} ${y1.toFixed(1)} L ${x2.toFixed(1)} ${y1.toFixed(1)}`
              : `M ${x1.toFixed(1)} ${y0.toFixed(1)} L ${x1.toFixed(1)} ${y1.toFixed(1)} L ${x2.toFixed(1)} ${y1.toFixed(1)}`;
          rampFill = `${rampPath} L ${x2.toFixed(1)} ${baseBottom.toFixed(1)} L ${x0.toFixed(1)} ${baseBottom.toFixed(1)} Z`;
        }

        return (
          <g>
            <line
              x1={ax.toFixed(1)}
              y1="28"
              x2={ax.toFixed(1)}
              y2={baseBottom}
              stroke="rgba(234,182,93,0.45)"
              stroke-dasharray="3 4"
              stroke-width="1.2"
            />
            {hasTw && (
              <g>
                <path d={rampFill} fill="url(#wakeFill)" />
                <path
                  d={rampPath}
                  fill="none"
                  stroke="#eab65d"
                  stroke-width="2.6"
                  stroke-linecap="round"
                  stroke-linejoin="round"
                />
                <circle
                  cx={x1.toFixed(1)}
                  cy={y1.toFixed(1)}
                  r="5"
                  fill="#050608"
                  stroke="#eab65d"
                  stroke-width="2.4"
                />
                {holdMin > 0 && (
                  <circle cx={x2.toFixed(1)} cy={y1.toFixed(1)} r="2.8" fill="#eab65d" />
                )}
              </g>
            )}
            <rect
              x={pillX.toFixed(1)}
              y="5"
              width={pillW}
              height="21"
              rx="10.5"
              fill="rgba(234,182,93,0.16)"
              stroke="rgba(234,182,93,0.45)"
              stroke-width="1"
            />
            <text
              x={(pillX + pillW / 2).toFixed(1)}
              y="19"
              text-anchor="middle"
              fill="#f3cd85"
              font-size={axisFont}
              font-weight="500"
            >
              {pillText}
            </text>
          </g>
        );
      })()}

      {visibleNodes.map((p, idx) => {
        const x = curveMapMinX(p.nightMin, m);
        const y = curveMapY(p.temp_f, m);
        const col = p.kind === "off" ? "#6e7785" : thermalColors(p.temp_f).stroke;
        let labelX = x;
        let labelY = p.place === "below" ? y + 21 : y - 14;
        let anchor: "start" | "middle" | "end" = "middle";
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
        const labelText =
          p.kind === "off"
            ? `Off ${p.time}`
            : p.tag
              ? `${p.tag} ${fmtTemp(p.temp_f, unit)}`
              : fmtTemp(p.temp_f, unit);
        return (
          <g
            key={`${p.kind}-${p.ptIdx ?? idx}`}
            class="curve-node"
            onPointerDown={(e) => onNodePointerDown(e, p)}
          >
            <circle cx={x.toFixed(1)} cy={y.toFixed(1)} r="18" fill="transparent" />
            <circle
              cx={x.toFixed(1)}
              cy={y.toFixed(1)}
              r="6"
              fill="#050608"
              stroke={col}
              stroke-width="2.6"
            />
            <text
              class="svg-label-halo"
              x={labelX.toFixed(1)}
              y={labelY.toFixed(1)}
              text-anchor={anchor}
              fill={p.kind === "off" ? "#7e8796" : "#e4e9f0"}
              font-size={nodeFont}
              font-weight="500"
            >
              {labelText}
            </text>
          </g>
        );
      })}
    </svg>
  );
}
