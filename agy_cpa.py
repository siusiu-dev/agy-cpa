"""Launch agy's native Orchestrator through a CPA Gemini-compatible API."""
import argparse
import ctypes
from ctypes import wintypes
import hashlib
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import select
import secrets
import socket
import sys
import threading
import urllib.parse

import frida


SUPPORTED_SHA256 = '1f9bb9c4f41f20af8dd1f9abedbc9d05c11c52c0cdcd84f8eba17f444a2dc826'


def register_skills(home, folders):
    manifest = home / '.gemini/config/skills.json'
    saved = json.loads(manifest.read_text(encoding='utf-8-sig')) if manifest.is_file() else {}
    entries = saved.setdefault('entries', [])
    known = {os.path.normcase(os.path.abspath(entry['path'])) for entry in entries if 'path' in entry}
    additions = [{'path': str(folder.resolve())} for folder in folders
                 if folder.is_dir() and os.path.normcase(str(folder.resolve())) not in known]
    if additions:
        entries.extend(additions)
        manifest.parent.mkdir(parents=True, exist_ok=True)
        manifest.write_text(json.dumps(saved, ensure_ascii=False, indent=2), encoding='utf-8')


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument('--agy', type=Path, default=Path(os.environ['LOCALAPPDATA']) / 'agy/bin/agy.exe')
    parser.add_argument('--base-url', default='http://127.0.0.1:8317')
    parser.add_argument('--planner', required=True, help='Exact CPA model ID')
    parser.add_argument('--executor', required=True, help='Exact CPA model ID')
    parser.add_argument('--effort', choices=('low', 'medium', 'high', 'xhigh', 'max'),
                        help='Reasoning effort requested from CPA for both roles')
    parser.add_argument('--debug', action='store_true', help='Print CPA request routing diagnostics')
    parser.add_argument('--skills-dir', type=Path, action='append', default=[],
                        help='Additional directory of skill bundles (repeatable)')
    after = []
    arguments = sys.argv[1:]
    if '--' in arguments:
        boundary = arguments.index('--')
        arguments, after = arguments[:boundary], arguments[boundary + 1:]
    args, agy_args = parser.parse_known_args(arguments)
    agy_args.extend(after)
    if any(a.split('=', 1)[0] in ('--settings', '--model') for a in agy_args):
        parser.error('Set models with --planner/--executor; API settings are managed by this launcher.')
    url = urllib.parse.urlsplit(args.base_url)
    if url.scheme not in ('http', 'https') or not url.hostname or url.username or url.password or url.query or url.fragment:
        parser.error('--base-url must be an HTTP(S) API root without credentials, query or fragment')
    if url.scheme == 'http' and url.hostname not in ('localhost', '127.0.0.1', '::1'):
        parser.error('Use HTTPS for a remote CPA endpoint')
    for model in (args.planner, args.executor):
        if not model or any(c.isspace() or ord(c) < 32 for c in model):
            parser.error('Model IDs must be nonempty and contain no whitespace')
    key = os.environ.get('CPA_API_KEY', '')
    exe = args.agy.resolve(strict=True)
    if hashlib.sha256(exe.read_bytes()).hexdigest() != SUPPORTED_SHA256:
        parser.error('Unsupported agy binary. This hook supports the inspected Windows x64 1.5.24 build only.')

    original_home = Path.home()
    skill_roots = [original_home / rel for rel in (
        '.gemini/config/skills', '.gemini/skills', '.gemini/antigravity-cli/skills',
        '.agents/skills', '.codex/skills', '.codex/skills/.system', '.claude/skills')]
    plugin_root = original_home / '.gemini/config/plugins'
    if plugin_root.is_dir():
        skill_roots.extend(plugin / 'skills' for plugin in sorted(plugin_root.iterdir())
                           if (plugin / 'skills').is_dir())
    for folder in args.skills_dir:
        if not folder.is_dir():
            parser.error(f'Skill directory does not exist: {folder}')
        skill_roots.append(folder.resolve())

    register_skills(original_home, skill_roots)
    token = secrets.token_urlsafe(32)
    upstream = args.base_url.rstrip('/')

    class Relay(BaseHTTPRequestHandler):
        protocol_version = 'HTTP/1.1'

        def log_message(self, *_):
            pass

        def do_POST(self):
            if self.headers.get('x-goog-api-key') != token:
                self.send_error(403)
                return
            route = urllib.parse.urlsplit(self.path)
            match = re.fullmatch(r'/(?:v1beta|v1)/models/([^:]+):(streamGenerateContent|generateContent|countTokens)', route.path)
            if not match:
                self.send_error(404)
                return
            alias, method = match.groups()
            role = 'executor' if any(x in alias.lower() for x in ('worker', 'hydrogen')) else 'planner'
            model = args.executor if role == 'executor' else args.planner
            if args.effort:
                model = re.sub(r'\([^()]*\)$', '', model) + f'({args.effort})'
            body = self.rfile.read(int(self.headers.get('Content-Length', 0)))
            target = upstream + '/v1beta/models/' + urllib.parse.quote(model, safe='') + ':' + method
            query = [(k, v) for k, v in urllib.parse.parse_qsl(route.query) if k != 'key']
            if query:
                target += '?' + urllib.parse.urlencode(query)
            headers = {'Content-Type': self.headers.get('Content-Type', 'application/json')}
            if key:
                headers.update({'x-goog-api-key': key, 'Authorization': 'Bearer ' + key})
            if args.debug:
                print(f'[agy-cpa] {alias} -> {role}: {model}', file=sys.stderr, flush=True)
            endpoint = urllib.parse.urlsplit(target)
            connection_type = http.client.HTTPSConnection if endpoint.scheme == 'https' else http.client.HTTPConnection
            connection = connection_type(endpoint.hostname, endpoint.port, timeout=300)
            finished, cancelled = threading.Event(), threading.Event()
            upstream_socket = None

            def cancel_on_disconnect():
                while not finished.wait(0.05):
                    try:
                        if not cancelled.is_set():
                            if not select.select([self.connection], [], [], 0)[0]:
                                continue
                            if self.connection.recv(1, socket.MSG_PEEK):
                                continue
                            cancelled.set()
                        transport = upstream_socket or connection.sock
                        if transport is not None:
                            transport.shutdown(socket.SHUT_RDWR)
                            return
                    except OSError:
                        cancelled.set()

            threading.Thread(target=cancel_on_disconnect, daemon=True).start()
            try:
                path = urllib.parse.urlunsplit(('', '', endpoint.path, endpoint.query, ''))
                connection.request('POST', path, body=body, headers=headers)
                upstream_socket = connection.sock
                if cancelled.is_set():
                    return
                response = connection.getresponse()
                self.send_response(response.status)
                self.send_header('Content-Type', response.headers.get('Content-Type', 'application/json'))
                self.send_header('Connection', 'close')
                self.end_headers()
                while chunk := response.read1(65536):
                    self.wfile.write(chunk)
                    self.wfile.flush()
            except (OSError, http.client.HTTPException):
                if not cancelled.is_set():
                    try:
                        self.send_error(502, 'CPA API connection failed')
                    except OSError:
                        pass
            finally:
                finished.set()
                connection.close()
                self.close_connection = True

    relay = ThreadingHTTPServer(('127.0.0.1', 0), Relay)
    relay.daemon_threads = True
    threading.Thread(target=relay.serve_forever, daemon=True).start()
    env = {k: v for k, v in os.environ.items() if not any(
        x in k.upper() for x in ('TOKEN', 'API_KEY', 'AUTH', 'GOOGLE', 'GEMINI', 'AGY', 'ANTIGRAVITY', 'OPENAI', 'ANTHROPIC'))}
    env.update(GEMINI_API_KEY=token, GOOGLE_GEMINI_BASE_URL=f'http://127.0.0.1:{relay.server_port}',
               AGY_CLI_DISABLE_AUTO_UPDATE='true')
    device = frida.get_local_device()
    pid = None
    handle = None
    session = None
    kernel = ctypes.WinDLL('kernel32', use_last_error=True)
    kernel.OpenProcess.argtypes = (wintypes.DWORD, wintypes.BOOL, wintypes.DWORD)
    kernel.OpenProcess.restype = wintypes.HANDLE
    kernel.GetExitCodeProcess.argtypes = (wintypes.HANDLE, ctypes.POINTER(wintypes.DWORD))
    kernel.WaitForSingleObject.argtypes = (wintypes.HANDLE, wintypes.DWORD)
    kernel.WaitForSingleObject.restype = wintypes.DWORD
    kernel.CloseHandle.argtypes = (wintypes.HANDLE,)
    done = threading.Event()
    ready = threading.Event()
    errors = []

    def message(msg, _data):
        if msg['type'] == 'send' and msg['payload'].get('ready'):
            ready.set()
        elif msg['type'] == 'error':
            errors.append(msg.get('stack', msg.get('description')))

    try:
        pid = device.spawn([str(exe), '--settings', '{"modelProvider":"gemini"}', '--model', 'gemini-pro-orchestrator', *agy_args],
                           envp=env, stdio='inherit')
        handle = kernel.OpenProcess(0x100000 | 0x1000, False, pid)
        if not handle:
            raise ctypes.WinError(ctypes.get_last_error())
        session = device.attach(pid)
        session.on('detached', lambda *_: done.set())
        script = session.create_script(Path(__file__).with_name('hook.js').read_text(encoding='utf-8'))
        script.on('message', message)
        script.load()
        if not ready.wait(5) or errors:
            raise RuntimeError('Hook did not initialize: ' + '; '.join(errors))
        effort = f' | effort={args.effort}' if args.effort else ''
        print(f'[agy-cpa] native Orchestrator | planner={args.planner} | executor={args.executor}{effort}', file=sys.stderr)
        device.resume(pid)
        while not done.wait(0.2):
            if errors:
                raise RuntimeError('; '.join(errors))
        if kernel.WaitForSingleObject(handle, 5000) != 0:
            raise RuntimeError('Hook session detached while agy was still running')
        code = wintypes.DWORD()
        if not kernel.GetExitCodeProcess(handle, ctypes.byref(code)):
            raise ctypes.WinError(ctypes.get_last_error())
        return code.value
    finally:
        if pid is not None and (not handle or kernel.WaitForSingleObject(handle, 0) == 258):
            try:
                device.kill(pid)
            except frida.ProcessNotFoundError:
                pass
            if handle:
                kernel.WaitForSingleObject(handle, 5000)
        if session is not None:
            try:
                session.detach()
            except frida.InvalidOperationError:
                pass
        if handle:
            kernel.CloseHandle(handle)
        relay.shutdown()
        relay.server_close()


if __name__ == '__main__':
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        sys.exit(130)
    except Exception as error:
        print(f'agy-cpa: {error}', file=sys.stderr)
        sys.exit(1)
