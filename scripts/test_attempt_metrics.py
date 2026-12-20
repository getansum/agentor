import json
import unittest
from unittest.mock import patch

from attempt_metrics import REQUIRED_PARTS, analyze, latest


class AttemptMetricsTest(unittest.TestCase):
    def setUp(self):
        self.events = []
        self.parents = {}
        self.start(1, 0, 'turn')
        self.start(2, 1, 'model_step', request_index=1)
        self.start(3, 1, 'tool', tool='agent_start')
        self.start(4, 3, 'runtime_session')
        self.start(5, 4, 'turn')
        self.start(6, 5, 'model_step', request_index=1)
        self.start(7, 5, 'model_step', request_index=2)

    def start(self, op, parent, kind, **fields):
        self.parents[op] = parent
        self.emit(op, 'operation_started', kind=kind, **fields)

    def emit(self, op, name, **fields):
        self.events.append(dict(operation=op, parent=self.parents[op], name=name,
                                elapsed_us=len(self.events), fields=fields))

    @patch('attempt_metrics.subprocess.check_output')
    def test_latest_public_report_only(self, command):
        command.return_value = b'{"events":[]}'
        self.assertEqual(analyze(latest('agentor', '.'))['turns'], [])
        command.assert_called_once_with(['agentor', 'diagnostics', 'show'], cwd='.', env=None, timeout=30)
        command.return_value = b'{"fields":{}}'
        with self.assertRaises(ValueError):
            latest('agentor', '.')

    def test_parts_require_consistent_complete_step(self):
        fields = dict.fromkeys(REQUIRED_PARTS, 0)
        fields['system_bytes'] = 9
        for _ in range(2):
            self.emit(2, 'context_prepared', required_json_bytes=9, **fields)
        self.emit(6, 'context_prepared', required_json_bytes=10, **fields)
        fields['system_bytes'] = 'private'
        self.emit(7, 'context_prepared', required_json_bytes=9, **fields)
        a, b = analyze(self.events)['turns']
        self.assertEqual(a['duplicate_step_events'], 1)
        self.assertEqual(a['required_parts']['system_bytes'], {'observed_sum': 9, 'samples': 1})
        self.assertEqual(a['required_parts']['team_bytes'], {'observed_sum': 0, 'samples': 1})
        self.assertNotIn('private', json.dumps(b))
        for item in b['required_parts'].values():
            self.assertEqual(item, {'observed_sum': None, 'samples': 0})

    def test_prefix_and_cache_use_only_matching_steps(self):
        sample = dict(adapter='chat', body_bytes=110, previous_bytes=100, shared_bytes=70,
                      tools_change='order', instructions_changed=False, extra='secret')
        self.emit(6, 'context_usage', actual_input_tokens=20, cached_input_tokens=5)
        for op in (6, 6, 7):
            self.emit(op, 'request_prefix', **sample)
        self.emit(2, 'request_prefix', **dict(sample, shared_bytes=101))
        self.emit(2, 'context_usage', actual_input_tokens=40, cached_input_tokens=0)
        result = analyze(self.events)
        self.assertNotIn('secret', json.dumps(result))
        a, b = (turn['prefix'] for turn in result['turns'])
        self.assertEqual(b['shared_bytes'], {'observed_sum': 140, 'samples': 2})
        self.assertEqual(b['paired_cached_tokens'], {'observed_sum': 5, 'samples': 1})
        self.assertEqual(b['tools'], {'order': 2})
        self.assertIsNone(a['paired_cached_tokens']['observed_sum'])

    def test_interleaved_nested_turns_and_partial_usage(self):
        self.emit(6, 'model_stream_completed', input_tokens=10, output_tokens=2)
        self.emit(2, 'model_stream_completed', input_tokens=3)
        self.emit(4, 'model_stream_completed', input_tokens=9999)
        self.emit(6, 'context_usage', actual_input_tokens=10, cached_input_tokens=0,
                  cost_microusd=25, estimated_input_tokens=100)
        self.emit(7, 'model_stream_completed', input_tokens=11)
        self.emit(2, 'context_usage', estimated_input_tokens=90, cached_input_tokens=-1)
        a, b = analyze(self.events)['turns']
        self.assertEqual((a['operation'], b['operation']), (1, 5))
        self.assertEqual(a['provider']['input_tokens']['observed_sum'], 3)
        self.assertEqual(b['responses'], 2)
        self.assertEqual(b['provider']['input_tokens']['observed_sum'], 21)
        self.assertEqual(b['provider']['cost_microusd'], {'observed_sum': 25, 'samples': 1})
        self.assertEqual(b['provider']['cached_input_tokens']['observed_sum'], 0)
        self.assertIsNone(a['provider']['cached_input_tokens']['observed_sum'])

    def test_reads_and_invalid_records(self):
        self.start(8, 5, 'tool', tool='read')
        self.emit(8, 'tool_started')
        self.emit(8, 'source_coverage', lines=10, new_lines=3)
        self.emit(5, 'completion_gate', decision='replan', reason='private')
        self.emit(5, 'turn_context_reduced', reduced=4)
        self.emit(5, 'duplicate_reads_collapsed', omitted=2)
        self.events.append({'name': 'invalid'})
        result = analyze(self.events)
        self.assertEqual(result['issues']['invalid_records'], 1)
        self.assertNotIn('private', json.dumps(result))
        turn, = result['turns']
        self.assertEqual(turn['read_calls'], 1)
        self.assertEqual(turn['source_coverage']['repeated_lines'], 7)
        self.assertEqual(turn['gate_decisions'], {'replan': 1})
        self.assertEqual((turn['context_reductions'], turn['collapsed_reads']), (1, 2))

    def test_pauses_without_model_step_and_prepared_bytes(self):
        self.emit(5, 'completion_gate', decision='pause', reason='unchanged_team')
        self.emit(5, 'completion_gate', decision='pause')
        self.emit(1, 'completion_gate', decision='pause', reason='private')
        self.emit(1, 'completion_gate', decision='pause', reason='incomplete_stop')
        self.emit(6, 'context_prepared', required_json_bytes=10,
                  selected_history_json_bytes=0, optional_context_json_bytes=4)
        self.emit(7, 'context_prepared', required_json_bytes=8)
        self.emit(2, 'context_prepared', required_json_bytes=-1, optional_context_json_bytes=True)
        a, b = analyze(self.events)['turns']
        self.assertEqual(b['pause_reasons'], {'unchanged_team': 1, 'unknown': 1})
        self.assertEqual(a['pause_reasons'], {'incomplete_stop': 1, 'unknown': 1})
        self.assertEqual(b['context_bytes'], {
            'required_json_bytes': {'observed_sum': 18, 'samples': 2},
            'selected_history_json_bytes': {'observed_sum': 0, 'samples': 1},
            'optional_context_json_bytes': {'observed_sum': 4, 'samples': 1},
        })
        for field in a['context_bytes'].values():
            self.assertEqual(field, {'observed_sum': None, 'samples': 0})


if __name__ == '__main__':
    unittest.main()
