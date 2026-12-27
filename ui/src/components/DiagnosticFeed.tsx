import { useEffect, useLayoutEffect, useRef, useState } from "preact/hooks";
import type { McuLogEntry } from "../types";

interface DiagnosticFeedProps {
  logs: McuLogEntry[];
  logTotal?: number;
}

export function DiagnosticFeed({ logs, logTotal }: DiagnosticFeedProps) {
  const [rows, setRows] = useState<McuLogEntry[]>(() => [...logs].reverse());
  const boxRef = useRef<HTMLDivElement>(null);
  const lastSeqRef = useRef<number>(logs.length ? Number(logs[logs.length - 1].seq || 0) : 0);
  const scrollTopRef = useRef<number>(0);
  const prevHeightRef = useRef<number>(0);

  useEffect(() => {
    if (logs.length === 0) {
      if (lastSeqRef.current !== 0) {
        lastSeqRef.current = 0;
        setRows([]);
      }
      return;
    }

    const newestSeq = Number(logs[logs.length - 1].seq || 0);
    if (newestSeq > 0 && newestSeq === lastSeqRef.current) return;

    const wasScrolled = scrollTopRef.current > 8;
    const maxNodes = wasScrolled ? 500 : 200;

    if (newestSeq === 0 || lastSeqRef.current === 0 || newestSeq < lastSeqRef.current) {
      lastSeqRef.current = newestSeq;
      setRows([...logs].reverse().slice(0, maxNodes));
      return;
    }

    const added: McuLogEntry[] = [];
    for (let i = logs.length - 1; i >= 0; i--) {
      const seq = Number(logs[i].seq || 0);
      if (seq <= lastSeqRef.current) break;
      added.push(logs[i]);
    }
    lastSeqRef.current = newestSeq;
    if (!added.length) return;

    setRows((prev) => [...added, ...prev].slice(0, maxNodes));
  }, [logs]);

  useLayoutEffect(() => {
    const box = boxRef.current;
    if (!box) return;
    if (scrollTopRef.current > 8 && prevHeightRef.current > 0) {
      const delta = box.scrollHeight - prevHeightRef.current;
      if (delta > 0) {
        box.scrollTop = scrollTopRef.current + delta;
        scrollTopRef.current = box.scrollTop;
      }
    }
    prevHeightRef.current = box.scrollHeight;
  }, [rows]);

  const handleScroll = () => {
    const box = boxRef.current;
    if (!box) return;
    scrollTopRef.current = box.scrollTop;
    if (box.scrollTop <= 8 && rows.length > 200) {
      setRows((prev) => (prev.length > 200 ? prev.slice(0, 200) : prev));
    }
  };

  const total = Number(logTotal ?? logs.length);
  const metaText =
    total > logs.length
      ? `${total.toLocaleString()} events · last ${logs.length}`
      : `${total.toLocaleString()} events`;

  return (
    <div class="panel panel-compact panel-wide">
      <div class="panel-title">
        <span>MCU Diagnostic Feed</span>
        <span class="panel-title-meta">{metaText}</span>
      </div>
      <div class="log-box" ref={boxRef} onScroll={handleScroll}>
        {rows.length === 0 ? (
          <div class="log-empty">Waiting for MCU frames…</div>
        ) : (
          rows.map((l, idx) => (
            <div class="log-line" key={l.seq ?? `${l.ts}-${idx}`}>
              <span class="log-ts">{(l.ts || "").slice(11, 19)}</span>
              <span class="log-src">[{l.source}]</span>
              {l.line || ""}
            </div>
          ))
        )}
      </div>
    </div>
  );
}
