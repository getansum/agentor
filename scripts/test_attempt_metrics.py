import json
import sqlite3
import tempfile
import unittest
from contextlib import closing
from pathlib import Path

from attempt_metrics import analyze


class AttemptMetricsTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.log = self.root / 'agentor.test.jsonl'
        with closing(sqlite3.connect(self.root / 'sessions.sqlite3')) as db:
            db.executescript('''
                CREATE TABLE session_catalog(id,number);
                INSERT INTO session_catalog VALUES ('owner',12);
                CREATE TABLE session_workers(owner,agent,id);
                INSERT INTO session_workers VALUES ('owner','editor','worker');
                CREATE TABLE external_actions(id,session_id,intent,outcome);
                INSERT INTO external_actions VALUES
                (1,'owner','{"kind":"turn"}','{"status":"cancelled"}'),
                (2,'owner','{"kind":"agent_turn","executor":"editor","tool_call_id":"a","parent_id":1}',
                 '{"status":"needs_input","reply":"private"}'),
                (3,'owner','{"kind":"agent_turn","executor":"editor","tool_call_id":"b","parent_id":1}',NULL);
            ''')

    def emit(self, call, event, run='r', **values):
        spans = [dict(name='run', run_id=run), dict(name='runtime_session', session_id='owner'),
                 dict(name='turn', turn_id=1)]
        if call:
            spans.extend([dict(name='tool', tool_call_id=call),
                          dict(name='runtime_session', session_id='worker'), dict(name='turn', turn_id=2)])
        spans.append(dict(name='model_step', request_index=1))
        with self.log.open('a', encoding='utf8') as out:
            print(json.dumps(dict(spans=spans, fields=dict(event=event, **values))), file=out)

    def test_dispatch_and_run_isolation_and_partial_usage(self):
        self.emit(None, 'model_stream_completed', input_tokens=3)
        self.emit(None, 'model_stream_completed', run='restart', input_tokens=4)
        self.emit('a', 'model_stream_completed', input_tokens=10, output_tokens=2)
        self.emit('a', 'context_usage', actual_input_tokens=10, cached_input_tokens=0,
                  cost_microusd=25, estimated_input_tokens=100)
        self.emit('a', 'model_stream_completed', run='restart', input_tokens=11)
        self.emit('b', 'context_usage', estimated_input_tokens=90, cached_input_tokens=-1)
        self.emit('unknown', 'model_stream_completed', input_tokens=9999)
        result = analyze(self.root, 12)
        self.assertEqual(result['coordinator']['provider']['input_tokens']['observed_sum'], 7)
        self.assertEqual(result['issues']['unmatched_worker_events'], 1)
        a, b = result['attempts']
        self.assertEqual(a['outcome'], 'needs_input')
        self.assertIsNone(b['outcome'])
        self.assertEqual(a['responses'], 2)
        self.assertEqual(a['provider']['input_tokens']['observed_sum'], 21)
        self.assertEqual(a['provider']['cost_microusd'], {'observed_sum': 25, 'samples': 1})
        self.assertEqual(a['provider']['cached_input_tokens']['observed_sum'], 0)
        self.assertIsNone(b['provider']['cached_input_tokens']['observed_sum'])
        self.assertIsNone(b['provider']['input_tokens']['observed_sum'])

    def test_repeats_and_truncated_log(self):
        for call in ['a', 'b', 'a']:
            self.emit(call, 'read_requested', path='private', end_line=10)
        self.emit('a', 'source_coverage', lines=10, new_lines=3)
        self.emit('a', 'completion_gate', decision='replan', reason='private')
        self.emit('a', 'turn_context_reduced', reduced=4)
        self.emit('a', 'duplicate_reads_collapsed', omitted=2)
        with self.log.open('ab') as out:
            out.write(b'{')
        result = analyze(self.root, 12)
        self.assertEqual(result['issues']['invalid_records'], 1)
        self.assertNotIn('private', json.dumps(result))
        a, b = result['attempts']
        self.assertEqual((a['repeated_ranges'], b['repeated_ranges']), (1, 0))
        self.assertEqual(a['source_coverage']['repeated_lines'], 7)
        self.assertEqual(a['gate_decisions'], {'replan': 1})
        self.assertEqual((a['context_reductions'], a['collapsed_reads']), (1, 2))

    def test_no_logs_preserves_journal(self):
        result = analyze(self.root, 12)
        self.assertEqual(result['log_files'], 0)
        self.assertIsNone(result['coordinator']['responses'])
        self.assertIsNone(result['attempts'][0]['repeated_ranges'])
        self.assertEqual(result['coordinator']['turns'][0]['outcome'], 'cancelled')


if __name__ == '__main__':
    unittest.main()
