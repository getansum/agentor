# Project checks as integration evidence

Define named checks in `.agentor/checks.json` in the coordinator workspace. A profile specifies the exact `exec` (`program`, `args`) or `shell` (`script`, optional `shell`) invocation, the acceptance positions it exercises (`criteria`, where 0 is the outcome and 1 onward are fixed constraints), and the workspace-relative input files it depends on (`inputs`). Agree the choice of checks and their scope with the operator or use definitions already maintained by the project. A process permission approval authorizes execution; it is not a confirmation that a criterion passed.

```json
{
  "api-tests": {
    "script": "cargo test --locked -p api --test contracts",
    "criteria": [0, 2],
    "inputs": ["Cargo.toml", "Cargo.lock", "api/Cargo.toml", "api/tests/contracts.rs", "api/src/lib.rs"]
  }
}
```

Run the exact command through `exec` or `shell`, supplying `check: "api-tests"`. For worker acceptance also supply `check_worker` with the submitted worker ID and run after publication or manual integration. `agent_accept` checks the latest attempt of each named check run for that worker submission; an ordinary successful command does not replace a failed or stale check. Manual integration still requires the separate integration review. Named attempts are foreground operations; exit status is recorded separately from input-verification errors.

`session_goal checks` accepts `before_check_id` from `next_before_check_id`, exact `check_ids`, and optional `check_name` and `check_criterion` filters. To group evidence, record up to 16 IDs per fixed criterion with `session_goal progress`; at `verify` the runtime combines verified groups and explicitly supplied IDs, validates them, and saves the combined references for the stop boundary.

The evidence covers the declared files, the check configuration and (for worker acceptance) the submission's changed files. Missing paths are versioned as absent. Workspace file contents are hashed before launch, after exit and before evidence is used. This detects persistent changes, not a transient change reverted between observations. Undeclared dependencies, external services, environment variables, toolchains and paths outside the workspace are not covered. Match the declaration to the test's actual inputs; no exit status or check ID alone proves semantic coverage. Existing journal entries without named-check metadata remain readable but are not worker integration checks.
