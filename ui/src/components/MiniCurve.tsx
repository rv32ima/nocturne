import type { AdaptiveConfig, DaySchedule, ScheduleMode } from "../types";
import {
  MAX_F,
  MIN_F,
  buildAdaptiveBand,
  buildOvernightPoints,
  hhmmToNightMin,
  scheduleTempAtNightMin,
} from "../thermal";

interface MiniCurveProps {
  sched: DaySchedule | undefined;
  accent: string;
  mode: ScheduleMode;
  adaptive: AdaptiveConfig | undefined;
  bedEntryAt: string | null | undefined;
}

export function MiniCurve({
  sched,
  accent,
  mode,
  adaptive,
  bedEntryAt,
}: MiniCurveProps) {
  const w = 320;
  const h = 54;
  const padX = 8;
  const padY = 8;
  const mapMinX = (nm: number) =>
    padX + (Math.max(0, Math.min(960, nm)) / 960) * (w - padX * 2);
  const mapY = (f: number) =>
    h - padY - Math.max(0, Math.min(1, (f - MIN_F) / (MAX_F - MIN_F))) * (h - padY * 2);

  const hasTw = Boolean(sched?.alarm?.enabled && sched?.alarm?.thermal_wake);
  const aMin = hasTw && sched ? hhmmToNightMin(sched.alarm.time) : null;
  const rStart =
    hasTw && aMin != null
      ? Math.max(0, aMin - Math.max(0, Number(sched?.alarm.ramp_minutes ?? 30)))
      : null;
  const hEnd =
    hasTw && aMin != null
      ? Math.min(960, aMin + Math.max(0, Number(sched?.alarm.hold_minutes ?? 15)))
      : null;

  const now = new Date();
  const nowStr = `${String(now.getHours()).padStart(2, "0")}:${String(now.getMinutes()).padStart(2, "0")}`;
  const nowMin = hhmmToNightMin(nowStr);
  const showNow = nowMin >= 0 && nowMin <= 960;

  if (mode === "adaptive" && adaptive) {
    const b = buildAdaptiveBand(
      adaptive,
      sched?.power_off || "10:00",
      bedEntryAt,
      hasTw,
      rStart,
    );
    const x0 = mapMinX(b.prepMin);
    const x1 = mapMinX(b.bandEnd);
    const yTop = mapY(b.maxF);
    const yBot = mapY(b.minF);
    const bandH = Math.max(4, yBot - yTop);
    const yMid = mapY(b.entryF);

    const peakF = Number(sched?.alarm?.temp_f ?? 105);
    return (
      <svg viewBox={`0 0 ${w} ${h}`} preserveAspectRatio="none">
        <line
          x1={padX}
          y1={mapY(82.5).toFixed(1)}
          x2={w - padX}
          y2={mapY(82.5).toFixed(1)}
          stroke="rgba(255,255,255,0.06)"
          stroke-dasharray="3 4"
        />
        <rect
          x={x0.toFixed(1)}
          y={yTop.toFixed(1)}
          width={Math.max(4, x1 - x0).toFixed(1)}
          height={bandH.toFixed(1)}
          rx="3"
          fill={accent}
          opacity="0.16"
        />
        <line
          x1={x0.toFixed(1)}
          y1={yMid.toFixed(1)}
          x2={x1.toFixed(1)}
          y2={yMid.toFixed(1)}
          stroke={accent}
          stroke-width="2"
          stroke-linecap="round"
          opacity="0.88"
        />
        <circle cx={x0.toFixed(1)} cy={yMid.toFixed(1)} r="2.5" fill={accent} />
        {sched?.alarm?.enabled && hasTw && aMin != null && rStart != null && hEnd != null && (
          <>
            {b.offMin > hEnd && (
              <path
                d={`M ${mapMinX(hEnd).toFixed(1)} ${mapY(peakF).toFixed(1)} L ${mapMinX(hEnd).toFixed(1)} ${yMid.toFixed(1)} L ${mapMinX(b.offMin).toFixed(1)} ${yMid.toFixed(1)}`}
                fill="none"
                stroke={accent}
                stroke-width="1.5"
                stroke-dasharray="3 3"
                opacity="0.35"
              />
            )}
            <path
              d={`M ${mapMinX(rStart).toFixed(1)} ${yMid.toFixed(1)} L ${mapMinX(aMin).toFixed(1)} ${mapY(peakF).toFixed(1)} L ${mapMinX(hEnd).toFixed(1)} ${mapY(peakF).toFixed(1)}`}
              fill="none"
              stroke="#eab65d"
              stroke-width="2.2"
              stroke-linecap="round"
              stroke-linejoin="round"
            />
            <circle cx={mapMinX(aMin).toFixed(1)} cy={mapY(peakF).toFixed(1)} r="3.4" fill="#eab65d" />
          </>
        )}
        {sched?.alarm?.enabled && !hasTw && (
          <circle
            cx={mapMinX(hhmmToNightMin(sched.alarm.time)).toFixed(1)}
            cy={yMid.toFixed(1)}
            r="3.2"
            fill="#eab65d"
          />
        )}
        {showNow && (
          <line
            x1={mapMinX(nowMin).toFixed(1)}
            y1="2"
            x2={mapMinX(nowMin).toFixed(1)}
            y2={h - 2}
            stroke="rgba(255,255,255,0.4)"
            stroke-dasharray="2 3"
            stroke-width="1"
          />
        )}
      </svg>
    );
  }

  const pts = buildOvernightPoints(sched);
  if (!pts.length) return null;
  const offMin = pts[pts.length - 1].nightMin;

  const prePts =
    hasTw && rStart != null
      ? [
          ...pts.filter((p) => p.nightMin < rStart),
          {
            time: "",
            nightMin: rStart,
            temp_f: scheduleTempAtNightMin(pts, rStart),
            kind: "join" as const,
          },
        ]
      : pts;

  let d = "";
  prePts.forEach((p, i) => {
    const x = mapMinX(p.nightMin);
    const y = mapY(p.temp_f);
    if (i === 0) d += `M ${x.toFixed(1)} ${y.toFixed(1)}`;
    else
      d += ` L ${x.toFixed(1)} ${mapY(prePts[i - 1].temp_f).toFixed(1)} L ${x.toFixed(1)} ${y.toFixed(1)}`;
  });

  let postD = "";
  if (hasTw && hEnd != null && offMin > hEnd) {
    const peakF = Number(sched?.alarm?.temp_f ?? 105);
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
      else
        postD += ` L ${x.toFixed(1)} ${mapY(afterPts[i - 1].temp_f).toFixed(1)} L ${x.toFixed(1)} ${y.toFixed(1)}`;
    });
  }

  const dots = pts
    .slice(0, -1)
    .filter((p) => !hasTw || rStart == null || hEnd == null || p.nightMin < rStart || p.nightMin > hEnd);

  return (
    <svg viewBox={`0 0 ${w} ${h}`} preserveAspectRatio="none">
      <line
        x1={padX}
        y1={mapY(82.5).toFixed(1)}
        x2={w - padX}
        y2={mapY(82.5).toFixed(1)}
        stroke="rgba(255,255,255,0.06)"
        stroke-dasharray="3 4"
      />
      {postD && (
        <path
          d={postD}
          fill="none"
          stroke={accent}
          stroke-width="1.6"
          stroke-dasharray="3 3"
          opacity="0.35"
        />
      )}
      <path
        d={d}
        fill="none"
        stroke={accent}
        stroke-width="2"
        stroke-linecap="round"
        stroke-linejoin="round"
        opacity="0.88"
      />
      {dots.map((p, idx) => (
        <circle
          key={idx}
          cx={mapMinX(p.nightMin).toFixed(1)}
          cy={mapY(p.temp_f).toFixed(1)}
          r="2.5"
          fill={accent}
        />
      ))}
      {sched?.alarm?.enabled && hasTw && rStart != null && aMin != null && hEnd != null && (() => {
        const startF = scheduleTempAtNightMin(pts, rStart);
        const peakF = Number(sched.alarm.temp_f ?? 105);
        return (
          <>
            <path
              d={`M ${mapMinX(rStart).toFixed(1)} ${mapY(startF).toFixed(1)} L ${mapMinX(aMin).toFixed(1)} ${mapY(peakF).toFixed(1)} L ${mapMinX(hEnd).toFixed(1)} ${mapY(peakF).toFixed(1)}`}
              fill="none"
              stroke="#eab65d"
              stroke-width="2.2"
              stroke-linecap="round"
              stroke-linejoin="round"
            />
            <circle cx={mapMinX(aMin).toFixed(1)} cy={mapY(peakF).toFixed(1)} r="3.4" fill="#eab65d" />
          </>
        );
      })()}
      {sched?.alarm?.enabled && !hasTw && (() => {
        const am = hhmmToNightMin(sched.alarm.time);
        return (
          <circle
            cx={mapMinX(am).toFixed(1)}
            cy={mapY(scheduleTempAtNightMin(pts, am)).toFixed(1)}
            r="3.2"
            fill="#eab65d"
          />
        );
      })()}
      {showNow && (
        <line
          x1={mapMinX(nowMin).toFixed(1)}
          y1="2"
          x2={mapMinX(nowMin).toFixed(1)}
          y2={h - 2}
          stroke="rgba(255,255,255,0.4)"
          stroke-dasharray="2 3"
          stroke-width="1"
        />
      )}
    </svg>
  );
}
