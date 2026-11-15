# OpenAI cache-write rate evidence (HORO-2325, `pricing-2026-11-static-v5`)

**Decision.** Libra prices `gpt-6.1-sol` cache writes at **1.25x input ($2.50 per 1M tokens)**. `pricing-2026-11-static-v4`
priced them as ordinary input ($2.00), which under-settled every Codex turn that wrote cache.

## What was wrong
C7-Codex (2026-11-15, candidate 11f9501, codex-cli 0.169.0): three `codex exec` turns on `gpt-6.1-sol`, each input 13,209 /
cached 0 / cache-write 13,077 / output 5. Libra settled **3 cents** per turn; the provider's rate gives **0.0330 USD**, i.e. **4 cents**
rounded up once per turn (ADR-0026). P1 (ledger == ceil(list cost)) and P3 (provider cost <= Libra) failed.

## Evidence for the rate
The organisation Cost export and the project's Usage export (completions, `gpt-6.1-sol`) were compared per UTC day.
Pricing the Usage buckets as uncached x 2.00 + cached x 0.10 + cache-write x 2.50 + output x 10.00 USD per 1M reproduces the Cost
export to the seventh decimal on three independent days; at a cache-write rate of 2.00 none matches:

| Day (UTC) | uncached | cached | cache write | output | Cost export | cache-write @ 2.50 | @ 2.00 |
|---|---|---|---|---|---|---|---|
| 2026-11-09 | 1,211 | 65,008 | 135,314 | 1,616 | 0.3633678 | 0.3633678 | 0.2957108 |
| 2026-11-14 | 93 | 744,009 | 82,864 | 13,018 | 0.4119269 | 0.4119269 | 0.3704949 |
| 2026-11-15 | 771 | 28,100 | 58,489 | 829 | 0.1588645 | 0.1588645 | 0.1296200 |

Both the usage tokens and the cost are the provider's own figures. The pricing page cited in `pricing.rs` is retained as the
source of the other rates.

## Limits (not hidden)
- The Usage export reports cache writes in a 30-minute tier (`input_cache_write_30m_tokens`) and a 12-hour tier
  (`input_cache_write_12h_tokens`, 0 on all three days). Codex reports one `cache_write_input_tokens` number with no tier, and
  Libra prices it at the 30-minute rate. A 12-hour write, if OpenAI prices it differently, is not modelled.
- Only `gpt-6.1-sol` has invoice evidence. `gpt-6.1-terra`, `gpt-6-sol`, `gpt-6-astra`, `gpt-6-luna` and `gpt-5.3-codex` still price a
  write as input and are under-counted if OpenAI bills them a premium as well. They are left unchanged rather than guessed.
- A write on an OpenAI row never takes the Anthropic 1-hour doubling (`PricingTable::one_hour_cache_write_usd_per_mtok`).
- Prompts above 272K input tokens are still under-counted (unchanged).

## Regression tests
`crates/gateway/src/pricing.rs`: `gpt_6_1_sol_c7_codex_turns_price_their_cache_writes_at_the_invoiced_rate` (the three C7 turns),
`gpt_6_1_sol_pinned_prices_reproduce_the_provider_cost_export` (the three days above), `an_openai_write_never_takes_the_anthropic_one_hour_doubling`.
`crates/daemon/tests/shared_budget_codex.rs`: `price_codex_turn_prices_gpt_6_1_sol_cache_writes_at_the_invoiced_rate`,
`a_measured_c7_codex_turn_on_the_pinned_gpt_6_1_sol_row_settles_four_cents_not_three`.
