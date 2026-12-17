import type { LedgerFreshnessT } from "../api/schemas";

const timeFmt = new Intl.DateTimeFormat("en-US", {
  year: "numeric",
  month: "short",
  day: "2-digit",
  hour: "2-digit",
  minute: "2-digit",
  hourCycle: "h23",
  timeZone: "UTC",
});

/** UTC, so a value reads the same on every machine and in every screenshot. */
export function formatTime(iso: string | null | undefined): string {
  if (!iso) return "unknown";
  const d = new Date(iso);
  return Number.isNaN(d.getTime()) ? "unknown" : `${timeFmt.format(d)} UTC`;
}

export function formatDuration(ms: number | null | undefined): string {
  if (ms === null || ms === undefined) return "unknown";
  // Durations are recorded in whole seconds, so a sub-second value is a rounding artefact, not a measurement.
  if (ms < 1000) return "< 1 s";
  const s = Math.round(ms / 1000);
  if (s < 60) return `${s} s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m} min ${s % 60} s`;
  return `${Math.floor(m / 60)} h ${m % 60} min`;
}

function age(secs: number): string {
  if (secs < 90) return `${secs} s`;
  if (secs < 5400) return `${Math.round(secs / 60)} min`;
  return `${Math.round(secs / 3600)} h`;
}

export interface FreshnessText {
  text: string;
  tone: "ok" | "warn" | "neutral";
}

/** Ledger freshness is passed through from the server (ADR-0022); this only words it. */
export function describeFreshness(f: LedgerFreshnessT | null | undefined): FreshnessText {
  if (!f) return { text: "Freshness not reported", tone: "neutral" };
  if ("fresh" in f) return { text: `Fresh, last update ${age(f.fresh.age_secs)} ago`, tone: "ok" };
  if ("stale" in f) return { text: `Stale, last update ${age(f.stale.age_secs)} ago`, tone: "warn" };
  return {
    text: f.unknown.reason === "no_timestamp" ? "Unknown: the ledger has no timestamp" : "Unknown: the ledger timestamp is in the future",
    tone: "neutral",
  };
}

export function triState(v: boolean | null | undefined, yes: string, no: string): string {
  if (v === true) return yes;
  if (v === false) return no;
  return "not evaluable";
}
