import json
from pathlib import Path
import tempfile
import unittest

from pilot import DEFAULTS, EXPECTED, RepeatedRepair, first_request_costs, measure, run


class RepeatTests(unittest.TestCase):
    def test_offline_only(self):
        with self.assertRaises(ValueError):
            run(None, live=True, repeats=True)

    def test_references_must_keep_both_versions(self):
        def result(values):
            return dict(truncated=False, lines=[dict(path=name, text=json.dumps(data)) for name, data in
                        [('defaults.json', DEFAULTS), ('active.json', values)]])

        with RepeatedRepair(Path('.')) as server:
            server.searches = 2
            messages = [dict(role='tool', tool_call_id=f'call_{i}', content=json.dumps(data))
                        for i, data in [(2, dict(output_omitted=True, same_output_as_later_call='call_3')),
                                        (3, result(DEFAULTS)), (6, result(EXPECTED)), (7, result(EXPECTED))]]
            server.check_searches(dict(messages=messages), 8)
            self.assertEqual(server.omitted, 1)
            messages[0]['content'] = json.dumps(dict(output_omitted=True, same_output_as_later_call='call_7'))
            with self.assertRaises(ValueError):
                server.check_searches(dict(messages=messages), 8)
            messages[0]['content'] = json.dumps(result(DEFAULTS))
            messages[-1]['content'] = json.dumps(result(DEFAULTS))
            with self.assertRaises(ValueError):
                server.check_searches(dict(messages=messages), 8)


class TraceTests(unittest.TestCase):
    def test_step_order_batch_and_redaction(self):
        spans = [dict(name='run', run_id='private'), dict(name='turn', turn_id=1)]
        events = []
        for index in (2, 1):
            events.append(dict(spans=spans + [dict(name='model_step', request_index=index)],
                               fields=dict(event='model_stream_completed', input_tokens=index, output_tokens=5)))
        for kind, action in [('read', None), ('session_goal', 'verify'), ('session_goal', 'private'),
                             ('private', 'get')]:
            events.append(dict(spans=spans, fields=dict(event='step_tool', request_index=1, ok=False,
                               kind=kind, action=action, arguments='private', result_bytes=10)))
        with tempfile.TemporaryDirectory() as root:
            Path(root, 'events.jsonl').write_text('\n'.join(map(json.dumps, events)))
            report = measure(Path(root))
        self.assertNotIn('private', json.dumps(report))
        first, last = report['steps']
        self.assertEqual([t['kind'] for t in first['tools']],
                         ['read', 'session_goal.verify', 'session_goal', 'other'])
        self.assertFalse(first['tools'][0]['ok'])
        self.assertEqual(last['tools'], [])
        self.assertEqual(last['actual_input_tokens'], 2)
        self.assertEqual(report['responses'], 2)


class FirstRequestTests(unittest.TestCase):
    def test_utf8_boundaries_json_escaping_and_ranking(self):
        request = {'messages': [{'content': 'я\n\n"\n'}], 'tools': [
            {'function': {'name': 'small', 'parameters': {}}},
            {'function': {'name': 'big', 'description': 'я\n', 'parameters': {'x': 1}}},
        ]}
        costs = first_request_costs(request, [{'name': 'a', 'bytes': 2}, {'name': 'b', 'bytes': 2}])
        self.assertEqual(costs['system'], {'a': 2, 'b': 4, 'separators': 4})
        self.assertEqual(list(costs['tools']), ['big', 'small'])
        self.assertEqual(costs['tools']['big'], {'description': 4, 'schema': 7, 'total': 11})

    def test_reject_mismatched_inspection(self):
        with self.assertRaises(ValueError):
            first_request_costs({'messages': [{'content': 'unexpected'}]}, [{'name': 'a', 'bytes': 2}])
