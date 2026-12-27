import { useRef, useState } from "preact/hooks";
import type { JSX } from "preact";
import type { Side, StateSnapshot } from "../types";
import {
  ARC_START_DEG,
  ARC_SWEEP_DEG,
  MAX_F,
  MIN_F,
  angleToTemp,
  arcPath,
  currentWeekdayKey,
  fmtDelta,
  fmtTemp,
  polar,
  tempToAngle,
  thermalColors,
} from "../thermal";
import { MiniCurve } from "./MiniCurve";

interface ZoneCardProps {
  side: Side;
  state: StateSnapshot;
  mobileHidden: boolean;
  onApi: (path: string, method?: string, body?: unknown) => Promise<unknown>;
  onToast: (msg: string) => void;
}

const DIAL_TICKS = Array.from({ length: (MAX_F - MIN_F) / 5 + 1 }, (_, i) => MIN_F + i * 5);

export function ZoneCard({
  side,
  state,
  mobileHidden,
  onApi,
  onToast,
}: ZoneCardProps) {
  const rt = state[side];
  const cfg = state.config[side];
  const unit = state.config.temperature_unit;

  const [dragTemp, setDragTemp] = useState<number | null>(null);
  const draggingRef = useRef(false);
  const dialRef = useRef<HTMLDivElement>(null);

  const effectiveOn = dragTemp != null ? true : rt.is_on;
  const effectiveTarget = dragTemp ?? rt.target_temp_f;
  const colors = thermalColors(effectiveTarget);

  const cx = 128;
  const cy = 128;
  const r = 102;
  const targetAng = tempToAngle(effectiveTarget);
  const knob = polar(cx, cy, r, targetAng);
  const trackD = arcPath(cx, cy, r, ARC_START_DEG, ARC_START_DEG + ARC_SWEEP_DEG);
  const activeD = arcPath(cx, cy, r, ARC_START_DEG, Math.max(ARC_START_DEG + 1, targetAng));

  let statusWord = "Off";
  if (rt.thermal_wake_active) {
    statusWord = rt.thermal_wake_phase === "ramp" ? "Wake ramp" : "Wake hold";
  } else if (effectiveOn) {
    if (rt.current_temp_f != null) {
      const diff = effectiveTarget - rt.current_temp_f;
      statusWord = diff > 1.2 ? "Warming" : diff < -1.2 ? "Cooling" : "Holding";
    } else {
      statusWord = "On";
    }
  }

  const piTrim =
    effectiveOn && rt.wire_target_f != null && Math.abs(rt.wire_target_f - effectiveTarget) >= 0.3
      ? ` · ${rt.heatsink_yielding ? "Sink yield" : "PI"} ${fmtDelta(rt.wire_target_f - effectiveTarget, unit)}`
      : "";
  const waterSub =
    rt.current_temp_f != null
      ? `Water ${fmtTemp(rt.current_temp_f, unit, 1)}${piTrim}`
      : "Water —";

  const dayKey = currentWeekdayKey();
  const todaySched = cfg.schedules?.[dayKey];
  const alarmSkipped =
    cfg.overrides?.skip_alarm_until && Date.parse(cfg.overrides.skip_alarm_until) > Date.now();
  const alarmStr = !todaySched?.alarm?.enabled
    ? "No alarm"
    : alarmSkipped
      ? "Alarm skipped"
      : todaySched.alarm.thermal_wake
        ? `Wake ${todaySched.alarm.time} · ${fmtTemp(todaySched.alarm.temp_f ?? 105, unit)}`
        : `Alarm ${todaySched.alarm.time}`;

  const ext = rt.external_nudge;
  const extRemMin = ext?.expires_at
    ? Math.ceil((Date.parse(ext.expires_at) - Date.now()) / 60000)
    : 0;

  const haptic = () => {
    if (navigator.vibrate) navigator.vibrate(8);
  };

  const tempFromPointer = (e: PointerEvent): number => {
    const el = dialRef.current;
    if (!el) return effectiveTarget;
    const rect = el.getBoundingClientRect();
    const x = e.clientX - (rect.left + rect.width / 2);
    const y = e.clientY - (rect.top + rect.height / 2);
    const deg = ((Math.atan2(y, x) * 180) / Math.PI + 360) % 360;
    return angleToTemp(deg);
  };

  const onPointerDown = (e: JSX.TargetedPointerEvent<HTMLDivElement>) => {
    draggingRef.current = true;
    e.currentTarget.setPointerCapture(e.pointerId);
    setDragTemp(tempFromPointer(e));
  };

  const onPointerMove = (e: JSX.TargetedPointerEvent<HTMLDivElement>) => {
    if (!draggingRef.current) return;
    setDragTemp(tempFromPointer(e));
  };

  const onPointerUp = (e: JSX.TargetedPointerEvent<HTMLDivElement>) => {
    if (!draggingRef.current) return;
    draggingRef.current = false;
    const committed = tempFromPointer(e);
    setDragTemp(null);
    onApi(`/api/side/${side}/thermal`, "POST", { is_on: true, target_temp_f: committed }).catch(
      () => {},
    );
  };

  const stepTemp = (delta: number) => {
    haptic();
    const next = Math.max(MIN_F, Math.min(MAX_F, Math.round(rt.target_temp_f + delta)));
    onApi(`/api/side/${side}/thermal`, "POST", { is_on: true, target_temp_f: next }).catch(
      () => {},
    );
  };

  const togglePower = () => {
    haptic();
    onApi(`/api/side/${side}/thermal`, "POST", { is_on: !rt.is_on }).catch(() => {});
  };

  const applyPreset = (t: number) => {
    haptic();
    onApi(`/api/side/${side}/thermal`, "POST", { is_on: true, target_temp_f: t }).catch(() => {});
  };

  return (
    <article
      class={`zone-card ${!effectiveOn ? "is-off" : ""} ${mobileHidden ? "mobile-hidden" : ""}`}
      style={{ "--aura": colors.aura, "--accent": colors.accent } as JSX.CSSProperties}
    >
      <div class="zone-head">
        <div class="zone-title-wrap">
          <span class="zone-name">{cfg.name}</span>
          <span class={`presence-badge ${rt.present ? "occupied" : ""}`}>
            <span class="pulse-dot" />
            <span>{rt.present ? "In bed" : "Empty"}</span>
            {rt.present && rt.heart_rate_bpm != null && (
              <span class="hr-readout">{Math.round(rt.heart_rate_bpm)} bpm</span>
            )}
            {rt.present && rt.heart_rate_bpm != null && rt.breathing_rate_rpm != null && (
              <span>·</span>
            )}
            {rt.present && rt.breathing_rate_rpm != null && (
              <span class="br-readout">{Math.round(rt.breathing_rate_rpm)} br/m</span>
            )}
          </span>
        </div>
        <button
          class={`pill-btn ${cfg.away ? "active" : ""}`}
          onClick={() => {
            haptic();
            const next = !cfg.away;
            onApi(`/api/side/${side}/away`, "POST", { away: next })
              .then(() => onToast(next ? "Away mode on" : "Welcome back"))
              .catch(() => {});
          }}
        >
          {cfg.away ? "Away" : "Home"}
        </button>
      </div>

      <div
        class="dial-wrap"
        ref={dialRef}
        onPointerDown={onPointerDown}
        onPointerMove={onPointerMove}
        onPointerUp={onPointerUp}
        onPointerCancel={() => {
          draggingRef.current = false;
          setDragTemp(null);
        }}
      >
        <svg class="dial-svg" viewBox="0 0 256 256">
          {DIAL_TICKS.map((f) => {
            const a = tempToAngle(f);
            const major = f % 10 === 0;
            const p1 = polar(cx, cy, r - (major ? 16 : 13), a);
            const p2 = polar(cx, cy, r - 10, a);
            return (
              <line
                key={f}
                x1={p1.x.toFixed(1)}
                y1={p1.y.toFixed(1)}
                x2={p2.x.toFixed(1)}
                y2={p2.y.toFixed(1)}
                stroke={`rgba(255,255,255,${major ? 0.16 : 0.06})`}
                stroke-width="1"
              />
            );
          })}
          <path
            d={trackD}
            fill="none"
            stroke="rgba(255,255,255,0.075)"
            stroke-width="9"
            stroke-linecap="round"
          />
          <path
            d={activeD}
            fill="none"
            stroke={effectiveOn ? colors.stroke : "rgba(151,161,176,0.24)"}
            stroke-width="9"
            stroke-linecap="round"
          />
          {rt.current_temp_f != null && (() => {
            const cAng = tempToAngle(rt.current_temp_f);
            const p1 = polar(cx, cy, r - 10, cAng);
            const p2 = polar(cx, cy, r + 10, cAng);
            return (
              <line
                x1={p1.x.toFixed(1)}
                y1={p1.y.toFixed(1)}
                x2={p2.x.toFixed(1)}
                y2={p2.y.toFixed(1)}
                stroke="rgba(228,233,240,0.6)"
                stroke-width="2"
                stroke-linecap="round"
              />
            );
          })()}
          <circle
            cx={knob.x.toFixed(1)}
            cy={knob.y.toFixed(1)}
            r="12"
            fill="#0b0c0f"
            stroke={effectiveOn ? colors.stroke : "#5c6573"}
            stroke-width="3"
          />
        </svg>
        <div class="dial-center">
          <div class="dial-state">{statusWord}</div>
          <div class="dial-temp">{fmtTemp(effectiveTarget, unit, 0)}</div>
          <div class="dial-sub">{waterSub}</div>
        </div>
      </div>

      <div class="dial-controls">
        <button class="step-btn" aria-label="Cooler" onClick={() => stepTemp(-1)}>
          −
        </button>
        <button
          class={`power-btn ${effectiveOn ? "on" : ""}`}
          aria-label="Toggle power"
          onClick={togglePower}
        >
          <svg viewBox="0 0 24 24" width="23" height="23" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round">
            <path d="M12 3v9" />
            <path d="M18.36 6.64a9 9 0 1 1-12.73 0" />
          </svg>
        </button>
        <button class="step-btn" aria-label="Warmer" onClick={() => stepTemp(1)}>
          +
        </button>
      </div>

      <div class="preset-row">
        <button class="pill-btn" onClick={() => applyPreset(66)}>
          Cool {fmtTemp(66, unit)}
        </button>
        <button class="pill-btn" onClick={() => applyPreset(82)}>
          Neutral {fmtTemp(82, unit)}
        </button>
        <button class="pill-btn" onClick={() => applyPreset(108)}>
          Warm {fmtTemp(108, unit)}
        </button>
        {rt.alarm_ringing || rt.thermal_wake_active ? (
          <button
            class="pill-btn alarm-hot"
            onClick={() => {
              haptic();
              onApi(`/api/side/${side}/alarm/dismiss`, "POST")
                .then(() => onToast("Alarm dismissed"))
                .catch(() => {});
            }}
          >
            {rt.alarm_ringing ? "Dismiss alarm" : "Stop wake"}
          </button>
        ) : (
          <button
            class="pill-btn"
            onClick={() => {
              haptic();
              onApi(`/api/side/${side}/vibrate`, "POST", {
                intensity: 85,
                pattern: "double",
                duration_secs: 2,
              })
                .then(() => onToast(`Pulsed ${cfg.name}'s side`))
                .catch(() => {});
            }}
          >
            Pulse
          </button>
        )}
      </div>

      <div class="mini-curve">
        <div class="mini-curve-head">
          {cfg.schedule_mode === "adaptive" ? (
            <span class="adaptive-reason">
              {rt.adaptive_reason || `Adaptive · prep ${cfg.adaptive?.prep_time || "22:00"}`}
            </span>
          ) : (
            <span>
              Tonight ·{" "}
              {todaySched?.enabled
                ? `${todaySched.power_on} – ${todaySched.power_off}`
                : "Schedule off"}
            </span>
          )}
          <span>{alarmStr}</span>
        </div>
        <MiniCurve
          sched={todaySched}
          accent={
            thermalColors(
              cfg.schedule_mode === "adaptive"
                ? (cfg.adaptive?.deep_temp_f ?? cfg.adaptive?.entry_temp_f ?? 68)
                : (todaySched?.on_temp_f ?? effectiveTarget),
            ).stroke
          }
          mode={cfg.schedule_mode || "fixed"}
          adaptive={cfg.adaptive}
          bedEntryAt={rt.bed_entry_at}
        />
      </div>

      {ext && extRemMin > 0 && (() => {
        const off = Number(ext.offset_f || 0);
        const offStr =
          Math.abs(off) < 0.05
            ? "+0°"
            : `${off > 0 ? "+" : "−"}${Math.abs(off).toFixed(1).replace(/\.0$/, "")}°`;
        const parts: string[] = [];
        if (ext.stage) parts.push(ext.stage);
        if (ext.reason) parts.push(ext.reason);
        if (ext.confidence != null) parts.push(`${Math.round(ext.confidence * 100)}%`);
        parts.push(`${extRemMin}m`);
        return (
          <div class="brain-bar">
            <div class="brain-bar-text">
              <span class="brain-tag">Brain {offStr}</span>
              <span>· {parts.join(" · ")}</span>
            </div>
            <button
              class="brain-clear"
              onClick={() =>
                onApi(`/api/side/${side}/adaptive/nudge`, "DELETE")
                  .then(() => onToast(`Cleared brain nudge for ${cfg.name}`))
                  .catch(() => {})
              }
            >
              Clear
            </button>
          </div>
        );
      })()}

      {state.mock_mode && (
        <div class="mock-bar">
          <button
            class="pill-btn"
            onClick={() =>
              onApi("/api/mock/presence", "POST", { side, present: !rt.present }).catch(() => {})
            }
          >
            {rt.present ? "Leave bed" : "Get in bed"}
          </button>
          {[2, 3, 4].map((taps) => (
            <button
              key={taps}
              class="pill-btn"
              onClick={() =>
                onApi("/api/mock/tap", "POST", { side, taps })
                  .then(() => onToast(`Simulated ${taps}× tap on ${side}`))
                  .catch(() => {})
              }
            >
              {taps}× tap
            </button>
          ))}
        </div>
      )}
    </article>
  );
}
