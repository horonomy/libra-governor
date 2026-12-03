/** Fixture mode is announced by whoever installs the mock layer (MSW in dev, Playwright routes in e2e). */
declare global {
  interface Window {
    __LIBRA_SYNTHETIC__?: boolean;
  }
}

export function isSynthetic(): boolean {
  return typeof window !== "undefined" && window.__LIBRA_SYNTHETIC__ === true;
}
