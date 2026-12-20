"""Report observed Agentor requests by coordinator and journal attempt (see docs/metrics.md)."""

import argparse
import json
import sqlite3
from collections import Counter, defaultdict
from contextlib import closing
from pathlib import Path


def journal(db, number):
    row = db.execute("SELECT id FROM session_catalog WHERE number=?", (number,)).fetchone()
    if not row:
        raise ValueError("session number not found")
    owner = row[0]
    workers = dict(db.execute("SELECT agent,id FROM session_workers WHERE owner=?", (owner,)))
    calls = defaultdict(list)
    turns, queued, attempts = [], [], {}
    for action, intent, outcome in db.execute(
        "SELECT id,intent,outcome FROM external_actions WHERE session_id=? ORDER BY id", (owner,)
    ):
        data = json.loads(intent)
        kind = data.get("kind")
        if kind not in ("turn", "continue_turn", "queued_turn", "agent_turn"):
            continue
        status = json.loads(outcome).get("status") if outcome is not None else None
        entry = {"action": action, "outcome": status}
        if kind == "queued_turn":
            queued.append(entry)
            continue
        if kind in ("turn", "continue_turn"):
            turns.append(dict(entry, kind=kind, parent=data.get("parent_id")))
            continue
        agent = data.get("executor")
        attempts[action] = dict(entry, agent=agent, parent=data.get("parent_id"))
        call = data.get("tool_call_id")
        if agent in workers and call:
            calls[workers[agent], call].append(action)
    return owner, turns, queued, attempts, calls


def records(files, issues):
    for path in files:
        with path.open("rb") as stream:
            for line in stream:
                try:
                    record = json.loads(line)
                    spans, fields = record.get("spans", []), record["fields"]
                    if (not isinstance(spans, list) or not all(isinstance(s, dict) for s in spans)
                            or not isinstance(fields.get("event"), str)):
                        raise ValueError
                except (ValueError, KeyError, TypeError, AttributeError):
                    issues["invalid_records"] += 1
                    continue
                yield spans, fields


def count(value):
    return type(value) is int and value >= 0


CONTEXT_BYTES = ("required_json_bytes", "selected_history_json_bytes", "optional_context_json_bytes")
REQUIRED_PARTS = ("system_bytes", "project_bytes", "team_bytes", "control_bytes",
                  "tool_description_bytes", "tool_schema_bytes", "goal_bytes",
                  "current_turn_bytes", "tool_result_bytes", "envelope_and_retained_bytes")


def required_parts(prepared):
    parts = {key: prepared.get(key) for key in REQUIRED_PARTS}
    total = prepared.get('required_json_bytes')
    if count(total) and all(map(count, parts.values())) and sum(parts.values()) == total:
        return parts
    return {}


PAUSE_REASONS = ("repeated_source_coverage", "unchanged_diagnostics", "unchanged_team",
                 "incomplete_stop", "stalled", "index_unavailable")


def prefix_sample(step):
    p = step.get('request_prefix', {})
    if p.get('adapter') not in ('chat', 'responses') or not count(p.get('body_bytes')):
        return {}
    result = dict(adapter=p['adapter'], body_bytes=p['body_bytes'])
    if (count(p.get('previous_bytes')) and count(p.get('shared_bytes'))
            and p['shared_bytes'] <= min(p['body_bytes'], p['previous_bytes'])
            and p.get('tools_change') in ('stable', 'order', 'selection', 'definitions')
            and isinstance(p.get('instructions_changed'), bool)):
        result.update({k: p[k] for k in ('previous_bytes', 'shared_bytes', 'tools_change', 'instructions_changed')})
    return result


class Metrics:
    def __init__(self):
        self.events = Counter()
        self.steps = defaultdict(dict)
        self.gates = Counter()
        self.pause_reasons = Counter()
        self.coverage = Counter()
        self.reads = Counter()
        self.ranges = set()
        self.duplicates = 0

    def observe(self, spans, fields):
        event = fields["event"]
        self.events[event] += 1
        if event in ("model_stream_completed", "context_usage", "context_prepared", "request_prefix",
                     "step_tool", "model_step_finished"):
            context = {s.get("name"): s for s in spans if isinstance(s.get("name"), str)}
            key = (context.get("run", {}).get("run_id"), context.get("turn", {}).get("turn_id"),
                   fields.get('request_index') if event == 'step_tool' else
                   context.get("model_step", {}).get("request_index"))
            if not (isinstance(key[0], str) and key[0] and count(key[1]) and count(key[2])):
                self.events["unkeyed_steps"] += 1
                return
            step = self.steps[key]
            if event == 'step_tool':
                kind = fields.get('kind')
                if kind not in ('read', 'read_batch', 'grep', 'glob', 'symbols', 'write', 'edit', 'apply_patch',
                                'tool_search', 'tool_list', 'shell', 'exec', 'process_wait', 'process_output',
                                'agent_start', 'agent_wait', 'agent_status', 'team_board', 'team_receive',
                                'session_goal', 'question'):
                    kind = 'other'
                action = fields.get('action')
                if kind == 'session_goal' and action in ('get', 'checks', 'start', 'revise', 'progress',
                                                         'verify', 'complete', 'continue', 'blocked'):
                    kind += '.' + action
                ok, size = fields.get('ok'), fields.get('result_bytes')
                step.setdefault('tools', []).append(dict(kind=kind, ok=ok if isinstance(ok, bool) else None,
                                                         result_bytes=size if count(size) else None))
            elif event in step:
                self.duplicates += 1
                if step[event] != fields:
                    step[event] = {}  # Conflicting records cannot supply a measurement.
            else:
                step[event] = fields
        elif event == "completion_gate":
            decision = fields.get("decision")
            if decision not in ("continue", "pause", "replan", "ready_to_commit",
                                "verified_complete", "no_active_assignment"):
                decision = "unknown"
            self.gates[decision] += 1
            if decision == "pause":
                reason = fields.get("reason")
                self.pause_reasons[reason if reason in PAUSE_REASONS else "unknown"] += 1
        elif event == "tool_started" and spans:
            tool = spans[-1].get("tool")
            if tool in ("read", "read_batch"):
                self.reads[tool] += 1
        elif event == "read_requested":
            path = fields.get("path")
            start, end = fields.get("start_line", 1), fields.get("end_line")
            if isinstance(path, str) and path and count(start) and (end is None or count(end)):
                self.ranges.add((path, start, end))
                self.reads["ranges"] += 1
        elif event == "source_coverage":
            lines, new = fields.get("lines"), fields.get("new_lines")
            if count(lines) and count(new) and lines >= new:
                self.coverage.update({"samples": 1, "lines": lines, "repeated_lines": lines - new,
                                      "fully_repeated": int(lines > 0 and new == 0)})
        elif event == "duplicate_reads_collapsed" and count(fields.get("omitted")):
            self.events["omitted"] += fields["omitted"]

    def report(self):
        sums, samples = Counter(), Counter()
        responses = 0
        changes = Counter()
        for step in self.steps.values():
            stream = step.get("model_stream_completed", {})
            usage = step.get("context_usage", {})
            prepared = step.get("context_prepared", {})
            if "model_stream_completed" in step or "context_usage" in step:
                responses += 1
            values = {
                "input_tokens": stream.get("input_tokens", usage.get("actual_input_tokens")),
                "cached_input_tokens": usage.get("cached_input_tokens"),
                "output_tokens": stream.get("output_tokens"),
                "cost_microusd": usage.get("cost_microusd"),
                **{name: prepared.get(name) for name in CONTEXT_BYTES},
                **required_parts(prepared),
                "estimated_input_tokens": prepared.get(
                    "estimated_input_tokens", usage.get("estimated_input_tokens")),
            }
            prefix = prefix_sample(step)
            if 'shared_bytes' in prefix:
                changes[prefix['tools_change']] += 1
                values.update(shared_bytes=prefix['shared_bytes'], paired_body_bytes=prefix['body_bytes'],
                              instructions_changed=int(prefix['instructions_changed']))
                actual, cached = values['input_tokens'], values['cached_input_tokens']
                if count(actual) and count(cached) and cached <= actual:
                    values.update(paired_input_tokens=actual, paired_cached_tokens=cached)
            for name, value in values.items():
                if count(value):
                    sums[name] += value
                    samples[name] += 1

        def measurement(name):
            return {"observed_sum": sums.get(name), "samples": samples[name]}

        e = self.events
        return {
            "http_started": e.get("model_http_started"),
            "responses": responses or None,
            "provider": {k: measurement(k) for k in (
                "input_tokens", "cached_input_tokens", "output_tokens", "cost_microusd")},
            "estimated_input_tokens": measurement("estimated_input_tokens"),
            "context_bytes": {name: measurement(name) for name in CONTEXT_BYTES},
            "required_parts": {name: measurement(name) for name in REQUIRED_PARTS},
            "prefix": dict(tools=changes or None, **{name: measurement(name) for name in (
                'shared_bytes', 'paired_body_bytes', 'instructions_changed',
                'paired_input_tokens', 'paired_cached_tokens')}),
            "context_reductions": e.get("turn_context_reduced"),
            "read_calls": self.reads.get("read"),
            "read_batch_calls": self.reads.get("read_batch"),
            "read_ranges": self.reads.get("ranges"),
            "repeated_ranges": self.reads["ranges"] - len(self.ranges) if self.ranges else None,
            "collapsed_reads": e.get("omitted"),
            "source_coverage": self.coverage or None,
            "gate_decisions": self.gates or None,
            "pause_reasons": self.pause_reasons or None,
            "unkeyed_step_events": e["unkeyed_steps"],
            "duplicate_step_events": self.duplicates,
        }


def analyze(root, number):
    uri = (root / "sessions.sqlite3").resolve().as_uri() + "?mode=ro"
    with closing(sqlite3.connect(uri, uri=True)) as db:
        db.execute("BEGIN")
        owner, turns, queued, attempts, calls = journal(db, number)
    files = sorted(root.glob("agentor.*.jsonl")) or sorted((root / "logs").glob("agentor.*.jsonl"))
    coordinator = Metrics()
    workers = {action: Metrics() for action in attempts}
    issues = Counter()
    for spans, fields in records(files, issues):
        # The outer tool is the dispatch; an inner tool belongs to the worker.
        sessions = [(i, s.get("session_id")) for i, s in enumerate(spans)
                    if s.get("name") == "runtime_session"]
        if not sessions or sessions[0][1] != owner:
            continue
        if len(sessions) == 1:
            coordinator.observe(spans, fields)
            continue
        i, worker = sessions[-1]
        call = next((s.get("tool_call_id") for s in reversed(spans[:i]) if s.get("name") == "tool"), None)
        matches = calls.get((worker, call), []) if isinstance(call, str) and isinstance(worker, str) else []
        if len(matches) != 1:
            issues["unmatched_worker_events"] += 1
            continue
        workers[matches[0]].observe(spans, fields)
    return {
        "session": number, "log_files": len(files), "issues": issues,
        "coordinator": {"turns": turns, "queued_turns": queued, **coordinator.report()},
        "attempts": [{**entry, **workers[action].report()} for action, entry in attempts.items()],
    }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path, help=".agentor/local directory or extracted snapshot")
    parser.add_argument("--session", required=True, type=int, help="catalog number")
    args = parser.parse_args()
    try:
        print(json.dumps(analyze(args.root, args.session), indent=2))
    except (OSError, sqlite3.Error, ValueError, TypeError, AttributeError) as exc:
        parser.error(f"cannot read requested session or journal ({type(exc).__name__})")
