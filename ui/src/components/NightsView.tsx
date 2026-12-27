import { useCallback, useEffect, useState } from "preact/hooks";
import type { SessionTracePoint, Side, SleepSessionSummary, StateSnapshot } from "../types";

interface NightsViewProps {
  state: StateSnapshot;
}

function fmtDur(m: number): string {
  const h = Math.floor(m / 60);
  const rem = m % 60;
  return h > 0 ? `${h}h ${rem}m` : `${rem}m`;
}

function fmtLocalClock(iso?: string): string {
  if (!iso) return "";
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return "";
  return d.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
}

function SessionSparkline({ trace }: { trace?: SessionTracePoint[] }) {
  if (!Array.isArray(trace) || trace.length < 2) return null;
  const temps = trace.map((p) => Number(p.target_f)).filter((v) => Number.isFinite(v));
  if (temps.length < 2) return null;
  const w = 132;
  const h = 28;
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
        stroke="rgba(142,202,230,0.85)"
        stroke-width="1.75"
        stroke-linecap="round"
        stroke-linejoin="round"
        points={pts}
      />
    </svg>
  );
}

export function NightsView({ state }: NightsViewProps) {
  const [sessions, setSessions] = useState<SleepSessionSummary[]>([]);
  const [loading, setLoading] = useState(false);
  const [filter, setFilter] = useState<"all" | Side>("all");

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

  return (
    <section id="view-nights" class="view active">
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
            {list.map((s, idx) => (
              <div class="session-row" key={`${s.date}-${s.side}-${idx}`}>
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
                <SessionSparkline trace={s.trace} />
              </div>
            ))}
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
