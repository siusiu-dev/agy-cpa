"""Exercise actual Windows console keys against agy and a stalled API."""
import ctypes
from ctypes import wintypes as W
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import select
import subprocess
import sys
import threading
import time
import unittest

from test_native import BINARY, TestDirectory, fixture_env


def console_probe(mode, cancel_key):
    started, disconnected, release = threading.Event(), threading.Event(), threading.Event()

    class Fixture(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            self.rfile.read(int(self.headers['Content-Length']))
            if mode == 'stream':
                self.send_response(200)
                self.send_header('Content-Type', 'text/event-stream')
                self.end_headers()
                self.wfile.write(b'\n')
            started.set()
            while not release.wait(0.05):
                try:
                    if select.select([self.connection], [], [], 0)[0] and not self.connection.recv(1):
                        disconnected.set()
                        return
                except OSError:
                    disconnected.set()
                    return

    kernel = ctypes.WinDLL('kernel32', use_last_error=True)
    kernel.AttachConsole.argtypes = (W.DWORD,)
    kernel.CreateFileW.argtypes = (W.LPCWSTR, W.DWORD, W.DWORD, W.LPVOID, W.DWORD, W.DWORD, W.HANDLE)
    kernel.CreateFileW.restype = W.HANDLE
    kernel.CloseHandle.argtypes = (W.HANDLE,)
    input_handle = output_handle = None

    class Coord(ctypes.Structure):
        _fields_ = [('x', W.SHORT), ('y', W.SHORT)]

    class Key(ctypes.Structure):
        _fields_ = [('down', W.BOOL), ('repeat', W.WORD), ('vk', W.WORD),
                    ('scan', W.WORD), ('char', W.WCHAR), ('state', W.DWORD)]

    class Payload(ctypes.Union):
        _fields_ = [('key', Key), ('pad', W.DWORD * 4)]

    class Input(ctypes.Structure):
        _fields_ = [('type', W.WORD), ('event', Payload)]

    kernel.WriteConsoleInputW.argtypes = (W.HANDLE, ctypes.POINTER(Input), W.DWORD, ctypes.POINTER(W.DWORD))
    kernel.ReadConsoleOutputCharacterW.argtypes = (W.HANDLE, W.LPWSTR, W.DWORD, Coord, ctypes.POINTER(W.DWORD))

    def key(code, char):
        events, count = (Input * 2)(), W.DWORD()
        for index in range(2):
            events[index].type = 1
            events[index].event.key = Key(not index, 1, code, 0, char, 0)
        if not kernel.WriteConsoleInputW(input_handle, events, 2, ctypes.byref(count)):
            raise ctypes.WinError(ctypes.get_last_error())

    def screen():
        buffer, count = ctypes.create_unicode_buffer(10000), W.DWORD()
        kernel.ReadConsoleOutputCharacterW(output_handle, buffer, 9999, Coord(0, 0), ctypes.byref(count))
        return buffer.value

    server = ThreadingHTTPServer(('127.0.0.1', 0), Fixture)
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()
    process = None
    try:
        with TestDirectory(prefix='agy-cpa-console-') as tmp:
            home = Path(tmp)
            work = home / 'workspace'
            work.mkdir()
            profile = home / '.gemini/antigravity-cli'
            (profile / 'cache').mkdir(parents=True)
            (profile / 'cache/onboarding.json').write_text('{"onboardingComplete":true}', encoding='utf-8')
            (profile / 'settings.json').write_text(json.dumps({'colorScheme': 'dark',
                                                              'trustedWorkspaces': [str(work)]}), encoding='utf-8')
            startup = subprocess.STARTUPINFO()
            startup.dwFlags |= subprocess.STARTF_USESHOWWINDOW
            startup.wShowWindow = 0
            process = subprocess.Popen(
                [sys.executable, str(Path(__file__).with_name('agy_cpa.py')), '--agy', str(BINARY),
                 '--planner', 'p', '--executor', 'e', '--base-url', f'http://127.0.0.1:{server.server_port}',
                 '-i', 'Reply only OK.'], cwd=work, env=fixture_env(home),
                creationflags=subprocess.CREATE_NEW_CONSOLE, startupinfo=startup)
            if not started.wait(12):
                raise AssertionError('agy never reached the stalled API')
            kernel.FreeConsole()
            if not kernel.AttachConsole(process.pid):
                raise ctypes.WinError(ctypes.get_last_error())
            kernel.SetConsoleCtrlHandler(None, True)
            input_handle = kernel.CreateFileW('CONIN$', 0xc0000000, 3, None, 3, 0, None)
            output_handle = kernel.CreateFileW('CONOUT$', 0x80000000, 3, None, 3, 0, None)
            try:
                deadline = time.monotonic() + 3
                while 'esc to cancel' not in screen().lower() and time.monotonic() < deadline:
                    time.sleep(0.05)
                time.sleep(0.25)
                key(27, '\x1b') if cancel_key == 'escape' else key(67, '\x03')
                deadline = time.monotonic() + 3
                while 'Interrupted' not in screen() and time.monotonic() < deadline:
                    time.sleep(0.05)
                interrupted = 'Interrupted' in screen()
                closed = disconnected.wait(2)
                key(67, '\x03')
                time.sleep(0.15)
                key(67, '\x03')
                exit_code = process.wait(4)
                clean = 'Traceback' not in screen()
                return {'interrupted': interrupted, 'upstream_closed': closed,
                        'exit_code': exit_code, 'clean_console': clean}
            finally:
                kernel.CloseHandle(input_handle)
                kernel.CloseHandle(output_handle)
                kernel.FreeConsole()
                release.set()
                if process.poll() is None:
                    subprocess.run(['taskkill', '/PID', str(process.pid), '/T', '/F'], capture_output=True)
                    process.wait(5)
    finally:
        release.set()
        if process is not None and process.poll() is None:
            subprocess.run(['taskkill', '/PID', str(process.pid), '/T', '/F'], capture_output=True)
            process.wait(5)
        server.shutdown()
        server.server_close()


class CancellationTest(unittest.TestCase):
    def test_cancel_keys_close_stalled_api_and_exit_without_waiting(self):
        for mode, key in [('headers', 'escape'), ('stream', 'ctrl-c')]:
            with self.subTest(mode=mode, key=key):
                result = subprocess.run([sys.executable, str(Path(__file__).resolve()), '--probe', mode, key],
                                        capture_output=True, text=True, timeout=25)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                actual = json.loads(result.stdout.strip().splitlines()[-1])
                self.assertTrue(actual['interrupted'], actual)
                self.assertTrue(actual['upstream_closed'], actual)
                self.assertEqual(actual['exit_code'], 0, actual)
                self.assertTrue(actual['clean_console'], actual)


if __name__ == '__main__':
    if sys.argv[1:2] == ['--probe']:
        print(json.dumps(console_probe(*sys.argv[2:])))
    else:
        unittest.main()
