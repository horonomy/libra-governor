import { z } from "zod";

// zod's JIT probes `new Function`, which the served CSP (no 'unsafe-eval') reports as a
// script-src violation. This module must be imported before any schema is created.
z.config({ jitless: true });
