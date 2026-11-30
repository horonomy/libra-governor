import { http, HttpResponse } from "msw";
import { responseFor, type Scenario } from "./fixtures";

let current: Scenario = "ok";
export const setScenario = (s: Scenario): void => {
  current = s;
};

/** One handler for every /api/v1 route; the scenario decides the body. */
export const handlers = [
  http.get("*/api/v1/*", ({ request }) => {
    const url = new URL(request.url);
    const r = responseFor(current, url.pathname, url.search);
    return HttpResponse.json(r.body as Record<string, unknown>, { status: r.status });
  }),
];
