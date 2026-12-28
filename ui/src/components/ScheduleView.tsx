import { useCallback, useEffect, useRef, useState } from "preact/hooks";
import {
  DAYS,
  DAY_SHORT,
  type AdaptiveConfig,
  type AlarmPattern,
  type DayKey,
  type DaySchedule,
  type ScheduleMode,
  type Side,
  type StateSnapshot,
} from "../types";
import { currentWeekdayKey, fmtTemp } from "../thermal";
import { ScheduleCurve } from "./ScheduleCurve";

interface ScheduleViewProps {
  state: StateSnapshot;
  onApi: (path: string, method?: string, body?: unknown) => Promise<unknown>;
  onToast: (msg: string) => void;
}

interface UndoEntry {
  days?: Partial<Record<DayKey, DaySchedule>>;
  adaptive?: { schedule_mode: ScheduleMode; adaptive: AdaptiveConfig };
  label: string;
}

const DEFAULT_ADAPTIVE: AdaptiveConfig = {
  prep_time: "22:00",
  prep_timeout_minutes: 120,
  entry_temp_f: 70,
  deep_temp_f: 67,
  late_temp_f: 73,
  empty_off_minutes: 20,
  min_sleep_minutes: 180,
  ambient_comp: true,
  restlessness_guard: true,
};

const ADAPTIVE_PRESETS = [
  { key: "cool", name: "Cool", entry: 70, deep: 67, rem: 75 },
  { key: "balanced", name: "Balanced", entry: 76, deep: 73, rem: 81 },
  { key: "warm", name: "Warm", entry: 84, deep: 80, rem: 88 },
] as const;

const WEEKDAYS: DayKey[] = ["monday", "tuesday", "wednesday", "thursday", "friday"];
const WEEKENDS: DayKey[] = ["saturday", "sunday"];

export function ScheduleView({ state, onApi, onToast }: ScheduleViewProps) {
  const unit = state.config.temperature_unit;
  const [side, setSide] = useState<Side>("left");
  const [day, setDay] = useState<DayKey>(() => currentWeekdayKey());
  const [mobileTab, setMobileTab] = useState<"thermal" | "alarm">("thermal");

  const [schedDraft, setSchedDraft] = useState<DaySchedule>(() =>
    structuredClone(state.config.left.schedules[currentWeekdayKey()]),
  );
  const [adaptiveDraft, setAdaptiveDraft] = useState<AdaptiveConfig>(() =>
    structuredClone(state.config.left.adaptive || DEFAULT_ADAPTIVE),
  );
  const [modeDraft, setModeDraft] = useState<ScheduleMode>(
    () => state.config.left.schedule_mode || "fixed",
  );

  const [dragHint, setDragHint] = useState<string | null>(null);
  const [saveStatus, setSaveStatus] = useState<{ text: string; saved: boolean }>({
    text: "Changes auto-save",
    saved: false,
  });
  const [undoStacks, setUndoStacks] = useState<Record<Side, UndoEntry[]>>({
    left: [],
    right: [],
  });

  const saveSchedTimer = useRef<number | null>(null);
  const saveAdaptiveTimer = useRef<number | null>(null);
  const burstTimer = useRef<number | null>(null);
  const burstOpen = useRef(false);

  const resetBurst = () => {
    if (burstTimer.current != null) window.clearTimeout(burstTimer.current);
    burstOpen.current = false;
  };

  const openBurst = (pushFn: () => void) => {
    if (!burstOpen.current) {
      pushFn();
      burstOpen.current = true;
    }
    if (burstTimer.current != null) window.clearTimeout(burstTimer.current);
    burstTimer.current = window.setTimeout(() => {
      burstOpen.current = false;
    }, 1200);
  };

  const pushUndo = useCallback((targetSide: Side, entry: UndoEntry) => {
    setUndoStacks((prev) => {
      const next = [...prev[targetSide], entry];
      if (next.length > 25) next.shift();
      return { ...prev, [targetSide]: next };
    });
  }, []);

  const [audioTracks, setAudioTracks] = useState<string[]>([]);
  useEffect(() => {
    fetch("/api/audio/status")
      .then((r) => r.json())
      .then((d: { tracks?: string[] }) => {
        if (Array.isArray(d.tracks)) setAudioTracks(d.tracks);
      })
      .catch(() => {});
  }, []);

  const persistSchedule = useCallback(
    (targetSide: Side, targetDay: DayKey, payload: DaySchedule, immediate = false) => {
      const cloned = structuredClone(payload);
      setSaveStatus({ text: "Saving…", saved: false });
      if (saveSchedTimer.current != null) window.clearTimeout(saveSchedTimer.current);
      const run = () => {
        onApi(`/api/side/${targetSide}/schedule/${targetDay}`, "PUT", cloned)
          .then(() => setSaveStatus({ text: `Saved ${DAY_SHORT[targetDay]}`, saved: true }))
          .catch(() => setSaveStatus({ text: "Save failed", saved: false }));
      };
      if (immediate) run();
      else saveSchedTimer.current = window.setTimeout(run, 380);
    },
    [onApi],
  );

  const persistAdaptive = useCallback(
    (
      targetSide: Side,
      nextMode: ScheduleMode,
      nextAdaptive: AdaptiveConfig,
      immediate = false,
    ) => {
      const payload = {
        schedule_mode: nextMode,
        adaptive: structuredClone(nextAdaptive),
      };
      setSaveStatus({ text: "Saving…", saved: false });
      if (saveAdaptiveTimer.current != null) window.clearTimeout(saveAdaptiveTimer.current);
      const run = () => {
        onApi(`/api/side/${targetSide}/adaptive`, "PUT", payload)
          .then(() =>
            setSaveStatus({
              text: nextMode === "adaptive" ? "Saved Adaptive" : "Saved Fixed",
              saved: true,
            }),
          )
          .catch(() => setSaveStatus({ text: "Save failed", saved: false }));
      };
      if (immediate) run();
      else saveAdaptiveTimer.current = window.setTimeout(run, 380);
    },
    [onApi],
  );

  useEffect(() => {
    return () => {
      if (saveSchedTimer.current != null) window.clearTimeout(saveSchedTimer.current);
      if (saveAdaptiveTimer.current != null) window.clearTimeout(saveAdaptiveTimer.current);
      if (burstTimer.current != null) window.clearTimeout(burstTimer.current);
    };
  }, []);

  const selectSide = (nextSide: Side) => {
    resetBurst();
    setSide(nextSide);
    setSchedDraft(structuredClone(state.config[nextSide].schedules[day]));
    setAdaptiveDraft(structuredClone(state.config[nextSide].adaptive || DEFAULT_ADAPTIVE));
    setModeDraft(state.config[nextSide].schedule_mode || "fixed");
  };

  const selectDay = (nextDay: DayKey) => {
    resetBurst();
    setDay(nextDay);
    setSchedDraft(structuredClone(state.config[side].schedules[nextDay]));
  };

  const handleUndo = useCallback(async () => {
    const stack = undoStacks[side];
    if (!stack.length) return;
    const entry = stack[stack.length - 1];
    setUndoStacks((prev) => ({
      ...prev,
      [side]: prev[side].slice(0, -1),
    }));
    resetBurst();
    if (saveSchedTimer.current != null) window.clearTimeout(saveSchedTimer.current);
    if (saveAdaptiveTimer.current != null) window.clearTimeout(saveAdaptiveTimer.current);

    const reqs: Array<Promise<unknown>> = [];
    if (entry.adaptive) {
      setModeDraft(entry.adaptive.schedule_mode);
      setAdaptiveDraft(structuredClone(entry.adaptive.adaptive));
      reqs.push(onApi(`/api/side/${side}/adaptive`, "PUT", entry.adaptive));
    }
    if (entry.days) {
      const entries = Object.entries(entry.days) as Array<[DayKey, DaySchedule]>;
      let restoreDay = day;
      if (!entry.days[day] && entries.length === 1) {
        restoreDay = entries[0][0];
        setDay(restoreDay);
      }
      for (const [d, s] of entries) {
        reqs.push(onApi(`/api/side/${side}/schedule/${d}`, "PUT", s));
      }
      const nextDraft = entry.days[restoreDay] ?? state.config[side].schedules[restoreDay];
      setSchedDraft(structuredClone(nextDraft));
    }

    setSaveStatus({ text: "Restoring…", saved: false });
    try {
      await Promise.all(reqs);
      setSaveStatus({ text: `Undid ${entry.label}`, saved: true });
      onToast(`Undid ${entry.label}`);
    } catch {
      setSaveStatus({ text: "Undo failed", saved: false });
      onToast("Undo save failed");
    }
  }, [day, onApi, onToast, side, state.config, undoStacks]);

  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && !e.shiftKey && e.key.toLowerCase() === "z") {
        const tag = document.activeElement?.tagName;
        if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return;
        e.preventDefault();
        void handleUndo();
      }
    };
    document.addEventListener("keydown", onKeyDown);
    return () => document.removeEventListener("keydown", onKeyDown);
  }, [handleUndo]);

  const defaultCurveHint = () => {
    if (modeDraft === "adaptive") {
      const rt = state[side];
      if (rt.bed_entry_at) {
        const d = new Date(rt.bed_entry_at);
        const hhmm = `${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}`;
        return rt.adaptive_reason
          ? `In bed ${hhmm} · ${rt.adaptive_reason}`
          : `In bed ${hhmm} · auto-detecting deep & REM cycles live`;
      }
      return "Smooth circadian curve + ±1.5° live stage nudges · drag handles to tune";
    }
    return "Drag any point to adjust time or temperature";
  };

  const updateSched = (
    mutator: (draft: DaySchedule) => void,
    label: string,
    immediate = false,
  ) => {
    const before = structuredClone(schedDraft);
    const next = structuredClone(schedDraft);
    mutator(next);
    if (immediate) {
      resetBurst();
      pushUndo(side, { days: { [day]: before }, label });
    } else {
      openBurst(() => pushUndo(side, { days: { [day]: before }, label }));
    }
    setSchedDraft(next);
    persistSchedule(side, day, next, immediate);
  };

  const updateAdaptive = (
    mutator: (draft: AdaptiveConfig) => void,
    label: string,
    immediate = false,
  ) => {
    const before = structuredClone(adaptiveDraft);
    const next = structuredClone(adaptiveDraft);
    mutator(next);
    if (immediate) {
      resetBurst();
      pushUndo(side, {
        adaptive: { schedule_mode: modeDraft, adaptive: before },
        label,
      });
    } else {
      openBurst(() =>
        pushUndo(side, {
          adaptive: { schedule_mode: modeDraft, adaptive: before },
          label,
        }),
      );
    }
    setAdaptiveDraft(next);
    persistAdaptive(side, modeDraft, next, immediate);
  };

  const copyToDays = (targets: readonly DayKey[], label: string, toastMsg: string) => {
    resetBurst();
    const snap: Partial<Record<DayKey, DaySchedule>> = {};
    for (const d of targets) {
      snap[d] = structuredClone(state.config[side].schedules[d]);
    }
    pushUndo(side, { days: snap, label });
    onApi(`/api/side/${side}/schedule/${day}`, "PUT", schedDraft)
      .then(() =>
        onApi(`/api/side/${side}/schedule/copy`, "POST", {
          source_day: day,
          target_days: [...targets],
        }),
      )
      .then(() => onToast(toastMsg))
      .catch(() => onToast("Copy failed"));
  };

  const isAdaptive = modeDraft === "adaptive";
  const sideStack = undoStacks[side];
  const alarmLabel = schedDraft.alarm.enabled
    ? `Alarm · ${schedDraft.alarm.time}`
    : "Wake Alarm";
  const alarmSkipped = Boolean(
    state.config[side].overrides?.skip_alarm_until &&
      Date.parse(state.config[side].overrides.skip_alarm_until!) > Date.now(),
  );

  return (
    <section id="view-schedules" class="view active">
      <div class="panel">
        <div class="panel-head">
          <div class="seg-group">
            <button
              class={`seg ${side === "left" ? "active" : ""}`}
              onClick={() => selectSide("left")}
            >
              {state.config.left.name}
            </button>
            <button
              class={`seg ${side === "right" ? "active" : ""}`}
              onClick={() => selectSide("right")}
            >
              {state.config.right.name}
            </button>
          </div>
          <div class="day-pills">
            {DAYS.map((d) => (
              <button
                key={d}
                class={`day-pill ${d === day ? "active" : ""}`}
                onClick={() => selectDay(d)}
              >
                {DAY_SHORT[d]}
              </button>
            ))}
          </div>
        </div>

        <div class="curve-stage">
          <ScheduleCurve
            sched={schedDraft}
            mode={modeDraft}
            adaptive={adaptiveDraft}
            bedEntryAt={state[side].bed_entry_at}
            unit={unit}
            onDragPreview={(nextSched, nextAdaptive, hint) => {
              setSchedDraft(nextSched);
              setAdaptiveDraft(nextAdaptive);
              setDragHint(hint);
            }}
            onDragCommit={(kind, beforeSched, beforeAdaptive, afterSched, afterAdaptive) => {
              if (kind.startsWith("ad-")) {
                if (JSON.stringify(beforeAdaptive) !== JSON.stringify(afterAdaptive)) {
                  resetBurst();
                  pushUndo(side, {
                    adaptive: { schedule_mode: modeDraft, adaptive: beforeAdaptive },
                    label: "adaptive drag",
                  });
                  persistAdaptive(side, modeDraft, afterAdaptive, true);
                }
                return;
              }
              if (JSON.stringify(beforeSched) !== JSON.stringify(afterSched)) {
                resetBurst();
                pushUndo(side, { days: { [day]: beforeSched }, label: "curve drag" });
                persistSchedule(side, day, afterSched, true);
              }
            }}
            onDragEnd={() => setDragHint(null)}
          />
          <div class="curve-footer">
            <div class="curve-hint">{dragHint ?? defaultCurveHint()}</div>
            <button
              class="btn btn-quiet btn-sm curve-undo"
              disabled={sideStack.length === 0}
              onClick={() => void handleUndo()}
            >
              {sideStack.length > 1 ? `Undo (${sideStack.length})` : "Undo"}
            </button>
          </div>
        </div>

        <div class="sched-grid">
          <div class="mobile-sched-tabs">
            <button
              class={`side-tab ${mobileTab === "thermal" ? "active" : ""}`}
              onClick={() => setMobileTab("thermal")}
            >
              Thermal
            </button>
            <button
              class={`side-tab ${mobileTab === "alarm" ? "active" : ""}`}
              onClick={() => setMobileTab("alarm")}
            >
              {alarmLabel}
            </button>
          </div>

          <div class={`subcard ${mobileTab !== "thermal" ? "mobile-tab-hidden" : ""}`}>
            <div class="subcard-title">
              <div style="display:flex;align-items:center;gap:10px;flex-wrap:wrap;">
                <span>Thermal</span>
                <div class="mode-seg">
                  {(["fixed", "adaptive"] as const).map((m) => (
                    <button
                      key={m}
                      type="button"
                      class={modeDraft === m ? "active" : ""}
                      onClick={() => {
                        if (m === modeDraft) return;
                        resetBurst();
                        pushUndo(side, {
                          adaptive: {
                            schedule_mode: modeDraft,
                            adaptive: structuredClone(adaptiveDraft),
                          },
                          label: "mode switch",
                        });
                        setModeDraft(m);
                        persistAdaptive(side, m, adaptiveDraft, true);
                        onToast(
                          m === "adaptive"
                            ? "Adaptive schedule enabled"
                            : "Fixed wall-clock schedule enabled",
                        );
                      }}
                    >
                      {m === "fixed" ? "Fixed" : "Adaptive"}
                    </button>
                  ))}
                </div>
              </div>
              <label class="toggle-label">
                <input
                  type="checkbox"
                  checked={schedDraft.enabled}
                  onInput={(e) => {
                    const checked = e.currentTarget.checked;
                    updateSched((d) => {
                      d.enabled = checked;
                    }, "edit");
                  }}
                />{" "}
                Active
              </label>
            </div>

            {isAdaptive ? (
              <>
                <div class="adaptive-presets">
                  {ADAPTIVE_PRESETS.map((p) => {
                    const active =
                      Math.round(adaptiveDraft.entry_temp_f) === p.entry &&
                      Math.round(adaptiveDraft.deep_temp_f) === p.deep &&
                      Math.round(adaptiveDraft.late_temp_f) === p.rem;
                    return (
                      <button
                        key={p.key}
                        type="button"
                        class={`adaptive-preset-btn ${active ? "active" : ""}`}
                        onClick={() => {
                          updateAdaptive(
                            (a) => {
                              a.entry_temp_f = p.entry;
                              a.deep_temp_f = p.deep;
                              a.late_temp_f = p.rem;
                            },
                            `${p.name.toLowerCase()} preset`,
                            true,
                          );
                          onToast(
                            `${p.name} baseline applied (${fmtTemp(p.entry, unit)} / ${fmtTemp(p.deep, unit)} / ${fmtTemp(p.rem, unit)})`,
                          );
                        }}
                      >
                        <span class="adaptive-preset-name">{p.name}</span>
                        <span class="adaptive-preset-vals">
                          {fmtTemp(p.entry, unit)} · {fmtTemp(p.deep, unit)} · {fmtTemp(p.rem, unit)}
                        </span>
                      </button>
                    );
                  })}
                </div>
                <div class="field-row">
                  <label>Bedtime prep</label>
                  <input
                    type="time"
                    value={adaptiveDraft.prep_time}
                    onInput={(e) => {
                      const val = e.currentTarget.value || "22:00";
                      updateAdaptive((a) => {
                        a.prep_time = val;
                      }, "adaptive edit");
                    }}
                  />
                </div>
                <div class="field-row">
                  <label>Bedtime &amp; light (°F)</label>
                  <input
                    type="number"
                    min="55"
                    max="110"
                    value={Math.round(adaptiveDraft.entry_temp_f)}
                    onInput={(e) => {
                      const val = Math.max(55, Math.min(110, Number(e.currentTarget.value) || 70));
                      updateAdaptive((a) => {
                        a.entry_temp_f = val;
                      }, "adaptive edit");
                    }}
                  />
                </div>
                <div class="field-row">
                  <label>Deep sleep (°F)</label>
                  <input
                    type="number"
                    min="55"
                    max="110"
                    value={Math.round(adaptiveDraft.deep_temp_f)}
                    onInput={(e) => {
                      const val = Math.max(55, Math.min(110, Number(e.currentTarget.value) || 67));
                      updateAdaptive((a) => {
                        a.deep_temp_f = val;
                      }, "adaptive edit");
                    }}
                  />
                </div>
                <div class="field-row">
                  <label>REM sleep (°F)</label>
                  <input
                    type="number"
                    min="55"
                    max="110"
                    value={Math.round(adaptiveDraft.late_temp_f)}
                    onInput={(e) => {
                      const val = Math.max(55, Math.min(110, Number(e.currentTarget.value) || 73));
                      updateAdaptive((a) => {
                        a.late_temp_f = val;
                      }, "adaptive edit");
                    }}
                  />
                </div>
                <div class="subcard-sub" style="margin-top:4px;">
                  <span>Automatic transitions · BCG + motion</span>
                </div>
                <div class="field-row">
                  <label>Prep timeout (min)</label>
                  <input
                    type="number"
                    min="15"
                    max="360"
                    step="15"
                    value={adaptiveDraft.prep_timeout_minutes}
                    onInput={(e) => {
                      const val = Math.max(
                        15,
                        Math.min(360, Number(e.currentTarget.value) || 120),
                      );
                      updateAdaptive((a) => {
                        a.prep_timeout_minutes = val;
                      }, "adaptive edit");
                    }}
                  />
                </div>
                <div class="field-row">
                  <label>Empty-bed auto-off (min)</label>
                  <input
                    type="number"
                    min="5"
                    max="120"
                    step="5"
                    value={adaptiveDraft.empty_off_minutes}
                    onInput={(e) => {
                      const val = Math.max(5, Math.min(120, Number(e.currentTarget.value) || 20));
                      updateAdaptive((a) => {
                        a.empty_off_minutes = val;
                      }, "adaptive edit");
                    }}
                  />
                </div>
                <div class="field-row">
                  <label>Morning cutoff</label>
                  <input
                    type="time"
                    value={schedDraft.power_off}
                    onInput={(e) => {
                      const val = e.currentTarget.value;
                      updateSched((d) => {
                        d.power_off = val;
                      }, "edit");
                    }}
                  />
                </div>
                <div class="subcard-sub" style="margin-top:4px;">
                  <span>Room ambient comp (±2°)</span>
                  <input
                    type="checkbox"
                    checked={adaptiveDraft.ambient_comp}
                    onInput={(e) => {
                      const checked = e.currentTarget.checked;
                      updateAdaptive((a) => {
                        a.ambient_comp = checked;
                      }, "adaptive edit");
                    }}
                  />
                </div>
                <div class="subcard-sub">
                  <span>Restlessness guard (±2°)</span>
                  <input
                    type="checkbox"
                    checked={adaptiveDraft.restlessness_guard}
                    onInput={(e) => {
                      const checked = e.currentTarget.checked;
                      updateAdaptive((a) => {
                        a.restlessness_guard = checked;
                      }, "adaptive edit");
                    }}
                  />
                </div>
              </>
            ) : (
              <>
                <div class="field-row">
                  <label>Bedtime on</label>
                  <input
                    type="time"
                    value={schedDraft.power_on}
                    onInput={(e) => {
                      const val = e.currentTarget.value;
                      updateSched((d) => {
                        d.power_on = val;
                      }, "edit");
                    }}
                  />
                </div>
                <div class="field-row">
                  <label>Bedtime temp (°F)</label>
                  <input
                    type="number"
                    min="55"
                    max="110"
                    value={Math.round(schedDraft.on_temp_f)}
                    onInput={(e) => {
                      const val = Number(e.currentTarget.value) || 70;
                      updateSched((d) => {
                        d.on_temp_f = val;
                      }, "edit");
                    }}
                  />
                </div>
                <div class="field-row">
                  <label>Morning off</label>
                  <input
                    type="time"
                    value={schedDraft.power_off}
                    onInput={(e) => {
                      const val = e.currentTarget.value;
                      updateSched((d) => {
                        d.power_off = val;
                      }, "edit");
                    }}
                  />
                </div>
                <div class="subcard-sub">
                  <span>Overnight steps</span>
                  <button
                    class="btn btn-quiet btn-sm"
                    onClick={() =>
                      updateSched(
                        (d) => {
                          d.points.push({ time: "04:00", temp_f: 76 });
                        },
                        "add step",
                        true,
                      )
                    }
                  >
                    + Add step
                  </button>
                </div>
                {schedDraft.points.length ? (
                  schedDraft.points.map((p, idx) => (
                    <div class="point-row" key={idx}>
                      <input
                        type="time"
                        value={p.time}
                        onInput={(e) => {
                          const val = e.currentTarget.value;
                          updateSched((d) => {
                            d.points[idx].time = val;
                          }, "edit");
                        }}
                      />
                      <input
                        type="number"
                        min="55"
                        max="110"
                        step="1"
                        value={Math.round(p.temp_f)}
                        onInput={(e) => {
                          const val = Number(e.currentTarget.value) || 82;
                          updateSched((d) => {
                            d.points[idx].temp_f = val;
                          }, "edit");
                        }}
                      />
                      <span style="color:var(--ink-dim);font-size:12.5px;">°F</span>
                      <button
                        class="btn btn-quiet btn-sm"
                        aria-label="Remove step"
                        onClick={() =>
                          updateSched(
                            (d) => {
                              d.points.splice(idx, 1);
                            },
                            "remove step",
                            true,
                          )
                        }
                      >
                        ×
                      </button>
                    </div>
                  ))
                ) : (
                  <div style="color:var(--ink-dim);font-size:12.5px;">No intermediate steps</div>
                )}
              </>
            )}
          </div>

          <div class={`subcard ${mobileTab !== "alarm" ? "mobile-tab-hidden" : ""}`}>
            <div class="subcard-title">
              <span>Wake Alarm</span>
              <label class="toggle-label">
                <input
                  type="checkbox"
                  checked={schedDraft.alarm.enabled}
                  onInput={(e) => {
                    const checked = e.currentTarget.checked;
                    updateSched((d) => {
                      d.alarm.enabled = checked;
                    }, "edit");
                  }}
                />{" "}
                Active
              </label>
            </div>
            <div class="field-row">
              <label>Alarm time</label>
              <input
                type="time"
                value={schedDraft.alarm.time}
                onInput={(e) => {
                  const val = e.currentTarget.value;
                  updateSched((d) => {
                    d.alarm.time = val;
                  }, "edit");
                }}
              />
            </div>
            <div class="field-row">
              <label>
                Vibration ·{" "}
                <span>
                  {schedDraft.alarm.intensity > 0 ? `${schedDraft.alarm.intensity}%` : "Off"}
                </span>
              </label>
              <input
                type="range"
                min="0"
                max="100"
                step="5"
                value={schedDraft.alarm.intensity}
                onInput={(e) => {
                  const val = Number(e.currentTarget.value);
                  updateSched((d) => {
                    d.alarm.intensity = val;
                  }, "edit");
                }}
              />
            </div>
            <div class="field-row">
              <label>Pattern</label>
              <select
                value={schedDraft.alarm.pattern}
                onInput={(e) => {
                  const val = e.currentTarget.value as AlarmPattern;
                  updateSched((d) => {
                    d.alarm.pattern = val;
                  }, "edit");
                }}
              >
                <option value="single">Single pulse</option>
                <option value="double">Double pulse</option>
              </select>
            </div>
            <div class="field-row">
              <label>Duration (sec)</label>
              <input
                type="number"
                min="5"
                max="300"
                value={schedDraft.alarm.duration_secs}
                onInput={(e) => {
                  const val = Number(e.currentTarget.value) || 60;
                  updateSched((d) => {
                    d.alarm.duration_secs = val;
                  }, "edit");
                }}
              />
            </div>
            <div class="field-row">
              <label>Repeat buzzes</label>
              <input
                type="number"
                min="1"
                max="8"
                value={schedDraft.alarm.repeat_count ?? 3}
                onInput={(e) => {
                  const val = Math.max(1, Math.min(8, Number(e.currentTarget.value) || 1));
                  updateSched((d) => {
                    d.alarm.repeat_count = val;
                  }, "edit");
                }}
              />
            </div>
            {(schedDraft.alarm.repeat_count ?? 3) > 1 && (
              <div class="field-row">
                <label>Repeat every (min)</label>
                <input
                  type="number"
                  min="1"
                  max="30"
                  value={schedDraft.alarm.repeat_interval_minutes ?? 5}
                  onInput={(e) => {
                    const val = Math.max(1, Math.min(30, Number(e.currentTarget.value) || 5));
                    updateSched((d) => {
                      d.alarm.repeat_interval_minutes = val;
                    }, "edit");
                  }}
                />
              </div>
            )}
            <div class="subcard-sub" style="margin-top:6px;">
              <span>Bluetooth Audio</span>
              <label class="toggle-label">
                <input
                  type="checkbox"
                  checked={Boolean(schedDraft.alarm.audio_alarm)}
                  onInput={(e) => {
                    const checked = e.currentTarget.checked;
                    updateSched(
                      (d) => {
                        d.alarm.audio_alarm = checked;
                      },
                      "edit",
                      true,
                    );
                  }}
                />{" "}
                Play audio
              </label>
            </div>
            {schedDraft.alarm.audio_alarm && (
              <div class="field-row">
                <label>Sound ({DAY_SHORT[day]})</label>
                <select
                  value={schedDraft.alarm.audio_sound ?? ""}
                  onChange={(e) => {
                    const val = e.currentTarget.value;
                    updateSched(
                      (d) => {
                        d.alarm.audio_sound = val ? val : null;
                      },
                      "edit",
                      true,
                    );
                  }}
                >
                  <option value="">Default ({state.config.audio?.chime?.replace(/^file:/, "") ?? "sunrise"})</option>
                  <option value="sunrise">Sunrise</option>
                  <option value="marimba">Marimba</option>
                  <option value="gentle">Gentle</option>
                  {audioTracks.map((t) => (
                    <option key={t} value={`file:${t}`}>
                      {t}
                    </option>
                  ))}
                </select>
              </div>
            )}
            <div class="subcard-sub" style="margin-top:6px;">
              <span>Thermal Wake</span>
              <label class="toggle-label">
                <input
                  type="checkbox"
                  checked={schedDraft.alarm.thermal_wake}
                  onInput={(e) => {
                    const checked = e.currentTarget.checked;
                    updateSched(
                      (d) => {
                        d.alarm.thermal_wake = checked;
                        if (checked) {
                          if (d.alarm.temp_f == null || d.alarm.temp_f <= 85) d.alarm.temp_f = 108;
                          if (d.alarm.ramp_minutes == null) d.alarm.ramp_minutes = 30;
                          if (d.alarm.hold_minutes == null) d.alarm.hold_minutes = 15;
                        }
                      },
                      "edit",
                      true,
                    );
                  }}
                />{" "}
                Ramp heat
              </label>
            </div>
            {schedDraft.alarm.thermal_wake && (
              <>
                <div class="field-row">
                  <label>Peak wake temp (°F)</label>
                  <input
                    type="number"
                    min="55"
                    max="110"
                    value={Math.round(schedDraft.alarm.temp_f ?? 108)}
                    onInput={(e) => {
                      const val = Number(e.currentTarget.value) || 108;
                      updateSched((d) => {
                        d.alarm.temp_f = val;
                      }, "edit");
                    }}
                  />
                </div>
                <div class="field-row">
                  <label>Ramp lead-in (min)</label>
                  <input
                    type="number"
                    min="0"
                    max="120"
                    step="5"
                    value={schedDraft.alarm.ramp_minutes ?? 30}
                    onInput={(e) => {
                      const val = Math.max(0, Math.min(120, Number(e.currentTarget.value) || 0));
                      updateSched((d) => {
                        d.alarm.ramp_minutes = val;
                      }, "edit");
                    }}
                  />
                </div>
                <div class="field-row">
                  <label>Hold after wake (min)</label>
                  <input
                    type="number"
                    min="0"
                    max="120"
                    step="5"
                    value={schedDraft.alarm.hold_minutes ?? 15}
                    onInput={(e) => {
                      const val = Math.max(0, Math.min(120, Number(e.currentTarget.value) || 0));
                      updateSched((d) => {
                        d.alarm.hold_minutes = val;
                      }, "edit");
                    }}
                  />
                </div>
              </>
            )}
            <div style="display:flex;gap:8px;margin-top:6px;flex-wrap:wrap;">
              <button
                class="btn btn-quiet btn-sm"
                onClick={() =>
                  onApi(`/api/side/${side}/vibrate`, "POST", {
                    intensity: Math.max(10, schedDraft.alarm.intensity || 80),
                    pattern: schedDraft.alarm.pattern,
                    duration_secs: 10,
                  })
                    .then(() => onToast("Testing wake alarm (ramps in ~2.5s)"))
                    .catch(() => {})
                }
              >
                Test alarm (10s)
              </button>
              <button
                class="btn btn-quiet btn-sm"
                onClick={() =>
                  onApi(`/api/side/${side}/alarm/dismiss`, "POST")
                    .then(() => onToast("Alarm stopped"))
                    .catch(() => {})
                }
              >
                Stop
              </button>
              <button
                class={`btn btn-quiet btn-sm ${alarmSkipped ? "alarm-hot" : ""}`}
                onClick={() => {
                  const ov = structuredClone(state.config[side].overrides || {});
                  ov.skip_alarm_until = alarmSkipped
                    ? null
                    : new Date(Date.now() + 24 * 3600 * 1000).toISOString();
                  onApi(`/api/side/${side}/override`, "PUT", ov)
                    .then(() =>
                      onToast(
                        alarmSkipped ? "Next alarm restored" : "Skipping next alarm + heat ramp",
                      ),
                    )
                    .catch(() => {});
                }}
              >
                {alarmSkipped ? "Alarm skipped" : "Skip next"}
              </button>
            </div>
          </div>
        </div>

        <div class="panel-actions">
          <div class="action-group">
            <button
              class="btn btn-quiet"
              onClick={() => copyToDays(WEEKDAYS, "copy to weekdays", "Copied to Mon–Fri")}
            >
              Copy to Weekdays
            </button>
            <button
              class="btn btn-quiet"
              onClick={() => copyToDays(WEEKENDS, "copy to weekends", "Copied to Sat–Sun")}
            >
              Copy to Weekends
            </button>
            <button
              id="btn-copy-all"
              class="btn btn-quiet"
              onClick={() => copyToDays(DAYS, "copy to all days", "Copied to all 7 days")}
            >
              Copy to All Days
            </button>
          </div>
          <span class={`save-status ${saveStatus.saved ? "saved" : ""}`}>{saveStatus.text}</span>
        </div>
      </div>
    </section>
  );
}
