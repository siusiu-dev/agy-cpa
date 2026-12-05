"""Exercise the real agy binary against a local Gemini fixture, without accounts."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from agy_cpa import register_skills


class TestDirectory(tempfile.TemporaryDirectory):
    def cleanup(self):
        # agy's short-lived shell probes may outlive the main process on Windows.
        for _ in range(30):
            try:
                return super().cleanup()
            except PermissionError:
                time.sleep(0.1)
        return super().cleanup()


BINARY = Path(os.environ['LOCALAPPDATA']) / 'agy/bin/agy.exe'


def fixture_env(home, **overrides):
    env = dict(os.environ)
    env['PYTHONPATH'] = os.pathsep.join(os.path.abspath(path) for path in sys.path if path)
    for name in ('HOME', 'USERPROFILE', 'APPDATA', 'LOCALAPPDATA', 'XDG_CONFIG_HOME', 'XDG_DATA_HOME', 'XDG_CACHE_HOME'):
        env[name] = str(home)
    env.update(overrides)
    return env


class NativeOrchestratorTest(unittest.TestCase):
    def test_native_profile_continue_and_explicit_resume_with_permissions_skipped(self):
        calls = []
        resumed = []
        output = None

        class Fixture(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                calls.append(body)
                number = len(calls)
                if number == 1:
                    part = {'text': 'SHARED_NATIVE_HISTORY_3918'}
                elif number == 2:
                    resumed.append(body)
                    part = {'functionCall': {'name': 'exit_plan_mode', 'args': {
                        'plan': 'Write the requested fixture file and finish.'}}}
                elif number == 3:
                    part = {'functionCall': {'name': 'write_file', 'args': {
                        'Path': str(output), 'Content': 'PERMISSIONS_SKIPPED_6281'}}}
                else:
                    part = {'text': 'SHARED_RESUME_OK'}
                payload = {'candidates': [{'content': {'role': 'model', 'parts': [part]},
                                           'finishReason': 'STOP'}]}
                self.send_response(200)
                self.send_header('Content-Type', 'text/event-stream')
                self.end_headers()
                self.wfile.write(('data: ' + json.dumps(payload) + '\n\n').encode())

        server = ThreadingHTTPServer(('127.0.0.1', 0), Fixture)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            with TestDirectory(prefix='agy-cpa-shared-resume-') as tmp:
                root = Path(tmp)
                home, work = root / 'user', root / 'workspace'
                work.mkdir()
                output = work / 'approved.txt'
                settings = home / '.gemini/antigravity-cli/settings.json'
                settings.parent.mkdir(parents=True)
                settings.write_text('{"colorScheme":"dark"}', encoding='utf-8')
                env = fixture_env(home, GEMINI_API_KEY='fixture-native-key',
                                  GOOGLE_GEMINI_BASE_URL=f'http://127.0.0.1:{server.server_port}',
                                  AGY_CLI_DISABLE_AUTO_UPDATE='true')
                seed = subprocess.run(
                    [str(BINARY), '--settings', '{"modelProvider":"gemini"}',
                     '--model', 'gemini-4-neon', '--print-timeout', '10s', '-p', 'Remember fixture history.'],
                    cwd=work, env=env, capture_output=True, text=True, timeout=20)
                self.assertEqual(seed.returncode, 0, seed.stdout + seed.stderr)
                profile = home / '.gemini/antigravity-cli'
                pointers = profile / 'cache/last_conversations.json'
                conversation = json.loads(pointers.read_text(encoding='utf-8'))[str(work)]
                original_settings = settings.read_bytes()
                command = [sys.executable, str(Path(__file__).with_name('agy_cpa.py').resolve()),
                           '--agy', str(BINARY), '--planner', 'p', '--executor', 'e',
                           '--base-url', f'http://127.0.0.1:{server.server_port}',
                           '--dangerously-skip-permissions', '--print-timeout', '10s']
                for flag in ['-c', '--conversation=' + conversation]:
                    result = subprocess.run(command + [flag, '-p', 'Continue the saved fixture.'],
                                            cwd=work, env=fixture_env(home), capture_output=True,
                                            text=True, timeout=20)
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                    self.assertIn('SHARED_RESUME_OK', result.stdout)
                    self.assertEqual(json.loads(pointers.read_text(encoding='utf-8'))[str(work)], conversation)
                self.assertIn('SHARED_NATIVE_HISTORY_3918', json.dumps(resumed[0]['contents']))
                self.assertEqual(output.read_text(encoding='utf-8'), 'PERMISSIONS_SKIPPED_6281')
                self.assertEqual(settings.read_bytes(), original_settings)
                self.assertEqual(len(list((profile / 'conversations').glob('*.db'))), 1)
        finally:
            server.shutdown()
            server.server_close()

    def test_shared_skill_manifest_preserves_existing_entries(self):
        with tempfile.TemporaryDirectory(prefix='agy-cpa-preferences-') as tmp:
            home = Path(tmp)
            manifest = home / '.gemini/config/skills.json'
            manifest.parent.mkdir(parents=True)
            existing = {'entries': [{'path': 'D:/existing', 'enabled': False}],
                        'inherits': [{'path': 'D:/shared.json'}], 'custom': True}
            manifest.write_text(json.dumps(existing), encoding='utf-8')
            folder = home / 'extra-skills'
            folder.mkdir()
            register_skills(home, [folder])
            expected = dict(existing, entries=existing['entries'] + [{'path': str(folder.resolve())}])
            self.assertEqual(json.loads(manifest.read_text(encoding='utf-8')), expected)
            saved = manifest.read_bytes()
            register_skills(home, [folder])
            self.assertEqual(manifest.read_bytes(), saved)

    def test_skills_expand_from_another_working_directory(self):
        launcher = Path(__file__).with_name('agy_cpa.py').resolve()
        binary = Path(os.environ['LOCALAPPDATA']) / 'agy/bin/agy.exe'
        calls = []

        class Fixture(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                calls.append(json.loads(self.rfile.read(int(self.headers['Content-Length']))))
                payload = {'candidates': [{'content': {'role': 'model', 'parts': [
                    {'text': 'SKILL_EXPANSION_OK'}]}, 'finishReason': 'STOP'}]}
                self.send_response(200)
                self.send_header('Content-Type', 'text/event-stream')
                self.end_headers()
                self.wfile.write(('data: ' + json.dumps(payload) + '\n\n').encode())

        server = ThreadingHTTPServer(('127.0.0.1', 0), Fixture)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            with TestDirectory(prefix='agy-cpa-skills-') as tmp:
                root = Path(tmp)
                home, work = root / 'user', root / 'other-project'
                for parent, name, secret in [
                    (home / '.agents/skills', 'cpa-global-fixture', 'GLOBAL_SKILL_BODY_3159'),
                    (home / '.codex/skills', 'cpa-codex-fixture', 'CODEX_SKILL_BODY_7094'),
                    (home / '.gemini/config/plugins/demo/skills', 'cpa-plugin-fixture', 'PLUGIN_SKILL_BODY_4851'),
                    (work / '.agents/skills', 'cpa-workspace-fixture', 'WORKSPACE_SKILL_BODY_8612'),
                    (root / 'extra-skills', 'cpa-extra-fixture', 'EXTRA_SKILL_BODY_1236'),
                ]:
                    folder = parent / name
                    folder.mkdir(parents=True)
                    (folder / 'SKILL.md').write_text(
                        f'---\nname: {name}\ndescription: Use for CPA fixture tests.\n---\n{secret}\n',
                        encoding='utf-8')
                env = fixture_env(home, CPA_API_KEY='fixture-cpa-key')
                for name, secret in [('cpa-global-fixture', 'GLOBAL_SKILL_BODY_3159'),
                                     ('cpa-codex-fixture', 'CODEX_SKILL_BODY_7094'),
                                     ('cpa-workspace-fixture', 'WORKSPACE_SKILL_BODY_8612'),
                                     ('cpa-extra-fixture', 'EXTRA_SKILL_BODY_1236')]:
                    result = subprocess.run(
                        [sys.executable, str(launcher), '--agy', str(binary),
                         '--planner', 'p', '--executor', 'e',
                         '--base-url', f'http://127.0.0.1:{server.server_port}',
                         '--skills-dir', str(root / 'extra-skills'),
                         '--', '--print-timeout', '10s', '-p', '/' + name],
                        cwd=work, env=env, capture_output=True, text=True, timeout=20)
                    diagnostic = result.stdout + result.stderr
                    self.assertEqual(result.returncode, 0, diagnostic)
                    self.assertTrue(calls, diagnostic)
                    body = json.dumps(calls[-1])
                    self.assertTrue(secret in body, secret + ' was not expanded into the request')
                    self.assertNotIn('slash commands are unavailable', diagnostic)
                    system = '\n'.join(p.get('text', '') for p in calls[-1].get('systemInstruction', {}).get('parts', []))
                    self.assertIn('cpa-plugin-fixture', system)
                    self.assertIn('plan_execute_protocol', system)
        finally:
            server.shutdown()
            server.server_close()

    def test_cpa_without_auth_runs_without_key_or_auth_headers(self):
        received = []

        class Fixture(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                self.rfile.read(int(self.headers['Content-Length']))
                received.append((self.headers.get('Authorization'), self.headers.get('x-goog-api-key')))
                payload = {'candidates': [{'content': {'role': 'model', 'parts': [
                    {'text': 'CPA_NO_KEY_OK'}]}, 'finishReason': 'STOP'}]}
                self.send_response(200)
                self.send_header('Content-Type', 'text/event-stream')
                self.end_headers()
                self.wfile.write(('data: ' + json.dumps(payload) + '\n\n').encode())

        server = ThreadingHTTPServer(('127.0.0.1', 0), Fixture)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            with TestDirectory(prefix='agy-cpa-no-key-') as tmp:
                env = fixture_env(tmp)
                env.pop('CPA_API_KEY', None)
                result = subprocess.run(
                    [sys.executable, str(Path(__file__).with_name('agy_cpa.py').resolve()),
                     '--base-url', f'http://127.0.0.1:{server.server_port}',
                     '--agy', str(BINARY), '--planner', 'p', '--executor', 'e',
                     '--', '--print-timeout', '10s', '-p', 'Reply OK; do not use tools.'],
                    env=env, capture_output=True, text=True, timeout=20)
                diagnostic = result.stdout + result.stderr
                self.assertEqual(result.returncode, 0, diagnostic)
                self.assertIn('CPA_NO_KEY_OK', result.stdout)
                self.assertFalse((Path(tmp) / '.gemini/antigravity-cli/updater').exists(),
                                 'The pinned agy binary must not start its auto-updater')
                self.assertNotIn(' -> planner:', result.stderr)
                self.assertEqual(received, [(None, None)], 'Relay sent authentication to a keyless CPA')
        finally:
            server.shutdown()
            server.server_close()

    def test_native_handoff_and_replan_use_both_cpa_models(self):
        calls = []

        class Fixture(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                if self.headers.get('Authorization') != 'Bearer fixture-cpa-key':
                    self.send_error(401)
                    return
                body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                calls.append((self.path, body))
                declarations = [f for t in body.get('tools', [])
                                for f in t.get('functionDeclarations', [])]
                names = [f['name'] for f in declarations]
                if len(calls) == 1 and 'exit_plan_mode' in names:
                    part = {'functionCall': {'name': 'exit_plan_mode', 'args': {
                        'plan': 'Reply NATIVE_HANDOFF_OK. Do not modify files or run commands.'}}}
                elif len(calls) == 2 and 'enter_plan_mode' in names:
                    part = {'functionCall': {'name': 'enter_plan_mode', 'args': {'reason': 'Review the result.'}}}
                else:
                    part = {'text': 'NATIVE_HANDOFF_OK'}
                payload = {'candidates': [{'content': {'role': 'model', 'parts': [part]},
                                          'finishReason': 'STOP'}],
                           'usageMetadata': {'promptTokenCount': 10, 'candidatesTokenCount': 10,
                                             'totalTokenCount': 20}}
                self.send_response(200)
                self.send_header('Content-Type', 'text/event-stream')
                self.end_headers()
                self.wfile.write(('data: ' + json.dumps(payload) + '\n\n').encode())

        server = ThreadingHTTPServer(('127.0.0.1', 0), Fixture)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            with TestDirectory(prefix='agy-cpa-test-') as home:
                env = fixture_env(home, CPA_API_KEY='fixture-cpa-key')
                result = subprocess.run(
                    [sys.executable, str(Path(__file__).with_name('agy_cpa.py')),
                     '--base-url', f'http://127.0.0.1:{server.server_port}',
                     '--planner', 'planner-fixture', '--executor', 'executor-fixture',
                     '--agy', str(BINARY), '--debug', '--', '--print-timeout', '30s',
                     '-p', 'Plan the task, hand off to the executor, then reply OK. Do not run shell commands.'],
                    capture_output=True, text=True, env=env, timeout=45)
            diagnostic = (result.stdout + result.stderr)[-3500:]
            self.assertEqual(result.returncode, 0, diagnostic)
            self.assertIn('NATIVE_HANDOFF_OK', diagnostic)
            self.assertIn(' -> planner: planner-fixture', result.stderr)
            self.assertIn(' -> executor: executor-fixture', result.stderr)
            self.assertNotIn('fixture-cpa-key', diagnostic)
            self.assertEqual([p.split('/models/')[1].split(':')[0] for p, _ in calls],
                             ['planner-fixture', 'executor-fixture', 'planner-fixture'], diagnostic)
        finally:
            server.shutdown()
            server.server_close()

    def test_uninspected_binary_is_rejected_before_execution(self):
        with tempfile.TemporaryDirectory(prefix='agy-cpa-guard-') as home:
            binary = Path(home) / 'uninspected.exe'
            binary.write_bytes(b'not a supported executable')
            result = subprocess.run(
                [sys.executable, str(Path(__file__).with_name('agy_cpa.py')),
                 '--agy', str(binary), '--planner', 'planner', '--executor', 'executor'],
                capture_output=True, text=True,
                env=dict(os.environ, CPA_API_KEY='fixture-cpa-key'), timeout=10)
            self.assertEqual(result.returncode, 2)
            self.assertIn('Unsupported agy binary', result.stderr)
            self.assertFalse((Path(home) / 'state').exists())

    def test_provider_override_is_rejected(self):
        result = subprocess.run(
            [sys.executable, str(Path(__file__).with_name('agy_cpa.py')),
             '--planner', 'planner', '--executor', 'executor',
             '--', '--settings', '{"modelProvider":"other"}'],
            capture_output=True, text=True, timeout=10)
        self.assertEqual(result.returncode, 2)
        self.assertIn('API settings are managed by this launcher', result.stderr)


if __name__ == '__main__':
    unittest.main()
