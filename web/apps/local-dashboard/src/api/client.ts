import type { z } from "zod";
import { getToken } from "../auth/token";
import { Problem } from "./schemas";

export type ApiErrorKind = "unauthorized" | "http" | "network" | "parse";

export class ApiError extends Error {
  readonly kind: ApiErrorKind;
  readonly status?: number;
  constructor(kind: ApiErrorKind, message: string, status?: number) {
    super(message);
    this.name = "ApiError";
    this.kind = kind;
    this.status = status;
  }
}

/**
 * GET a JSON document, send the bearer token, and parse the body with zod.
 * Nothing leaves this function unparsed: a body that violates the contract
 * (for example a `provider_billed` basis) becomes an `ApiError("parse")`.
 */
export async function apiGet<T>(
  path: string,
  schema: z.ZodType<T>,
  options: { signal?: AbortSignal; params?: Record<string, string | number | undefined> } = {},
): Promise<T> {
  const token = getToken();
  if (!token) throw new ApiError("unauthorized", "No dashboard token is available in this tab.", 401);

  const query = new URLSearchParams();
  for (const [k, v] of Object.entries(options.params ?? {})) {
    if (v !== undefined && v !== "") query.set(k, String(v));
  }
  const qs = query.toString();
  const url = qs ? `${path}?${qs}` : path;

  let response: Response;
  try {
    response = await fetch(url, {
      method: "GET",
      headers: { Authorization: `Bearer ${token}`, Accept: "application/json" },
      cache: "no-store",
      credentials: "omit",
      signal: options.signal,
    });
  } catch (cause) {
    if (cause instanceof DOMException && cause.name === "AbortError") throw cause;
    throw new ApiError("network", "The local dashboard server could not be reached.");
  }

  let body: unknown;
  try {
    body = await response.json();
  } catch {
    body = undefined;
  }

  if (!response.ok) {
    const problem = Problem.safeParse(body);
    const message = problem.success ? problem.data.message : `Request failed with status ${response.status}.`;
    throw new ApiError(response.status === 401 ? "unauthorized" : "http", message, response.status);
  }

  const parsed = schema.safeParse(body);
  if (!parsed.success) {
    throw new ApiError("parse", "The server response did not match the dashboard contract.", response.status);
  }
  return parsed.data;
}
