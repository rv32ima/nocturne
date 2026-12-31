import { useCallback, useEffect, useState } from "preact/hooks";
import type { AudioStatus, BtDevice, Side, SideRuntime, StateSnapshot, TapAction } from "../types";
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

function BluetoothAudioPanel({
  state,
  onApi,
  onToast,
}: {
  state: StateSnapshot;
  onApi: (path: string, method?: string, body?: unknown) => Promise<unknown>;
  onToast: (msg: string) => void;
}) {
  const [status, setStatus] = useState<AudioStatus | null>(null);
  const [devices, setDevices] = useState<BtDevice[]>([]);
  const [tracks, setTracks] = useState<string[]>([]);
  const [scanning, setScanning] = useState(false);
  const [pairingMac, setPairingMac] = useState<string | null>(null);
  const [testing, setTesting] = useState(false);
  const [uploading, setUploading] = useState(false);
  const [deviceFilter, setDeviceFilter] = useState("");

  const audioCfg = state.config.audio;
  const chime = status?.chime ?? audioCfg?.chime ?? "sunrise";
  const volume = status?.volume_pct ?? audioCfg?.volume_pct ?? 60;
  const configuredMac = status?.configured_mac ?? audioCfg?.bt_speaker_mac ?? null;
  const configuredName = status?.configured_name ?? audioCfg?.bt_speaker_name ?? null;

  const refresh = useCallback(() => {
    fetch("/api/audio/status")
      .then((r) => r.json())
      .then((d: AudioStatus) => {
        setStatus(d);
        if (Array.isArray(d.devices)) {
          setDevices(d.devices);
        }
        if (Array.isArray(d.tracks)) {
          setTracks(d.tracks);
        }
      })
      .catch(() => {});
  }, []);

  useEffect(() => {
    refresh();
  }, [refresh]);

  const activeDev = configuredMac
    ? devices.find((d) => d.mac.toUpperCase() === configuredMac.toUpperCase())
    : null;
  const metaText = activeDev?.has_audio_sink
    ? "A2DP ready"
    : activeDev?.connected
      ? "Connected"
      : configuredMac
        ? "Paired (standby)"
        : "Not configured";

  const handleScan = () => {
    setScanning(true);
    setDeviceFilter("");
    onApi("/api/audio/scan", "POST")
      .then((res) => {
        const list = (res as { devices?: BtDevice[] })?.devices;
        if (Array.isArray(list)) {
          setDevices(list);
          onToast(`Found ${list.length} Bluetooth device${list.length === 1 ? "" : "s"}`);
        }
      })
      .catch((e) => onToast(`Scan failed: ${String(e)}`))
      .finally(() => setScanning(false));
  };

  const handleDismissNearby = () => {
    setDeviceFilter("");
    setDevices((prev) =>
      prev.filter(
        (d) =>
          d.paired ||
          d.connected ||
          (configuredMac != null && d.mac.toUpperCase() === configuredMac.toUpperCase()),
      ),
    );
  };

  const handlePair = (dev: BtDevice) => {
    setPairingMac(dev.mac);
    onApi("/api/audio/pair", "POST", { mac: dev.mac })
      .then(() => {
        onToast(`Paired ${dev.name}`);
        refresh();
      })
      .catch((e) => onToast(`Pair failed: ${String(e)}`))
      .finally(() => setPairingMac(null));
  };

  const updateAudio = (patch: { volume_pct?: number; chime?: string }) => {
    onApi("/api/audio/config", "PUT", patch)
      .then(() => refresh())
      .catch((e) => onToast(`Audio update failed: ${String(e)}`));
  };

  const handleTest = (overrideSound?: string) => {
    const sound = overrideSound ?? chime;
    setTesting(true);
    onApi("/api/audio/test", "POST", { chime: sound, volume_pct: volume })
      .then(() => {
        onToast(sound.startsWith("file:") ? `Previewing ${sound.slice(5)}` : "Playing test chime");
        setTimeout(() => {
          setTesting(false);
          refresh();
        }, sound.startsWith("file:") ? 8200 : 4200);
      })
      .catch((e) => {
        setTesting(false);
        onToast(`Chime failed: ${String(e)}`);
      });
  };

  const handleStop = () => {
    onApi("/api/audio/stop", "POST")
      .then(() => {
        setTesting(false);
        refresh();
      })
      .catch(() => {});
  };

  const handleUpload = (file: File | undefined) => {
    if (!file) return;
    setUploading(true);
    fetch(`/api/audio/tracks/${encodeURIComponent(file.name)}`, {
      method: "PUT",
      body: file,
    })
      .then(async (r) => {
        const data = (await r.json()) as { track?: string; tracks?: string[]; error?: string };
        if (!r.ok) throw new Error(data.error || `HTTP ${r.status}`);
        if (Array.isArray(data.tracks)) setTracks(data.tracks);
        onToast(`Uploaded ${data.track ?? file.name}`);
      })
      .catch((e) => onToast(`Upload failed: ${String(e)}`))
      .finally(() => setUploading(false));
  };

  const handleDeleteTrack = (name: string) => {
    onApi(`/api/audio/tracks/${encodeURIComponent(name)}`, "DELETE")
      .then((res) => {
        const list = (res as { tracks?: string[] })?.tracks;
        if (Array.isArray(list)) setTracks(list);
        onToast(`Removed ${name}`);
      })
      .catch((e) => onToast(`Delete failed: ${String(e)}`));
  };

  const pairedDevices = devices.filter(
    (d) =>
      d.paired ||
      d.connected ||
      (configuredMac != null && d.mac.toUpperCase() === configuredMac.toUpperCase()),
  );
  const nearbyDevices = devices.filter((d) => !pairedDevices.includes(d));
  const filterQ = deviceFilter.trim().toLowerCase();
  const filteredNearby = filterQ
    ? nearbyDevices.filter(
        (d) => d.name.toLowerCase().includes(filterQ) || d.mac.toLowerCase().includes(filterQ),
      )
    : nearbyDevices;

  return (
    <div class="panel panel-compact panel-wide">
      <div class="panel-title">
        <span>Bluetooth Audio</span>
        <span class="panel-title-meta">{metaText}</span>
      </div>
      <div class="bt-grid">
        <div class="bt-col">
          <div class="field-row">
            <label>Speaker</label>
            <span style={{ fontSize: "13px", color: configuredMac ? "var(--ink)" : "var(--ink-dim)" }}>
              {configuredName || configuredMac || "None selected"}
            </span>
          </div>
          <div class="field-row">
            <label>Default sound</label>
            <select
              value={chime}
              onChange={(e) => updateAudio({ chime: e.currentTarget.value })}
            >
              <option value="sunrise">Sunrise</option>
              <option value="marimba">Marimba</option>
              <option value="gentle">Gentle</option>
              {tracks.map((t) => (
                <option key={t} value={`file:${t}`}>
                  {t}
                </option>
              ))}
            </select>
          </div>
          <div class="field-row">
            <label>Volume · {volume}%</label>
            <input
              type="range"
              min="10"
              max="100"
              step="5"
              value={volume}
              onChange={(e) => updateAudio({ volume_pct: Number(e.currentTarget.value) })}
            />
          </div>
          <div class="action-group">
            <button
              class="btn btn-primary btn-sm"
              disabled={!configuredMac || testing}
              onClick={() => handleTest()}
            >
              {testing ? "Playing…" : "Test Sound"}
            </button>
            {(testing || status?.playing) && (
              <button class="btn btn-quiet btn-sm" onClick={handleStop}>
                Stop
              </button>
            )}
            <button class="btn btn-quiet btn-sm" disabled={scanning} onClick={handleScan}>
              {scanning ? "Scanning (8s)…" : "Scan Speakers"}
            </button>
            <label class="btn btn-quiet btn-sm" style={{ cursor: uploading ? "wait" : "pointer" }}>
              {uploading ? "Uploading…" : "Upload Audio"}
              <input
                type="file"
                accept=".flac,.mp3,.wav,.ogg,.opus,.m4a,.aac"
                style={{ display: "none" }}
                disabled={uploading}
                onChange={(e) => {
                  const f = e.currentTarget.files?.[0];
                  e.currentTarget.value = "";
                  handleUpload(f);
                }}
              />
            </label>
          </div>
          {pairedDevices.length > 0 && (
            <div class="bt-section">
              <div class="bt-subhead">
                <span>Speakers</span>
              </div>
              <div class="bt-device-list">
                {pairedDevices.map((dev) => {
                  const isSelected =
                    configuredMac != null &&
                    dev.mac.toUpperCase() === configuredMac.toUpperCase();
                  return (
                    <div class="bt-device-row" key={dev.mac}>
                      <div class="bt-device-info">
                        <span class="bt-device-name" title={dev.name}>
                          {dev.name}
                        </span>
                        <span class="bt-device-meta">
                          {dev.has_audio_sink
                            ? "A2DP connected"
                            : dev.connected
                              ? "Connected"
                              : dev.paired
                                ? "Paired"
                                : dev.mac}
                        </span>
                      </div>
                      <button
                        class={`btn btn-sm ${isSelected ? "btn-primary" : "btn-quiet"}`}
                        disabled={pairingMac != null}
                        onClick={() => handlePair(dev)}
                      >
                        {pairingMac === dev.mac
                          ? "Connecting…"
                          : isSelected && dev.has_audio_sink
                            ? "Active"
                            : dev.paired
                              ? "Use"
                              : "Pair"}
                      </button>
                    </div>
                  );
                })}
              </div>
            </div>
          )}
          {nearbyDevices.length > 0 && (
            <div class="bt-section">
              <div class="bt-subhead">
                <span>Nearby ({nearbyDevices.length})</span>
                <button class="bt-link-btn" onClick={handleDismissNearby}>
                  Clear
                </button>
              </div>
              {nearbyDevices.length > 5 && (
                <input
                  type="search"
                  class="bt-filter-input"
                  placeholder="Filter nearby devices…"
                  value={deviceFilter}
                  onInput={(e) => setDeviceFilter(e.currentTarget.value)}
                />
              )}
              <div class="bt-device-list bt-nearby-list">
                {filteredNearby.length > 0 ? (
                  filteredNearby.map((dev) => (
                    <div class="bt-device-row bt-nearby-row" key={dev.mac}>
                      <div class="bt-device-info">
                        <span class="bt-device-name" title={`${dev.name} (${dev.mac})`}>
                          {dev.name}
                        </span>
                        <span class="bt-device-meta">{dev.mac}</span>
                      </div>
                      <button
                        class="btn btn-quiet btn-sm"
                        disabled={pairingMac != null}
                        onClick={() => handlePair(dev)}
                      >
                        {pairingMac === dev.mac ? "Connecting…" : "Pair"}
                      </button>
                    </div>
                  ))
                ) : (
                  <div class="bt-empty">No devices matching “{deviceFilter}”</div>
                )}
              </div>
            </div>
          )}
        </div>

        <div class="bt-col bt-tracks-col">
          <div class="bt-subhead">
            <span>Custom Tracks{tracks.length > 0 ? ` (${tracks.length})` : ""}</span>
            <span class="bt-subhead-hint">Selectable per day in Schedules</span>
          </div>
          {tracks.length > 0 ? (
            <div class="bt-device-list bt-track-list">
              {tracks.map((t) => (
                <div class="bt-device-row bt-track-row" key={t}>
                  <span class="bt-device-name" title={t}>
                    {t}
                  </span>
                  <div class="bt-row-actions">
                    <button
                      class="btn btn-quiet btn-sm"
                      disabled={!configuredMac || testing}
                      onClick={() => handleTest(`file:${t}`)}
                    >
                      Play
                    </button>
                    <button
                      class="btn btn-quiet btn-sm bt-remove-btn"
                      onClick={() => handleDeleteTrack(t)}
                    >
                      Remove
                    </button>
                  </div>
                </div>
              ))}
            </div>
          ) : (
            <div class="bt-empty">
              No custom tracks uploaded · FLAC, MP3, WAV, OGG, Opus, M4A, AAC
            </div>
          )}
        </div>
      </div>
    </div>
  );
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

        <BluetoothAudioPanel state={state} onApi={onApi} onToast={onToast} />

        <DiagnosticFeed logs={state.logs || []} logTotal={state.log_total} />
      </div>
    </section>
  );
}
