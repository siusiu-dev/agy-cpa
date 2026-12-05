"""Exercise independent native subagent planner/executor handoffs."""
import json
from pathlib import Path
import subprocess
import sys
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from test_native import BINARY, TestDirectory, fixture_env


class SubagentOrchestratorTest(unittest.TestCase):
    def test_inherited_subagent_plans_executes_and_replans(self):
        self.run_fixture()

    def test_executor_parent_delegates_a_complete_orchestrator(self):
        self.run_fixture(parent_executes=True)

    def test_explicit_pro_subagent_can_use_its_native_handoffs(self):
        self.run_fixture(model='pro')

    def test_sibling_subagents_switch_phases_independently(self):
        self.run_fixture(child_count=2)

    def run_fixture(self, parent_executes=False, model='inherit', child_count=1):
        calls = []
        completed = set()
        children_done = threading.Event()
        lock = threading.Lock()

        class Fixture(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                serialized = json.dumps(body)
                parent = 'PARENT_ORCHESTRATOR_75931' in serialized
                identity = 'parent' if parent else next(
                    (str(i) for i in range(child_count) if f'CHILD_PROBE_{i}' in serialized), 'unknown')
                tools = [f['name'] for t in body.get('tools', [])
                         for f in t.get('functionDeclarations', [])]
                with lock:
                    number = 1 + sum(call['identity'] == identity for call in calls)
                    calls.append({'identity': identity, 'path': self.path, 'tools': tools})
                if parent and parent_executes and number == 1:
                    parts = [{'functionCall': {'name': 'exit_plan_mode', 'args': {
                        'plan': 'Delegate the harmless fixture task.'}}}]
                elif parent and number == 1 + int(parent_executes):
                    parts = [{'functionCall': {'name': 'invoke_subagent', 'args': {
                        'TypeName': 'self', 'Role': f'Inheritance Probe {i}', 'Model': model,
                        'Workspace': 'inherit', 'Prompt': f'CHILD_PROBE_{i}: Plan, execute, review, then finish. '
                        'Do not edit files or run commands.'}}} for i in range(child_count)]
                elif parent:
                    children_done.wait(10)
                    parts = [{'text': 'PARENT_ORCHESTRATOR_OK'}]
                elif number == 1 and 'exit_plan_mode' in tools:
                    parts = [{'functionCall': {'name': 'exit_plan_mode', 'args': {
                        'plan': 'Review the harmless result and finish.'}}}]
                elif number == 2 and 'enter_plan_mode' in tools:
                    parts = [{'functionCall': {'name': 'enter_plan_mode', 'args': {
                        'reason': 'Review the result before finishing.'}}}]
                else:
                    parts = [{'text': f'CHILD_ORCHESTRATOR_OK_{identity}'}]
                    with lock:
                        completed.add(identity)
                        if len(completed) == child_count:
                            children_done.set()
                payload = {'candidates': [{'content': {'role': 'model', 'parts': parts},
                                           'finishReason': 'STOP'}]}
                data = ('data: ' + json.dumps(payload) + '\n\n').encode()
                self.send_response(200)
                self.send_header('Content-Type', 'text/event-stream')
                self.send_header('Content-Length', str(len(data)))
                self.end_headers()
                self.wfile.write(data)

        server = ThreadingHTTPServer(('127.0.0.1', 0), Fixture)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            with TestDirectory(prefix='agy-subagent-orchestrator-') as tmp:
                root = Path(tmp)
                work = root / 'workspace'
                work.mkdir()
                result = subprocess.run(
                    [sys.executable, str(Path(__file__).with_name('agy_cpa.py').resolve()),
                     '--agy', str(BINARY), '--planner', 'planner-fixture', '--executor', 'executor-fixture',
                     '--base-url', f'http://127.0.0.1:{server.server_port}',
                     '--dangerously-skip-permissions', '--print-timeout', '25s', '-p',
                     'PARENT_ORCHESTRATOR_75931: Delegate harmless work to native self subagents, '
                     'wait for completion, then reply.'],
                    cwd=work, env=fixture_env(root / 'user'), capture_output=True, text=True, timeout=35)
            diagnostic = (result.stdout + result.stderr)[-3000:] + '\n' + json.dumps(calls)
            self.assertEqual(result.returncode, 0, diagnostic)
            self.assertNotIn('unknown', completed, diagnostic)
            for i in range(child_count):
                children = [call for call in calls if call['identity'] == str(i)]
                self.assertEqual([call['path'].split('/models/')[1].split(':')[0] for call in children],
                                 ['planner-fixture', 'executor-fixture', 'planner-fixture'], diagnostic)
                self.assertIn('exit_plan_mode', children[0]['tools'], diagnostic)
                self.assertIn('enter_plan_mode', children[1]['tools'], diagnostic)
                self.assertIn('exit_plan_mode', children[2]['tools'], diagnostic)
            parents = [call for call in calls if call['identity'] == 'parent']
            self.assertTrue(all(('executor-fixture' if parent_executes else 'planner-fixture')
                                in call['path'] for call in parents[1:]), diagnostic)
            self.assertTrue(children_done.is_set(), diagnostic)
            self.assertIn('PARENT_ORCHESTRATOR_OK', result.stdout, diagnostic)
        finally:
            server.shutdown()
            server.server_close()


if __name__ == '__main__':
    unittest.main()
