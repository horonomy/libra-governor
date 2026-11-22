# Corporate budget authority: conformance suite

Contract [section 7](contract.md#7-conformance-obligations-of-an-authority) lists what an authority behind a
connector MUST do. The suite below checks the sample authority
(`examples/corporate-budget-connector/fake_budget_service.py`, with its connector) against each item. It speaks the
real stdio contract to the connector and validates every request and reply against the published JSON schemas.
Using it on your own authority means pointing the same harness at your connector instead of the sample one; it
proves nothing about a service until you do.

## Run it

```sh
cd examples/corporate-budget-connector
python3 -B -m unittest -v test_connector
```

Recorded run: `ent-conformance-1.out` (evidence directory `libra-release-evidence/v0.0.5-20261029/ent-jobs/`), head
`0aa5cb6e22ee1525e1639f905af1c68c9ddcff0c` of the sample-connector branch: 50 tests, all OK, exit 0. This is a local
run, not hosted CI.

## Item to test map

| Section 7 item | Test (class.method in `test_connector.py`) |
|---|---|
| 1. `reserve` atomic across callers | `Concurrency.test_64_concurrent_reserves_never_exceed_the_pool`; `Conformance.test_denials` |
| 2. Idempotent on `(installation_id, op_class, request_id)`; `conflict` on different content | `Idempotency.test_reserve_replay_returns_same_result_without_second_hold`, `test_reserve_replay_with_different_content_is_conflict`, `test_charge_replay_and_conflict`, `test_release_replay_returns_original`, `test_same_request_id_is_independent_across_op_classes`, `test_replay_denied_decision_is_stable_after_capacity_returns` |
| 3. `settle` by `seq` (amend, replay no-op, conflict on any difference incl. `usage_known`, `basis`, `pricing_version`); `local_expiry` basis; overrun recorded without clamping; settle after lapse | `Settlement.test_seq_amend_replay_conflict_and_lower_seq`, `test_local_expiry_basis_is_always_accepted_and_unknown_basis_is_not`, `test_settle_over_is_recorded_as_overrun_and_blocks_later_reserves`, `test_settle_under_releases_the_difference`, `ReleaseFenceAndLapse.test_lapse_charges_full_hold_then_settle_replaces_it` |
| 4. Lapse rule (section 6) | `ReleaseFenceAndLapse.test_lapse_charges_full_hold_then_settle_replaces_it`, `test_release_of_lapsed_hold_refunds_the_provisional_charge` |
| 5. `charge` never refused for capacity; attributed to its window by hint | `Charge.test_charge_is_never_refused_for_capacity`, `test_hinted_charge_after_window_roll_is_attributed_to_the_open_old_window`, `test_hint_for_a_closed_window_falls_back_to_current` |
| 6. Settle-after-release and release-after-settle are `already_final`, no change | `ReleaseFenceAndLapse.test_release_after_settle_and_settle_after_release_are_already_final` |
| 7. Fence request ids (late `reserve` after `get` unknown or `release` unknown_request is `request_fenced`; later `get` is `unknown` again) | `ReleaseFenceAndLapse.test_release_unknown_request_fences_a_late_reserve`, `test_get_unknown_fences_a_late_reserve`, `Persistence.test_fence_survives_service_restart` |
| 8. `get` and `release` safe for in-doubt recovery | `UnknownOutcome.test_lost_reserve_reply_is_recovered_by_get_then_release`, `test_reserve_that_never_arrived_is_unknown_and_gets_fenced` |
| 9. Envelope identity, monotonic `balance.version`, `request_id` echo | `Conformance.test_balance_identity_and_initial_pool`, `test_balance_version_is_monotonic`, `test_every_op_round_trip`, `Rejections.test_service_side_wrong_pool_is_rejected` |
| 10. Authenticates callers and binds them to a pool | `FaultModes.test_wrong_token_is_unauthenticated`, `Rejections.test_wrong_pool_request_is_rejected_before_any_service_call` |
| 11. `describe.capabilities` truthful | `Conformance.test_describe` |

State survives a service restart (`Persistence.test_state_survives_service_restart`) and a connector upgrade or
rollback does not change authority state (`Persistence.test_connector_upgrade_and_rollback_do_not_change_authority_state`).

## What this is not

It is not a certification of any real budget service, and the sample authority is a single-process loopback fake
that keeps its state in a file. Real atomicity under your service's own concurrency, real authentication and window
semantics remain real-customer validation, listed as not covered in the
[operator guide](operator-guide.md).
