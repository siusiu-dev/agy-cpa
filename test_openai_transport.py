"""Real agy + real CPA + a deterministic OpenAI Chat Completions upstream."""
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import threading
import time
import unittest
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from test_native import BINARY, TestDirectory, fixture_env


class OpenAITransportTest(unittest.TestCase):
    def test_openai_tool_calls_preserve_skills_and_native_handoff(self):
        calls = []
        launcher = Path(__file__).with_name('agy_cpa.py').resolve()
        cpa = Path(os.environ.get('CPA_BINARY', launcher.with_name('cli-proxy-api.exe'))).resolve()
        if not cpa.is_file():
            self.skipTest('Set CPA_BINARY to the CLIProxyAPI executable to run the transport test.')
        with TestDirectory(prefix='agy-openai-transport-') as tmp:
            root = Path(tmp)
            work = root / 'another project'
            work.mkdir()
            skill = work / '.agents/skills/openai-fixture/SKILL.md'
            skill.parent.mkdir(parents=True)
            skill.write_text('---\nname: openai-fixture\ndescription: Use for transport verification.\n---\n'
                             'OPENAI_SKILL_SECRET_4892: inspect sample.txt without modifying it.\n', encoding='utf-8')
            sample = work / 'sample.txt'
            sample.write_text('EXECUTOR_FILE_SECRET_7391\n', encoding='utf-8')

            class Upstream(BaseHTTPRequestHandler):
                def log_message(self, *_):
                    pass

                def do_POST(self):
                    body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                    calls.append((self.path, body))
                    number = len(calls)
                    sequence = [
                        ('read_file', {'Path': str(skill)}),
                        ('exit_plan_mode', {'plan': 'Read sample.txt and return to planner for review.'}),
                        ('read_file', {'Path': str(sample)}),
                        ('enter_plan_mode', {'reason': 'The requested file is inspected; review the result.'}),
                    ]
                    if number <= len(sequence):
                        name, arguments = sequence[number - 1]
                        delta = {'role': 'assistant', 'tool_calls': [{
                            'index': 0, 'id': f'fixture_call_{number}', 'type': 'function',
                            'function': {'name': name, 'arguments': json.dumps(arguments)}}]}
                        reason = 'tool_calls'
                    else:
                        delta = {'role': 'assistant', 'content': 'OPENAI_NATIVE_SKILLS_OK'}
                        reason = 'stop'
                    chunks = [
                        {'id': 'fixture-response', 'object': 'chat.completion.chunk', 'created': 1,
                         'model': body['model'], 'choices': [{'index': 0, 'delta': delta, 'finish_reason': None}]},
                        {'id': 'fixture-response', 'object': 'chat.completion.chunk', 'created': 1,
                         'model': body['model'], 'choices': [{'index': 0, 'delta': {}, 'finish_reason': reason}]},
                    ]
                    self.send_response(200)
                    self.send_header('Content-Type', 'text/event-stream')
                    self.end_headers()
                    for chunk in chunks:
                        self.wfile.write(('data: ' + json.dumps(chunk) + '\n\n').encode())
                    self.wfile.write(b'data: [DONE]\n\n')

            upstream = ThreadingHTTPServer(('127.0.0.1', 0), Upstream)
            threading.Thread(target=upstream.serve_forever, daemon=True).start()
            with socket.socket() as sock:
                sock.bind(('127.0.0.1', 0))
                port = sock.getsockname()[1]
            config = {
                'config-version': 8,
                'server': {'host': '127.0.0.1', 'port': port, 'discovery': {'enabled': False}},
                'management': {'disable-control-panel': True},
                'access': {'api-keys': ['fixture-client-key']},
                'oauth': {'auth-dir': str(root / 'empty-auth')},
                'api-keys': {'openai-compatibility': [{
                    'name': 'fixture-upstream',
                    'base-url': f'http://127.0.0.1:{upstream.server_port}/v1',
                    'keys': [{'api-key': 'fixture-upstream-key'}],
                    'models': [{'name': 'openai-planner', 'alias': 'planner-fixture',
                                'thinking': {'levels': ['low', 'medium', 'high', 'xhigh']}},
                               {'name': 'openai-executor', 'alias': 'executor-fixture',
                                'thinking': {'levels': ['low', 'medium', 'high', 'xhigh']}}],
                }]},
            }
            config_path = root / 'cpa.json'
            config_path.write_text(json.dumps(config), encoding='utf-8')
            process = None
            try:
                with (root / 'cpa.log').open('w', encoding='utf-8') as log:
                    process = subprocess.Popen([str(cpa), '-local-model', '-config', str(config_path)],
                                               cwd=root, stdout=log, stderr=log)
                    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
                    for _ in range(80):
                        try:
                            req = urllib.request.Request(f'http://127.0.0.1:{port}/v1/models',
                                                         headers={'Authorization': 'Bearer fixture-client-key'})
                            with opener.open(req, timeout=0.3) as response:
                                models = json.load(response)
                            if 'planner-fixture' in str(models):
                                break
                        except OSError:
                            pass
                        if process.poll() is not None:
                            self.fail((root / 'cpa.log').read_text(encoding='utf-8')[-3500:])
                        time.sleep(0.1)
                    else:
                        self.fail('Fixture CPA did not become ready')
                    result = subprocess.run(
                        [sys.executable, str(launcher), '--planner', 'planner-fixture',
                         '--executor', 'executor-fixture', '--base-url', f'http://127.0.0.1:{port}',
                         '--agy', str(BINARY), '--effort', 'xhigh', '--', '--print-timeout', '20s', '-p',
                         'Use openai-fixture to inspect sample.txt; do not change files.'],
                        cwd=work, env=fixture_env(root / 'user', CPA_API_KEY='fixture-client-key'),
                        capture_output=True, text=True, timeout=30)
                    diagnostic = (result.stdout + result.stderr)[-2500:]
                    self.assertEqual(result.returncode, 0, diagnostic)
                    self.assertIn('OPENAI_NATIVE_SKILLS_OK', diagnostic)
                    self.assertEqual([p for p, _ in calls], ['/v1/chat/completions'] * 5)
                    self.assertEqual([b['model'] for _, b in calls],
                                     ['openai-planner', 'openai-planner', 'openai-executor',
                                      'openai-executor', 'openai-planner'])
                    self.assertEqual([b.get('reasoning_effort') for _, b in calls], ['xhigh'] * 5)
                    tool_results = [m for _, b in calls for m in b.get('messages', []) if m['role'] == 'tool']
                    self.assertTrue(any('OPENAI_SKILL_SECRET_4892' in str(m) for m in tool_results),
                                    'Skill read result was not returned as an OpenAI tool message')
                    self.assertTrue(any('EXECUTOR_FILE_SECRET_7391' in str(m) for m in tool_results),
                                    'Executor file read result was not returned as an OpenAI tool message')
                    self.assertEqual(sample.read_text(encoding='utf-8'), 'EXECUTOR_FILE_SECRET_7391\n')
            finally:
                if process is not None:
                    process.terminate()
                    process.wait(timeout=10)
                upstream.shutdown()
                upstream.server_close()


if __name__ == '__main__':
    unittest.main()
