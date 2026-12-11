"""Launch agy's native Orchestrator through a CPA Gemini-compatible API."""
import argparse
import ctypes
from ctypes import wintypes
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

from compatibility import inspect_binary
from repair_signatures import RepairError, repair_profile


def snapshot_db_state(profile_dir):
    """Capture mtime/size state for conversation SQLite files and their WAL sidecars."""
    state = {}
    for sub in ('conversations', 'implicit'):
        directory = profile_dir / sub
        if not directory.is_dir():
            continue
        with os.scandir(directory) as entries:
            for entry in entries:
                if not entry.name.endswith('.db') or entry.name.endswith('.bak.db') or not entry.is_file():
                    continue
                stat = entry.stat()
                wal = Path(entry.path + '-wal')
                try:
                    wal_stat = wal.stat()
                    wal_info = (wal_stat.st_mtime_ns, wal_stat.st_size)
                except FileNotFoundError:
                    wal_info = (0, 0)
                state[Path(entry.path)] = (stat.st_mtime_ns, stat.st_size, *wal_info)
    return state


def selected_conversations(profile_dir, agy_args, cwd):
    """Identify explicitly targeted or workspace-resumed conversation databases."""
    targets = set()
    conv_dir = profile_dir / 'conversations'
    for index, arg in enumerate(agy_args):
        conv_id = None
        if arg.startswith('--conversation='):
            conv_id = arg.split('=', 1)[1]
        elif arg == '--conversation' and index + 1 < len(agy_args):
            conv_id = agy_args[index + 1]
        if conv_id:
            conv_id = conv_id.strip()
            if conv_id.endswith('.db'):
                conv_id = conv_id[:-3]
            if conv_id and '/' not in conv_id and '\\' not in conv_id:
                targets.add(conv_dir / f'{conv_id}.db')
    pointers = profile_dir / 'cache/last_conversations.json'
    if pointers.is_file():
        try:
            mapping = json.loads(pointers.read_text(encoding='utf-8'))
            cwd_str = str(cwd)
            conv_id = mapping.get(cwd_str)
            if not conv_id:
                norm_cwd = os.path.normcase(cwd_str)
                conv_id = next((v for k, v in mapping.items() if os.path.normcase(k) == norm_cwd), None)
            if isinstance(conv_id, str) and conv_id and '/' not in conv_id and '\\' not in conv_id:
                targets.add(conv_dir / f'{conv_id}.db')
        except (OSError, ValueError, TypeError):
            pass
    return targets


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


RETRYABLE_CPA_400_PATTERNS = (
    b'requires responses for tool calls',
    b'only supports chat completions',
)
RETRYABLE_CONTEXT_LIMIT_PATTERNS = (
    b'reduce the number of tokens',
    b'fit within the limit',
    b'context_length_exceeded',
    b'maximum_context_length',
    b'context_window_exceeded',
    b'exceeds the maximum context',
    b'token limit exceeded',
)
LARGE_PAYLOAD_HIGH_BYTES = 2_500_000
LARGE_PAYLOAD_EXTREME_BYTES = 3_400_000
RETRY_FALLBACK_MAX_OUTPUT_TOKENS = 4096
RELAY_MAX_ATTEMPTS = 15
MAX_CHAT_RETRIES = 3
MAX_CONTEXT_RETRIES = 4
MAX_BAD_REQUEST_RETRIES = 8
TRANSIENT_400_BACKOFF_STEP = 0.2
TRANSIENT_400_BACKOFF_MAX = 0.6
_BARE_UPSTREAM_BAD_REQUEST_RE = re.compile(
    r'(?:^|\bupstream detail:\s*)bad request\.?\s*$',
    re.IGNORECASE,
)


def is_retryable_cpa_error(status, body):
    """Return True when CPA forwarded a transient pooled-account capability 400."""
    if status != 400 or not body:
        return False
    lowered = body.lower()
    return any(pattern in lowered for pattern in RETRYABLE_CPA_400_PATTERNS)


def is_retryable_context_limit_error(status, body):
    """Return True when CPA/upstream rejected a request for exceeding token limits."""
    if status != 400 or not body:
        return False
    lowered = body.lower()
    return any(pattern in lowered for pattern in RETRYABLE_CONTEXT_LIMIT_PATTERNS)


def _extract_error_message(body):
    try:
        payload = json.loads(body)
    except (UnicodeDecodeError, ValueError):
        return body.decode('utf-8', errors='replace').strip()
    if isinstance(payload, dict):
        err = payload.get('error')
        if isinstance(err, dict) and isinstance(err.get('message'), str):
            return err['message'].strip()
        if isinstance(err, str):
            return err.strip()
        if isinstance(payload.get('message'), str):
            return payload['message'].strip()
    return ''


def _is_bare_bad_request_message(message):
    if not message:
        return False
    if _BARE_UPSTREAM_BAD_REQUEST_RE.search(message):
        return True
    prefix_match = re.fullmatch(r'(?:\[\s*400\s*\]\s*:\s*)?(\{.*\})', message, re.DOTALL)
    if prefix_match:
        try:
            nested = json.loads(prefix_match.group(1))
        except ValueError:
            return False
        if isinstance(nested, dict):
            nested_msg = nested.get('message')
            allowed_keys = {'status_code', 'message', 'code', 'type'}
            if (
                isinstance(nested_msg, str)
                and nested.get('status_code', 400) == 400
                and set(nested).issubset(allowed_keys)
                and re.fullmatch(r'bad request\.?', nested_msg.strip(), re.IGNORECASE)
            ):
                return True
    return False


def is_retryable_transient_bad_request(status, body):
    """Return True when upstream returned a bare HTTP 400 'Bad Request' without field detail."""
    if status != 400 or not body:
        return False
    return _is_bare_bad_request_message(_extract_error_message(body))


def _json_dumps_compact(payload):
    return json.dumps(payload, ensure_ascii=False, separators=(',', ':')).encode('utf-8')


def apply_proactive_output_cap(body_bytes):
    """Cap generationConfig.maxOutputTokens on huge payloads so output headroom stays safe."""
    size = len(body_bytes)
    if size < LARGE_PAYLOAD_HIGH_BYTES:
        return body_bytes
    try:
        payload = json.loads(body_bytes)
    except (UnicodeDecodeError, ValueError):
        return body_bytes
    if not isinstance(payload, dict):
        return body_bytes
    gen_cfg = payload.get('generationConfig')
    if not isinstance(gen_cfg, dict):
        return body_bytes
    cur_max = gen_cfg.get('maxOutputTokens')
    cap = 8192 if size >= LARGE_PAYLOAD_EXTREME_BYTES else 16384
    if isinstance(cur_max, int) and cur_max > cap:
        gen_cfg['maxOutputTokens'] = cap
        return _json_dumps_compact(payload)
    return body_bytes


def _is_function_response_turn(turn):
    if not isinstance(turn, dict):
        return False
    parts = turn.get('parts')
    if not isinstance(parts, list):
        return False
    return any(isinstance(part, dict) and 'functionResponse' in part for part in parts)


def _truncate_middle_str(text, keep_ratio=0.65, min_len=8000):
    if len(text) <= min_len:
        return text
    marker = '\n...[truncated middle to fit model context limit]...\n'
    keep = max(min_len // 2, int(len(text) * keep_ratio))
    head = max(1024, int(keep * 0.30))
    tail = max(1024, keep - head)
    if head + tail + len(marker) >= len(text):
        return text
    return text[:head] + marker + text[-tail:]


def _truncate_large_strings(obj, keep_ratio=0.65, min_len=8000):
    if isinstance(obj, str):
        shortened = _truncate_middle_str(obj, keep_ratio=keep_ratio, min_len=min_len)
        return shortened, shortened != obj
    if isinstance(obj, list):
        changed = False
        out = []
        for item in obj:
            new_item, item_changed = _truncate_large_strings(item, keep_ratio=keep_ratio, min_len=min_len)
            out.append(new_item)
            changed = changed or item_changed
        return out, changed
    if isinstance(obj, dict):
        changed = False
        out = {}
        for k, v in obj.items():
            if k in ('thoughtSignature', 'data', 'mimeType'):
                out[k] = v
                continue
            new_v, v_changed = _truncate_large_strings(v, keep_ratio=keep_ratio, min_len=min_len)
            out[k] = new_v
            changed = changed or v_changed
        return out, changed
    return obj, False


def shrink_gemini_request_body(body_bytes):
    """Reduce maxOutputTokens first, then trim oldest turns/oversized strings to fit limit."""
    try:
        payload = json.loads(body_bytes)
    except (UnicodeDecodeError, ValueError):
        return None
    if not isinstance(payload, dict):
        return None

    gen_cfg = payload.get('generationConfig')
    cur_max = gen_cfg.get('maxOutputTokens') if isinstance(gen_cfg, dict) else None
    if not isinstance(gen_cfg, dict) or not isinstance(cur_max, int) or cur_max > RETRY_FALLBACK_MAX_OUTPUT_TOKENS:
        if not isinstance(gen_cfg, dict):
            gen_cfg = {}
            payload['generationConfig'] = gen_cfg
        gen_cfg['maxOutputTokens'] = RETRY_FALLBACK_MAX_OUTPUT_TOKENS
        return _json_dumps_compact(payload)

    contents = payload.get('contents')
    if isinstance(contents, list) and len(contents) > 2:
        orig_contents_bytes = len(_json_dumps_compact(contents))
        first_small = (
            isinstance(contents[0], dict)
            and contents[0].get('role') == 'user'
            and not _is_function_response_turn(contents[0])
            and len(_json_dumps_compact(contents[0])) <= 24000
        )
        start = 1 if first_small else 0
        min_keep_idx = len(contents) - 1
        drop_n = max(1, (len(contents) - start - 1) // 3)
        cut = min(len(contents) - 2, start + drop_n)
        while cut < min_keep_idx and (
            not isinstance(contents[cut], dict)
            or contents[cut].get('role') != 'user'
            or _is_function_response_turn(contents[cut])
        ):
            cut += 1
        if cut > start and cut < len(contents):
            trimmed = (contents[:1] if start == 1 else []) + contents[cut:]
            if len(trimmed) < len(contents):
                new_contents_bytes = len(_json_dumps_compact(trimmed))
                if new_contents_bytes <= int(orig_contents_bytes * 0.85):
                    payload['contents'] = trimmed
                    return _json_dumps_compact(payload)

    for min_len in (8000, 2000):
        if 'contents' in payload:
            new_contents, changed = _truncate_large_strings(payload['contents'], keep_ratio=0.65, min_len=min_len)
            if changed:
                payload['contents'] = new_contents
                candidate = _json_dumps_compact(payload)
                if len(candidate) < len(body_bytes):
                    return candidate

    if 'systemInstruction' in payload:
        new_sys, changed = _truncate_large_strings(payload['systemInstruction'], keep_ratio=0.65, min_len=12000)
        if changed:
            payload['systemInstruction'] = new_sys
            candidate = _json_dumps_compact(payload)
            if len(candidate) < len(body_bytes):
                return candidate

    return None


def make_relay_handler(upstream, key, token, planner, executor, effort=None, debug=False):
    """Build the local HTTP relay handler class forwarding agy requests to CPA."""
    upstream_base = upstream.rstrip('/')

    class Relay(BaseHTTPRequestHandler):
        protocol_version = 'HTTP/1.1'

        def log_message(self, *_):
            pass

        def do_POST(self):
            if self.headers.get('x-goog-api-key') != token:
                self.send_error(403)
                return
            route = urllib.parse.urlsplit(self.path)
            match = re.fullmatch(
                r'/(?:v1beta|v1)/models/([^:]+):(streamGenerateContent|generateContent|countTokens)',
                route.path,
            )
            if not match:
                self.send_error(404)
                return
            alias, method = match.groups()
            role = 'executor' if any(x in alias.lower() for x in ('worker', 'hydrogen')) else 'planner'
            model = executor if role == 'executor' else planner
            if effort:
                model = re.sub(r'\([^()]*\)$', '', model) + f'({effort})'
            raw_body = self.rfile.read(int(self.headers.get('Content-Length', 0)))
            current_body = apply_proactive_output_cap(raw_body)
            target = upstream_base + '/v1beta/models/' + urllib.parse.quote(model, safe='') + ':' + method
            query = [(k, v) for k, v in urllib.parse.parse_qsl(route.query) if k != 'key']
            if query:
                target += '?' + urllib.parse.urlencode(query)
            headers = {'Content-Type': self.headers.get('Content-Type', 'application/json')}
            if key:
                headers.update({'x-goog-api-key': key, 'Authorization': 'Bearer ' + key})
            if debug:
                print(f'[agy-cpa] {alias} -> {role}: {model}', file=sys.stderr, flush=True)
            endpoint = urllib.parse.urlsplit(target)
            connection_type = http.client.HTTPSConnection if endpoint.scheme == 'https' else http.client.HTTPConnection
            finished, cancelled = threading.Event(), threading.Event()
            conn_lock = threading.Lock()
            connection = None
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
                        with conn_lock:
                            transport = upstream_socket or (connection.sock if connection is not None else None)
                        if transport is not None:
                            transport.shutdown(socket.SHUT_RDWR)
                            return
                    except OSError:
                        cancelled.set()

            threading.Thread(target=cancel_on_disconnect, daemon=True).start()
            try:
                path = urllib.parse.urlunsplit(('', '', endpoint.path, endpoint.query, ''))
                chat_retries = 0
                context_retries = 0
                bad_request_retries = 0
                for _attempt in range(RELAY_MAX_ATTEMPTS):
                    conn = connection_type(endpoint.hostname, endpoint.port, timeout=300)
                    with conn_lock:
                        connection = conn
                        upstream_socket = None
                    conn.request('POST', path, body=current_body, headers=headers)
                    with conn_lock:
                        upstream_socket = conn.sock
                    if cancelled.is_set():
                        return
                    response = conn.getresponse()
                    if response.status == 400:
                        error_body = response.read()
                        if not cancelled.is_set():
                            if chat_retries < MAX_CHAT_RETRIES and is_retryable_cpa_error(response.status, error_body):
                                chat_retries += 1
                                if debug:
                                    print(
                                        f'[agy-cpa] retrying upstream Chat-Completions-only 400 '
                                        f'({chat_retries}/{MAX_CHAT_RETRIES})',
                                        file=sys.stderr,
                                        flush=True,
                                    )
                                with conn_lock:
                                    connection = None
                                    upstream_socket = None
                                conn.close()
                                if cancelled.wait(0.2):
                                    return
                                continue
                            if context_retries < MAX_CONTEXT_RETRIES and is_retryable_context_limit_error(
                                response.status, error_body
                            ):
                                shrunk = shrink_gemini_request_body(current_body)
                                if shrunk is not None:
                                    context_retries += 1
                                    current_body = shrunk
                                    if debug:
                                        print(
                                            f'[agy-cpa] retrying after context-limit 400 '
                                            f'(pass {context_retries}/{MAX_CONTEXT_RETRIES}, bytes={len(current_body)})',
                                            file=sys.stderr,
                                            flush=True,
                                        )
                                    with conn_lock:
                                        connection = None
                                        upstream_socket = None
                                    conn.close()
                                    if cancelled.wait(0.1):
                                        return
                                    continue
                            if bad_request_retries < MAX_BAD_REQUEST_RETRIES and is_retryable_transient_bad_request(
                                response.status, error_body
                            ):
                                bad_request_retries += 1
                                if debug:
                                    print(
                                        f'[agy-cpa] retrying transient upstream 400 Bad Request '
                                        f'({bad_request_retries}/{MAX_BAD_REQUEST_RETRIES})',
                                        file=sys.stderr,
                                        flush=True,
                                    )
                                with conn_lock:
                                    connection = None
                                    upstream_socket = None
                                conn.close()
                                delay = min(
                                    TRANSIENT_400_BACKOFF_STEP * bad_request_retries,
                                    TRANSIENT_400_BACKOFF_MAX,
                                )
                                if delay > 0 and cancelled.wait(delay):
                                    return
                                continue
                        self.send_response(response.status)
                        self.send_header('Content-Type', response.headers.get('Content-Type', 'application/json'))
                        self.send_header('Connection', 'close')
                        self.end_headers()
                        if error_body:
                            self.wfile.write(error_body)
                        self.wfile.flush()
                        break
                    self.send_response(response.status)
                    self.send_header('Content-Type', response.headers.get('Content-Type', 'application/json'))
                    self.send_header('Connection', 'close')
                    self.end_headers()
                    while chunk := response.read1(65536):
                        self.wfile.write(chunk)
                        self.wfile.flush()
                    break
            except (OSError, http.client.HTTPException):
                if not cancelled.is_set():
                    try:
                        self.send_error(502, 'CPA API connection failed')
                    except OSError:
                        pass
            finally:
                finished.set()
                with conn_lock:
                    active_conn = connection
                    connection = None
                    upstream_socket = None
                if active_conn is not None:
                    active_conn.close()
                self.close_connection = True

    return Relay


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
    try:
        layout = inspect_binary(exe)
    except ValueError as error:
        parser.error(str(error))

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
    profile_dir = original_home / '.gemini/antigravity-cli'
    launch_cwd = Path.cwd()
    before_dbs = snapshot_db_state(profile_dir)
    initial_targets = selected_conversations(profile_dir, agy_args, launch_cwd)
    token = secrets.token_urlsafe(32)
    upstream = args.base_url.rstrip('/')
    Relay = make_relay_handler(upstream, key, token, args.planner, args.executor, args.effort, args.debug)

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
    handler_routine = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.DWORD)
    kernel.SetConsoleCtrlHandler.argtypes = (handler_routine, wintypes.BOOL)
    kernel.SetConsoleCtrlHandler.restype = wintypes.BOOL
    done = threading.Event()
    ready = threading.Event()
    errors = []
    cleanup_lock = threading.Lock()
    cleaned = False
    handler_registered = False

    def cleanup_signatures():
        nonlocal cleaned
        with cleanup_lock:
            if cleaned:
                return
            cleaned = True
        try:
            after_dbs = snapshot_db_state(profile_dir)
            final_targets = selected_conversations(profile_dir, agy_args, launch_cwd)
            touched = sorted(
                {p for p, st in after_dbs.items() if before_dbs.get(p) != st}
                | {p for p in (initial_targets | final_targets) if p.is_file()}
            )
            if not touched:
                return
            summary = repair_profile(profile_dir, candidates=touched, apply=True, backup=False)
            if args.debug and summary['changed_rows'] > 0:
                print(
                    f"[agy-cpa] cleaned CPA thought signatures "
                    f"({summary['changed_rows']} rows across {len(summary['repaired_databases'])} db)",
                    file=sys.stderr,
                )
        except (OSError, RepairError, Exception) as cleanup_error:
            print(f'[agy-cpa] warning: signature cleanup skipped: {cleanup_error}', file=sys.stderr)

    @handler_routine
    def on_console_event(event):
        if event not in (2, 5, 6):
            return False
        if pid is not None and (not handle or kernel.WaitForSingleObject(handle, 0) == 258):
            try:
                device.kill(pid)
            except frida.ProcessNotFoundError:
                pass
            if handle:
                kernel.WaitForSingleObject(handle, 3000)
        cleanup_signatures()
        return False

    def message(msg, _data):
        if msg['type'] == 'send' and msg['payload'].get('ready'):
            ready.set()
        elif msg['type'] == 'error':
            errors.append(msg.get('stack', msg.get('description')))

    try:
        handler_registered = bool(kernel.SetConsoleCtrlHandler(on_console_event, True))
        pid = device.spawn([str(exe), '--settings', '{"modelProvider":"gemini"}', '--model', 'gemini-pro-orchestrator', *agy_args],
                           envp=env, stdio='inherit')
        handle = kernel.OpenProcess(0x100000 | 0x1000, False, pid)
        if not handle:
            raise ctypes.WinError(ctypes.get_last_error())
        session = device.attach(pid)
        session.on('detached', lambda *_: done.set())
        script = session.create_script('const layout = ' + json.dumps(layout) + ';\n' +
                                       Path(__file__).with_name('hook.js').read_text(encoding='utf-8'))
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
        if handler_registered:
            kernel.SetConsoleCtrlHandler(on_console_event, False)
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
            handle = None
        relay.shutdown()
        relay.server_close()
        cleanup_signatures()


if __name__ == '__main__':
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        sys.exit(130)
    except Exception as error:
        print(f'agy-cpa: {error}', file=sys.stderr)
        sys.exit(1)
