import { useCallback, useEffect, useRef, useState } from "preact/hooks";
import type { Side, StateSnapshot, ViewId } from "./types";
import { apiRequest } from "./api";
import { Header } from "./components/Header";
import { ZoneCard } from "./components/ZoneCard";
import { ScheduleView } from "./components/ScheduleView";
import { NightsView } from "./components/NightsView";
import { HardwareView } from "./components/HardwareView";

export function App() {
  const [state, setState] = useState<StateSnapshot | null>(null);
  const [activeView, setActiveView] = useState<ViewId>("bedside");
  const [mobileSide, setMobileSide] = useState<Side>("left");
  const [toastMsg, setToastMsg] = useState<string>("");
  const [toastVisible, setToastVisible] = useState<boolean>(false);
  const toastTimerRef = useRef<number | null>(null);

  const showToast = useCallback((msg: string) => {
    setToastMsg(msg);
    setToastVisible(true);
    if (toastTimerRef.current != null) window.clearTimeout(toastTimerRef.current);
    toastTimerRef.current = window.setTimeout(() => setToastVisible(false), 2000);
  }, []);

  const callApi = useCallback(
    (path: string, method = "POST", body?: unknown) =>
      apiRequest(path, method, body, (snap) => setState(snap)),
    [],
  );

  useEffect(() => {
    let closed = false;
    let ws: WebSocket | null = null;
    let reconnectTimer: number | null = null;

    const connectWs = () => {
      if (closed) return;
      const proto = location.protocol === "https:" ? "wss:" : "ws:";
      ws = new WebSocket(`${proto}//${location.host}/ws`);
      ws.onmessage = (ev) => {
        try {
          const snap = JSON.parse(ev.data) as StateSnapshot;
          setState(snap);
        } catch {
          // ignore malformed frames
        }
      };
      ws.onclose = () => {
        if (!closed) {
          reconnectTimer = window.setTimeout(connectWs, 2000);
        }
      };
      ws.onerror = () => ws?.close();
    };

    fetch("/api/state")
      .then((r) => r.json())
      .then((d: StateSnapshot) => {
        if (!closed) setState(d);
        connectWs();
      })
      .catch(() => connectWs());

    return () => {
      closed = true;
      if (reconnectTimer != null) window.clearTimeout(reconnectTimer);
      if (toastTimerRef.current != null) window.clearTimeout(toastTimerRef.current);
      ws?.close();
    };
  }, []);

  if (!state) {
    return (
      <div class="shell">
        <div class="panel" style={{ textAlign: "center", color: "var(--ink-dim)" }}>
          Connecting to Nocturne…
        </div>
      </div>
    );
  }

  const toggleUnit = () => {
    const next = state.config.temperature_unit === "fahrenheit" ? "celsius" : "fahrenheit";
    callApi("/api/unit", "POST", { unit: next }).catch(() => {});
  };

  return (
    <div class="shell">
      <Header
        state={state}
        activeView={activeView}
        onSelectView={setActiveView}
        onToggleUnit={toggleUnit}
      />

      {activeView === "bedside" && (
        <section id="view-bedside" class="view active">
          <div class="mobile-side-tabs">
            <button
              class={`side-tab ${mobileSide === "left" ? "active" : ""}`}
              onClick={() => setMobileSide("left")}
            >
              {state.config.left.name}
            </button>
            <button
              class={`side-tab ${mobileSide === "right" ? "active" : ""}`}
              onClick={() => setMobileSide("right")}
            >
              {state.config.right.name}
            </button>
          </div>
          <div class="dual-grid">
            <ZoneCard
              side="left"
              state={state}
              mobileHidden={mobileSide !== "left"}
              onApi={callApi}
              onToast={showToast}
            />
            <ZoneCard
              side="right"
              state={state}
              mobileHidden={mobileSide !== "right"}
              onApi={callApi}
              onToast={showToast}
            />
          </div>
        </section>
      )}

      {activeView === "schedules" && (
        <ScheduleView state={state} onApi={callApi} onToast={showToast} />
      )}

      {activeView === "nights" && <NightsView state={state} />}

      {activeView === "hardware" && (
        <HardwareView state={state} onApi={callApi} onToast={showToast} />
      )}

      <div class={`toast ${toastVisible ? "show" : ""}`} role="status" aria-live="polite">
        {toastMsg}
      </div>
    </div>
  );
}
