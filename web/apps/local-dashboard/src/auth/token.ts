/*
 * ADR-0028 D2: the per-run token arrives only in the URL fragment (`#t=`).
 * On load it moves to sessionStorage and is removed from the address bar with
 * history.replaceState. It is never put in a path, query string or cookie and
 * never logged.
 */
const STORAGE_KEY = "libra.dashboard.token";

let memoryToken: string | null = null;

function readStorage(): string | null {
  try {
    return window.sessionStorage.getItem(STORAGE_KEY);
  } catch {
    return null;
  }
}

function writeStorage(token: string): void {
  try {
    window.sessionStorage.setItem(STORAGE_KEY, token);
  } catch {
    // sessionStorage can be blocked; the in-memory copy keeps this tab working.
  }
}

/** Move a `#t=` fragment into sessionStorage and strip it from the address bar. Returns true if one was found. */
export function captureTokenFromFragment(win: Window = window): boolean {
  const hash = win.location.hash.startsWith("#") ? win.location.hash.slice(1) : win.location.hash;
  const token = new URLSearchParams(hash).get("t");
  if (!token) return false;
  memoryToken = token;
  writeStorage(token);
  win.history.replaceState(null, "", win.location.pathname + win.location.search);
  return true;
}

export function getToken(): string | null {
  return memoryToken ?? readStorage();
}

/** Test helper: forget any token held in memory. */
export function resetTokenForTests(): void {
  memoryToken = null;
  try {
    window.sessionStorage.removeItem(STORAGE_KEY);
  } catch {
    // ignore
  }
}
