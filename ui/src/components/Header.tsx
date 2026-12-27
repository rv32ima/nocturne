import type { StateSnapshot, ViewId } from "../types";
import { fmtTemp, unitLabel } from "../thermal";

interface HeaderProps {
  state: StateSnapshot;
  activeView: ViewId;
  onSelectView: (view: ViewId) => void;
  onToggleUnit: () => void;
}

export function Header({
  state,
  activeView,
  onSelectView,
  onToggleUnit,
}: HeaderProps) {
  const hw = state.hardware;
  const unit = state.config.temperature_unit;

  let waterText = "Water —";
  let waterClass = "status-pill";
  if (hw.priming) {
    waterText = "Priming…";
    waterClass = "status-pill warn";
  } else if (hw.water_tank_present === false) {
    waterText = "Water low";
    waterClass = "status-pill err";
  } else if (hw.water_tank_present === true) {
    waterText = "Water ok";
    waterClass = "status-pill ok";
  }

  return (
    <header class="topbar">
      <div class="brand">
        <img class="brand-icon" src="/icon.png" alt="" width="28" height="28" />
        <span class="brand-name">Nocturne</span>
        {state.mock_mode && (
          <span id="mock-pill" class="badge badge-warn">
            Simulated
          </span>
        )}
      </div>

      <nav class="primary-nav" aria-label="Primary navigation">
        <button
          class={`nav-btn ${activeView === "bedside" ? "active" : ""}`}
          onClick={() => onSelectView("bedside")}
        >
          <svg viewBox="0 0 24 24" width="17" height="17" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round">
            <circle cx="12" cy="12" r="8" />
            <path d="M12 8v4l2.5 2.5" />
          </svg>
          <span>Bedside</span>
        </button>
        <button
          class={`nav-btn ${activeView === "schedules" ? "active" : ""}`}
          onClick={() => onSelectView("schedules")}
        >
          <svg viewBox="0 0 24 24" width="17" height="17" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round">
            <path d="M3 17c4 0 5-10 9-10s5 10 9 10" />
            <circle cx="12" cy="7" r="2" />
          </svg>
          <span>Schedules</span>
        </button>
        <button
          class={`nav-btn ${activeView === "nights" ? "active" : ""}`}
          onClick={() => onSelectView("nights")}
        >
          <svg viewBox="0 0 24 24" width="17" height="17" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round">
            <path d="M20 14.5A8.5 8.5 0 1 1 9.5 4a6.5 6.5 0 0 0 10.5 10.5Z" />
          </svg>
          <span>Nights</span>
        </button>
        <button
          class={`nav-btn ${activeView === "hardware" ? "active" : ""}`}
          onClick={() => onSelectView("hardware")}
        >
          <svg viewBox="0 0 24 24" width="17" height="17" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round">
            <rect x="4" y="4" width="16" height="16" rx="4" />
            <path d="M8 14l2.5-3 2.5 2 3-4" />
          </svg>
          <span>Pod</span>
        </button>
      </nav>

      <div class="status-strip">
        <span id="pill-links" class="status-pill" title="Hardware links">
          <span class={`dot ${hw.frozen_link ? "up" : ""}`} />
          <span class={`dot ${hw.sensor_link ? "up" : ""}`} />
          <span class={`dot ${hw.mqtt_connected ? "up" : ""}`} />
        </span>
        <span class={waterClass}>{waterText}</span>
        <span class="status-pill">
          {hw.ambient ? `Room ${fmtTemp(hw.ambient.temp_f, unit, 0)}` : "Room —"}
        </span>
        <button
          class="status-pill status-btn"
          title="Switch temperature unit"
          onClick={onToggleUnit}
        >
          {unitLabel(unit)}
        </button>
      </div>
    </header>
  );
}
