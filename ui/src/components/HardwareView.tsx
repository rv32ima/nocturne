import type { Side, SideRuntime, StateSnapshot, TapAction } from "../types";
import { fmtDelta, fmtTemp } from "../thermal";
import { BenchmarkPanel } from "./BenchmarkPanel";
import { DiagnosticFeed } from "./DiagnosticFeed";

interface HardwareViewProps {
  state: StateSnapshot;
  onApi: (path: string, method?: string, body?: unknown) => Promise<unknown>;
  onToast: (msg: string) => void;
}

const LED_SWATCHES: Array<[string, [number, number, number]]> = [
  ["#6eb5ff", [110, 181, 255]],
  ["#f2a65a", [242, 166, 90]],
  ["#b69df8", [182, 157, 248]],
  ["#5cd6a0", [92, 214, 160]],
  ["#e87a64", [232, 122, 100]],
];

function fmtTapAction(a?: TapAction): string {
  if (!a) return "None";
  if (a.action === "temp_delta") return `${a.delta_f > 0 ? "+" : ""}${a.delta_f}°F`;
  if (a.action === "dismiss_or_toggle_power") return "Dismiss / power";
  return a.action;
}

export function HardwareView({ state, onApi, onToast }: HardwareViewProps) {
  const hw = state.hardware;
  const unit = state.config.temperature_unit;

  const renderLoopVal = (rt: SideRuntime) => {
    if (rt.current_temp_c == null) return "—";
    const base = `${rt.current_temp_c.toFixed(2)} °C`;
    const parts: string[] = [];
    if (rt.is_on && rt.return_temp_c != null && rt.supply_temp_c != null) {
      parts.push(`TEC ${rt.supply_temp_c.toFixed(1)}°`);
    }
    if (
      rt.is_on &&
      rt.wire_target_f != null &&
      Math.abs(rt.wire_target_f - rt.target_temp_f) >= 0.3
    ) {
      const df = rt.wire_target_f - rt.target_temp_f;
      parts.push(
        `${rt.heatsink_yielding ? "Sink yield" : "PI"} ${fmtTemp(rt.wire_target_f, unit, 1)} (${fmtDelta(df, unit)})`,
      );
    }
    if (!parts.length) return base;
    return (
      <>
        {base}{" "}
        <span style={{ fontSize: "12px", color: "var(--ink-dim)", fontWeight: 400 }}>
          · {parts.join(" · ")}
        </span>
      </>
    );
  };

  const cw = hw.capwater;
  let cwPct = 50;
  if (cw && cw.empty != null && cw.full != null && cw.empty !== cw.full) {
    cwPct = Math.max(0, Math.min(100, ((cw.empty - cw.raw) / (cw.empty - cw.full)) * 100));
  }
  let cwAge = "";
  if (cw?.updated_at) {
    const mins = Math.max(0, Math.floor((Date.now() - Date.parse(cw.updated_at)) / 60000));
    cwAge = mins < 1 ? " · just now" : mins < 60 ? ` · ${mins}m ago` : ` · ${Math.floor(mins / 60)}h ago`;
  }
  const cwFallback =
    hw.water_tank_present === true
      ? "Tank full · next sample ≤30m"
      : hw.water_tank_present === false
        ? "Tank low · next sample ≤30m"
        : "Waiting for 30m MCU sample…";

  const savePrime = (enabled: boolean, time: string) => {
    onApi("/api/prime/config", "PUT", { enabled, time })
      .then(() => onToast("Daily prime updated"))
      .catch(() => {});
  };

  const maxZone = Math.max(1300, ...hw.cap_zones);
  const minZone = 850;

  const rgb: [number, number, number] = hw.led_rgb || [110, 181, 255];
  const hex = "#" + rgb.map((c) => c.toString(16).padStart(2, "0")).join("");
  const sendLed = (enabled: boolean, cArr: [number, number, number], br: number) => {
    onApi("/api/led", "POST", {
      mode: enabled ? "manual" : "off",
      enabled,
      rgb: cArr,
      brightness: br,
    }).catch(() => {});
  };

  const sides: Side[] = ["left", "right"];
  const anyBrainActive = sides.some((s) => {
    const e = state[s].external_nudge;
    return e && Date.parse(e.expires_at) > Date.now();
  });

  return (
    <section id="view-hardware" class="view active">
      <div class="hw-grid">
        <div class="hw-col">
          <div class="panel panel-compact">
            <div class="panel-title">
              <span>Thermal &amp; Hub Vitals</span>
              <span class="panel-title-meta">Uptime {Math.floor(state.uptime_secs / 60)}m</span>
            </div>
            <div class="metrics-grid">
              <div class="metric-box">
                <div class="metric-label">{state.config.left.name} water loop</div>
                <div class="metric-val">{renderLoopVal(state.left)}</div>
              </div>
              <div class="metric-box">
                <div class="metric-label">{state.config.right.name} water loop</div>
                <div class="metric-val">{renderLoopVal(state.right)}</div>
              </div>
              <div class="metric-box">
                <div class="metric-label">Heatsink</div>
                <div class="metric-val">
                  {hw.heatsink_c != null ? `${hw.heatsink_c.toFixed(1)} °C` : "—"}
                </div>
              </div>
              <div class="metric-box">
                <div class="metric-label">Hub dew point</div>
                <div class="metric-val">
                  {hw.condensation ? `${hw.condensation.dew_point_c.toFixed(1)} °C` : "—"}
                </div>
              </div>
              <div class="metric-box">
                <div class="metric-label">Top / bottom fan</div>
                <div class="metric-val">
                  {hw.top_fan_rpm ?? "—"} / {hw.bottom_fan_rpm ?? "—"} rpm
                </div>
              </div>
              <div class="metric-box">
                <div class="metric-label">Solenoid current</div>
                <div class="metric-val">
                  {hw.solenoid_amps != null ? `${(hw.solenoid_amps * 1000).toFixed(2)} mA` : "—"}
                </div>
              </div>
            </div>
          </div>

          <div class="panel panel-compact">
            <div class="panel-title">
              <span>Water &amp; Priming</span>
              <span class="panel-title-meta">
                {hw.priming ? "Priming…" : hw.water_tank_present === false ? "Low / removed" : "Ready"}
              </span>
            </div>
            <div class="metric-box">
              <div class="metric-label">Capacitive water sensor{cwAge}</div>
              <div class="metric-val">{cw ? cw.raw.toFixed(4) : cwFallback}</div>
              {cw && (
                <>
                  <div class="capwater-bar">
                    <div class="capwater-marker" style={{ left: `${cwPct.toFixed(1)}%` }} />
                  </div>
                  <div style="display:flex;justify-content:space-between;font-size:11.5px;color:var(--ink-dim);">
                    <span>Empty {cw.empty != null ? cw.empty.toFixed(2) : "—"}</span>
                    <span>Full {cw.full != null ? cw.full.toFixed(2) : "—"}</span>
                  </div>
                </>
              )}
            </div>
            <div class="field-row">
              <label>Daily prime</label>
              <div style="display:flex;gap:10px;align-items:center;">
                <input
                  type="checkbox"
                  checked={state.config.prime.enabled}
                  onChange={(e) => savePrime(e.currentTarget.checked, state.config.prime.time)}
                />
                <input
                  type="time"
                  value={state.config.prime.time}
                  onChange={(e) => savePrime(state.config.prime.enabled, e.currentTarget.value)}
                />
              </div>
            </div>
            <button
              class="btn btn-primary"
              disabled={hw.priming}
              onClick={() =>
                onApi("/api/prime", "POST")
                  .then(() => onToast("Priming started"))
                  .catch(() => {})
              }
            >
              {hw.priming ? "Priming in progress…" : "Prime pod now"}
            </button>
          </div>

          <div class="panel panel-compact">
            <div class="panel-title">
              <span>Hub Light</span>
              <span class="panel-title-meta">{hw.led_enabled ? "On" : "Off"}</span>
            </div>
            <div class="swatch-row">
              {LED_SWATCHES.map(([color, arr]) => (
                <button
                  key={color}
                  class="swatch"
                  style={{ background: color }}
                  onClick={() => sendLed(true, arr, hw.led_brightness)}
                />
              ))}
              <input
                type="color"
                value={hex}
                style={{
                  width: "30px",
                  height: "30px",
                  border: "none",
                  background: "none",
                  cursor: "pointer",
                }}
                onChange={(e) => {
                  const v = e.currentTarget.value;
                  const arr: [number, number, number] = [
                    parseInt(v.slice(1, 3), 16),
                    parseInt(v.slice(3, 5), 16),
                    parseInt(v.slice(5, 7), 16),
                  ];
                  sendLed(true, arr, hw.led_brightness);
                }}
              />
            </div>
            <div class="field-row">
              <label>Brightness · {Math.round((hw.led_brightness / 255) * 100)}%</label>
              <input
                type="range"
                min="1"
                max="255"
                value={hw.led_brightness}
                onChange={(e) => sendLed(true, rgb, Number(e.currentTarget.value))}
              />
            </div>
            <button
              class="btn btn-quiet"
              style={{ alignSelf: "flex-start" }}
              onClick={() => sendLed(!hw.led_enabled, rgb, hw.led_brightness)}
            >
              {hw.led_enabled ? "Turn off" : "Turn on"}
            </button>
          </div>

          <div class="panel panel-compact">
            <div class="panel-title">
              <span>Companion Brain</span>
              <span class="panel-title-meta">{anyBrainActive ? "Active nudge" : "Standing by"}</span>
            </div>
            <div class="metrics-grid">
              {sides.map((s) => {
                const e = state[s].external_nudge;
                const rem = e?.expires_at
                  ? Math.ceil((Date.parse(e.expires_at) - Date.now()) / 60000)
                  : 0;
                if (!e || rem <= 0) {
                  return (
                    <div class="metric-box" key={s}>
                      <div class="metric-label">{state.config[s].name}</div>
                      <div style={{ fontSize: "13px", marginTop: "6px", color: "var(--ink-dim)" }}>
                        Local adaptive · no active brain nudge
                      </div>
                    </div>
                  );
                }
                const off = Number(e.offset_f || 0);
                const offStr =
                  Math.abs(off) < 0.05
                    ? "+0°F"
                    : `${off > 0 ? "+" : "−"}${Math.abs(off).toFixed(1).replace(/\.0$/, "")}°F`;
                return (
                  <div class="metric-box" key={s}>
                    <div
                      class="metric-label"
                      style={{ display: "flex", justifyContent: "space-between", alignItems: "center" }}
                    >
                      <span>{state.config[s].name}</span>
                      <button
                        class="brain-clear"
                        onClick={() =>
                          onApi(`/api/side/${s}/adaptive/nudge`, "DELETE")
                            .then(() => onToast(`Cleared brain nudge for ${state.config[s].name}`))
                            .catch(() => {})
                        }
                      >
                        Clear
                      </button>
                    </div>
                    <div class="metric-val" style={{ color: "#c7b4ff" }}>
                      {offStr}
                      {e.stage ? ` · ${e.stage}` : ""}
                    </div>
                    <div style={{ fontSize: "12px", marginTop: "4px", color: "var(--ink-soft)" }}>
                      {e.reason || "external nudge"}
                      {e.confidence != null ? ` · ${Math.round(e.confidence * 100)}%` : ""} · {rem}m
                      TTL
                    </div>
                  </div>
                );
              })}
            </div>
          </div>
        </div>

        <div class="hw-col">
          <BenchmarkPanel state={state} onApi={onApi} onToast={onToast} />

          <div class="panel panel-compact">
            <div class="panel-title">
              <span>6-Zone Presence</span>
              <span class="panel-title-meta">{hw.cap_calibrating ? "Calibrating…" : "Live"}</span>
            </div>
            <div class="cap-bars">
              {hw.cap_zones.map((z, i) => {
                const pct = Math.max(6, Math.min(100, ((z - minZone) / (maxZone - minZone)) * 100));
                const hot = i < 3 ? state.left.present : state.right.present;
                const lbl = i < 3 ? `L${i + 1}` : `R${i - 2}`;
                return (
                  <div class="cap-col" key={lbl}>
                    <div
                      class={`cap-fill ${hot ? "hot" : ""}`}
                      style={{ height: `${pct.toFixed(0)}%` }}
                      title={String(z)}
                    />
                    <div class="cap-lbl">{lbl}</div>
                  </div>
                );
              })}
            </div>
            <button
              class="btn btn-quiet"
              disabled={hw.cap_calibrating}
              onClick={() =>
                onApi("/api/calibrate-presence", "POST")
                  .then(() => onToast("Calibrating empty bed for 10s"))
                  .catch(() => {})
              }
            >
              {hw.cap_calibrating ? "Keep bed empty for 10s…" : "Calibrate empty bed (10s)"}
            </button>
          </div>

          <div class="panel panel-compact">
            <div class="panel-title">
              <span>Cover Tap Gestures</span>
              <span class="panel-title-meta">Native haptics</span>
            </div>
            <div class="metrics-grid">
              {sides.map((s) => (
                <div class="metric-box" key={s}>
                  <div class="metric-label">{state.config[s].name}</div>
                  <div style={{ fontSize: "13px", marginTop: "6px", lineHeight: 1.75, color: "var(--ink)" }}>
                    Double · {fmtTapAction(state.config[s].taps.double_tap)}
                    <br />
                    Triple · {fmtTapAction(state.config[s].taps.triple_tap)}
                    <br />
                    Quad · {fmtTapAction(state.config[s].taps.quad_tap)}
                  </div>
                </div>
              ))}
            </div>
          </div>
        </div>

        <DiagnosticFeed logs={state.logs || []} logTotal={state.log_total} />
      </div>
    </section>
  );
}
