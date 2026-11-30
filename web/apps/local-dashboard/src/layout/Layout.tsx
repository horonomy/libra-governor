import { useEffect, useRef, type ReactNode } from "react";
import { NavLink, Outlet, useLocation } from "react-router";
import { SyntheticBanner } from "@libra/ui";
import { isSynthetic } from "../mocks/synthetic";

const NAV = [
  ["/budget", "Budget"],
  ["/tasks", "Tasks"],
  ["/metrics", "Metrics"],
  ["/sync", "Sync"],
] as const;

export function pageTitle(pathname: string): string {
  if (pathname.startsWith("/tasks/")) return "Task";
  const hit = NAV.find(([to]) => pathname === to);
  return hit ? hit[1] : "Page not found";
}

/**
 * The skip link is a button, not `<a href="#main">`: with a hash router a
 * `#main` fragment would be routed as the page `/main`.
 */
function focusMain(): void {
  document.getElementById("main")?.focus();
}

export function Layout(): ReactNode {
  const { pathname } = useLocation();
  const first = useRef(true);

  useEffect(() => {
    document.title = `${pageTitle(pathname)} · Libra Governor`;
    // Keep the initial load where the browser put it; move focus on later route changes.
    if (first.current) {
      first.current = false;
      return;
    }
    const heading = document.querySelector<HTMLElement>("main h1");
    if (heading) {
      heading.tabIndex = -1;
      heading.focus();
    } else {
      focusMain();
    }
  }, [pathname]);

  return (
    <>
      <button type="button" className="skip" onClick={focusMain}>
        Skip to content
      </button>
      <header className="app-header">
        <span className="brand">Libra Governor</span>
        <nav aria-label="Primary">
          <ul>
            {NAV.map(([to, label]) => (
              <li key={to}>
                <NavLink to={to}>{label}</NavLink>
              </li>
            ))}
          </ul>
        </nav>
      </header>
      <main id="main" tabIndex={-1}>
        {isSynthetic() ? <SyntheticBanner /> : null}
        <Outlet />
      </main>
      <footer className="app-footer">
        Read-only local view. Every number comes from the local Libra API; nothing here is recalculated in the browser.
      </footer>
    </>
  );
}
