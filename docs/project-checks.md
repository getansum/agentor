# Project checks

The coordinator chooses the tests and reviews integrated changes. Run ordinary `exec` or `shell` commands without `check` or `check_worker`. No separate check approval is needed. Command permissions and workspace trust still apply.

## Optional profiles

`.agentor/checks.json` names commands in the coordinator workspace. It does not run them or grant permissions. For example:

```json
{
  "lint": {"script": "cargo lint"},
  "api-tests": {
    "script": "cargo test --locked -p api --test contracts",
    "criteria": [0, 2],
    "scripts": ["api/tests/contracts.rs"],
    "inputs": ["Cargo.toml", "Cargo.lock", "api/Cargo.toml", "api/src/lib.rs"]
  }
}
```

Run the exact foreground command through `exec` (`program`, `args`) or `shell` (`script`, optional `shell`) with `check: "api-tests"`. `criteria` optionally identifies the outcome (0) and original constraints (1 onward). `inputs` and `scripts` are workspace-relative file paths. Changes to a profile or declared files invalidate old evidence; rerun the command. Files remain editable. Checks do not cover undeclared dependencies, external services or transient changes reverted between observations.

`check_worker` optionally links a named check to a publication. The latest results explicitly linked to that submission must still pass and match its files. Without such links, `agent_accept` records review without fabricating check IDs. Manual integration and revised publications still require review.

## Journal

`session_goal checks` lists recorded results. Filter by `check_name`, `check_criterion` or `check_ids` and page with `before_check_id`. For a passing `verify` without explicit IDs, the runtime attaches the latest command in this goal revision and combines it with IDs from verified criteria. It validates exit status and freshness; it does not skip a failed command in search of a passing one. The model explains what the evidence establishes.
