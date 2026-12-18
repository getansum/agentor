"""Run one isolated B3 CLI repair. Offline unless --live is explicit."""
import argparse
from collections import Counter
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import time

from attempt_metrics import Metrics, prefix_sample, records, required_parts
from windows_team_replay import Provider, debug_binary


SPEC = 'Use defaults.json. Override EU retries to 5. Keep every other value unchanged.\n'
DEFAULTS = {'eu': {'retries': 2, 'timeout': 15}, 'us': {'retries': 3, 'timeout': 20}}
EXPECTED = {'eu': {'retries': 5, 'timeout': 15}, 'us': {'retries': 3, 'timeout': 20}}
PROMPT = ('Repair only active.json following spec.txt. Use file tools only, no commands or delegation. '
          'Re-read the saved file, compare all values with the specification and report briefly.')


def seed(root):
    (root / 'spec.txt').write_bytes(SPEC.encode())
    for name in ('defaults.json', 'active.json'):
        (root / name).write_bytes(json.dumps(DEFAULTS).encode())


def valid(root):
    try:
        return (all(not (root / name).is_symlink() for name in ('active.json', 'defaults.json', 'spec.txt'))
                and (root / 'spec.txt').read_bytes() == SPEC.encode()
                and (root / 'defaults.json').read_bytes() == json.dumps(DEFAULTS).encode()
                and json.loads((root / 'active.json').read_bytes()) == EXPECTED
                and not {p.name for p in root.iterdir()} - {'active.json', 'defaults.json', 'spec.txt', '.agentor'})
    except (OSError, ValueError):
        return False


def json_size(value):
    size = len(json.dumps(value, ensure_ascii=False, separators=(',', ':')).encode())
    return size - 2 if isinstance(value, str) else size


def first_request_costs(request, sections):
    """Offline fixture only: split the actual system message using this binary's section lengths."""
    system = request['messages'][0]['content'].encode()
    prompt = {}
    offset = 0
    for section in sections:
        if offset:
            if system[offset:offset + 2] != b'\n\n':
                raise ValueError('Unexpected prompt separator')
            offset += 2
        end = offset + section['bytes']
        prompt[section['name']] = json_size(system[offset:end].decode())
        offset = end
    if offset != len(system):
        raise ValueError('Unexpected fixture prompt length')
    prompt['separators'] = json_size(request['messages'][0]['content']) - sum(prompt.values())
    tools = {}
    for tool in request['tools']:
        fn = tool['function']
        description = json_size(fn.get('description') or '')
        schema = json_size(fn['parameters'])
        tools[fn['name']] = dict(description=description, schema=schema, total=description + schema)
    return dict(system=prompt, tools=dict(sorted(tools.items(), key=lambda item: -item[1]['total'])))


class Repair(Provider):
    def respond(self, request):
        step = len(self.calls)
        if step == 0:
            self.costs = first_request_costs(request, self.sections)
        self.calls[step] = True
        if step == 5:
            return {'content': 'Verified.'}, 'stop'
        name = 'read'
        args = {'path': 'active.json'}
        if step < 2:
            args['path'] = ['spec.txt', 'defaults.json'][step]
        elif step == 2:
            args['for_edit'] = True
        elif step == 3:
            name = 'write'
            snapshot = json.loads(request['messages'][-1]['content'])['snapshot_id']
            args.update(snapshot_id=snapshot, text=json.dumps(EXPECTED))
        fn = dict(name=name, arguments=json.dumps(args))
        return {'tool_calls': [dict(index=0, id=f'call_{step}', type='function', function=fn)]}, 'tool_calls'


def measure(logs):
    metrics = Metrics()
    issues = Counter()
    model = window = None
    for spans, fields in records(sorted(logs.glob('*.jsonl')), issues):
        metrics.observe(spans, fields)
        if fields['event'] == 'context_prepared':
            window = fields.get('window_tokens')
        if fields['event'] == 'model_http_started':
            model = fields.get('model')
    # Use the same run/turn/request keys as the aggregate, not event arrival order.
    steps = []
    for (_, turn, index), step in sorted(metrics.steps.items()):
        usage = step.get('context_usage', {})
        prepared = step.get('context_prepared', {})
        stream = step.get('model_stream_completed', {})
        steps.append(dict(turn=turn, request=index, tools=step.get('tools', []),
                          model_ms=step.get('model_step_finished', {}).get('elapsed_ms'),
                          output_tokens=stream.get('output_tokens'), cost_microusd=usage.get('cost_microusd'),
                          required_bytes=prepared.get('required_json_bytes'),
                          required_parts=required_parts(prepared) or None,
                          prefix=prefix_sample(step) or None,
                          history_bytes=prepared.get('selected_history_json_bytes'),
                          optional_bytes=prepared.get('optional_context_json_bytes'),
                          estimated_input_tokens=prepared.get('estimated_input_tokens'),
                          actual_input_tokens=stream.get('input_tokens', usage.get('actual_input_tokens')),
                          cached_input_tokens=usage.get('cached_input_tokens')))
    return dict(model=model, window_tokens=window, steps=steps, issues=issues, **metrics.report())


def execute(binary, home, root, config=None):
    logs = home / 'logs'
    env = dict(os.environ, AGENTOR_LOG='debug', AGENTOR_LOG_DIR=str(logs))
    cmd = [binary, '--mode', 'read-write', '--no-delegate']
    if config:
        cmd.extend(['--config', config])
        env.update(HOME=str(home), USERPROFILE=str(home), NO_PROXY='127.0.0.1')
    start = time.monotonic()
    try:
        result = subprocess.run(cmd, input=(PROMPT + '\n/exit\n').encode(), cwd=root,
                                env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=180)
        status = result.returncode
    except subprocess.TimeoutExpired:
        status = 'timeout'
    elapsed = round(time.monotonic() - start, 3)
    return dict(scenario='regional-config-v1', live=config is None, exit=status,
                elapsed_seconds=elapsed, files_valid=valid(root), metrics=measure(logs))


def run(binary, live):
    with tempfile.TemporaryDirectory() as directory:
        home = Path(directory).resolve()
        root = home / 'project'
        root.mkdir()
        seed(root)
        if live:
            return execute(binary, home, root)
        with Repair(root) as server:
            config = home / 'fixture.toml'
            config.write_text(f'''[defaults]
model='fixture/default'
[providers.fixture]
type='openai-compatible'
base_url='http://127.0.0.1:{server.server_port}/v1'
api_key='fixture'
[providers.fixture.models.default]
id='fixture'
context_window=128000
''')
            inspection = subprocess.check_output(
                [binary, 'prompt', 'inspect', '--config', config], cwd=root,
                env=dict(os.environ, HOME=str(home), USERPROFILE=str(home)), timeout=30)
            server.sections = json.loads(inspection)['sections']
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                report = execute(binary, home, root, config)
            finally:
                server.shutdown()
            if server.errors or len(server.calls) != 6:
                raise RuntimeError('Unexpected fixture request sequence')
            report['metrics']['first_request_bytes'] = server.costs
            return report


def binary_sha256(binary):
    digest = hashlib.sha256()
    with binary.open('rb') as source:
        for block in iter(lambda: source.read(1024 * 1024), b''):
            digest.update(block)
    return digest.hexdigest()


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--live', action='store_true', help='Use configured default model; may incur charges')
    parser.add_argument('--binary', type=Path, default=debug_binary())
    args = parser.parse_args()
    binary = args.binary.resolve()
    digest = binary_sha256(binary)
    report = run(binary, args.live)
    report['binary_sha256'] = digest
    print(json.dumps(report, indent=2))
    if report['exit'] != 0 or not report['files_valid'] or not report['metrics']['responses']:
        raise SystemExit(1)
