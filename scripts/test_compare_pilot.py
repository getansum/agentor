import unittest
from unittest.mock import patch

import compare_pilot as pilot


def sample():
    return dict(scenario='regional-config-v1', exit=0, files_valid=True, elapsed_seconds=1,
                metrics=dict(responses=2, model='fixture', window_tokens=128000, read_calls=1,
                             repeated_ranges=0, pause_reasons=None, issues={},
                             provider={'input_tokens': dict(observed_sum=10, samples=1),
                                       'cached_input_tokens': dict(observed_sum=0, samples=2),
                                       'output_tokens': dict(observed_sum=3, samples=2),
                                       'cost_microusd': dict(observed_sum=None, samples=0)},
                             context_bytes={'required_json_bytes': dict(observed_sum=70, samples=2)}))


class ComparisonTests(unittest.TestCase):
    def test_partial_usage_and_failed_runs(self):
        before = pilot.observation(sample())
        after = dict(before, required_json_bytes=42)
        summary = pilot.summarize([dict(before=before, after=after),
                                   dict(before=before, after=dict(after, success=False))])
        self.assertEqual(summary['successes'], {'before': 2, 'after': 1})
        self.assertEqual(summary['metrics']['input_tokens']['pairs'], 0)
        self.assertEqual(summary['metrics']['cached_input_tokens']['pairs'], 1)
        self.assertEqual(summary['metrics']['required_json_bytes']['delta']['median'], -28)

    def test_changed_model_disables_comparison(self):
        before = pilot.observation(sample())
        result = pilot.summarize([dict(before=before, after=dict(before, model='other'))])
        self.assertFalse(result['comparable'])
        self.assertEqual(result['metrics']['responses']['pairs'], 0)

    @patch('compare_pilot.binary_sha256', side_effect=lambda path: path)
    @patch('compare_pilot.run', return_value=sample())
    def test_order_and_duplicate_binary_guard(self, run, _digest):
        with self.assertRaises(ValueError):
            pilot.compare(dict(before='A', after='A'), True)
        pilot.compare(dict(before='A', after='B'), True)
        self.assertEqual([call.args[0] for call in run.call_args_list], list('ABBAAB'))
