import type { StateSnapshot } from "./types";

type StateListener = (snap: StateSnapshot) => void;

export async function apiRequest(
  path: string,
  method = "POST",
  body?: unknown,
  onState?: StateListener,
): Promise<unknown> {
  const opts: RequestInit = { method, headers: {} };
  if (body !== undefined) {
    opts.headers = { "Content-Type": "application/json" };
    opts.body = JSON.stringify(body);
  }
  const res = await fetch(path, opts);
  if (!res.ok) {
    const errBody = await res.json().catch(() => null);
    const msg = errBody && typeof errBody.error === "string" ? errBody.error : `HTTP ${res.status}`;
    throw new Error(msg);
  }
  if (res.status === 204) return null;
  const data = await res.json();
  if (data && typeof data === "object" && "hardware" in data && onState) {
    onState(data as StateSnapshot);
  }
  return data;
}
