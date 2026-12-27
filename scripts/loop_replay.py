"""Reproduce the P2.1 overlapping-read loop against the actual CLI, offline."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import threading

sys.dont_write_bytecode = True
from windows_team_replay import Provider, debug_binary, diagnostic_events, replay_environment


class RepeatingProvider(Provider):
    def respond(self, request):
        messages = request['messages']
        step = len(self.calls)
        assert step < 40, 'loop guard failed to pause'
        if step:
            call_id = f'call_{step - 1}'
            content = next(m['content'] for m in messages if m.get('tool_call_id') == call_id)
            if content.startswith('{'):
                last, _ = json.JSONDecoder().raw_decode(content)
                assert 'error' not in last, (call_id, last)
            else:
                assert content.startswith(('read "coding.rs"\n', 'read coding.rs\n', 'grep\n')), (call_id, content)
        if step == 0:
            name, args = 'session_goal', dict(action='start', outcome='Investigate acceptance')
        elif step % 2:
            # Same section, slightly different views.
            start, end = [(539, 610), (539, 605), (539, 610), (558, 602), (539, 609),
                          (539, 610), (565, 612), (565, 600), (539, 607), (563, 614),
                          (570, 611), (555, 611), (539, 596), (550, 613)][step // 2 % 14]
            name, args = 'read', dict(path='coding.rs', start_line=start, end_line=end)
        else:
            # New hits outside the repeated region defeat an exact-call guard.
            name, args = 'grep', dict(pattern=f'line {100 + step}', include='coding.rs')
        self.calls[step] = name
        fn = dict(name=name, arguments=json.dumps(args))
        return {'tool_calls': [dict(index=0, id=f'call_{step}', type='function', function=fn)]}, 'tool_calls'


def run(home):
    root = home / 'project'
    root.mkdir()
    (root / 'coding.rs').write_text(''.join(f'// line {i}\n' for i in range(1, 640)))
    exe = debug_binary()
    env = replay_environment(home)
    with RepeatingProvider(root) as server:
        config = home / 'config.toml'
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
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            result = subprocess.run([exe, '--config', config, '--mode', 'read-write'], cwd=root,
                                    env=env, input=b'Investigate acceptance\n/exit\n',
                                    capture_output=True, timeout=60)
        finally:
            server.shutdown()
        assert not server.errors, server.errors
        assert result.returncode == 0, (result.stdout, result.stderr)
        events = diagnostic_events(exe, root, env)
        decisions = [e['fields']['decision'] for e in events
                     if e['fields'].get('reason') == 'repeated_source_coverage']
        # Extending the range to 612 and 614 is real progress. Each extension
        # can start another replan cycle, but no pause until new lines run out.
        assert decisions[-2:] == ['replan', 'pause'], (decisions, result.stdout[-500:], result.stderr)
        assert len(server.calls) > 20 and decisions.count('pause') == 1
        assert any(e['name'] == 'source_coverage' for e in events)
        # Reopen the session; successful pause must leave the saved goal active.
        reopened = subprocess.run([exe, '--config', config, '--mode', 'read-write'],
                                  cwd=root, env=env, input=b'/goal\n/exit\n',
                                  capture_output=True, timeout=30, check=True)
        assert b'Goal #1 (revision 1, Active): Investigate acceptance' in reopened.stdout, reopened.stdout
        print(f'PASS: replan and pause after {len(server.calls)} model calls; goal remains active')


if __name__ == '__main__':
    if not __debug__:
        raise RuntimeError('Run with assertions enabled')
    temp = Path(tempfile.gettempdir()) / 'opencode'
    temp.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=temp) as directory:
        run(Path(directory))
