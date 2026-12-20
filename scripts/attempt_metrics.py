"""Report observed requests by turn in the latest Agentor diagnostics (see docs/metrics.md)."""

import argparse
import json
import subprocess
from collections import Counter, defaultdict
from pathlib import Path


def latest(binary, root, env=None):
    data = subprocess.check_output([binary, 'diagnostics', 'show'], cwd=root, env=env, timeout=30)
    report = json.loads(data)
    if not isinstance(report, dict) or not isinstance(report.get('events'), list):
        raise ValueError('Expected a diagnostics report')
    return report['events']


def records(events, issues):
    # Operations can interleave. Inherit only the nearest turn, request and tool.
    contexts = {0: {}}
    for event in events:
        if (not isinstance(event, dict) or not isinstance(event.get('fields'), dict)
                or not isinstance(event.get('name'), str) or not count(event.get('operation'))
                or not count(event.get('parent'))):
            issues['invalid_records'] += 1
            continue
        op, name, fields = event['operation'], event['name'], event['fields']
        if name == 'operation_started':
            if op in contexts:
                issues['invalid_records'] += 1
                continue
            context = contexts.get(event['parent'], {}).copy()
            kind = fields.get('kind')
            if kind == 'runtime_session':
                context = {}
            elif kind == 'turn':
                context = {'turn': op}
            elif kind == 'model_step':
                context['request'] = fields.get('request_index')
            elif kind == 'tool':
                context['tool'] = fields.get('tool')
            contexts[op] = context
        elif name != 'operation_closed':
            yield contexts.get(op, {}), name, fields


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
        self.duplicates = 0

    def observe(self, context, event, fields):
        self.events[event] += 1
        if event in ("model_stream_completed", "context_usage", "context_prepared", "request_prefix",
                     "step_tool", "model_step_finished"):
            key = (context.get('turn'), fields.get('request_index') if event == 'step_tool'
                   else context.get('request'))
            if not all(map(count, key)):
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
        elif event == "tool_started":
            tool = context.get('tool')
            if tool in ("read", "read_batch"):
                self.reads[tool] += 1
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
            "collapsed_reads": e.get("omitted"),
            "source_coverage": self.coverage or None,
            "gate_decisions": self.gates or None,
            "pause_reasons": self.pause_reasons or None,
            "unkeyed_step_events": e["unkeyed_steps"],
            "duplicate_step_events": self.duplicates,
        }


def analyze(events):
    turns = defaultdict(Metrics)
    issues = Counter()
    for context, name, fields in records(events, issues):
        if 'turn' in context:
            turns[context['turn']].observe(context, name, fields)
    return {'issues': issues, 'turns': [dict(operation=op, **metrics.report())
                                       for op, metrics in sorted(turns.items())]}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('root', type=Path, help='project directory')
    parser.add_argument('--binary', type=Path, help='Agentor CLI (default: agentor on PATH)')
    args = parser.parse_args()
    try:
        binary = args.binary.resolve() if args.binary else 'agentor'
        print(json.dumps(analyze(latest(binary, args.root)), indent=2))
    except (OSError, subprocess.SubprocessError, ValueError) as exc:
        parser.error(f"cannot read diagnostics ({type(exc).__name__})")
