import "./zodConfig";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import "@libra/ui/tokens.css";
import "@libra/ui/components.css";
import "./app.css";
import { App } from "./App";
import { captureTokenFromFragment } from "./auth/token";

async function start(): Promise<void> {
  // Must run before the router reads the hash: it moves `#t=` into sessionStorage and strips it.
  captureTokenFromFragment();
  if (import.meta.env.MODE === "mock") {
    const { startMocks } = await import("./mocks/browser");
    await startMocks();
  }
  const root = document.getElementById("root");
  if (!root) throw new Error("missing #root");
  createRoot(root).render(
    <StrictMode>
      <App />
    </StrictMode>,
  );
}

void start();
