"""Run after `cargo build -p agentor` on Windows: python scripts/windows_team_replay.py.

Only the OpenAI-compatible SSE provider is scripted. Each generator represents
one conversation and resumes with the CLI's actual result for its last call.
"""

import http.server
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import threading
import traceback


TASK = 'Implement Double and Triple in parallel, review and test their composition.'
DONE = 'Both functions reviewed and verified.'
FACTORS = {'Double': 2, 'Triple': 3}
SPEC = 'Double multiplies by 2. Triple multiplies by 3.'
PROMPTS = {
    'lead': TASK,
    'research': 'Read spec.txt and report the required factors.',
    'draft': 'Find the first factor in spec.txt.',
    'review': 'Review both published PowerShell functions against the spec.',
    **{name: f'Implement {name} in {name}.ps1 using factor {n}.'
       for name, n in FACTORS.items()},
}


def source(name, factor):
    return f'function {name}([int]$x) {{ $x * {factor} }}\n'


def start_goal(role):
    started = yield 'session_goal', dict(action='start', outcome=PROMPTS[role])
    return {key: started['goal'][key] for key in ('id', 'revision')}


def finish_goal(ref, evidence, **proof):
    verified = yield 'session_goal', dict(action='verify', passed=True, evidence=evidence,
                                         coverage=[evidence], **proof, **ref)
    assert verified['goal']['verification']['passed'], verified
    yield 'session_goal', dict(action='complete', **ref)


def worker(role, barrier):
    yield 'tool_search', dict(names=['team_members'])
    if role in FACTORS:
        path = f'{role}.ps1'
        read = yield 'read', dict(path=path, for_edit=True)
        assert read['text'] == source(role, 0), read
        edit = yield 'edit', dict(path=path, snapshot_id=read['snapshot_id'],
                                  changes=[{'old': '* 0', 'new': f'* {FACTORS[role]}'}])
        assert edit['status'] == 'edited', edit
        # Neither worker can finish until both isolated edits have succeeded.
        barrier.wait(timeout=20)
        body = f'{role} ready for publication.'
    else:
        ref = yield from start_goal(role)
        item = 'research' if role == 'draft' else role
        claimed = yield 'team_claim', dict(item=item)
        assert claimed['claimed'], claimed
        spec = yield 'read', dict(path='spec.txt')
        assert spec['lines'][0]['text'] == SPEC, spec
        sources = [dict(path='spec.txt', line=1, quote=SPEC)]
        body = 'Double multiplies by 2.' if role == 'draft' else SPEC
        if role == 'review':
            for name, n in FACTORS.items():
                read = yield 'read', dict(path=f'{name}.ps1')
                assert read['lines'][0]['text'] == source(name, n).rstrip(), read
                sources.append(dict(path=f'{name}.ps1', line=1, quote=read['lines'][0]['text']))
            body = 'Both published functions match spec.txt.'
        submitted = yield 'team_submit', dict(item=item, artifacts=[body])
        assert submitted['status'] == 'submitted', submitted
    members = yield 'team_members', {}
    assert members['self'] == role, members
    sent = yield 'team_send', dict(to=members['coordinator'], body=body)
    assert sent['sent'], sent
    if role not in FACTORS:
        yield from finish_goal(ref, body, sources=sources)
    if role == 'review':
        # agent_wait must still deliver the verified evidence after an empty Stop.
        return ''
    return body


def wait_for(role):
    result = yield 'agent_wait', dict(id=role)
    assert not result['stale'] and result['attempt']['id'] and result['reply'], result
    if role in FACTORS:
        assert result['work']['ready'], result
    return result['reply']


def research(role, replies):
    work = dict(id=role, expected_result=PROMPTS[role], requirement='research')
    added = yield 'team_add', work
    assert added['requirement'] == 'research', added
    if role == 'research':
        yield 'agent_start', dict(id='draft', prompt=PROMPTS['draft'])
        replies['draft'] = yield from wait_for('draft')
        board = yield 'team_board', {}
        assert board['items'][0]['artifacts'] == [replies['draft']]
        assert 'Triple' not in replies['draft']
        retry = yield 'team_rework', dict(item=role, id='draft')
        assert retry['status'] == 'ready', retry
    yield 'agent_start', dict(id=role, prompt=PROMPTS[role])
    reply = yield from wait_for(role)
    board = yield 'team_board', {}
    item = next(i for i in board['items'] if i['id'] == role)
    assert item['status'] == 'submitted' and item['artifacts'] == [reply], item
    accepted = yield 'team_accept', dict(item=role, id=role)
    assert accepted['status'] == 'completed', accepted
    return reply


def coordinator(root):
    ref = yield from start_goal('lead')
    yield 'tool_search', dict(names=['team_add', 'team_accept', 'team_rework', 'agent_publish', 'agent_accept'])
    replies = {}
    replies['research'] = yield from research('research', replies)
    for role in FACTORS:
        item = f'implement-{role}'
        added = yield 'team_add', dict(id=item, expected_result=PROMPTS[role], dependencies=['research'])
        assert added['requirement'] == 'implementation', added
        yield 'agent_start', dict(id=role, prompt=PROMPTS[role], item=item, paths=[f'{role}.ps1'])
    for role in FACTORS:
        replies[role] = yield from wait_for(role)
        assert (root / f'{role}.ps1').read_text() == source(role, 0)
    for role in FACTORS:
        published = yield 'agent_publish', dict(id=role)
        assert published['work']['change_set'], published
    replies['review'] = yield from research('review', replies)

    # All messages fit one FIFO batch, but the coders may finish in either order.
    received = yield 'team_receive', dict(batch=True)
    assert received['remaining'] == 0 and len(received['messages']) == len(replies), received
    assert {m['from']: m['body'] for m in received['messages']} == replies, received

    script = '''$ErrorActionPreference = 'Stop'
. ./Double.ps1
. ./Triple.ps1
if ((Double 4) -ne 8 -or (Triple 4) -ne 12 -or (Triple (Double 4)) -ne 24) { exit 1 }
'''
    check = yield 'shell', dict(script=script)
    assert check['exit_code'] == 0, check
    for role in FACTORS:
        accepted = yield 'agent_accept', dict(id=role)
        assert accepted['published'], accepted
    board = yield 'team_board', {}
    assert all(item['status'] == 'completed' for item in board['items']), board
    assert {item['assignee']: item['requirement'] for item in board['items']} == {
        'research': 'research', 'review': 'research', **dict.fromkeys(FACTORS, 'implementation')
    }, board
    # Acceptance advances the goal's check boundary. Verify the accepted state.
    final_check = yield 'shell', dict(script=script)
    assert final_check['exit_code'] == 0, final_check
    checks = yield 'session_goal', dict(action='checks')
    check_id = checks['checks'][0]['id']
    evidence = 'Review passed; Double 4 = 8, Triple 4 = 12, Triple (Double 4) = 24.'
    yield from finish_goal(ref, evidence, check_ids=[check_id])
    return DONE


class Provider(http.server.ThreadingHTTPServer):
    def __init__(self, root):
        super().__init__(('127.0.0.1', 0), Handler)
        self.barrier = threading.Barrier(2)
        self.sessions = {role: worker(role, self.barrier) for role in PROMPTS if role != 'lead'}
        self.sessions['lead'] = coordinator(root)
        self.calls = {}
        self.errors = []

    def respond(self, request):
        messages = request['messages']
        prompt, = [m['content'] for m in messages if m['role'] == 'user']
        # The worker prompt includes the coordinator goal before its assignment.
        role, = [key for key, text in PROMPTS.items() if prompt.endswith(text)]
        tools = {t['function']['name'] for t in request['tools']}
        if role in ('draft', 'research', 'review'):
            assert not tools.intersection({'write', 'edit', 'shell', 'exec', 'agent_start'}), tools
        step = self.calls.get(role, 0)
        result = None
        if step:
            call_id = f'{role}_{step}'
            result = json.loads(next(m['content'] for m in messages if m.get('tool_call_id') == call_id))
            assert 'error' not in result, (call_id, result)
        try:
            name, args = self.sessions[role].send(result)
        except StopIteration as stop:
            del self.sessions[role]
            return {'content': stop.value}, 'stop'
        assert name in tools, (role, name, tools)
        self.calls[role] = step + 1
        call_id = f'{role}_{step + 1}'
        print(call_id, name, args.get('action', ''), flush=True)
        function = dict(name=name, arguments=json.dumps(args))
        return {'tool_calls': [dict(index=0, id=call_id, type='function', function=function)]}, 'tool_calls'


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        try:
            request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
            delta, finish = self.server.respond(request)
        except Exception:
            self.server.errors.append(traceback.format_exc())
            self.server.barrier.abort()
            self.send_error(400, 'Unexpected replay request')
            return
        chunk = {'choices': [dict(index=0, delta=delta, finish_reason=finish)]}
        body = f'data: {json.dumps(chunk)}\n\ndata: [DONE]\n\n'.encode()
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def run(home):
    exe = Path(__file__).resolve().parents[1] / 'target/debug/agentor.exe'
    root = home / 'workspace'
    root.mkdir()
    (root / 'spec.txt').write_text(SPEC)
    for name in FACTORS:
        (root / f'{name}.ps1').write_bytes(source(name, 0).encode())
    env = dict(os.environ, HOME=str(home), USERPROFILE=str(home), NO_PROXY='127.0.0.1',
               AGENTOR_LOG='info')
    env.pop('AGENTOR_LOG_DIR', None)
    trust = ['--trust-db', home / 'trust.sqlite3']
    subprocess.run([exe, 'workspace', 'trust-set', *trust, '--confirm', 'trusted'],
                   cwd=root, env=env, check=True, timeout=15)
    with Provider(root) as server:
        config = home / 'config.toml'
        config.write_text(f'''[defaults]
model='fixture/default'
[providers.fixture]
type='openai-compatible'
base_url='http://127.0.0.1:{server.server_port}/v1'
api_key='fixture'
[providers.fixture.models.default]
id='fixture'
''')
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            cli = subprocess.run([exe, '--config', config, *trust, '--mode', 'bypass'],
                                 cwd=root, env=env, input=f'{TASK}\n/exit\n'.encode(),
                                 capture_output=True, timeout=90)
        finally:
            server.shutdown()
        if server.errors:
            raise AssertionError('\n'.join(server.errors))
        assert cli.returncode == 0 and DONE.encode() in cli.stdout, (cli.stdout[-1500:], cli.stderr)
        assert not server.sessions, server.sessions.keys()
    for name, n in FACTORS.items():
        assert (root / f'{name}.ps1').read_text() == source(name, n)
    # The goal transition is committed only when the final assistant reply stops.
    db = sqlite3.connect(root / '.agentor/local/sessions.sqlite3')
    try:
        goals = [json.loads(row[0]).get('goal') for row in db.execute('SELECT payload FROM sessions')]
    finally:
        db.close()
    for role in ('lead', 'draft', 'research', 'review'):
        saved, = [goal for goal in goals if goal and goal['spec']['outcome'] == PROMPTS[role]]
        assert saved['status'] == 'completed' and saved['verification']['passed'], saved
    events = [json.loads(line)['fields'] for path in (root / '.agentor/local/logs').glob('*.jsonl')
              for line in path.read_text(encoding='utf-8').splitlines()]
    assert sum(e.get('event') == 'worker_outcome' for e in events) == 5
    assert sum(e.get('received', 0) for e in events if e.get('event') == 'team_operation') == 5
    assert any(e.get('event') == 'tool_catalog' and e.get('automatic') for e in events)
    print('PASS:', DONE)


if __name__ == '__main__':
    if not __debug__:
        raise RuntimeError('This test requires Python assertions enabled')
    temp = Path(tempfile.gettempdir()) / 'opencode'
    temp.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=temp) as directory:
        run(Path(directory))
