"""Protect saved tool history while removing only foreign CPA signatures."""
import base64
import contextlib
import hashlib
import importlib
import importlib.util
import io
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from unittest.mock import patch

from test_native import BINARY, TestDirectory, fixture_env

MAGIC = b'cpa-codex-gemini-carrier-v1:'
NATIVE = b'\x01\xff\x80native-signature'


def varint(value):
    out = bytearray()
    while value > 127:
        out.append((value & 127) | 128)
        value >>= 7
    return bytes(out) + bytes([value])


def field(number, value):
    return varint(number * 8 + 2) + varint(len(value)) + value


def fixture_parts():
    # Unknown field with a noncanonical varint must survive byte-for-byte.
    unknown = b'\xf8\x07\x81\x00'
    ordinary = field(1, b'call_1') + field(2, b'read_file') + field(3, MAGIC + b'in arguments')
    foreign = ordinary + field(7, MAGIC + b'codex-encrypted-state') + unknown
    clean_tool = ordinary + unknown
    native = field(1, b'call_2') + field(7, NATIVE)
    meta = field(4, foreign) + field(29, foreign) + field(16, native)
    clean_meta = field(4, clean_tool) + field(29, clean_tool) + field(16, native)
    planner = (field(1, b'answer') + field(3, b'thinking text')
               + field(4, MAGIC + b'legacy-string') + field(14, MAGIC + b'codex-state')
               + field(7, foreign) + field(7, native))
    clean_planner = (field(1, b'answer') + field(3, b'thinking text')
                     + field(7, clean_tool) + field(7, native))
    suffix = field(114, field(1, MAGIC + b'ordinary system text')) + unknown
    payload = b'\x08\x0f' + field(5, meta) + field(20, planner) + suffix
    clean_payload = b'\x08\x0f' + field(5, clean_meta) + field(20, clean_planner) + suffix
    return meta, payload, clean_meta, clean_payload


def make_database(path):
    meta, payload, _, _ = fixture_parts()
    with contextlib.closing(sqlite3.connect(path)) as db, db:
        db.executescript('''
            CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER,
                metadata BLOB, step_payload BLOB, step_format INTEGER, error_details BLOB);
            CREATE TABLE trajectory_meta (trajectory_id TEXT, cascade_id TEXT);
            CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB, size INTEGER);
        ''')
        db.execute('INSERT INTO steps VALUES (1, 15, ?, ?, 0, ?)', (meta, payload, b'keep-error'))
        db.execute('INSERT INTO trajectory_meta VALUES (?, ?)', ('trajectory-id', 'session-id'))
        db.execute('INSERT INTO gen_metadata VALUES (1, ?, 4)', (b'keep',))


class RepairSignaturesTest(unittest.TestCase):
    def setUp(self):
        self.assertIsNotNone(importlib.util.find_spec('repair_signatures'), 'repair tool is missing')
        self.repair = importlib.import_module('repair_signatures')
        self.temp = tempfile.TemporaryDirectory(prefix='agy-history-repair-')
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.source = self.root / 'source.db'
        make_database(self.source)

    def run_cli(self, *args):
        output = io.StringIO()
        with contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
            result = self.repair.main(['--database', str(self.source), *map(str, args)])
        return result, output.getvalue()

    def test_repairs_all_signature_paths_and_preserves_native_and_text(self):
        meta, payload, expected_meta, expected_payload = fixture_parts()
        self.assertEqual(self.repair.clean_message(meta, 'metadata')[0], expected_meta)
        self.assertEqual(self.repair.clean_message(payload, 'step')[0], expected_payload)
        self.assertEqual(self.repair.clean_message(expected_payload, 'step')[0], expected_payload)
        # Tool choices are independent of the regular and modified call fields.
        choices = field(16, field(6, MAGIC + b'choice'))
        self.assertEqual(self.repair.clean_message(choices, 'metadata')[0], field(16, b''))
        self.assertEqual(self.repair.clean_message(field(7, b'x' + MAGIC), 'tool')[0], field(7, b'x' + MAGIC))

    def test_default_dry_run_never_writes_source(self):
        before = hashlib.sha256(self.source.read_bytes()).digest()
        result, output = self.run_cli()
        self.assertEqual(result, 0, output)
        self.assertIn('dry-run', output)
        self.assertEqual(hashlib.sha256(self.source.read_bytes()).digest(), before)
        self.assertEqual(list(self.root.iterdir()), [self.source])

    def test_output_preserves_complete_database_and_source(self):
        before = hashlib.sha256(self.source.read_bytes()).digest()
        dest = self.root / 'repaired.db'
        result, output = self.run_cli('--output', dest)
        self.assertEqual(result, 0, output)
        self.assertEqual(hashlib.sha256(self.source.read_bytes()).digest(), before)
        with contextlib.closing(sqlite3.connect(dest)) as db, db:
            _, _, expected_meta, expected_payload = fixture_parts()
            self.assertEqual(db.execute('SELECT * FROM steps').fetchone(),
                             (1, 15, expected_meta, expected_payload, 0, b'keep-error'))
            self.assertEqual(db.execute('SELECT * FROM trajectory_meta').fetchall(), [('trajectory-id', 'session-id')])
            self.assertEqual(db.execute('SELECT * FROM gen_metadata').fetchall(), [(1, b'keep', 4)])
            self.assertEqual(db.execute('PRAGMA integrity_check').fetchone(), ('ok',))

    def test_refuses_overwrite_and_source_as_destination(self):
        dest = self.root / 'exists.db'
        dest.write_bytes(b'existing content')
        self.assertNotEqual(self.run_cli('--output', dest)[0], 0)
        self.assertEqual(dest.read_bytes(), b'existing content')
        before = self.source.read_bytes()
        self.assertNotEqual(self.run_cli('--output', self.source)[0], 0)
        self.assertEqual(self.source.read_bytes(), before)

    def test_missing_database_does_not_create_file(self):
        absent = self.root / 'absent.db'
        with contextlib.redirect_stderr(io.StringIO()):
            result = self.repair.main(['--database', str(absent)])
        self.assertNotEqual(result, 0)
        self.assertFalse(absent.exists())

    def test_malformed_protobuf_fails_without_output_or_source_changes(self):
        for malformed in (b'\x00', b'\x0a\x05x', b'\x09x', b'\x0dxx', b'\x0b',
                          b'\x80' * 11, b'\xff' * 9 + b'\x02', field(4, b'\x00')):
            with self.subTest(malformed=malformed):
                with contextlib.closing(sqlite3.connect(self.source)) as db, db:
                    db.execute('UPDATE steps SET metadata=?', (malformed,))
                before = hashlib.sha256(self.source.read_bytes()).digest()
                dest = self.root / 'bad-output.db'
                self.assertNotEqual(self.run_cli('--output', dest)[0], 0)
                self.assertFalse(dest.exists())
                self.assertEqual(hashlib.sha256(self.source.read_bytes()).digest(), before)

    def test_unknown_step_format_and_unexpected_carrier_column_fail(self):
        with contextlib.closing(sqlite3.connect(self.source)) as db, db:
            db.execute('UPDATE steps SET step_format=1')
        self.assertNotEqual(self.run_cli()[0], 0)
        with contextlib.closing(sqlite3.connect(self.source)) as db, db:
            db.execute('UPDATE steps SET step_format=0')
            db.execute('UPDATE gen_metadata SET data=?', (MAGIC + b'unknown-schema',))
        self.assertNotEqual(self.run_cli()[0], 0)

    def test_transaction_rolls_back_updates_if_trigger_changes_other_data(self):
        with contextlib.closing(sqlite3.connect(self.source)) as db, db:
            db.executescript("""CREATE TRIGGER unexpected AFTER UPDATE ON steps BEGIN
                UPDATE gen_metadata SET size=999; END;""")
        dest = self.root / 'trigger-output.db'
        result, output = self.run_cli('--output', dest)
        self.assertNotEqual(result, 0, output)
        self.assertFalse(dest.exists())
        with contextlib.closing(sqlite3.connect(self.source)) as db, db:
            self.assertEqual(db.execute('SELECT size FROM gen_metadata').fetchone(), (4,))

    def test_offline_apply_rolls_back_if_other_data_changes(self):
        with contextlib.closing(sqlite3.connect(self.source)) as db, db:
            db.executescript("""CREATE TRIGGER unexpected AFTER UPDATE ON steps BEGIN
                UPDATE gen_metadata SET size=999; END;""")
            before = db.execute('SELECT * FROM steps').fetchall()
        with patch.object(self.repair, 'agy_running', return_value=False):
            result, output = self.run_cli('--apply')
        self.assertNotEqual(result, 0, output)
        with contextlib.closing(sqlite3.connect(self.source)) as db, db:
            self.assertEqual(db.execute('SELECT * FROM steps').fetchall(), before)
            self.assertEqual(db.execute('SELECT size FROM gen_metadata').fetchone(), (4,))
        self.assertEqual(len(list(self.root.glob('*.bak.db'))), 1)

    def test_apply_refuses_running_agy_before_any_writes(self):
        before = hashlib.sha256(self.source.read_bytes()).digest()
        with patch.object(self.repair, 'agy_running', return_value=True):
            result, output = self.run_cli('--apply')
        self.assertNotEqual(result, 0, output)
        self.assertIn('agy.exe', output)
        self.assertEqual(hashlib.sha256(self.source.read_bytes()).digest(), before)
        self.assertEqual(list(self.root.iterdir()), [self.source])

    def test_offline_apply_creates_recoverable_backup(self):
        original_rows = None
        with contextlib.closing(sqlite3.connect(self.source)) as db, db:
            original_rows = db.execute('SELECT * FROM steps').fetchall()
        with patch.object(self.repair, 'agy_running', return_value=False):
            result, output = self.run_cli('--apply')
        self.assertEqual(result, 0, output)
        backups = list(self.root.glob('*.bak.db'))
        self.assertEqual(len(backups), 1)
        with contextlib.closing(sqlite3.connect(backups[0])) as db, db:
            self.assertEqual(db.execute('SELECT * FROM steps').fetchall(), original_rows)
        with contextlib.closing(sqlite3.connect(self.source)) as db, db:
            self.assertEqual(db.execute('SELECT metadata, step_payload FROM steps').fetchone(), fixture_parts()[2:])

    def test_repairs_gen_metadata_extended_steps_and_extra_carriers(self):
        c1 = b'cpa-gemini-carrier-v1:g'
        c2 = b'cpa-gemini-responses-carrier-v1:r'
        c3 = b'cpa:commentary:v1:m'
        carrier_tool = field(1, b'call_x') + field(6, c1) + field(7, c2)
        clean_tool = field(1, b'call_x')
        native_tool = field(1, b'call_n') + field(7, NATIVE)

        # gen_metadata -> chat_model(1) -> message_prompts(2) with #6, #12, #20, #28 (genai.Step)
        g_thought_step = field(3, field(1, MAGIC + b't') + field(2, field(5, field(7, c1))))
        g_tool_call_step = field(4, field(2, c2))
        g_tool_res_step = field(5, field(2, c3))
        g_compact_step = field(11, field(1, MAGIC + b'cmp'))
        prompt_msg = (field(6, carrier_tool) + field(6, native_tool)
                      + field(12, c1) + field(20, c2)
                      + g_thought_step + g_tool_call_step + g_tool_res_step + g_compact_step)
        # message_prompts is #2 inside chat_model (#1); wrap #28 genai.Step properly
        prompt_msg = (field(6, carrier_tool) + field(6, native_tool)
                      + field(12, c1) + field(20, c2)
                      + field(28, g_thought_step) + field(28, g_tool_call_step)
                      + field(28, g_tool_res_step) + field(28, g_compact_step))
        gen_blob = field(1, field(2, prompt_msg))
        clean_prompt_msg = (field(6, clean_tool) + field(6, native_tool)
                            + field(28, field(3, field(2, field(5, b''))))
                            + field(28, field(4, b''))
                            + field(28, field(5, b''))
                            + field(28, field(11, b'')))
        expected_gen_blob = field(1, field(2, clean_prompt_msg))

        # Extended step payload: #114 system_message, #47 mcp_tool, #49 proposal, #50 choice, #20.21, #6 subtraj
        sys_msg = field(114, field(1, MAGIC + b'txt') + field(4, field(12, field(1, field(3, carrier_tool)))))
        mcp_step = field(47, field(2, carrier_tool))
        prop_step = field(49, field(1, carrier_tool))
        choice_step = field(50, field(1, carrier_tool))
        planner_with_genai = field(20, field(21, g_thought_step))
        sub_step = field(6, field(2, field(47, field(2, carrier_tool))))
        ext_payload = sys_msg + mcp_step + prop_step + choice_step + planner_with_genai + sub_step

        # trajectory_metadata_blob.data -> source_metadata(12) -> tool(1) -> tool_call(3)
        tmb_blob = field(12, field(1, field(3, carrier_tool)))
        # passthrough column steps.task_details containing literal MAGIC text
        task_blob = field(1, MAGIC + b'literal-task-text')

        with contextlib.closing(sqlite3.connect(self.source)) as db, db:
            db.executescript('''
                CREATE TABLE trajectory_metadata_blob (id TEXT PRIMARY KEY, data BLOB);
                CREATE TABLE executor_metadata (idx INTEGER PRIMARY KEY, data BLOB);
                ALTER TABLE steps ADD COLUMN task_details BLOB;
            ''')
            db.execute('INSERT INTO steps VALUES (2, 101, ?, ?, 0, ?, ?)',
                       (None, ext_payload, b'err', task_blob))
            db.execute('INSERT INTO gen_metadata VALUES (2, ?, ?)', (gen_blob, len(gen_blob)))
            db.execute('INSERT INTO gen_metadata VALUES (3, ?, 0)', (gen_blob,))
            db.execute('INSERT INTO trajectory_metadata_blob VALUES (?, ?)', ('main', tmb_blob))

        with patch.object(self.repair, 'agy_running', return_value=False):
            result, output = self.run_cli('--apply')
        self.assertEqual(result, 0, output)
        report = json.loads(output)
        self.assertEqual(report['exact_data_verification'], 'passed')
        with contextlib.closing(sqlite3.connect(self.source)) as db, db:
            g2, s2 = db.execute('SELECT data, size FROM gen_metadata WHERE idx=2').fetchone()
            g3, s3 = db.execute('SELECT data, size FROM gen_metadata WHERE idx=3').fetchone()
            self.assertEqual(g2, expected_gen_blob)
            self.assertEqual(s2, len(expected_gen_blob))
            self.assertEqual(g3, expected_gen_blob)
            self.assertEqual(s3, 0)
            td2, pl2 = db.execute('SELECT task_details, step_payload FROM steps WHERE idx=2').fetchone()
            self.assertEqual(td2, task_blob)
            self.assertFalse(self.repair.has_carrier(pl2.replace(MAGIC + b'txt', b'')))
            tmb = db.execute('SELECT data FROM trajectory_metadata_blob').fetchone()[0]
            self.assertEqual(tmb, field(12, field(1, field(3, clean_tool))))

    def test_conversations_backup_moves_outside_conversations_and_unsupported_fails_cleanly(self):
        conv_dir = self.root / '.gemini/antigravity-cli/conversations'
        conv_dir.mkdir(parents=True)
        conv_db = conv_dir / '11111111-1111-1111-1111-111111111111.db'
        make_database(conv_db)
        with patch.object(self.repair, 'agy_running', return_value=False):
            output = io.StringIO()
            with contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
                rc = self.repair.main(['--database', str(conv_db), '--apply'])
        self.assertEqual(rc, 0, output.getvalue())
        self.assertEqual(list(conv_dir.glob('*.bak.db')), [])
        backups = list((self.root / '.gemini/antigravity-cli/backups/conversations').glob('*.bak.db'))
        self.assertEqual(len(backups), 1)

        # Unsupported BLOB table must fail during pre-validation with zero backups created.
        bad_db = conv_dir / '22222222-2222-2222-2222-222222222222.db'
        make_database(bad_db)
        with contextlib.closing(sqlite3.connect(bad_db)) as db, db:
            db.execute('CREATE TABLE other_blobs (id INTEGER PRIMARY KEY, raw BLOB)')
            db.execute('INSERT INTO other_blobs VALUES (1, ?)', (MAGIC + b'bad',))
        with patch.object(self.repair, 'agy_running', return_value=False):
            err = io.StringIO()
            with contextlib.redirect_stdout(err), contextlib.redirect_stderr(err):
                rc2 = self.repair.main(['--database', str(bad_db), '--apply'])
        self.assertNotEqual(rc2, 0)
        self.assertIn('unsupported BLOB column other_blobs.raw', err.getvalue())
        self.assertEqual(list((self.root / '.gemini/antigravity-cli/backups/conversations').glob('22222222*')), [])

    def test_per_database_in_use_detection_and_all_profile_repair(self):
        # Closed temp database is not in use even if another agy.exe runs elsewhere.
        with patch.object(self.repair, '_agy_command_lines', return_value=('--conversation=other-id',)):
            self.assertFalse(self.repair.agy_running(self.source))
        # An open file handle on the target database triggers database_in_use -> True.
        with self.source.open('rb'):
            self.assertTrue(self.repair.database_in_use(self.source))
            self.assertTrue(self.repair.agy_running(self.source))

        profile = self.root / 'profile'
        conv = profile / 'conversations'
        conv.mkdir(parents=True)
        offline_db = conv / '33333333-3333-3333-3333-333333333333.db'
        active_db = conv / '44444444-4444-4444-4444-444444444444.db'
        make_database(offline_db)
        make_database(active_db)
        with active_db.open('rb'):
            with patch.object(self.repair, '_agy_command_lines', return_value=()):
                summary = self.repair.repair_profile(profile, apply=True, backup=False)
        self.assertEqual(summary['repaired_databases'], [str(offline_db)])
        self.assertEqual(summary['skipped_active'], [str(active_db)])
        self.assertEqual(summary['backups'], [])
        self.assertEqual(list(conv.glob('*.bak.db')), [])

    def test_agy_cpa_auto_cleans_carriers_so_native_agy_resumes_without_400(self):
        carrier_b64 = base64.b64encode(MAGIC + b'codex-encrypted-state').decode('ascii')
        cpa_calls = []
        native_calls = []

        class MockCpaAndStrictNative(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                is_native = self.headers.get('x-goog-api-key') == 'fixture-native-key'
                if is_native:
                    native_calls.append(body)
                    for content in body.get('contents', []):
                        for part in content.get('parts', []):
                            sig = part.get('thoughtSignature')
                            if sig:
                                try:
                                    raw = base64.b64decode(sig)
                                except Exception:
                                    raw = b''
                                if self.server.has_carrier(raw):
                                    err = {'error': {'code': 400,
                                                     'message': 'Corrupted thought signature.',
                                                     'status': 'INVALID_ARGUMENT'}}
                                    data = json.dumps(err).encode('utf-8')
                                    self.send_response(400)
                                    self.send_header('Content-Type', 'application/json')
                                    self.send_header('Content-Length', str(len(data)))
                                    self.end_headers()
                                    self.wfile.write(data)
                                    return
                    parts = [{'text': 'NATIVE_RESUME_CLEAN_OK'}]
                else:
                    cpa_calls.append(body)
                    if len(cpa_calls) == 1:
                        parts = [
                            {'thought': True, 'text': 'Planning via CPA.', 'thoughtSignature': carrier_b64},
                            {'functionCall': {'name': 'exit_plan_mode', 'args': {'plan': 'Finish with HANDOFF_DONE.'}},
                             'thoughtSignature': carrier_b64},
                        ]
                    else:
                        parts = [
                            {'thought': True, 'text': 'Executing via CPA.', 'thoughtSignature': carrier_b64},
                            {'text': 'HANDOFF_DONE', 'thoughtSignature': carrier_b64},
                        ]
                payload = {'candidates': [{'content': {'role': 'model', 'parts': parts}, 'finishReason': 'STOP'}]}
                raw_sse = ('data: ' + json.dumps(payload) + '\n\n').encode('utf-8')
                self.send_response(200)
                self.send_header('Content-Type', 'text/event-stream')
                self.send_header('Content-Length', str(len(raw_sse)))
                self.end_headers()
                self.wfile.write(raw_sse)

        server = ThreadingHTTPServer(('127.0.0.1', 0), MockCpaAndStrictNative)
        server.has_carrier = self.repair.has_carrier
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            with TestDirectory(prefix='agy-cpa-auto-clean-') as tmp:
                root = Path(tmp)
                home, work = root / 'user', root / 'work'
                work.mkdir()
                launcher = Path(__file__).with_name('agy_cpa.py').resolve()
                res1 = subprocess.run(
                    [sys.executable, str(launcher), '--agy', str(BINARY),
                     '--planner', 'p', '--executor', 'e',
                     '--base-url', f'http://127.0.0.1:{server.server_port}',
                     '--', '--print-timeout', '20s', '-p', 'Run CPA handoff probe.'],
                    cwd=work, env=fixture_env(home), capture_output=True, text=True, timeout=30)
                self.assertEqual(res1.returncode, 0, res1.stdout + res1.stderr)
                self.assertIn('HANDOFF_DONE', res1.stdout)

                conv_dir = home / '.gemini/antigravity-cli/conversations'
                dbs = list(conv_dir.glob('*.db'))
                self.assertEqual(len(dbs), 1)
                self.assertEqual(list(conv_dir.glob('*.bak.db')), [])
                conv_id = dbs[0].stem
                with contextlib.closing(sqlite3.connect(dbs[0])) as db:
                    for meta, payload in db.execute('SELECT metadata, step_payload FROM steps'):
                        for val in (meta, payload):
                            if val:
                                self.assertNotIn(MAGIC, val)
                    for (gdata,) in db.execute('SELECT data FROM gen_metadata'):
                        if gdata:
                            self.assertNotIn(MAGIC, gdata)

                native_env = fixture_env(home, GEMINI_API_KEY='fixture-native-key',
                                         GOOGLE_GEMINI_BASE_URL=f'http://127.0.0.1:{server.server_port}',
                                         AGY_CLI_DISABLE_AUTO_UPDATE='true')
                res2 = subprocess.run(
                    [str(BINARY), '--settings', '{"modelProvider":"gemini"}',
                     '--model', 'gemini-4-neon', '--conversation', conv_id,
                     '--print-timeout', '20s', '-p', 'Continue in native mode.'],
                    cwd=work, env=native_env, capture_output=True, text=True, timeout=30)
                self.assertEqual(res2.returncode, 0, res2.stdout + res2.stderr)
                self.assertIn('NATIVE_RESUME_CLEAN_OK', res2.stdout)
                self.assertNotIn('Corrupted thought signature', res2.stdout + res2.stderr)
                replayed_sigs = [
                    base64.b64decode(p['thoughtSignature'])
                    for c in native_calls[0].get('contents', [])
                    for p in c.get('parts', [])
                    if p.get('thoughtSignature')
                ]
                self.assertIn(b'skip_thought_signature_validator', replayed_sigs)
        finally:
            server.shutdown()
            server.server_close()


if __name__ == '__main__':
    unittest.main()
