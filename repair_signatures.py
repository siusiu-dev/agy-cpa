"""Remove known CPA signature carriers from agy history; dry-run by default."""
import argparse
from collections import Counter
from contextlib import closing
import ctypes
from ctypes import wintypes
from datetime import datetime
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import struct
import subprocess
import sys
import time
import uuid

MAGIC = b'cpa-codex-gemini-carrier-v1:'
CARRIERS = (
    MAGIC,
    b'cpa-gemini-carrier-v1:',
    b'cpa-gemini-responses-carrier-v1:',
    b'cpa:commentary:v1',
)
CHILDREN = {
    'passthrough': {},
    'step': {5: 'metadata', 6: 'trajectory', 20: 'planner', 47: 'mcp_tool',
             49: 'tool_proposal', 50: 'tool_choice', 114: 'system_msg',
             140: 'step_generic', 159: 'step'},
    'trajectory': {2: 'step', 3: 'gen_metadata', 7: 'traj_metadata'},
    'metadata': {4: 'tool', 16: 'tool', 29: 'tool'},
    'planner': {7: 'tool', 21: 'g_step'},
    'mcp_tool': {2: 'tool'},
    'tool_proposal': {1: 'tool'},
    'tool_choice': {1: 'tool'},
    'system_msg': {4: 'agent_msg'},
    'agent_msg': {12: 'source_meta'},
    'traj_metadata': {12: 'source_meta'},
    'source_meta': {1: 'tool_source'},
    'tool_source': {3: 'tool'},
    'step_generic': {2: 'generic_res'},
    'generic_res': {8: 'g_tool_call_step', 9: 'g_tool_res_step', 11: 'g_val'},
    'gen_metadata': {1: 'chat_model'},
    'chat_model': {2: 'chat_prompt'},
    'chat_prompt': {6: 'tool', 25: 'g_struct', 28: 'g_step'},
    'g_step': {1: 'g_user_step', 2: 'g_model_step', 3: 'g_thought_step',
               4: 'g_tool_call_step', 5: 'g_tool_res_step', 11: 'g_compact_step',
               12: 'g_content_step', 13: 'g_elicit_call', 14: 'g_elicit_res',
               28: 'g_sys_step', 29: 'g_harness_step'},
    'g_user_step': {2: 'g_content_list'},
    'g_model_step': {1: 'g_content'},
    'g_thought_step': {2: 'g_content'},
    'g_tool_call_step': {3: 'g_fc_step', 6: 'g_mcp_call_step',
                         27: 'g_finish_step', 28: 'g_agent_call_step'},
    'g_fc_step': {2: 'g_struct'},
    'g_mcp_call_step': {3: 'g_struct'},
    'g_finish_step': {1: 'g_struct'},
    'g_agent_call_step': {1: 'g_invoke_sub', 2: 'g_send_msg'},
    'g_invoke_sub': {3: 'g_content'},
    'g_send_msg': {2: 'g_content'},
    'g_tool_res_step': {3: 'g_fr_step', 4: 'g_code_res_step',
                        7: 'g_mcp_res_step', 11: 'g_tsearch_res_step'},
    'g_fr_step': {7: 'g_val'},
    'g_code_res_step': {5: 'g_content_list'},
    'g_mcp_res_step': {7: 'g_val'},
    'g_tsearch_res_step': {1: 'g_func'},
    'g_compact_step': {},
    'g_content_step': {2: 'g_content'},
    'g_elicit_call': {2: 'g_elicit_pre', 3: 'g_confirm_req', 5: 'g_mc_req'},
    'g_elicit_pre': {1: 'g_content'},
    'g_confirm_req': {1: 'g_elicit_choice', 2: 'g_elicit_choice'},
    'g_elicit_choice': {2: 'g_content'},
    'g_mc_req': {1: 'g_elicit_choice'},
    'g_elicit_res': {2: 'g_content_list', 5: 'g_mc_res'},
    'g_mc_res': {2: 'g_content_list'},
    'g_sys_step': {1: 'g_content', 3: 'g_tool_def', 4: 'g_tool_def'},
    'g_tool_def': {1: 'g_func', 28: 'g_tsearch'},
    'g_tsearch': {3: 'g_val'},
    'g_harness_step': {3: 'g_content'},
    'g_content_list': {1: 'g_content'},
    'g_content': {5: 'g_thought_content', 24: 'g_tcall_content', 25: 'g_tres_content'},
    'g_thought_content': {},
    'g_tcall_content': {2: 'g_fc_content', 6: 'g_mcp_call_content'},
    'g_fc_content': {4: 'g_struct'},
    'g_mcp_call_content': {3: 'g_struct'},
    'g_tres_content': {2: 'g_fr_content', 6: 'g_mcp_res_content'},
    'g_fr_content': {3: 'g_struct', 9: 'g_fr_sublist'},
    'g_mcp_res_content': {3: 'g_struct', 6: 'g_fr_sublist'},
    'g_fr_sublist': {1: 'g_fr_sub'},
    'g_fr_sub': {3: 'g_func'},
    'g_func': {3: 'g_val', 5: 'g_val'},
    'g_struct': {1: 'g_field'},
    'g_field': {2: 'g_val'},
    'g_list': {1: 'g_val'},
    'g_val': {5: 'g_struct', 6: 'g_list', 7: 'g_content', 9: 'g_func'},
    'tool': {},
}
SIGNATURES = {
    'tool': {6, 7},
    'planner': {4, 14},
    'chat_prompt': {12, 20},
    'g_thought_step': {1},
    'g_tool_call_step': {2},
    'g_tool_res_step': {2},
    'g_compact_step': {1},
    'g_thought_content': {7},
    'g_tcall_content': {9},
    'g_tres_content': {9},
}
SIGNATURE_COLUMNS = {
    ('steps', 'metadata'): 'metadata',
    ('steps', 'step_payload'): 'step',
    ('gen_metadata', 'data'): 'gen_metadata',
    ('trajectory_metadata_blob', 'data'): 'traj_metadata',
}
PASSTHROUGH_COLUMNS = {
    ('steps', 'error_details'),
    ('steps', 'permissions'),
    ('steps', 'task_details'),
    ('steps', 'render_info'),
    ('executor_metadata', 'data'),
    ('parent_references', 'data'),
    ('battle_mode_infos', 'data'),
}


class RepairError(ValueError):
    pass


def has_carrier(data):
    """Return True if raw bytes contain any recognized CPA carrier marker."""
    return any(marker in data for marker in CARRIERS)


def is_carrier(data):
    """Return True if a signature field starts with a recognized CPA carrier marker."""
    return data.startswith(CARRIERS)


def count_carriers(data):
    """Count total occurrences of all recognized CPA carrier markers in data."""
    return sum(data.count(marker) for marker in CARRIERS)


def read_varint(data, offset):
    value = 0
    for index in range(10):
        if offset >= len(data):
            raise RepairError('Truncated protobuf varint')
        byte = data[offset]
        offset += 1
        if index == 9 and byte > 1:
            raise RepairError('Protobuf varint exceeds 64 bits')
        value |= (byte & 127) << (index * 7)
        if byte < 128:
            return value, offset
    raise RepairError('Unterminated protobuf varint')


def encode_varint(value):
    result = bytearray()
    while value > 127:
        result.append((value & 127) | 128)
        value >>= 7
    result.append(value)
    return bytes(result)


def clean_message(data, kind, path=None):
    """Preserve every raw field except explicitly recognized foreign signatures."""
    if kind not in CHILDREN:
        raise RepairError('Unknown protobuf message layout')
    path = path or kind
    offset = 0
    output = []
    stats = Counter()
    sigs = SIGNATURES.get(kind, ())
    children = CHILDREN[kind]
    while offset < len(data):
        start = offset
        tag, offset = read_varint(data, offset)
        number, wire = tag >> 3, tag & 7
        if not 1 <= number < (1 << 29):
            raise RepairError('Invalid protobuf field number')
        tag_end = offset
        value = None
        if wire == 0:
            _, offset = read_varint(data, offset)
        elif wire in (1, 5):
            offset += 8 if wire == 1 else 4
        elif wire == 2:
            length, offset = read_varint(data, offset)
            end = offset + length
            if end > len(data):
                raise RepairError('Truncated protobuf bytes field')
            value = data[offset:end]
            offset = end
        else:
            raise RepairError(f'Unsupported protobuf wire type {wire}')
        if offset > len(data):
            raise RepairError('Truncated protobuf fixed-width field')
        is_signature = number in sigs
        child = children.get(number)
        if (is_signature or child) and wire != 2:
            raise RepairError(f'Unexpected wire type at {path}.{number}')
        if is_signature and is_carrier(value):
            stats['removed:' + path + '.' + str(number)] += 1
            continue
        if is_signature and value:
            stats['preserved:' + path + '.' + str(number)] += 1
        if child:
            cleaned, child_stats = clean_message(value, child, path + '.' + str(number))
            stats.update(child_stats)
            if cleaned != value:
                output.append(data[start:tag_end] + encode_varint(len(cleaned)) + cleaned)
                continue
        output.append(data[start:offset])
    return b''.join(output), stats


def quote(name):
    return '"' + name.replace('"', '""') + '"'


def read_database(path):
    path = path.resolve(strict=True)
    return sqlite3.connect(path.as_uri() + '?mode=ro', uri=True, timeout=10)


def validate_schema(db):
    columns = {r[1] for r in db.execute('PRAGMA table_info(steps)')}
    required = {'idx', 'step_type', 'metadata', 'step_payload', 'step_format'}
    if not required <= columns:
        raise RepairError('Unsupported database: missing steps columns')
    if db.execute('SELECT 1 FROM steps WHERE step_format IS NULL OR step_format != 0 LIMIT 1').fetchone():
        raise RepairError('Unsupported step_format; expected protobuf format 0')
    if db.execute('PRAGMA integrity_check').fetchall() != [('ok',)]:
        raise RepairError('SQLite integrity check failed')


def hash_values(values):
    digest = hashlib.sha256()
    for value in values:
        if value is None:
            kind, raw = b'n', b''
        elif isinstance(value, bytes):
            kind, raw = b'b', value
        elif isinstance(value, str):
            kind, raw = b's', value.encode('utf-8')
        elif isinstance(value, int):
            kind, raw = b'i', str(value).encode('ascii')
        elif isinstance(value, float):
            kind, raw = b'f', struct.pack('<d', value)
        else:
            raise RepairError('Unsupported SQLite value type')
        digest.update(kind + struct.pack('<Q', len(raw)))
        digest.update(raw)
    return digest.digest()


def _row_label(table, columns, row):
    if 'idx' in columns:
        return f'{table} {row[columns.index("idx")]}'
    return f'{table} {row[0]!r}'


def fingerprint(db, normalize=False):
    """Compare the whole database against the exact, narrowly transformed baseline."""
    result = {}
    stats = Counter()
    schema = db.execute('SELECT type,name,tbl_name,sql FROM sqlite_master ORDER BY type,name').fetchall()
    result['schema'] = hash_values([hash_values(row) for row in schema]).hex()
    result['pragmas'] = (db.execute('PRAGMA user_version').fetchone()[0],
                         db.execute('PRAGMA application_id').fetchone()[0])
    tables = [r[0] for r in db.execute("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")]
    for table in tables:
        columns = [r[1] for r in db.execute('PRAGMA table_info(' + quote(table) + ')')]
        row_hashes = []
        for row in db.execute('SELECT * FROM ' + quote(table)):
            values = list(row)
            changed = False
            for index, (column, value) in enumerate(zip(columns, row)):
                key = (table, column)
                if key in (('steps', 'metadata'), ('steps', 'step_payload')) and value is not None:
                    if not isinstance(value, bytes):
                        raise RepairError('Expected a protobuf BLOB in steps.' + column)
                    kind = SIGNATURE_COLUMNS[key]
                    try:
                        cleaned, found = clean_message(value, kind)
                    except RepairError as error:
                        step_idx = row[columns.index('idx')]
                        raise RepairError(f'Step {step_idx}, {column}: {error}') from error
                    stats.update(found)
                    stats['content_marker_occurrences'] += count_carriers(cleaned)
                    if value != cleaned:
                        changed = True
                        stats['changed_columns'] += 1
                    if normalize:
                        values[index] = cleaned
                elif key in SIGNATURE_COLUMNS and value is not None:
                    if not isinstance(value, bytes):
                        raise RepairError(f'Expected a protobuf BLOB in {table}.{column}')
                    if has_carrier(value):
                        try:
                            cleaned, found = clean_message(value, SIGNATURE_COLUMNS[key])
                        except RepairError as error:
                            raise RepairError(f'{_row_label(table, columns, row)}, {column}: {error}') from error
                        stats.update(found)
                        stats['content_marker_occurrences'] += count_carriers(cleaned)
                        if value != cleaned:
                            changed = True
                            stats['changed_columns'] += 1
                            if normalize:
                                values[index] = cleaned
                                if table == 'gen_metadata' and 'size' in columns:
                                    size_idx = columns.index('size')
                                    if isinstance(row[size_idx], int) and row[size_idx] == len(value):
                                        values[size_idx] = len(cleaned)
                                        stats['changed_columns'] += 1
                elif key in PASSTHROUGH_COLUMNS and value is not None:
                    if not isinstance(value, bytes):
                        raise RepairError(f'Expected a protobuf BLOB in {table}.{column}')
                    if has_carrier(value):
                        try:
                            clean_message(value, 'passthrough')
                        except RepairError as error:
                            raise RepairError(f'{_row_label(table, columns, row)}, {column}: {error}') from error
                        stats['content_marker_occurrences'] += count_carriers(value)
                elif isinstance(value, bytes) and has_carrier(value):
                    raise RepairError(f'Carrier in unsupported BLOB column {table}.{column}; no writes made')
            if changed:
                stats['changed_rows'] += 1
            row_hashes.append(hash_values(values))
        result[table] = {'rows': len(row_hashes),
                         'sha256': hashlib.sha256(b''.join(sorted(row_hashes))).hexdigest()}
    return result, stats


def repair_transaction(db):
    """Caller owns the transaction, including commit or rollback on any error."""
    validate_schema(db)
    expected, stats = fingerprint(db, normalize=True)
    for idx, metadata, payload in db.execute('SELECT idx,metadata,step_payload FROM steps'):
        new_meta = clean_message(metadata, 'metadata')[0] if metadata is not None else None
        new_payload = clean_message(payload, 'step')[0] if payload is not None else None
        if (new_meta, new_payload) != (metadata, payload):
            db.execute('UPDATE steps SET metadata=?,step_payload=? WHERE idx=?', (new_meta, new_payload, idx))
    tables = {r[0] for r in db.execute("SELECT name FROM sqlite_master WHERE type='table'")}
    if 'gen_metadata' in tables:
        gen_cols = {r[1] for r in db.execute('PRAGMA table_info("gen_metadata")')}
        if not {'idx', 'data'} <= gen_cols:
            raise RepairError('Unsupported database: missing gen_metadata columns')
        if 'size' in gen_cols:
            for idx, data, size in db.execute('SELECT idx,data,size FROM gen_metadata'):
                if isinstance(data, bytes) and has_carrier(data):
                    cleaned = clean_message(data, 'gen_metadata')[0]
                    if cleaned != data:
                        new_size = len(cleaned) if isinstance(size, int) and size == len(data) else size
                        db.execute('UPDATE gen_metadata SET data=?,size=? WHERE idx=?', (cleaned, new_size, idx))
        else:
            for idx, data in db.execute('SELECT idx,data FROM gen_metadata'):
                if isinstance(data, bytes) and has_carrier(data):
                    cleaned = clean_message(data, 'gen_metadata')[0]
                    if cleaned != data:
                        db.execute('UPDATE gen_metadata SET data=? WHERE idx=?', (cleaned, idx))
    if 'trajectory_metadata_blob' in tables:
        tmb_cols = {r[1] for r in db.execute('PRAGMA table_info("trajectory_metadata_blob")')}
        if 'data' not in tmb_cols:
            raise RepairError('Unsupported database: missing trajectory_metadata_blob.data column')
        for rowid, data in db.execute('SELECT rowid,data FROM trajectory_metadata_blob'):
            if isinstance(data, bytes) and has_carrier(data):
                cleaned = clean_message(data, 'traj_metadata')[0]
                if cleaned != data:
                    db.execute('UPDATE trajectory_metadata_blob SET data=? WHERE rowid=?', (cleaned, rowid))
    validate_schema(db)
    actual, remaining = fingerprint(db)
    if actual != expected or any(k.startswith('removed:') and n for k, n in remaining.items()):
        raise RepairError('Post-repair verification failed; transaction must be rolled back')
    return stats, actual


def new_destination(path):
    path.parent.mkdir(parents=True, exist_ok=True)
    descriptor = os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
    os.close(descriptor)


def snapshot(source, destination):
    new_destination(destination)
    try:
        with closing(read_database(source)) as original, closing(sqlite3.connect(destination)) as copy:
            original.backup(copy)
    except BaseException:
        destination.unlink(missing_ok=True)
        raise


def database_in_use(path):
    """Return True if any process holds an open handle on the DB or its sidecar files."""
    if os.name != 'nt':
        raise RepairError('--apply requires Windows file-share probing')
    kernel = ctypes.WinDLL('kernel32', use_last_error=True)
    kernel.CreateFileW.argtypes = (wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD,
                                   wintypes.LPVOID, wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE)
    kernel.CreateFileW.restype = wintypes.HANDLE
    kernel.CloseHandle.argtypes = (wintypes.HANDLE,)
    invalid = wintypes.HANDLE(-1).value
    for suffix in ('', '-wal', '-shm', '-journal'):
        candidate = Path(str(path) + suffix)
        if not candidate.exists():
            continue
        handle = kernel.CreateFileW(str(candidate), 0x80000000, 0, None, 3, 0x80, None)
        if handle == invalid:
            if ctypes.get_last_error() in (2, 3):
                continue
            return True
        kernel.CloseHandle(handle)
    return False


_AGY_CMD_CACHE = (0.0, ())


def _agy_command_lines(max_age=1.0):
    global _AGY_CMD_CACHE
    now = time.monotonic()
    if max_age > 0 and now - _AGY_CMD_CACHE[0] < max_age:
        return _AGY_CMD_CACHE[1]
    task = subprocess.run(['tasklist.exe', '/FI', 'IMAGENAME eq agy.exe', '/NH', '/FO', 'CSV'],
                          capture_output=True, text=True, timeout=15, check=True)
    if '"agy.exe"' not in task.stdout.lower():
        _AGY_CMD_CACHE = (now, ())
        return ()
    command = ("Get-CimInstance Win32_Process -Filter \"Name='agy.exe'\" -ErrorAction Stop | "
               "ForEach-Object { if ($_.CommandLine) { $_.CommandLine } else { '<empty>' } }")
    result = subprocess.run(['powershell.exe', '-NoProfile', '-NonInteractive', '-Command', command],
                            capture_output=True, text=True, timeout=30, check=True)
    lines = tuple(line.strip().lower() for line in result.stdout.splitlines() if line.strip())
    _AGY_CMD_CACHE = (now, lines)
    return lines


def agy_running(path=None):
    if os.name != 'nt':
        raise RepairError('--apply requires Windows process enumeration')
    if path is not None:
        resolved = Path(path).resolve()
        if database_in_use(resolved):
            return True
        lines = _agy_command_lines()
        if not lines:
            return False
        needles = (resolved.stem.lower(), resolved.name.lower())
        return any(any(needle in line for needle in needles) for line in lines)
    return len(_agy_command_lines(max_age=0.0)) > 0


def require_offline(path=None):
    if agy_running(path):
        raise RepairError('Close all agy.exe processes using this conversation before --apply; live history is not modified')


def backup_destination(path):
    timestamp = datetime.now().strftime('%Y%m%d-%H%M%S-%f')
    filename = f'{path.stem}.{timestamp}.bak.db'
    if path.parent.name.lower() == 'conversations':
        return path.parent.parent / 'backups' / 'conversations' / filename
    return path.with_name(filename)


def build_report(mode, path, stats, verification=None, backup=None):
    details = {'mode': mode, 'database': str(path), 'changed_rows': stats['changed_rows'],
               'changed_columns': stats['changed_columns'],
               'removed_carrier_fields': {k[8:]: v for k, v in sorted(stats.items()) if k.startswith('removed:')},
               'preserved_other_signature_fields': sum(v for k, v in stats.items() if k.startswith('preserved:')),
               'preserved_content_marker_occurrences': stats['content_marker_occurrences']}
    if verification is not None:
        details.update(integrity_check='ok', exact_data_verification='passed',
                       table_rows={k: v['rows'] for k, v in verification.items() if isinstance(v, dict)})
    if backup:
        details['backup'] = str(backup)
    return details


def report(mode, path, stats, verification=None, backup=None):
    print(json.dumps(build_report(mode, path, stats, verification, backup), indent=2))


def file_may_contain_carrier(path):
    """Fast chunked binary pre-scan so clean databases are skipped without full row decoding."""
    max_len = max(len(marker) for marker in CARRIERS)
    overlap = max(64, max_len)
    for candidate in (path, Path(str(path) + '-wal')):
        if not candidate.is_file():
            continue
        tail = b''
        with candidate.open('rb') as stream:
            while chunk := stream.read(4 * 1024 * 1024):
                window = tail + chunk
                if has_carrier(window):
                    return True
                tail = window[-overlap:]
    return False


def repair_database(path, *, apply=False, output=None, backup=True):
    """Inspect or repair a single conversation SQLite database."""
    path = Path(path).resolve(strict=True)
    if output is not None:
        destination = Path(output).resolve()
        if destination == path:
            raise RepairError('Output must differ from the source database')
        # Keep snapshots outside the directory agy enumerates as live history.
        if destination.parent == path.parent and path.parent.name == 'conversations':
            raise RepairError('Choose an output directory outside live conversations')
        snapshot(path, destination)
        try:
            with closing(sqlite3.connect(destination)) as db:
                with db:
                    db.execute('BEGIN EXCLUSIVE')
                    stats, verification = repair_transaction(db)
            return build_report('repaired-copy', destination, stats, verification)
        except BaseException:
            for suffix in ('', '-wal', '-shm', '-journal'):
                Path(str(destination) + suffix).unlink(missing_ok=True)
            raise
    if apply:
        require_offline(path)
        with closing(read_database(path)) as ro_db:
            ro_db.execute('BEGIN')
            validate_schema(ro_db)
            pre_expected, pre_stats = fingerprint(ro_db, normalize=True)
        if pre_stats['changed_rows'] == 0:
            return build_report('applied-offline', path, pre_stats, pre_expected)
        backup_path = backup_destination(path) if backup else None
        if backup_path is not None:
            snapshot(path, backup_path)
        require_offline(path)
        with closing(sqlite3.connect(path.as_uri() + '?mode=rw', uri=True, timeout=10)) as db:
            with db:
                db.execute('BEGIN EXCLUSIVE')
                if backup_path is not None:
                    # The backup must still equal the locked source before applying.
                    with closing(read_database(backup_path)) as saved:
                        if fingerprint(saved)[0] != fingerprint(db)[0]:
                            raise RepairError('History changed since backup; retry after closing agy')
                elif fingerprint(db, normalize=True)[0] != pre_expected:
                    raise RepairError('History changed since inspection; retry after closing agy')
                stats, verification = repair_transaction(db)
        return build_report('applied-offline', path, stats, verification, backup_path)
    with closing(read_database(path)) as db:
        db.execute('BEGIN')
        validate_schema(db)
        _, stats = fingerprint(db, normalize=True)
    return build_report('dry-run', path, stats)


def discover_profile_databases(profile_dir):
    """List non-backup conversation SQLite databases under a standard agy profile."""
    found = []
    for sub in ('conversations', 'implicit'):
        directory = Path(profile_dir) / sub
        if not directory.is_dir():
            continue
        for entry in sorted(directory.glob('*.db')):
            if not entry.name.endswith('.bak.db'):
                found.append(entry)
    return found


def repair_profile(profile_dir=None, *, candidates=None, apply=False, backup=True):
    """Inspect or repair all candidate databases in an agy profile."""
    profile_dir = Path(profile_dir) if profile_dir is not None else Path.home() / '.gemini/antigravity-cli'
    db_paths = [Path(p) for p in candidates] if candidates is not None else discover_profile_databases(profile_dir)
    removed_totals = Counter()
    repaired = []
    skipped_active = []
    backups = []
    clean_databases = 0
    changed_rows = 0
    changed_columns = 0
    preserved_other = 0
    preserved_markers = 0

    for db_path in db_paths:
        if not db_path.is_file():
            continue
        if not file_may_contain_carrier(db_path):
            clean_databases += 1
            continue
        if apply and agy_running(db_path):
            skipped_active.append(str(db_path))
            continue
        details = repair_database(db_path, apply=apply, backup=backup)
        changed_rows += details['changed_rows']
        changed_columns += details['changed_columns']
        preserved_other += details['preserved_other_signature_fields']
        preserved_markers += details['preserved_content_marker_occurrences']
        removed_totals.update(details['removed_carrier_fields'])
        if details['changed_rows'] > 0:
            repaired.append(details['database'])
        else:
            clean_databases += 1
        if details.get('backup'):
            backups.append(details['backup'])

    return {
        'mode': 'applied-offline-all' if apply else 'dry-run-all',
        'profile': str(profile_dir),
        'inspected_databases': len(db_paths),
        'clean_databases': clean_databases,
        'repaired_databases': repaired,
        'skipped_active': skipped_active,
        'changed_rows': changed_rows,
        'changed_columns': changed_columns,
        'removed_carrier_fields': dict(sorted(removed_totals.items())),
        'preserved_other_signature_fields': preserved_other,
        'preserved_content_marker_occurrences': preserved_markers,
        'backups': backups,
    }


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument('--conversation', type=uuid.UUID, help='Conversation UUID in the standard agy profile')
    source.add_argument('--database', type=Path, help='Explicit existing SQLite history database')
    source.add_argument('--all', action='store_true', help='Scan/repair all offline databases in the standard agy profile')
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument('--output', type=Path, help='Create and repair a new snapshot; source stays read-only')
    mode.add_argument('--apply', action='store_true', help='Repair offline history in place after a verified backup')
    parser.add_argument('--no-backup', action='store_true', help='Skip creating a backup file during --apply')
    args = parser.parse_args(argv)
    if args.no_backup and not args.apply:
        parser.error('--no-backup requires --apply')
    if args.all and args.output:
        parser.error('--output cannot be combined with --all')
    try:
        if args.all:
            summary = repair_profile(apply=args.apply, backup=not args.no_backup)
            print(json.dumps(summary, indent=2))
            return 0
        path = args.database or Path.home() / '.gemini/antigravity-cli/conversations' / (str(args.conversation) + '.db')
        details = repair_database(path, apply=args.apply, output=args.output, backup=not args.no_backup)
        print(json.dumps(details, indent=2))
        return 0
    except (OSError, RepairError, sqlite3.Error, subprocess.SubprocessError) as error:
        print('Repair refused: ' + str(error), file=sys.stderr)
        return 1


if __name__ == '__main__':
    raise SystemExit(main())
