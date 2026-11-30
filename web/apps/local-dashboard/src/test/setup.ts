import "@testing-library/jest-dom/vitest";
import { cleanup } from "@testing-library/react";
import { afterAll, afterEach, beforeAll } from "vitest";
import { setupServer } from "msw/node";
import { handlers, setScenario } from "../mocks/handlers";
import { resetTokenForTests } from "../auth/token";

export const server = setupServer(...handlers);

beforeAll(() => server.listen({ onUnhandledRequest: "error" }));
afterEach(() => {
  cleanup();
  server.resetHandlers();
  setScenario("ok");
  resetTokenForTests();
  window.location.hash = "";
});
afterAll(() => server.close());
