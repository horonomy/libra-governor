import type { ReactNode } from "react";
import { NavLink, Outlet } from "react-router";
import { SyntheticBanner } from "@libra/ui";
import { isSynthetic } from "../mocks/synthetic";

const NAV = [
  ["/budget", "Budget"],
  ["/tasks", "Tasks"],
  ["/metrics", "Metrics"],
  ["/sync", "Sync"],
] as const;

export function Layout(): ReactNode {
  return (
    <>
      <a className="skip" href="#main">
        Skip to content
      </a>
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
