use rusqlite::{Connection, OpenFlags, types::ValueRef};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

pub const CARRIERS: &[&[u8]] = &[
    b"cpa-codex-gemini-carrier-v1:",
    b"cpa-gemini-carrier-v1:",
    b"cpa-gemini-responses-carrier-v1:",
    b"cpa:commentary:v1",
];

#[derive(Default)]
pub struct RepairSummary {
    pub changed_rows: usize,
    pub repaired_databases: Vec<String>,
}

fn has_carrier(data: &[u8]) -> bool {
    CARRIERS.iter().any(|m| data.windows(m.len()).any(|w| w == *m))
}

fn is_carrier(data: &[u8]) -> bool {
    CARRIERS.iter().any(|m| data.starts_with(m))
}

fn read_varint(data: &[u8], offset: &mut usize) -> Result<u64, String> {
    let mut value = 0u64;
    for index in 0..10 {
        if *offset >= data.len() {
            return Err("Truncated protobuf varint".into());
        }
        let byte = data[*offset];
        *offset += 1;
        if index == 9 && byte > 1 {
            return Err("Protobuf varint exceeds 64 bits".into());
        }
        value |= ((byte & 127) as u64) << (index * 7);
        if byte < 128 {
            return Ok(value);
        }
    }
    Err("Unterminated protobuf varint".into())
}

fn encode_varint(mut value: u64, out: &mut Vec<u8>) {
    while value > 127 {
        out.push(((value & 127) as u8) | 128);
        value >>= 7;
    }
    out.push(value as u8);
}

fn is_sig_field(kind: &str, num: u64) -> bool {
    matches!(
        (kind, num),
        ("tool", 6 | 7)
            | ("planner", 4 | 14)
            | ("chat_prompt", 12 | 20)
            | ("g_thought_step", 1)
            | ("g_tool_call_step", 2)
            | ("g_tool_res_step", 2)
            | ("g_compact_step", 1)
            | ("g_thought_content", 7)
            | ("g_tcall_content", 9)
            | ("g_tres_content", 9)
    )
}

fn child_kind(kind: &str, num: u64) -> Option<&'static str> {
    match (kind, num) {
        ("step", 5) => Some("metadata"),
        ("step", 6) => Some("trajectory"),
        ("step", 20) => Some("planner"),
        ("step", 47) => Some("mcp_tool"),
        ("step", 49) => Some("tool_proposal"),
        ("step", 50) => Some("tool_choice"),
        ("step", 114) => Some("system_msg"),
        ("step", 140) => Some("step_generic"),
        ("step", 159) => Some("step"),
        ("trajectory", 2) => Some("step"),
        ("trajectory", 3) => Some("gen_metadata"),
        ("trajectory", 7) => Some("traj_metadata"),
        ("metadata", 4 | 16 | 29) => Some("tool"),
        ("planner", 7) => Some("tool"),
        ("planner", 21) => Some("g_step"),
        ("mcp_tool", 2) => Some("tool"),
        ("tool_proposal", 1) => Some("tool"),
        ("tool_choice", 1) => Some("tool"),
        ("system_msg", 4) => Some("agent_msg"),
        ("agent_msg", 12) => Some("source_meta"),
        ("traj_metadata", 12) => Some("source_meta"),
        ("source_meta", 1) => Some("tool_source"),
        ("tool_source", 3) => Some("tool"),
        ("step_generic", 2) => Some("generic_res"),
        ("generic_res", 8) => Some("g_tool_call_step"),
        ("generic_res", 9) => Some("g_tool_res_step"),
        ("generic_res", 11) => Some("g_val"),
        ("gen_metadata", 1) => Some("chat_model"),
        ("chat_model", 2) => Some("chat_prompt"),
        ("chat_prompt", 6) => Some("tool"),
        ("chat_prompt", 25) => Some("g_struct"),
        ("chat_prompt", 28) => Some("g_step"),
        ("g_step", 1) => Some("g_user_step"),
        ("g_step", 2) => Some("g_model_step"),
        ("g_step", 3) => Some("g_thought_step"),
        ("g_step", 4) => Some("g_tool_call_step"),
        ("g_step", 5) => Some("g_tool_res_step"),
        ("g_step", 11) => Some("g_compact_step"),
        ("g_step", 12) => Some("g_content_step"),
        ("g_step", 13) => Some("g_elicit_call"),
        ("g_step", 14) => Some("g_elicit_res"),
        ("g_step", 28) => Some("g_sys_step"),
        ("g_step", 29) => Some("g_harness_step"),
        ("g_user_step", 2) => Some("g_content_list"),
        ("g_model_step", 1) => Some("g_content"),
        ("g_thought_step", 2) => Some("g_content"),
        ("g_tool_call_step", 3) => Some("g_fc_step"),
        ("g_tool_call_step", 6) => Some("g_mcp_call_step"),
        ("g_tool_call_step", 27) => Some("g_finish_step"),
        ("g_tool_call_step", 28) => Some("g_agent_call_step"),
        ("g_fc_step", 2) => Some("g_struct"),
        ("g_mcp_call_step", 3) => Some("g_struct"),
        ("g_finish_step", 1) => Some("g_struct"),
        ("g_agent_call_step", 1) => Some("g_invoke_sub"),
        ("g_agent_call_step", 2) => Some("g_send_msg"),
        ("g_invoke_sub", 3) => Some("g_content"),
        ("g_send_msg", 2) => Some("g_content"),
        ("g_tool_res_step", 3) => Some("g_fr_step"),
        ("g_tool_res_step", 4) => Some("g_code_res_step"),
        ("g_tool_res_step", 7) => Some("g_mcp_res_step"),
        ("g_tool_res_step", 11) => Some("g_tsearch_res_step"),
        ("g_fr_step", 7) => Some("g_val"),
        ("g_code_res_step", 5) => Some("g_content_list"),
        ("g_mcp_res_step", 7) => Some("g_val"),
        ("g_tsearch_res_step", 1) => Some("g_func"),
        ("g_content_step", 2) => Some("g_content"),
        ("g_elicit_call", 2) => Some("g_elicit_pre"),
        ("g_elicit_call", 3) => Some("g_confirm_req"),
        ("g_elicit_call", 5) => Some("g_mc_req"),
        ("g_elicit_pre", 1) => Some("g_content"),
        ("g_confirm_req", 1 | 2) => Some("g_elicit_choice"),
        ("g_elicit_choice", 2) => Some("g_content"),
        ("g_mc_req", 1) => Some("g_elicit_choice"),
        ("g_elicit_res", 2) => Some("g_content_list"),
        ("g_elicit_res", 5) => Some("g_mc_res"),
        ("g_mc_res", 2) => Some("g_content_list"),
        ("g_sys_step", 1) => Some("g_content"),
        ("g_sys_step", 3 | 4) => Some("g_tool_def"),
        ("g_tool_def", 1) => Some("g_func"),
        ("g_tool_def", 28) => Some("g_tsearch"),
        ("g_tsearch", 3) => Some("g_val"),
        ("g_harness_step", 3) => Some("g_content"),
        ("g_content_list", 1) => Some("g_content"),
        ("g_content", 5) => Some("g_thought_content"),
        ("g_content", 24) => Some("g_tcall_content"),
        ("g_content", 25) => Some("g_tres_content"),
        ("g_tcall_content", 2) => Some("g_fc_content"),
        ("g_tcall_content", 6) => Some("g_mcp_call_content"),
        ("g_fc_content", 4) => Some("g_struct"),
        ("g_mcp_call_content", 3) => Some("g_struct"),
        ("g_tres_content", 2) => Some("g_fr_content"),
        ("g_tres_content", 6) => Some("g_mcp_res_content"),
        ("g_fr_content", 3) => Some("g_struct"),
        ("g_fr_content", 9) => Some("g_fr_sublist"),
        ("g_mcp_res_content", 3) => Some("g_struct"),
        ("g_mcp_res_content", 6) => Some("g_fr_sublist"),
        ("g_fr_sublist", 1) => Some("g_fr_sub"),
        ("g_fr_sub", 3) => Some("g_func"),
        ("g_func", 3 | 5) => Some("g_val"),
        ("g_struct", 1) => Some("g_field"),
        ("g_field", 2) => Some("g_val"),
        ("g_list", 1) => Some("g_val"),
        ("g_val", 5) => Some("g_struct"),
        ("g_val", 6) => Some("g_list"),
        ("g_val", 7) => Some("g_content"),
        ("g_val", 9) => Some("g_func"),
        _ => None,
    }
}

pub fn clean_message(data: &[u8], kind: &str, removed: &mut usize) -> Result<Vec<u8>, String> {
    let mut offset = 0usize;
    let mut output = Vec::with_capacity(data.len());
    while offset < data.len() {
        let start = offset;
        let tag = read_varint(data, &mut offset)?;
        let number = tag >> 3;
        let wire = tag & 7;
        if number == 0 || number >= (1 << 29) {
            return Err("Invalid protobuf field number".into());
        }
        let tag_end = offset;
        let mut value: &[u8] = &[];
        match wire {
            0 => {
                let _ = read_varint(data, &mut offset)?;
            }
            1 => offset += 8,
            5 => offset += 4,
            2 => {
                let length = read_varint(data, &mut offset)? as usize;
                let end = offset.checked_add(length).ok_or_else(|| "Length overflow".to_string())?;
                if end > data.len() {
                    return Err("Truncated protobuf bytes field".into());
                }
                value = &data[offset..end];
                offset = end;
            }
            _ => return Err(format!("Unsupported protobuf wire type {wire}")),
        }
        if offset > data.len() {
            return Err("Truncated protobuf fixed-width field".into());
        }
        let is_sig = is_sig_field(kind, number);
        let child = child_kind(kind, number);
        if (is_sig || child.is_some()) && wire != 2 {
            return Err(format!("Unexpected wire type at {kind}.{number}"));
        }
        if is_sig && is_carrier(value) {
            *removed += 1;
            continue;
        }
        if let Some(ck) = child {
            let cleaned = clean_message(value, ck, removed)?;
            if cleaned != value {
                output.extend_from_slice(&data[start..tag_end]);
                encode_varint(cleaned.len() as u64, &mut output);
                output.extend_from_slice(&cleaned);
                continue;
            }
        }
        output.extend_from_slice(&data[start..offset]);
    }
    Ok(output)
}

pub fn database_in_use(path: &Path) -> bool {
    let base = path.to_string_lossy();
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let cand = PathBuf::from(format!("{base}{suffix}"));
        if !cand.exists() {
            continue;
        }
        match OpenOptions::new().read(true).share_mode(0).open(&cand) {
            Ok(_) => {}
            Err(e) => {
                let code = e.raw_os_error().unwrap_or(0);
                if code != 2 && code != 3 {
                    return true;
                }
            }
        }
    }
    false
}

fn file_may_contain_carrier(path: &Path) -> bool {
    let overlap = 64usize;
    let base = path.to_string_lossy();
    for cand in [path.to_path_buf(), PathBuf::from(format!("{base}-wal"))] {
        if !cand.is_file() {
            continue;
        }
        let Ok(mut f) = File::open(&cand) else {
            continue;
        };
        let mut tail: Vec<u8> = Vec::new();
        let mut buf = vec![0u8; 4 * 1024 * 1024];
        loop {
            match f.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let mut window = Vec::with_capacity(tail.len() + n);
                    window.extend_from_slice(&tail);
                    window.extend_from_slice(&buf[..n]);
                    if has_carrier(&window) {
                        return true;
                    }
                    let start = window.len().saturating_sub(overlap);
                    tail.clear();
                    tail.extend_from_slice(&window[start..]);
                }
                Err(_) => break,
            }
        }
    }
    false
}

pub type DbSnapshot = HashMap<PathBuf, (u128, u64, u128, u64)>;

fn file_mtime_size(p: &Path) -> Option<(u128, u64)> {
    let md = fs::metadata(p).ok()?;
    if !md.is_file() {
        return None;
    }
    let ns = md.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_nanos();
    Some((ns, md.len()))
}

pub fn snapshot_db_state(profile_dir: &Path) -> DbSnapshot {
    let mut state = HashMap::new();
    for sub in ["conversations", "implicit"] {
        let dir = profile_dir.join(sub);
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.ends_with(".db") || name.ends_with(".bak.db") {
                continue;
            }
            let Some((mt, sz)) = file_mtime_size(&p) else {
                continue;
            };
            let wal = PathBuf::from(format!("{}-wal", p.to_string_lossy()));
            let (wmt, wsz) = file_mtime_size(&wal).unwrap_or((0, 0));
            state.insert(p, (mt, sz, wmt, wsz));
        }
    }
    state
}

pub fn selected_conversations(profile_dir: &Path, agy_args: &[String], cwd: &Path) -> HashSet<PathBuf> {
    let mut targets = HashSet::new();
    let conv_dir = profile_dir.join("conversations");
    for (idx, arg) in agy_args.iter().enumerate() {
        let mut cid: Option<&str> = None;
        if let Some(rest) = arg.strip_prefix("--conversation=") {
            cid = Some(rest);
        } else if arg == "--conversation" && idx + 1 < agy_args.len() {
            cid = Some(&agy_args[idx + 1]);
        }
        if let Some(raw) = cid {
            let trimmed = raw.trim().strip_suffix(".db").unwrap_or(raw.trim());
            if !trimmed.is_empty() && !trimmed.contains('/') && !trimmed.contains('\\') {
                targets.insert(conv_dir.join(format!("{trimmed}.db")));
            }
        }
    }
    let pointers = profile_dir.join("cache").join("last_conversations.json");
    if pointers.is_file() {
        if let Ok(raw) = fs::read_to_string(&pointers) {
            if let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(&raw) {
                let cwd_str = cwd.to_string_lossy();
                let norm_cwd = cwd_str.to_ascii_lowercase();
                let found = map
                    .get(cwd_str.as_ref())
                    .or_else(|| map.iter().find(|(k, _)| k.to_ascii_lowercase() == norm_cwd).map(|(_, v)| v));
                if let Some(serde_json::Value::String(cid)) = found {
                    if !cid.is_empty() && !cid.contains('/') && !cid.contains('\\') {
                        targets.insert(conv_dir.join(format!("{cid}.db")));
                    }
                }
            }
        }
    }
    targets
}

fn validate_schema(conn: &Connection) -> Result<(), String> {
    let mut stmt = conn.prepare("PRAGMA table_info(steps)").map_err(|e| e.to_string())?;
    let cols: HashSet<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .collect();
    for req in ["idx", "step_type", "metadata", "step_payload", "step_format"] {
        if !cols.contains(req) {
            return Err("Unsupported database: missing steps columns".into());
        }
    }
    let bad_fmt: Option<i64> = conn
        .query_row("SELECT 1 FROM steps WHERE step_format IS NULL OR step_format != 0 LIMIT 1", [], |r| r.get(0))
        .ok();
    if bad_fmt.is_some() {
        return Err("Unsupported step_format; expected protobuf format 0".into());
    }
    let integ: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0)).map_err(|e| e.to_string())?;
    if integ != "ok" {
        return Err("SQLite integrity check failed".into());
    }
    Ok(())
}

fn repair_single_database(path: &Path) -> Result<usize, String> {
    let ro = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|e| e.to_string())?;
    validate_schema(&ro)?;
    drop(ro);

    let mut conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE).map_err(|e| e.to_string())?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Exclusive).map_err(|e| e.to_string())?;
    validate_schema(&tx)?;

    let mut changed_rows = 0usize;
    let mut removed = 0usize;

    {
        let mut updates: Vec<(i64, Option<Vec<u8>>, Option<Vec<u8>>)> = Vec::new();
        {
            let mut stmt = tx.prepare("SELECT idx, metadata, step_payload FROM steps").map_err(|e| e.to_string())?;
            let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
            while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                let idx: i64 = row.get(0).map_err(|e| e.to_string())?;
                let meta: Option<Vec<u8>> = row.get(1).map_err(|e| e.to_string())?;
                let payload: Option<Vec<u8>> = row.get(2).map_err(|e| e.to_string())?;
                let new_meta = match &meta {
                    Some(m) if has_carrier(m) => Some(clean_message(m, "metadata", &mut removed)?),
                    _ => meta.clone(),
                };
                let new_payload = match &payload {
                    Some(p) if has_carrier(p) => Some(clean_message(p, "step", &mut removed)?),
                    _ => payload.clone(),
                };
                if new_meta != meta || new_payload != payload {
                    updates.push((idx, new_meta, new_payload));
                }
            }
        }
        changed_rows += updates.len();
        for (idx, nm, np) in updates {
            tx.execute("UPDATE steps SET metadata=?, step_payload=? WHERE idx=?", rusqlite::params![nm, np, idx])
                .map_err(|e| e.to_string())?;
        }
    }

    let tables: HashSet<String> = {
        let mut s = tx.prepare("SELECT name FROM sqlite_master WHERE type='table'").map_err(|e| e.to_string())?;
        let r = s.query_map([], |row| row.get(0)).map_err(|e| e.to_string())?;
        r.filter_map(Result::ok).collect()
    };

    if tables.contains("gen_metadata") {
        let gen_cols: HashSet<String> = {
            let mut s = tx.prepare(r#"PRAGMA table_info("gen_metadata")"#).map_err(|e| e.to_string())?;
            let r = s.query_map([], |row| row.get(1)).map_err(|e| e.to_string())?;
            r.filter_map(Result::ok).collect()
        };
        if gen_cols.contains("idx") && gen_cols.contains("data") {
            let has_size = gen_cols.contains("size");
            let mut updates: Vec<(i64, Vec<u8>, Option<i64>)> = Vec::new();
            {
                let sql = if has_size {
                    "SELECT idx, data, size FROM gen_metadata"
                } else {
                    "SELECT idx, data, NULL FROM gen_metadata"
                };
                let mut stmt = tx.prepare(sql).map_err(|e| e.to_string())?;
                let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
                while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                    let idx: i64 = row.get(0).map_err(|e| e.to_string())?;
                    if let ValueRef::Blob(data) = row.get_ref(1).map_err(|e| e.to_string())? {
                        if has_carrier(data) {
                            let cleaned = clean_message(data, "gen_metadata", &mut removed)?;
                            if cleaned != data {
                                let new_size = if has_size {
                                    let old_sz: Option<i64> = row.get(2).ok();
                                    if old_sz == Some(data.len() as i64) {
                                        Some(cleaned.len() as i64)
                                    } else {
                                        old_sz
                                    }
                                } else {
                                    None
                                };
                                updates.push((idx, cleaned, new_size));
                            }
                        }
                    }
                }
            }
            changed_rows += updates.len();
            for (idx, cleaned, new_size) in updates {
                if has_size {
                    tx.execute("UPDATE gen_metadata SET data=?, size=? WHERE idx=?", rusqlite::params![cleaned, new_size, idx])
                        .map_err(|e| e.to_string())?;
                } else {
                    tx.execute("UPDATE gen_metadata SET data=? WHERE idx=?", rusqlite::params![cleaned, idx])
                        .map_err(|e| e.to_string())?;
                }
            }
        }
    }

    if tables.contains("trajectory_metadata_blob") {
        let mut updates: Vec<(i64, Vec<u8>)> = Vec::new();
        {
            let mut stmt = tx.prepare("SELECT rowid, data FROM trajectory_metadata_blob").map_err(|e| e.to_string())?;
            let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
            while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                let rowid: i64 = row.get(0).map_err(|e| e.to_string())?;
                if let ValueRef::Blob(data) = row.get_ref(1).map_err(|e| e.to_string())? {
                    if has_carrier(data) {
                        let cleaned = clean_message(data, "traj_metadata", &mut removed)?;
                        if cleaned != data {
                            updates.push((rowid, cleaned));
                        }
                    }
                }
            }
        }
        changed_rows += updates.len();
        for (rowid, cleaned) in updates {
            tx.execute("UPDATE trajectory_metadata_blob SET data=? WHERE rowid=?", rusqlite::params![cleaned, rowid])
                .map_err(|e| e.to_string())?;
        }
    }

    // Refuse if any unexpected carrier remains in other columns
    let check_tables: BTreeMap<String, Vec<String>> = tables
        .iter()
        .map(|t| {
            let mut s = tx.prepare(&format!("PRAGMA table_info(\"{}\")", t.replace('"', "\"\""))).unwrap();
            let cols = s.query_map([], |r| r.get::<_, String>(1)).unwrap().filter_map(Result::ok).collect();
            (t.clone(), cols)
        })
        .collect();
    for (t, cols) in check_tables {
        let sql = format!("SELECT * FROM \"{}\"", t.replace('"', "\"\""));
        let mut stmt = tx.prepare(&sql).map_err(|e| e.to_string())?;
        let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            for (ci, col) in cols.iter().enumerate() {
                if matches!(
                    (t.as_str(), col.as_str()),
                    ("steps", "metadata")
                        | ("steps", "step_payload")
                        | ("steps", "error_details")
                        | ("steps", "permissions")
                        | ("steps", "task_details")
                        | ("steps", "render_info")
                        | ("gen_metadata", "data")
                        | ("trajectory_metadata_blob", "data")
                        | ("executor_metadata", "data")
                        | ("parent_references", "data")
                        | ("battle_mode_infos", "data")
                ) {
                    continue;
                }
                if let Ok(ValueRef::Blob(b)) = row.get_ref(ci) {
                    if has_carrier(b) {
                        return Err(format!("Carrier in unsupported BLOB column {t}.{col}; no writes made"));
                    }
                }
            }
        }
    }

    tx.commit().map_err(|e| e.to_string())?;
    Ok(changed_rows)
}

pub fn repair_profile(candidates: &[PathBuf]) -> RepairSummary {
    let mut summary = RepairSummary::default();
    for db_path in candidates {
        if !db_path.is_file() {
            continue;
        }
        if !file_may_contain_carrier(db_path) {
            continue;
        }
        if database_in_use(db_path) {
            continue;
        }
        if let Ok(changed) = repair_single_database(db_path) {
            if changed > 0 {
                summary.changed_rows += changed;
                summary.repaired_databases.push(db_path.to_string_lossy().to_string());
            }
        }
    }
    summary
}
