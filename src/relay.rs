use crate::repair_signatures::CARRIERS;
use crate::planner_failover::{PlannerFailover, PlannerRoute};
use base64::{Engine as _, engine::general_purpose};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

pub const LARGE_PAYLOAD_HIGH_BYTES: usize = 2_500_000;
pub const LARGE_PAYLOAD_EXTREME_BYTES: usize = 3_400_000;
pub const RETRY_FALLBACK_MAX_OUTPUT_TOKENS: i64 = 4096;
pub const RELAY_MAX_ATTEMPTS: usize = 18;
pub const MAX_CHAT_RETRIES: usize = 3;
pub const MAX_CONTEXT_RETRIES: usize = 4;
pub const MAX_BAD_REQUEST_RETRIES: usize = 8;
pub const MAX_DEGENERATE_STREAM_RETRIES: usize = 4;
pub const DEGENERATE_STREAM_BACKOFF_STEP: f64 = 0.2;
pub const TRANSIENT_400_BACKOFF_STEP: f64 = 0.2;
pub const TRANSIENT_400_BACKOFF_MAX: f64 = 0.6;
pub const SSE_COMMIT_TEXT_CHARS: usize = 320;
pub const SSE_COMMIT_THOUGHT_CHARS: usize = 200;
pub const DEFAULT_SUPERVISOR_REVIEW_STEPS: usize = 12;
pub const DEFAULT_SUPERVISOR_PLAN_STEPS: usize = 15;
pub const DEFAULT_SUPERVISOR_MAX_PLAN_STEPS: usize = 30;
pub const MAX_EXECUTOR_ERROR_STREAK: usize = 3;
pub const MAX_EXECUTOR_EDIT_FAIL_CYCLES: usize = 3;
pub const MAX_ZERO_TOOL_HANDBACKS: usize = 2;

pub const PLANNER_MUTATION_REFUSAL_CMD: &str =
    "Write-Output \"[agy-cpa] Refused mutating run_command in Plan mode. Keep investigating with read-only tools or call exit_plan_mode.\"";
pub const PLANNER_THOUGHT_TRUNCATION_CMD: &str =
    "Write-Output \"[agy-cpa] Reasoning output hit limit before emitting a tool call or reply. Continue concisely or call exit_plan_mode.\"";

const RETRYABLE_CPA_400_PATTERNS: &[&str] = &[
    "requires responses for tool calls",
    "only supports chat completions",
];

const RETRYABLE_CONTEXT_LIMIT_PATTERNS: &[&str] = &[
    "reduce the number of tokens",
    "fit within the limit",
    "context_length_exceeded",
    "maximum_context_length",
    "context_window_exceeded",
    "exceeds the maximum context",
    "token limit exceeded",
];

const FOREIGN_CARRIER_MARKERS: &[&[u8]] = &[b"abulu1.", b"cpa-codex-gemini-carrier-v1:"];

fn re_route() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^/(?:v1beta|v1)/models/([^:]+):(streamGenerateContent|generateContent|countTokens)$").unwrap())
}

fn re_bare_400() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)(?:^|\bupstream detail:\s*)bad request\.?\s*$").unwrap())
}

fn re_nested_400() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)^(?:\[\s*400\s*\]\s*:\s*)?(\{.*\})$").unwrap())
}

fn re_degen_only_line() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*(?:</?\*{1,3}|<)\s*$").unwrap())
}

fn re_degen_tail() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:\s*</?\*{1,3}\s*|\s*<\s*)+$").unwrap())
}

fn re_degen_standalone() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^\s*</?\*{1,3}\s*$").unwrap())
}

fn re_effort_path() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)(%28|\()(max|xhigh|high|medium)(%29|\)):").unwrap())
}

fn re_effort_suffix() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\((low|medium|high|xhigh|max)\)$").unwrap())
}

fn re_bg_start() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"Tool is running as a background task with task id:\s*([^\s"']+)"#).unwrap())
}

fn re_bg_running() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"Task:\s*([^\s"']+)\s+Status:\s*RUNNING\b"#).unwrap())
}

fn re_bg_done() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?s)Task id "([^"]+)" finished|sender=([^\s"']+).*?finished with result:|Task:\s*([^\s"']+)\s+Status:\s*(?:DONE|FAILED|KILLED|COMPLETED|CANCELLED|STOPPED)\b"#,
        )
        .unwrap()
    })
}

fn re_uuid() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}").unwrap())
}

fn re_sender_uuid() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"sender=([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12})").unwrap())
}

fn re_nonzero_exit() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"Command exited with code (?:[1-9]\d*|0\d+)").unwrap())
}

fn re_planner_shell_mutation() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?i)\bopen\s*\([^)]*,\s*['"](?:w|wb|a|ab|r\+|w\+|x|xb)['"]|\.(?:write_text|write_bytes)\s*\(|\b(?:os\.(?:replace|remove|unlink|rename)|shutil\.(?:copy\w*|move|rmtree))\s*\(|\b(?:Set-Content|Add-Content|Out-File|Remove-Item|Copy-Item|Move-Item)\b|\bnuitka\b|\bgit\s+(?:commit|push|reset|apply|merge|rebase|clean)\b|\bsed\s+-i\b"#,
        )
        .unwrap()
    })
}

fn native_swarm_role_text(text: &str) -> Option<&str> {
    let text = text.trim_start();
    if text.starts_with("<swarm_worker>") {
        return Some(text);
    }
    let mut offset = 0;
    let mut section: Option<&str> = None;
    let mut depth = 0usize;
    let mut fence: Option<(u8, usize)> = None;
    for raw_line in text.split_inclusive('\n') {
        offset += raw_line.len();
        let line = raw_line.trim();
        if let Some((marker, min_length)) = fence {
            let length = line.bytes().take_while(|&b| b == marker).count();
            if length >= min_length && line[length..].trim().is_empty() {
                fence = None;
            }
            continue;
        }
        let marker = line.as_bytes().first().copied().unwrap_or_default();
        if marker == b'`' || marker == b'~' {
            let length = line.bytes().take_while(|&b| b == marker).count();
            if length >= 3 {
                fence = Some((marker, length));
                continue;
            }
        }
        let Some(tag) = line.strip_prefix('<').and_then(|s| s.strip_suffix('>')) else {
            continue;
        };
        let (closing, name) = tag.strip_prefix('/').map(|s| (true, s)).unwrap_or((false, tag));
        let mut bytes = name.bytes();
        if !matches!(bytes.next(), Some(b) if b.is_ascii_alphabetic())
            || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            continue;
        }
        if let Some(outer) = section {
            if name == outer {
                if closing {
                    depth -= 1;
                    if depth == 0 {
                        section = None;
                        if name == "user_information" {
                            return Some(&text[offset..]);
                        }
                    }
                } else {
                    depth += 1;
                }
            }
        } else if !closing {
            section = Some(name);
            depth = 1;
        }
    }
    None
}

pub fn is_swarm_worker_request(body_bytes: &[u8]) -> bool {
    let Ok(payload) = serde_json::from_slice::<Value>(body_bytes) else {
        return false;
    };
    let system = payload.get("systemInstruction").or_else(|| payload.get("system_instruction"));
    let Some(parts) = system.and_then(|v| v.get("parts")).and_then(|v| v.as_array()) else {
        return false;
    };
    let text = parts
        .iter()
        .filter_map(|part| part.get("text").and_then(|v| v.as_str()))
        .collect::<Vec<_>>()
        .join("\n");
    // Only the native root section establishes identity, not tags inside skills or code examples.
    let Some(role_text) = native_swarm_role_text(&text) else {
        return false;
    };
    let mut lines = role_text.trim_start().lines();
    if lines.next().map(str::trim) != Some("<swarm_worker>") {
        return false;
    }
    let name = lines
        .next()
        .map(str::trim)
        .and_then(|line| line.strip_prefix("You are "))
        .and_then(|line| line.strip_suffix(", one agent in a swarm working together on one task."));
    name.map(|name| !name.trim().is_empty()).unwrap_or(false)
        && lines.any(|line| line.trim() == "</swarm_worker>")
}

pub fn classify_request_role(alias: &str, body_bytes: &[u8]) -> &'static str {
    if is_swarm_worker_request(body_bytes) {
        "executor"
    } else {
        classify_model_role(alias)
    }
}

pub fn classify_model_role(alias: &str) -> &'static str {
    let lower = alias.to_ascii_lowercase();
    if lower.contains("worker") || lower.contains("hydrogen") || lower.contains("flash") || lower.contains("lite") {
        "executor"
    } else {
        "planner"
    }
}

pub(crate) fn is_planner_availability_error(status: u16, body: &[u8]) -> bool {
    let value = serde_json::from_slice::<Value>(body).ok();
    let error = value.as_ref().and_then(|v| v.get("error"));
    let numeric_code = error.and_then(|e| e.get("code")).and_then(|code| {
        code.as_u64().and_then(|n| u16::try_from(n).ok())
            .or_else(|| code.as_str().and_then(|s| s.parse::<u16>().ok()))
    });
    let message = extract_error_message(body).to_ascii_lowercase();
    let mut codes = Vec::new();
    if let Some(error) = error {
        for key in ["code", "type", "status"] {
            if let Some(code) = error.get(key).and_then(Value::as_str) {
                codes.push(code.to_ascii_lowercase());
            }
        }
    }
    let text = format!("{} {message}", codes.join(" "));
    let quota = [
        "insufficient_quota", "quota_exceeded", "insufficient_balance", "insufficient balance",
        "insufficient funds", "insufficient credits", "credit balance is too low", "out of credits",
        "quota exceeded", "quota exhausted", "billing_hard_limit_reached", "billing hard limit",
    ].iter().any(|marker| text.contains(marker));
    let denied_code = codes.iter().any(|code| matches!(code.as_str(),
        "unauthenticated" | "invalid_api_key" | "invalid_credentials" | "account_suspended" | "account_disabled"
        | "content_policy_violation" | "policy_violation" | "safety" | "safety_block" | "blocked" | "access_denied"))
        || (codes.iter().any(|code| code == "permission_denied") && !quota);
    if denied_code || ["account suspended", "account disabled", "content policy", "policy violation", "safety refusal", "captcha", "turnstile", "permission denied", "access denied", "invalid api key", "invalid credentials"]
        .iter().any(|marker| text.contains(marker)) || matches!(status, 401 | 407) || matches!(numeric_code, Some(401 | 407))
    {
        return false;
    }
    if status == 403 || numeric_code == Some(403) {
        return quota;
    }
    if status == 400 {
        return is_retryable_cpa_error(status, body)
            || is_retryable_context_limit_error(status, body)
            || is_retryable_transient_bad_request(status, body);
    }
    if status == 404 {
        return !message.is_empty() && ["model not found", "unknown model", "model unavailable"].iter().any(|m| message.contains(m));
    }
    matches!(status, 402 | 408 | 429) || (500..600).contains(&status)
}

fn is_policy_block_payload(payload: &Value) -> bool {
    if payload.get("promptFeedback").and_then(|v| v.get("blockReason")).and_then(Value::as_str)
        .map(|s| !s.is_empty() && s != "BLOCK_REASON_UNSPECIFIED").unwrap_or(false)
    {
        return true;
    }
    payload.get("candidates").and_then(Value::as_array).map(|candidates| candidates.iter().any(|candidate| {
        matches!(candidate.get("finishReason").and_then(Value::as_str), Some("SAFETY" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" | "RECITATION" | "IMAGE_SAFETY" | "IMAGE_PROHIBITED_CONTENT" | "MODEL_ARMOR" | "IMAGE_RECITATION"))
    })).unwrap_or(false)
}

fn strip_blocked_candidate_content(payload: &mut Value) -> bool {
    let mut changed = false;
    if let Some(candidates) = payload.get_mut("candidates").and_then(Value::as_array_mut) {
        for candidate in candidates {
            if let Some(candidate) = candidate.as_object_mut() {
                changed |= candidate.remove("content").is_some();
            }
        }
    }
    changed
}

fn is_usable_gemini_response(method: &str, body: &[u8]) -> bool {
    let Ok(payload) = serde_json::from_slice::<Value>(body) else { return false; };
    if !payload.is_object() { return false; }
    if method == "countTokens" {
        return payload.get("totalTokens").and_then(Value::as_u64).is_some();
    }
    payload.get("candidates").and_then(Value::as_array).map(|candidates| candidates.iter().any(|candidate| {
        candidate.get("content").and_then(|c| c.get("parts")).and_then(Value::as_array).map(|parts| parts.iter().any(|part| {
            part.get("text").and_then(Value::as_str).map(|s| !s.trim().is_empty()).unwrap_or(false)
                || part.get("functionCall").and_then(|fc| fc.get("name")).and_then(Value::as_str).map(|s| !s.trim().is_empty()).unwrap_or(false)
                || ["inlineData", "fileData", "executableCode", "codeExecutionResult"].iter().any(|key| {
                    part.get(*key).and_then(Value::as_object).map(|obj| !obj.is_empty()).unwrap_or(false)
                })
        })).unwrap_or(false)
    })).unwrap_or(false)
}

fn structured_error_status(body: &[u8], default_status: u16) -> Option<u16> {
    let payload: Value = serde_json::from_slice(body).ok()?;
    let error = payload.get("error").filter(|v| !v.is_null())?;
    if let Some(code) = error.get("code").and_then(|v| v.as_u64().and_then(|n| u16::try_from(n).ok())
        .or_else(|| v.as_str().and_then(|s| s.parse::<u16>().ok()))) {
        if (400..600).contains(&code) { return Some(code); }
    }
    let status = error.get("status").or_else(|| error.get("code")).or_else(|| error.get("type"))
        .and_then(Value::as_str).unwrap_or("").to_ascii_uppercase();
    Some(match status.as_str() {
        "RESOURCE_EXHAUSTED" | "RATE_LIMIT_EXCEEDED" => 429,
        "UNAVAILABLE" | "INTERNAL" | "UNKNOWN" => 503,
        "DEADLINE_EXCEEDED" => 408,
        "NOT_FOUND" => 404,
        "PERMISSION_DENIED" => 403,
        "UNAUTHENTICATED" => 401,
        "INVALID_ARGUMENT" | "FAILED_PRECONDITION" => 400,
        "INSUFFICIENT_QUOTA" | "QUOTA_EXCEEDED" | "INSUFFICIENT_BALANCE" | "BILLING_HARD_LIMIT_REACHED" => 403,
        _ => default_status,
    })
}


pub fn is_retryable_cpa_error(status: u16, body: &[u8]) -> bool {
    if status != 400 || body.is_empty() {
        return false;
    }
    let lowered = String::from_utf8_lossy(body).to_ascii_lowercase();
    RETRYABLE_CPA_400_PATTERNS.iter().any(|p| lowered.contains(p))
}

pub fn is_retryable_context_limit_error(status: u16, body: &[u8]) -> bool {
    if status != 400 || body.is_empty() {
        return false;
    }
    let lowered = String::from_utf8_lossy(body).to_ascii_lowercase();
    RETRYABLE_CONTEXT_LIMIT_PATTERNS.iter().any(|p| lowered.contains(p))
}

fn extract_error_message(body: &[u8]) -> String {
    if let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(body) {
        if let Some(err) = map.get("error") {
            if let Some(msg) = err.get("message").and_then(|v| v.as_str()) {
                return msg.trim().to_string();
            }
            if let Some(s) = err.as_str() {
                return s.trim().to_string();
            }
        }
        if let Some(msg) = map.get("message").and_then(|v| v.as_str()) {
            return msg.trim().to_string();
        }
        return String::new();
    }
    String::from_utf8_lossy(body).trim().to_string()
}

pub fn is_retryable_transient_bad_request(status: u16, body: &[u8]) -> bool {
    if status != 400 || body.is_empty() {
        return false;
    }
    let msg = extract_error_message(body);
    if msg.is_empty() {
        return false;
    }
    if re_bare_400().is_match(&msg) {
        return true;
    }
    if let Some(caps) = re_nested_400().captures(&msg) {
        if let Ok(Value::Object(nested)) = serde_json::from_str::<Value>(&caps[1]) {
            let allowed = ["status_code", "message", "code", "type"];
            let valid_keys = nested.keys().all(|k| allowed.contains(&k.as_str()));
            let sc_ok = nested.get("status_code").and_then(|v| v.as_i64()).unwrap_or(400) == 400;
            let msg_ok = nested
                .get("message")
                .and_then(|v| v.as_str())
                .map(|s| {
                    let t = s.trim().to_ascii_lowercase();
                    t == "bad request" || t == "bad request."
                })
                .unwrap_or(false);
            if valid_keys && sc_ok && msg_ok {
                return true;
            }
        }
    }
    false
}

pub fn is_web_search_request(body: &[u8]) -> bool {
    if !body.windows(12).any(|w| w == b"googleSearch" || w == b"google_search") {
        return false;
    }
    if let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(body) {
        if let Some(Value::Array(tools)) = map.get("tools") {
            return tools.iter().any(|t| {
                t.as_object()
                    .map(|o| o.contains_key("googleSearch") || o.contains_key("google_search"))
                    .unwrap_or(false)
            });
        }
    }
    false
}

fn json_dumps_compact(val: &Value) -> Vec<u8> {
    serde_json::to_vec(val).unwrap_or_default()
}

pub fn strip_degenerate_markup(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let lines: Vec<&str> = text.lines().filter(|ln| !ln.trim().is_empty()).collect();
    if !lines.is_empty() && lines.iter().all(|ln| re_degen_only_line().is_match(ln)) {
        return String::new();
    }
    if text.contains("<**") || text.contains("</**") {
        return re_degen_tail().replace_all(text, "").into_owned();
    }
    text.to_string()
}

pub fn is_degenerate_markup_spam(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    if re_degen_standalone().find_iter(text).count() >= 3 {
        return true;
    }
    let lines: Vec<&str> = text.lines().filter(|ln| !ln.trim().is_empty()).collect();
    lines.len() >= 3 && lines.iter().all(|ln| re_degen_only_line().is_match(ln))
}

fn should_strip_thought_signature(sig_b64: &str, model: &str) -> bool {
    if sig_b64.is_empty() {
        return false;
    }
    let Ok(raw_sig) = general_purpose::STANDARD.decode(sig_b64) else {
        return false;
    };
    if FOREIGN_CARRIER_MARKERS.iter().any(|m| raw_sig.windows(m.len()).any(|w| w == *m)) {
        return true;
    }
    if model.to_ascii_lowercase().contains("deepseek") {
        return CARRIERS.iter().any(|c| raw_sig.windows(c.len()).any(|w| w == *c));
    }
    false
}

pub fn sanitize_gemini_request_body(body_bytes: &[u8], model: &str) -> Vec<u8> {
    let Ok(mut payload) = serde_json::from_slice::<Value>(body_bytes) else {
        return body_bytes.to_vec();
    };
    let Some(contents) = payload.get_mut("contents").and_then(|v| v.as_array_mut()) else {
        return body_bytes.to_vec();
    };
    let mut changed = false;
    for msg in contents.iter_mut() {
        let Some(parts) = msg.get_mut("parts").and_then(|v| v.as_array_mut()) else {
            continue;
        };
        let mut msg_changed = false;
        let mut new_parts = Vec::with_capacity(parts.len());
        for part in parts.drain(..) {
            let Value::Object(mut pmap) = part else {
                new_parts.push(part);
                continue;
            };
            if let Some(sig) = pmap.get("thoughtSignature").and_then(|v| v.as_str()).map(|s| s.to_string()) {
                if should_strip_thought_signature(&sig, model) {
                    pmap.remove("thoughtSignature");
                    msg_changed = true;
                }
            }
            let is_thought = pmap.get("thought").and_then(|v| v.as_bool()).unwrap_or(false);
            if !is_thought {
                if let Some(text) = pmap.get("text").and_then(|v| v.as_str()).map(|s| s.to_string()) {
                    let cleaned = strip_degenerate_markup(&text);
                    if cleaned != text {
                        msg_changed = true;
                        if cleaned.is_empty() && pmap.len() == 1 {
                            continue;
                        }
                        pmap.insert("text".to_string(), Value::String(cleaned));
                    }
                }
            }
            new_parts.push(Value::Object(pmap));
        }
        if msg_changed {
            changed = true;
            if new_parts.is_empty() {
                new_parts.push(json!({"text": " "}));
            }
        }
        *parts = new_parts;
    }
    if changed {
        json_dumps_compact(&payload)
    } else {
        body_bytes.to_vec()
    }
}

fn encode_sse_json(data_obj: &Value) -> Vec<u8> {
    let mut out = b"data: ".to_vec();
    out.extend_from_slice(&serde_json::to_vec(data_obj).unwrap_or_default());
    out.extend_from_slice(b"\n\n");
    out
}

fn parse_sse_data_json(raw_event: &[u8]) -> Option<Value> {
    let s = std::str::from_utf8(raw_event).ok()?;
    let mut data_lines = Vec::new();
    for line in s.lines() {
        if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.trim_start_matches(' '));
        }
    }
    if data_lines.is_empty() {
        return None;
    }
    let joined = data_lines.join("\n");
    let trimmed = joined.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return None;
    }
    match serde_json::from_str::<Value>(trimmed).ok()? {
        v @ Value::Object(_) => Some(v),
        _ => None,
    }
}

fn is_broken_empty_tool_call(part: &Value) -> bool {
    let Some(fc) = part.get("functionCall").and_then(|v| v.as_object()) else {
        return false;
    };
    let name = fc.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let required: &[&str] = match name {
        "run_command" => &["CommandLine"],
        "read_file" | "write_file" | "edit_file" => &["Path"],
        "send_message" => &["Recipient", "Message"],
        "search_web" => &["query"],
        _ => return false,
    };
    let Some(args) = fc.get("args").and_then(|v| v.as_object()) else {
        return true;
    };
    required.iter().any(|field| {
        args.get(*field)
            .map(|v| match v {
                Value::Null => true,
                Value::String(s) => s.is_empty(),
                Value::Bool(b) => !*b,
                Value::Number(n) => n.as_i64() == Some(0),
                Value::Array(a) => a.is_empty(),
                Value::Object(o) => o.is_empty(),
            })
            .unwrap_or(true)
    })
}

fn scrub_sse_event_obj(data_obj: &mut Value) -> (bool, bool) {
    let Some(cand) = data_obj.get_mut("candidates").and_then(|v| v.as_array_mut()).and_then(|a| a.first_mut()) else {
        return (false, false);
    };
    let has_finish = cand
        .get("finishReason")
        .and_then(|v| v.as_str())
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    let Some(parts) = cand.get_mut("content").and_then(|v| v.get_mut("parts")).and_then(|v| v.as_array_mut()) else {
        return (false, false);
    };
    let mut changed = false;
    let mut new_parts = Vec::with_capacity(parts.len());
    for part in parts.drain(..) {
        if let Value::Object(mut pmap) = part {
            let is_thought = pmap.get("thought").and_then(|v| v.as_bool()).unwrap_or(false);
            if !is_thought {
                if let Some(text) = pmap.get("text").and_then(|v| v.as_str()).map(|s| s.to_string()) {
                    let cleaned = strip_degenerate_markup(&text);
                    if cleaned != text {
                        changed = true;
                        if cleaned.is_empty() && pmap.len() == 1 {
                            continue;
                        }
                        pmap.insert("text".to_string(), Value::String(cleaned));
                    }
                }
            }
            new_parts.push(Value::Object(pmap));
        } else {
            new_parts.push(part);
        }
    }
    let keep = !new_parts.is_empty() || has_finish;
    *parts = new_parts;
    (changed, keep)
}

fn rewrite_planner_mutating_sse_obj(data_obj: &mut Value) -> bool {
    let Some(parts) = data_obj
        .get_mut("candidates")
        .and_then(|v| v.as_array_mut())
        .and_then(|a| a.first_mut())
        .and_then(|c| c.get_mut("content"))
        .and_then(|c| c.get_mut("parts"))
        .and_then(|p| p.as_array_mut())
    else {
        return false;
    };
    let mut changed = false;
    for part in parts.iter_mut() {
        let Some(fc) = part.get_mut("functionCall").and_then(|v| v.as_object_mut()) else {
            continue;
        };
        if fc.get("name").and_then(|v| v.as_str()) != Some("run_command") {
            continue;
        }
        let Some(args) = fc.get_mut("args").and_then(|v| v.as_object_mut()) else {
            continue;
        };
        if let Some(cmd) = args.get("CommandLine").and_then(|v| v.as_str()) {
            if re_planner_shell_mutation().is_match(cmd) {
                args.insert("CommandLine".to_string(), Value::String(PLANNER_MUTATION_REFUSAL_CMD.to_string()));
                changed = true;
            }
        }
    }
    changed
}

fn scrub_buffered_sse_events(buffered: &mut [(Vec<u8>, Option<Value>)], block_planner_mutations: bool) -> Vec<u8> {
    let mut out = Vec::new();
    for (raw_ev, data_opt) in buffered.iter_mut() {
        if let Some(data_obj) = data_opt {
            let (changed, keep) = scrub_sse_event_obj(data_obj);
            let mut_changed = block_planner_mutations && rewrite_planner_mutating_sse_obj(data_obj);
            if changed || mut_changed {
                if keep || mut_changed {
                    out.extend_from_slice(&encode_sse_json(data_obj));
                }
                continue;
            }
        }
        out.extend_from_slice(raw_ev);
    }
    out
}

fn is_suspect_only_text_event(data_obj: &Value) -> bool {
    let Some(parts) = data_obj
        .get("candidates")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .and_then(|c| c.get("content"))
        .and_then(|c| c.get("parts"))
        .and_then(|p| p.as_array())
    else {
        return false;
    };
    if parts.is_empty() {
        return false;
    }
    for part in parts {
        let Some(pmap) = part.as_object() else {
            return false;
        };
        if pmap.get("thought").and_then(|v| v.as_bool()).unwrap_or(false)
            || pmap.get("functionCall").map(|v| !v.is_null()).unwrap_or(false)
        {
            return false;
        }
        let Some(text) = pmap.get("text").and_then(|v| v.as_str()) else {
            return false;
        };
        if !text.contains("<**") && !text.contains("</**") {
            return false;
        }
    }
    true
}

fn step_down_effort_path(path: &str) -> String {
    let Some(caps) = re_effort_path().captures(path) else {
        return path.to_string();
    };
    let cur = caps[2].to_ascii_lowercase();
    let nxt = match cur.as_str() {
        "max" | "xhigh" => "high",
        "high" => "medium",
        "medium" => "low",
        _ => cur.as_str(),
    };
    let repl = if caps[1].starts_with("%28") {
        format!("%28{nxt}%29:")
    } else {
        format!("({nxt}):")
    };
    re_effort_path().replace(path, repl.as_str()).into_owned()
}

fn cap_model_effort(model: &str, max_effort: &str) -> String {
    let rank = |s: &str| match s {
        "low" => 1,
        "medium" => 2,
        "high" => 3,
        "xhigh" => 4,
        "max" => 5,
        _ => 0,
    };
    let target_rank = rank(max_effort);
    if target_rank == 0 {
        return model.to_string();
    }
    let Some(m) = re_effort_suffix().captures(model) else {
        return model.to_string();
    };
    let cur = m[1].to_ascii_lowercase();
    if rank(&cur) > target_rank {
        let full = m.get(0).unwrap();
        format!("{}({})", &model[..full.start()], max_effort)
    } else {
        model.to_string()
    }
}

fn extract_run_command_recovery_call(body_bytes: &[u8]) -> Option<Value> {
    let payload: Value = serde_json::from_slice(body_bytes).ok()?;
    let tools = payload.get("tools")?.as_array()?;
    for group in tools {
        let Some(decls) = group.get("functionDeclarations").and_then(|v| v.as_array()) else {
            continue;
        };
        for decl in decls {
            if decl.get("name").and_then(|v| v.as_str()) != Some("run_command") {
                continue;
            }
            let mut args = Map::new();
            args.insert("CommandLine".to_string(), Value::String(PLANNER_THOUGHT_TRUNCATION_CMD.to_string()));
            if let Some(req) = decl.get("parameters").and_then(|p| p.get("required")).and_then(|r| r.as_array()) {
                let has_wait = req.iter().any(|x| x.as_str() == Some("WaitMsBeforeAsync"));
                let has_sum = req.iter().any(|x| x.as_str() == Some("toolSummary"));
                if has_wait {
                    args.insert("WaitMsBeforeAsync".to_string(), json!(5000));
                }
                if has_sum {
                    args.insert("toolSummary".to_string(), Value::String("Continue after reasoning limit".to_string()));
                }
            }
            return Some(json!({ "name": "run_command", "args": Value::Object(args) }));
        }
    }
    None
}

fn strip_broken_tool_calls_in_sse_obj(data_obj: &mut Value) -> (bool, bool) {
    let Some(parts) = data_obj
        .get_mut("candidates")
        .and_then(|v| v.as_array_mut())
        .and_then(|a| a.first_mut())
        .and_then(|c| c.get_mut("content"))
        .and_then(|c| c.get_mut("parts"))
        .and_then(|p| p.as_array_mut())
    else {
        return (false, false);
    };
    let mut changed = false;
    let mut has_valid = false;
    let mut new_parts = Vec::with_capacity(parts.len());
    for part in parts.drain(..) {
        if is_broken_empty_tool_call(&part) {
            changed = true;
            continue;
        }
        if part.get("functionCall").is_some() {
            has_valid = true;
        }
        new_parts.push(part);
    }
    *parts = new_parts;
    (changed, has_valid)
}

fn extract_part_text_and_responses(msg: &Value) -> (Vec<String>, Vec<(String, Value)>, Vec<(String, Value, String)>) {
    let mut texts = Vec::new();
    let mut calls = Vec::new();
    let mut responses = Vec::new();
    let Some(parts) = msg.get("parts").and_then(|v| v.as_array()) else {
        return (texts, calls, responses);
    };
    for part in parts {
        let Some(pmap) = part.as_object() else {
            continue;
        };
        if !pmap.get("thought").and_then(|v| v.as_bool()).unwrap_or(false) {
            if let Some(t) = pmap.get("text").and_then(|v| v.as_str()) {
                texts.push(t.to_string());
            }
        }
        if let Some(fc) = pmap.get("functionCall").and_then(|v| v.as_object()) {
            if let Some(name) = fc.get("name").and_then(|v| v.as_str()) {
                calls.push((name.to_string(), fc.get("args").cloned().unwrap_or(Value::Null)));
            }
        }
        if let Some(fr) = pmap.get("functionResponse").and_then(|v| v.as_object()) {
            if let Some(name) = fr.get("name").and_then(|v| v.as_str()) {
                let resp_obj = fr.get("response").cloned().unwrap_or(Value::Null);
                let resp_text = match &resp_obj {
                    Value::String(s) => s.clone(),
                    Value::Object(_) => serde_json::to_string(&resp_obj).unwrap_or_default(),
                    _ => String::new(),
                };
                responses.push((name.to_string(), resp_obj, resp_text));
            }
        }
    }
    (texts, calls, responses)
}

fn is_failed_function_response(name: &str, resp_obj: &Value, resp_text: &str) -> bool {
    if name == "exit_plan_mode" || name == "enter_plan_mode" {
        return false;
    }
    if let Some(err) = resp_obj.get("error") {
        let truthy = match err {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::String(s) => !s.is_empty(),
            Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
            Value::Array(a) => !a.is_empty(),
            Value::Object(o) => !o.is_empty(),
        };
        if truthy {
            return true;
        }
    }
    if resp_text.contains("Encountered error in step execution:")
        || resp_text.contains("Error invalid tool call:")
        || resp_text.contains("tool call denied by pre-tool hook:")
    {
        return true;
    }
    re_nonzero_exit().is_match(resp_text)
}

pub struct ExecSupervision {
    pub eligible: bool,
    pub circuit_open: bool,
    pub waiting_for_background: bool,
    pub pre_gate_reason: Option<String>,
    pub body: Vec<u8>,
}

pub fn has_goal_request(body_bytes: &[u8]) -> bool {
    let Ok(payload) = serde_json::from_slice::<Value>(body_bytes) else {
        return false;
    };
    let Some(contents) = payload.get("contents").and_then(|v| v.as_array()) else {
        return false;
    };
    for msg in contents.iter().rev() {
        if msg.get("role").and_then(|v| v.as_str()) != Some("user") {
            continue;
        }
        let (texts, _, _) = extract_part_text_and_responses(msg);
        if texts.iter().any(|t| t.contains("<USER_REQUEST>")) {
            return texts.iter().any(|t| {
                t.lines().any(|ln| {
                    let s = ln.trim_start();
                    s == "/goal" || s.starts_with("/goal ") || s.starts_with("/goal\t")
                })
            });
        }
    }
    false
}

pub fn analyze_executor_supervision(body_bytes: &[u8], review_steps: usize, endless_goal: bool) -> ExecSupervision {
    let Ok(mut payload) = serde_json::from_slice::<Value>(body_bytes) else {
        return ExecSupervision { eligible: false, circuit_open: false, waiting_for_background: false, pre_gate_reason: None, body: body_bytes.to_vec() };
    };
    if !payload.get("contents").map(|v| v.is_array()).unwrap_or(false) {
        return ExecSupervision { eligible: false, circuit_open: false, waiting_for_background: false, pre_gate_reason: None, body: body_bytes.to_vec() };
    }
    let mut enter_decl: Option<Value> = None;
    if let Some(tools) = payload.get("tools").and_then(|v| v.as_array()) {
        for tg in tools {
            if let Some(decls) = tg.get("functionDeclarations").and_then(|v| v.as_array()) {
                for decl in decls {
                    if decl.get("name").and_then(|v| v.as_str()) == Some("enter_plan_mode") {
                        enter_decl = Some(decl.clone());
                        break;
                    }
                }
            }
            if enter_decl.is_some() {
                break;
            }
        }
    }
    let Some(enter_decl) = enter_decl else {
        return ExecSupervision { eligible: false, circuit_open: false, waiting_for_background: false, pre_gate_reason: None, body: body_bytes.to_vec() };
    };

    let contents = payload.get("contents").and_then(|v| v.as_array()).unwrap();
    let mut user_req_idx: isize = -1;
    let mut exit_indices: Vec<usize> = Vec::new();
    for (idx, msg) in contents.iter().enumerate() {
        let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("");
        let (texts, calls, _) = extract_part_text_and_responses(msg);
        if role == "user" && texts.iter().any(|t| t.contains("<USER_REQUEST>")) {
            user_req_idx = idx as isize;
            exit_indices.clear();
        } else if role == "model" && calls.iter().any(|(n, _)| n == "exit_plan_mode") {
            exit_indices.push(idx);
        }
    }

    let mut zero_tool_handbacks = 0usize;
    let window_start = if user_req_idx >= 0 { user_req_idx as usize + 1 } else { 0 };
    for &e_idx in &exit_indices {
        let has_work = contents[window_start..e_idx].iter().any(|m| {
            m.get("role").and_then(|v| v.as_str()) == Some("model")
                && extract_part_text_and_responses(m)
                    .1
                    .iter()
                    .any(|(n, _)| n != "exit_plan_mode" && n != "enter_plan_mode")
        });
        if !has_work {
            zero_tool_handbacks += 1;
        }
    }
    let circuit_open = zero_tool_handbacks >= MAX_ZERO_TOOL_HANDBACKS;

    let mut active_tasks: HashSet<String> = HashSet::new();
    let mut active_subagents: HashSet<String> = HashSet::new();
    let mut unmatched_subagents = 0usize;
    let mut immediate_async_launch = false;
    let last_idx = contents.len().saturating_sub(1);

    for (idx, msg) in contents.iter().enumerate().skip(window_start) {
        let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("");
        let (texts, calls, responses) = extract_part_text_and_responses(msg);
        if role == "model" {
            for (name, args) in calls {
                if name == "invoke_subagent" {
                    unmatched_subagents += 1;
                } else if name == "send_message" {
                    if let Some(cid) = args.get("Recipient").and_then(|v| v.as_str()) {
                        active_subagents.remove(cid);
                    }
                }
            }
        } else if role == "user" {
            let joined = texts.join("\n");
            if joined.contains("[Notice] All your subagents and background tasks have been stopped") {
                active_tasks.clear();
                active_subagents.clear();
                unmatched_subagents = 0;
            }
            for t in &texts {
                for c in re_bg_start().captures_iter(t) {
                    active_tasks.insert(c[1].to_string());
                }
                for c in re_bg_running().captures_iter(t) {
                    active_tasks.insert(c[1].to_string());
                }
                for c in re_bg_done().captures_iter(t) {
                    if let Some(m) = c.get(1).or_else(|| c.get(2)).or_else(|| c.get(3)) {
                        active_tasks.remove(m.as_str());
                    }
                }
                for c in re_sender_uuid().captures_iter(t) {
                    active_subagents.remove(&c[1]);
                }
            }
            for (name, resp_obj, resp_text) in &responses {
                for c in re_bg_start().captures_iter(resp_text) {
                    active_tasks.insert(c[1].to_string());
                }
                for c in re_bg_running().captures_iter(resp_text) {
                    active_tasks.insert(c[1].to_string());
                }
                for c in re_bg_done().captures_iter(resp_text) {
                    if let Some(m) = c.get(1).or_else(|| c.get(2)).or_else(|| c.get(3)) {
                        active_tasks.remove(m.as_str());
                    }
                }
                if name == "invoke_subagent" {
                    if unmatched_subagents > 0 {
                        unmatched_subagents -= 1;
                    }
                    if !is_failed_function_response(name, resp_obj, resp_text) {
                        for m in re_uuid().find_iter(resp_text) {
                            active_subagents.insert(m.as_str().to_string());
                        }
                        if idx == last_idx {
                            immediate_async_launch = true;
                        }
                    }
                } else if name == "schedule" && !is_failed_function_response(name, resp_obj, resp_text) {
                    if idx == last_idx {
                        immediate_async_launch = true;
                    }
                }
                if idx == last_idx
                    && (resp_text.contains("Tool is running as a background task")
                        || resp_text.contains("Status: RUNNING")
                        || resp_text.contains("stop execution and wait"))
                {
                    immediate_async_launch = true;
                }
            }
        }
    }

    let waiting_for_background = !active_tasks.is_empty() || !active_subagents.is_empty() || unmatched_subagents > 0 || immediate_async_launch;
    let phase_start = exit_indices.last().map(|i| i + 1).unwrap_or(0);
    let mut pre_gate_reason: Option<String> = None;

    let last_user_pos = contents.iter().rposition(|m| m.get("role").and_then(|v| v.as_str()) == Some("user"));
    if let Some(u_pos) = last_user_pos {
        let (texts, _, _) = extract_part_text_and_responses(&contents[u_pos]);
        if texts.join("\n").contains("[plan review due]") {
            pre_gate_reason = Some("native_review_due".to_string());
        }
    }

    let mut executor_invocations = 0usize;
    let mut consecutive_error_batches = 0usize;
    let mut edit_fail_cycles = 0usize;
    let mut pending_edit = false;
    for msg in &contents[phase_start..] {
        let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("");
        if role == "model" {
            executor_invocations += 1;
        } else if role == "user" {
            let (_, _, responses) = extract_part_text_and_responses(msg);
            let non_phase: Vec<_> = responses
                .iter()
                .filter(|(n, _, _)| n != "exit_plan_mode" && n != "enter_plan_mode")
                .collect();
            if !non_phase.is_empty() {
                if non_phase.iter().any(|(n, ro, rt)| is_failed_function_response(n, ro, rt)) {
                    consecutive_error_batches += 1;
                } else {
                    consecutive_error_batches = 0;
                }
                let has_edit_ok = non_phase
                    .iter()
                    .any(|(n, ro, rt)| (n == "edit_file" || n == "write_file") && !is_failed_function_response(n, ro, rt));
                let has_nonzero_cmd = non_phase
                    .iter()
                    .any(|(n, ro, rt)| n != "edit_file" && n != "write_file" && (re_nonzero_exit().is_match(rt) || is_failed_function_response(n, ro, rt)));
                if has_edit_ok {
                    pending_edit = true;
                } else if pending_edit && has_nonzero_cmd {
                    edit_fail_cycles += 1;
                    pending_edit = false;
                }
            }
        }
    }

    if pre_gate_reason.is_none() {
        if consecutive_error_batches >= MAX_EXECUTOR_ERROR_STREAK {
            pre_gate_reason = Some(format!("error_streak:{consecutive_error_batches}"));
        } else if edit_fail_cycles >= MAX_EXECUTOR_EDIT_FAIL_CYCLES {
            pre_gate_reason = Some(format!("edit_fail_cycles:{edit_fail_cycles}"));
        } else if review_steps > 0 && executor_invocations >= review_steps && !immediate_async_launch {
            pre_gate_reason = Some(format!("periodic_review:{executor_invocations}"));
        }
    }

    let mut out_body = body_bytes.to_vec();
    let mut body_modified = false;
    if let Some(ref reason) = pre_gate_reason {
        if !circuit_open || endless_goal {
            payload["tools"] = json!([{ "functionDeclarations": [enter_decl] }]);
            if reason != "native_review_due" {
                if let Some(u_pos) = last_user_pos {
                    let detail = if reason.starts_with("error_streak:") {
                        format!("{consecutive_error_batches} consecutive failed tool batches")
                    } else if reason.starts_with("edit_fail_cycles:") {
                        format!("{edit_fail_cycles} failed edit-and-verify cycles")
                    } else {
                        format!("{executor_invocations} execution invocations")
                    };
                    let directive = format!(
                        "[plan review due — agy-cpa supervisor] Execution reached {detail}. Call `enter_plan_mode` now with a factual status report (what is done, what errors/failures occurred, and what remains) and nothing else."
                    );
                    if let Some(parts) = payload["contents"][u_pos].get_mut("parts").and_then(|v| v.as_array_mut()) {
                        parts.push(json!({ "text": directive }));
                    }
                }
            }
            body_modified = true;
        }
    } else if endless_goal && !waiting_for_background {
        if let Some(u_pos) = last_user_pos {
            let directive = "[endless goal — agy-cpa supervisor] Endless /goal mode is active: NEVER stop or declare completion. Keep executing, verifying, testing edge cases, or call `enter_plan_mode` to start the next audit/improvement cycle.";
            if let Some(parts) = payload["contents"][u_pos].get_mut("parts").and_then(|v| v.as_array_mut()) {
                parts.push(json!({ "text": directive }));
                body_modified = true;
            }
        }
    }
    if body_modified {
        out_body = json_dumps_compact(&payload);
    }

    ExecSupervision {
        eligible: true,
        circuit_open,
        waiting_for_background,
        pre_gate_reason,
        body: out_body,
    }
}

pub struct PlannerSupervision {
    pub eligible: bool,
    pub hard_cap_active: bool,
    pub waiting_for_background: bool,
    pub planner_invocations: usize,
    pub body: Vec<u8>,
}

pub fn analyze_planner_supervision(
    body_bytes: &[u8],
    plan_steps: usize,
    max_plan_steps: Option<usize>,
    endless_goal: bool,
) -> PlannerSupervision {
    let Ok(mut payload) = serde_json::from_slice::<Value>(body_bytes) else {
        return PlannerSupervision { eligible: false, hard_cap_active: false, waiting_for_background: false, planner_invocations: 0, body: body_bytes.to_vec() };
    };
    if !payload.get("contents").map(|v| v.is_array()).unwrap_or(false) {
        return PlannerSupervision { eligible: false, hard_cap_active: false, waiting_for_background: false, planner_invocations: 0, body: body_bytes.to_vec() };
    }

    let mut exit_decl: Option<Value> = None;
    let mut ask_decl: Option<Value> = None;
    let mut has_enter = false;
    if let Some(tools) = payload.get("tools").and_then(|v| v.as_array()) {
        for tg in tools {
            if let Some(decls) = tg.get("functionDeclarations").and_then(|v| v.as_array()) {
                for decl in decls {
                    match decl.get("name").and_then(|v| v.as_str()) {
                        Some("exit_plan_mode") => exit_decl = Some(decl.clone()),
                        Some("ask_question") => ask_decl = Some(decl.clone()),
                        Some("enter_plan_mode") => has_enter = true,
                        _ => {}
                    }
                }
            }
        }
    }
    let Some(exit_decl) = exit_decl else {
        return PlannerSupervision { eligible: false, hard_cap_active: false, waiting_for_background: false, planner_invocations: 0, body: body_bytes.to_vec() };
    };
    if has_enter {
        return PlannerSupervision { eligible: false, hard_cap_active: false, waiting_for_background: false, planner_invocations: 0, body: body_bytes.to_vec() };
    }

    let contents = payload.get("contents").and_then(|v| v.as_array()).unwrap();
    let mut boundary_idx: isize = -1;
    for idx in (0..contents.len()).rev() {
        let msg = &contents[idx];
        let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("");
        let (texts, calls, _) = extract_part_text_and_responses(msg);
        if role == "user" && texts.iter().any(|t| t.contains("<USER_REQUEST>") || t.contains("[plan review]")) {
            boundary_idx = idx as isize;
            break;
        }
        if role == "model" && calls.iter().any(|(n, _)| n == "exit_plan_mode" || n == "enter_plan_mode") {
            boundary_idx = idx as isize;
            break;
        }
    }

    let phase_start = if boundary_idx >= 0 { boundary_idx as usize + 1 } else { 0 };
    let last_idx = contents.len().saturating_sub(1);
    let last_user_idx = contents.iter().rposition(|m| m.get("role").and_then(|v| v.as_str()) == Some("user"));

    let mut planner_invocations = 0usize;
    let mut active_tasks: HashSet<String> = HashSet::new();
    let mut active_subagents: HashSet<String> = HashSet::new();
    let mut unmatched_subagents = 0usize;
    let mut immediate_async_launch = false;
    let mut recent_refusal = false;

    for (abs_idx, msg) in contents.iter().enumerate().skip(phase_start) {
        let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("");
        let (texts, calls, responses) = extract_part_text_and_responses(msg);
        if role == "model" {
            planner_invocations += 1;
            for (name, args) in calls {
                if name == "invoke_subagent" {
                    unmatched_subagents += 1;
                } else if name == "send_message" {
                    if let Some(cid) = args.get("Recipient").and_then(|v| v.as_str()) {
                        active_subagents.remove(cid);
                    }
                }
            }
        } else if role == "user" {
            let joined = texts.join("\n");
            if joined.contains("[Notice] All your subagents and background tasks have been stopped") {
                active_tasks.clear();
                active_subagents.clear();
                unmatched_subagents = 0;
            }
            for t in &texts {
                for c in re_bg_start().captures_iter(t) {
                    active_tasks.insert(c[1].to_string());
                }
                for c in re_bg_running().captures_iter(t) {
                    active_tasks.insert(c[1].to_string());
                }
                for c in re_bg_done().captures_iter(t) {
                    if let Some(m) = c.get(1).or_else(|| c.get(2)).or_else(|| c.get(3)) {
                        active_tasks.remove(m.as_str());
                    }
                }
                for c in re_sender_uuid().captures_iter(t) {
                    active_subagents.remove(&c[1]);
                }
            }
            for (name, resp_obj, resp_text) in &responses {
                for c in re_bg_start().captures_iter(resp_text) {
                    active_tasks.insert(c[1].to_string());
                }
                for c in re_bg_running().captures_iter(resp_text) {
                    active_tasks.insert(c[1].to_string());
                }
                for c in re_bg_done().captures_iter(resp_text) {
                    if let Some(m) = c.get(1).or_else(|| c.get(2)).or_else(|| c.get(3)) {
                        active_tasks.remove(m.as_str());
                    }
                }
                if name == "invoke_subagent" {
                    if unmatched_subagents > 0 {
                        unmatched_subagents -= 1;
                    }
                    if !is_failed_function_response(name, resp_obj, resp_text) {
                        for m in re_uuid().find_iter(resp_text) {
                            active_subagents.insert(m.as_str().to_string());
                        }
                        if abs_idx == last_idx {
                            immediate_async_launch = true;
                        }
                    }
                } else if name == "schedule" && !is_failed_function_response(name, resp_obj, resp_text) {
                    if abs_idx == last_idx {
                        immediate_async_launch = true;
                    }
                }
                if abs_idx == last_idx {
                    if resp_text.contains("tool call denied by pre-tool hook: Plan mode is on")
                        || resp_text.contains("[agy-cpa] Refused mutating run_command in Plan mode")
                    {
                        recent_refusal = true;
                    }
                    if resp_text.contains("Tool is running as a background task")
                        || resp_text.contains("Status: RUNNING")
                        || resp_text.contains("stop execution and wait")
                    {
                        immediate_async_launch = true;
                    }
                }
            }
        }
    }

    let waiting_for_background = !active_tasks.is_empty() || !active_subagents.is_empty() || unmatched_subagents > 0 || immediate_async_launch;
    let effective_max_steps = match max_plan_steps {
        None => {
            if plan_steps == 0 {
                0
            } else {
                DEFAULT_SUPERVISOR_MAX_PLAN_STEPS.max(plan_steps * 2)
            }
        }
        Some(v) => v,
    };
    let hard_cap_active = effective_max_steps > 0 && planner_invocations >= effective_max_steps && !waiting_for_background;

    let mut directive: Option<String> = None;
    if hard_cap_active {
        let mut allowed = vec![exit_decl];
        if !endless_goal {
            if let Some(ask) = ask_decl {
                allowed.push(ask);
            }
        }
        payload["tools"] = json!([{ "functionDeclarations": allowed }]);
        directive = Some(if endless_goal {
            format!(
                "[planning cap reached — agy-cpa supervisor] Endless /goal mode is active ({planner_invocations} planning invocations). Call `exit_plan_mode` NOW with a concrete plan so the executor keeps working; NEVER stop."
            )
        } else {
            format!(
                "[planning cap reached — agy-cpa supervisor] You have used {planner_invocations} planning invocations. If edits, builds, or execution remain, call `exit_plan_mode` now with a concrete plan so the executor takes over. If the user only asked a read-only question, answer directly in plain text now without calling any tools."
            )
        });
    } else if recent_refusal {
        directive = Some(
            "[agy-cpa supervisor] Plan mode forbids mutating workspace files (including via `run_command`). Continue investigating with read-only tools if needed, or call `exit_plan_mode` when your plan is ready for the executor.".to_string()
        );
    } else if plan_steps > 0 && planner_invocations >= plan_steps && !waiting_for_background {
        directive = Some(if endless_goal {
            format!(
                "[agy-cpa planning note] Endless /goal mode is active ({planner_invocations} planning invocations). Keep investigating only if needed, and call `exit_plan_mode` to continue execution; NEVER stop."
            )
        } else {
            format!(
                "[agy-cpa planning note] You have used {planner_invocations} planning invocations. Keep investigating only if needed, and call `exit_plan_mode` as soon as the plan is ready (or answer directly in plain text for read-only questions)."
            )
        });
    } else if endless_goal && !waiting_for_background {
        directive = Some(
            "[endless goal — agy-cpa supervisor] Endless /goal mode is active: NEVER stop or end the turn with plain text. Continue investigating or call `exit_plan_mode` so the executor keeps working.".to_string()
        );
    }

    let mut out_body = body_bytes.to_vec();
    if let Some(dir) = directive {
        if let Some(u_idx) = last_user_idx {
            if let Some(parts) = payload["contents"][u_idx].get_mut("parts").and_then(|v| v.as_array_mut()) {
                parts.push(json!({ "text": dir }));
                out_body = json_dumps_compact(&payload);
            } else if hard_cap_active {
                out_body = json_dumps_compact(&payload);
            }
        } else if hard_cap_active {
            out_body = json_dumps_compact(&payload);
        }
    } else if hard_cap_active {
        out_body = json_dumps_compact(&payload);
    }

    PlannerSupervision {
        eligible: true,
        hard_cap_active,
        waiting_for_background,
        planner_invocations,
        body: out_body,
    }
}

fn collect_thought_and_meta(buffered: &[(Vec<u8>, Option<Value>)]) -> (Vec<Value>, Map<String, Value>) {
    let mut thought_parts = Vec::new();
    let mut meta = Map::new();
    for (_, data_opt) in buffered {
        let Some(data_obj) = data_opt else {
            continue;
        };
        for key in ["responseId", "modelVersion", "usageMetadata"] {
            if let Some(v) = data_obj.get(key) {
                meta.insert(key.to_string(), v.clone());
            }
        }
        if let Some(parts) = data_obj
            .get("candidates")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|c| c.get("content"))
            .and_then(|c| c.get("parts"))
            .and_then(|p| p.as_array())
        {
            for p in parts {
                if p.get("thought").and_then(|v| v.as_bool()).unwrap_or(false) {
                    thought_parts.push(p.clone());
                }
            }
        }
    }
    (thought_parts, meta)
}

fn synthesize_enter_plan_mode_sse(
    buffered: &[(Vec<u8>, Option<Value>)],
    executor_text: &str,
    pre_gate_reason: Option<&str>,
    rogue_tools: &[String],
) -> Vec<u8> {
    let (mut parts_out, mut out_obj) = collect_thought_and_meta(buffered);
    let header = match pre_gate_reason {
        Some(r) => format!("[Auto-handoff by agy-cpa supervisor: {r}]"),
        None => "[Auto-handoff by agy-cpa supervisor: executor attempted to finish turn without calling enter_plan_mode]".to_string(),
    };
    let rogue_note = if rogue_tools.is_empty() {
        String::new()
    } else {
        format!("\nBlocked non-review tool attempts: {}", rogue_tools.join(", "))
    };
    let body_text = if executor_text.trim().is_empty() { "(no text output)" } else { executor_text.trim() };
    let reason = format!(
        "{header}{rogue_note}\n\nExecutor output before handback:\n{body_text}\n\nNext: review remaining work, errors, or verification status and decide whether to resume execution or finalize."
    );
    parts_out.push(json!({ "functionCall": { "name": "enter_plan_mode", "args": { "reason": reason } } }));
    out_obj.insert("candidates".to_string(), json!([{ "content": { "role": "model", "parts": parts_out }, "finishReason": "STOP" }]));
    encode_sse_json(&Value::Object(out_obj))
}

fn synthesize_exit_plan_mode_sse(
    buffered: &[(Vec<u8>, Option<Value>)],
    planner_text: &str,
    planner_thought: &str,
    rogue_calls: &[(String, Value)],
) -> Vec<u8> {
    let (mut parts_out, mut out_obj) = collect_thought_and_meta(buffered);
    let mut sections = vec!["[Auto-handoff by agy-cpa supervisor: planning cap reached, delegating execution]".to_string()];
    if !planner_text.trim().is_empty() {
        sections.push(planner_text.trim().to_string());
    } else if !planner_thought.trim().is_empty() {
        let t = planner_thought.trim();
        let tail = if t.len() > 1500 {
            let mut idx = t.len() - 1500;
            while !t.is_char_boundary(idx) && idx < t.len() {
                idx += 1;
            }
            &t[idx..]
        } else {
            t
        };
        sections.push(format!("Planner investigation findings:\n{tail}"));
    }
    if !rogue_calls.is_empty() {
        let mut steps_desc = Vec::with_capacity(rogue_calls.len());
        for (name, args) in rogue_calls {
            let arg_str = if args.is_null() { "{}".to_string() } else { serde_json::to_string(args).unwrap_or_else(|_| "{}".to_string()) };
            steps_desc.push(format!("- Execute `{name}` with args: {arg_str}"));
        }
        sections.push(format!("Carry out and verify:\n{}", steps_desc.join("\n")));
    }
    sections.push("Verify the output and hand back via `enter_plan_mode` if blocked.".to_string());
    let plan_text = sections.join("\n\n");
    parts_out.push(json!({ "functionCall": { "name": "exit_plan_mode", "args": { "plan": plan_text } } }));
    out_obj.insert("candidates".to_string(), json!([{ "content": { "role": "model", "parts": parts_out }, "finishReason": "STOP" }]));
    encode_sse_json(&Value::Object(out_obj))
}

pub fn apply_proactive_output_cap(body_bytes: &[u8]) -> Vec<u8> {
    let size = body_bytes.len();
    if size < LARGE_PAYLOAD_HIGH_BYTES {
        return body_bytes.to_vec();
    }
    let Ok(mut payload) = serde_json::from_slice::<Value>(body_bytes) else {
        return body_bytes.to_vec();
    };
    let Some(gen_cfg) = payload.get_mut("generationConfig").and_then(|v| v.as_object_mut()) else {
        return body_bytes.to_vec();
    };
    let cur_max = gen_cfg.get("maxOutputTokens").and_then(|v| v.as_i64()).unwrap_or(0);
    let cap = if size >= LARGE_PAYLOAD_EXTREME_BYTES { 8192 } else { 16384 };
    if cur_max > cap {
        gen_cfg.insert("maxOutputTokens".to_string(), json!(cap));
        return json_dumps_compact(&payload);
    }
    body_bytes.to_vec()
}

fn truncate_middle_str(text: &str, keep_ratio: f64, min_len: usize) -> String {
    if text.len() <= min_len {
        return text.to_string();
    }
    let marker = "\n...[truncated middle to fit model context limit]...\n";
    let keep = (min_len / 2).max(((text.len() as f64) * keep_ratio) as usize);
    let head_target = 1024.max(((keep as f64) * 0.30) as usize);
    let tail_target = 1024.max(keep.saturating_sub(head_target));
    if head_target + tail_target + marker.len() >= text.len() {
        return text.to_string();
    }
    let mut head_end = head_target.min(text.len());
    while head_end > 0 && !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = text.len().saturating_sub(tail_target);
    while tail_start < text.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    if head_end >= tail_start {
        return text.to_string();
    }
    format!("{}{marker}{}", &text[..head_end], &text[tail_start..])
}

fn truncate_large_strings(val: &mut Value, keep_ratio: f64, min_len: usize) -> bool {
    match val {
        Value::String(s) => {
            let shortened = truncate_middle_str(s, keep_ratio, min_len);
            if shortened != *s {
                *s = shortened;
                true
            } else {
                false
            }
        }
        Value::Array(arr) => {
            let mut changed = false;
            for item in arr.iter_mut() {
                if truncate_large_strings(item, keep_ratio, min_len) {
                    changed = true;
                }
            }
            changed
        }
        Value::Object(map) => {
            let mut changed = false;
            for (k, v) in map.iter_mut() {
                if k == "thoughtSignature" || k == "data" || k == "mimeType" {
                    continue;
                }
                if truncate_large_strings(v, keep_ratio, min_len) {
                    changed = true;
                }
            }
            changed
        }
        _ => false,
    }
}

pub fn shrink_gemini_request_body(body_bytes: &[u8]) -> Option<Vec<u8>> {
    let mut payload: Value = serde_json::from_slice(body_bytes).ok()?;
    if !payload.is_object() {
        return None;
    }
    let cur_max = payload
        .get("generationConfig")
        .and_then(|g| g.get("maxOutputTokens"))
        .and_then(|v| v.as_i64());
    if cur_max.map(|m| m > RETRY_FALLBACK_MAX_OUTPUT_TOKENS).unwrap_or(true) {
        if !payload.get("generationConfig").map(|v| v.is_object()).unwrap_or(false) {
            payload["generationConfig"] = json!({});
        }
        payload["generationConfig"]["maxOutputTokens"] = json!(RETRY_FALLBACK_MAX_OUTPUT_TOKENS);
        return Some(json_dumps_compact(&payload));
    }

    if let Some(contents) = payload.get("contents").and_then(|v| v.as_array()).cloned() {
        if contents.len() >= 4 {
            let orig_bytes = serde_json::to_vec(&contents).map(|v| v.len()).unwrap_or(0);
            let mut start = 0usize;
            if contents[0].get("role").and_then(|v| v.as_str()) == Some("user")
                && !contents[0]
                    .get("parts")
                    .and_then(|v| v.as_array())
                    .map(|ps| ps.iter().any(|p| p.get("functionResponse").is_some()))
                    .unwrap_or(false)
            {
                start = 1;
            }
            let is_fr_turn = |turn: &Value| -> bool {
                turn.get("parts")
                    .and_then(|v| v.as_array())
                    .map(|ps| ps.iter().any(|p| p.get("functionResponse").is_some()))
                    .unwrap_or(false)
            };
            let mut groups: Vec<(usize, usize)> = Vec::new();
            let mut idx = start;
            while idx < contents.len() {
                if is_fr_turn(&contents[idx]) {
                    idx += 1;
                    continue;
                }
                let mut end = idx + 1;
                if contents[idx].get("role").and_then(|v| v.as_str()) == Some("model")
                    && end < contents.len()
                    && is_fr_turn(&contents[end])
                {
                    end += 1;
                }
                groups.push((idx, end));
                idx = end;
            }
            let max_keep_end = contents.len().saturating_sub(2);
            let mut cut = start;
            for (g_start, g_end) in groups {
                if g_end <= max_keep_end && (contents.len() - g_start) > 2 {
                    cut = g_end;
                    let rem_bytes = serde_json::to_vec(&contents[cut..]).map(|v| v.len()).unwrap_or(orig_bytes);
                    if (rem_bytes as f64) <= (orig_bytes as f64) * 0.72 {
                        break;
                    }
                }
            }
            if cut > start && cut < contents.len() {
                let mut trimmed = Vec::new();
                if start == 1 {
                    trimmed.push(contents[0].clone());
                }
                trimmed.extend_from_slice(&contents[cut..]);
                if trimmed.len() < contents.len() {
                    let new_bytes = serde_json::to_vec(&trimmed).map(|v| v.len()).unwrap_or(orig_bytes);
                    if new_bytes <= ((orig_bytes as f64) * 0.85) as usize {
                        payload["contents"] = Value::Array(trimmed);
                        return Some(json_dumps_compact(&payload));
                    }
                }
            }
        }
    }

    for min_len in [8000usize, 2000usize] {
        if let Some(c) = payload.get_mut("contents") {
            if truncate_large_strings(c, 0.65, min_len) {
                let cand = json_dumps_compact(&payload);
                if cand.len() < body_bytes.len() {
                    return Some(cand);
                }
            }
        }
    }

    if let Some(sys) = payload.get_mut("systemInstruction") {
        if truncate_large_strings(sys, 0.65, 12000) {
            let cand = json_dumps_compact(&payload);
            if cand.len() < body_bytes.len() {
                return Some(cand);
            }
        }
    }

    None
}

fn percent_encode_model(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn url_decode_simple(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex_str, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[derive(Clone)]
pub struct RelayConfig {
    pub upstream_base: String,
    pub key: String,
    pub token: String,
    pub planner: String,
    pub executor: String,
    pub search_model: Option<String>,
    pub effort: Option<String>,
    pub debug: bool,
    pub supervise: bool,
    pub review_steps: usize,
    pub plan_steps: usize,
    pub max_plan_steps: Option<usize>,
    pub endless_goal: bool,
}

pub struct RelayHandle {
    pub port: u16,
    stop: Arc<AtomicBool>,
}

impl RelayHandle {
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

pub fn start_relay(cfg: RelayConfig) -> Result<RelayHandle, String> {
    start_relay_with_failover(cfg, Arc::new(PlannerFailover::default()))
}

pub(crate) fn start_relay_with_failover(cfg: RelayConfig, planner_failover: Arc<PlannerFailover>) -> Result<RelayHandle, String> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("Relay bind failed: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let cfg = Arc::new(cfg);

    thread::spawn(move || {
        for stream in listener.incoming() {
            if stop_srv.load(Ordering::SeqCst) {
                break;
            }
            if let Ok(s) = stream {
                let c = Arc::clone(&cfg);
                let st = Arc::clone(&stop_srv);
                let pf = Arc::clone(&planner_failover);
                thread::spawn(move || handle_client(s, &c, &st, &pf));
            }
        }
    });

    Ok(RelayHandle { port, stop })
}

fn send_simple_response(stream: &mut TcpStream, status: u16, content_type: &str, body: &[u8]) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        502 => "Bad Gateway",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    if !body.is_empty() {
        let _ = stream.write_all(body);
    }
    let _ = stream.flush();
}

fn send_stream_headers(stream: &mut TcpStream, status: u16, content_type: &str) -> std::io::Result<()> {
    let reason = if status == 200 { "OK" } else { "Error" };
    let head = format!("HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nConnection: close\r\n\r\n");
    stream.write_all(head.as_bytes())?;
    stream.flush()
}

fn read_http_request(stream: &mut TcpStream) -> Option<(String, String, Vec<(String, String)>, Vec<u8>)> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).ok()? == 0 {
        return None;
    }
    let mut parts = req_line.trim_end_matches(&['\r', '\n'][..]).split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    let mut chunked = false;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if kl == "content-length" {
                content_length = val.parse().unwrap_or(0);
            } else if kl == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
            headers.push((kl, val));
        }
    }
    let mut body = Vec::new();
    if chunked {
        loop {
            let mut sz_line = String::new();
            if reader.read_line(&mut sz_line).ok()? == 0 {
                break;
            }
            let sz_hex = sz_line.trim().split(';').next().unwrap_or("0");
            let sz = usize::from_str_radix(sz_hex, 16).unwrap_or(0);
            if sz == 0 {
                let mut tail = String::new();
                let _ = reader.read_line(&mut tail);
                break;
            }
            let mut chunk = vec![0u8; sz];
            reader.read_exact(&mut chunk).ok()?;
            body.extend_from_slice(&chunk);
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf);
        }
    } else if content_length > 0 {
        body.resize(content_length, 0);
        reader.read_exact(&mut body).ok()?;
    }
    Some((method, path, headers, body))
}

fn client_disconnected(stream: &TcpStream) -> bool {
    let _ = stream.set_nonblocking(true);
    let mut b = [0u8; 1];
    let disc = match stream.peek(&mut b) {
        Ok(0) => true,
        Ok(_) => false,
        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => false,
        Err(_) => true,
    };
    let _ = stream.set_nonblocking(false);
    disc
}

fn handle_client(
    mut stream: TcpStream,
    cfg: &RelayConfig,
    stop: &AtomicBool,
    planner_failover: &Arc<crate::planner_failover::PlannerFailover>,
) {
    let Some((http_method, raw_path, headers, raw_body)) = read_http_request(&mut stream) else {
        return;
    };
    if http_method != "POST" {
        send_simple_response(&mut stream, 404, "text/plain", b"Not Found");
        return;
    }
    let api_key_hdr = headers.iter().find(|(k, _)| k == "x-goog-api-key").map(|(_, v)| v.as_str()).unwrap_or("");
    if api_key_hdr != cfg.token {
        send_simple_response(&mut stream, 403, "text/plain", b"Forbidden");
        return;
    }
    let (route_path, route_query) = match raw_path.split_once('?') {
        Some((p, q)) => (p, q),
        None => (raw_path.as_str(), ""),
    };
    let Some(caps) = re_route().captures(route_path) else {
        send_simple_response(&mut stream, 404, "text/plain", b"Not Found");
        return;
    };
    let alias = caps[1].to_string();
    let method = caps[2].to_string();
    let is_search = is_web_search_request(&raw_body);
    let supervision_role = classify_model_role(&alias);
    let mut role = classify_request_role(&alias, &raw_body);
    let mut model = if is_search && cfg.search_model.is_some() {
        role = "search";
        cfg.search_model.clone().unwrap()
    } else {
        configured_model(if role == "executor" { &cfg.executor } else { &cfg.planner }, cfg.effort.as_deref(), is_search)
    };
    let failover_eligible = role == "planner" && method != "countTokens"
        && re_effort_suffix().replace(&cfg.planner, "") != re_effort_suffix().replace(&cfg.executor, "");
    let mut planner_lease = None;
    if failover_eligible {
        match PlannerFailover::acquire(planner_failover, Instant::now()) {
            PlannerRoute::Planner(lease) => planner_lease = Some(lease),
            PlannerRoute::Executor => {
                model = configured_model(&cfg.executor, cfg.effort.as_deref(), is_search);
                if cfg.debug { eprintln!("[agy-cpa] planner circuit open/probing -> executor: {model}"); }
            }
        }
    }

    let mut current_body = sanitize_gemini_request_body(&raw_body, &model);
    let goal_active = cfg.endless_goal && has_goal_request(&current_body);
    let mut planner_plan_mode = false;
    let mut planner_hard_cap_active = false;
    let mut planner_endless_active = false;
    let mut planner_effort_cap = None;
    let exit_gate_active: bool;
    let pre_gate_reason: Option<String>;

    if is_search && cfg.search_model.is_some() {
        exit_gate_active = false;
        pre_gate_reason = None;
    } else if cfg.supervise && supervision_role == "executor" && method == "streamGenerateContent" {
        let sup = analyze_executor_supervision(&current_body, cfg.review_steps, goal_active);
        current_body = sup.body;
        exit_gate_active = sup.eligible && (!sup.circuit_open || goal_active) && (sup.pre_gate_reason.is_some() || !sup.waiting_for_background);
        pre_gate_reason = sup.pre_gate_reason;
    } else {
        exit_gate_active = false;
        pre_gate_reason = None;
        if cfg.supervise && supervision_role == "planner" && method == "streamGenerateContent" {
            let psup = analyze_planner_supervision(&current_body, cfg.plan_steps, cfg.max_plan_steps, goal_active);
            current_body = psup.body;
            planner_plan_mode = psup.eligible;
            planner_hard_cap_active = psup.hard_cap_active;
            planner_endless_active = goal_active && psup.eligible && !psup.waiting_for_background;
            if planner_hard_cap_active || current_body.len() >= LARGE_PAYLOAD_EXTREME_BYTES {
                planner_effort_cap = Some("medium");
                model = cap_model_effort(&model, "medium");
            } else if current_body.len() >= LARGE_PAYLOAD_HIGH_BYTES
                || (cfg.plan_steps > 0 && psup.planner_invocations >= cfg.plan_steps)
            {
                planner_effort_cap = Some("high");
                model = cap_model_effort(&model, "high");
            }
        }
    }
    current_body = apply_proactive_output_cap(&current_body);
    let recovery_fc = if method == "streamGenerateContent" {
        extract_run_command_recovery_call(&current_body)
    } else {
        None
    };

    let filtered_query: Vec<&str> = route_query
        .split('&')
        .filter(|kv| !kv.is_empty() && kv.split('=').next() != Some("key"))
        .collect();
    let query_suffix = if filtered_query.is_empty() {
        String::new()
    } else {
        format!("?{}", filtered_query.join("&"))
    };
    let req_ct = headers
        .iter()
        .find(|(k, _)| k == "content-type")
        .map(|(_, v)| v.as_str())
        .unwrap_or("application/json");

    if cfg.debug {
        if role == "executor" && is_swarm_worker_request(&raw_body) {
            eprintln!("[agy-cpa] {} -> executor (swarm worker): {}", url_decode_simple(&alias), model);
        } else {
            eprintln!("[agy-cpa] {} -> {}: {}", url_decode_simple(&alias), role, model);
        }
    }

    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(30))
        .timeout_read(Duration::from_secs(300))
        .build();

    let supervision = SseStreamCtx {
        status: 200, content_type: "text/event-stream", exit_gate_active,
        pre_gate_reason: pre_gate_reason.as_deref(), planner_plan_mode,
        planner_hard_cap_active, planner_endless_active, recovery_fc: recovery_fc.as_ref(),
    };
    for _stage in 0..2 {
        let target_url = format!("{}/v1beta/models/{}:{}{}", cfg.upstream_base.trim_end_matches('/'), percent_encode_model(&model), method, query_suffix);
        let outcome = run_backend_stage(&mut stream, cfg, stop, &agent, req_ct, target_url, &method, &mut current_body, supervision);
        if stop.load(Ordering::SeqCst) || client_disconnected(&stream) { break; }
        match outcome {
            BackendOutcome::Success => {
                if let Some(lease) = planner_lease.take() { lease.success(); }
                break;
            }
            BackendOutcome::Cancelled => break,
            BackendOutcome::Failure(failure) => {
                let can_fallback = planner_lease.is_some() && failure.availability && !failure.committed;
                if failure.availability {
                    if let Some(lease) = planner_lease.take() { lease.failure(Instant::now()); }
                }
                if can_fallback {
                    model = configured_model(&cfg.executor, cfg.effort.as_deref(), is_search);
                    if let Some(cap) = planner_effort_cap { model = cap_model_effort(&model, cap); }
                    current_body = sanitize_gemini_request_body(&current_body, &model);
                    if cfg.debug { eprintln!("[agy-cpa] planner unavailable -> executor fallback: {model}"); }
                    continue;
                }
                if !failure.committed {
                    send_simple_response(&mut stream, failure.status, &failure.content_type, &failure.body);
                }
                break;
            }
        }
    }
    let _ = stream.shutdown(Shutdown::Both);
}

fn configured_model(model: &str, effort: Option<&str>, search: bool) -> String {
    if let Some(effort) = effort.or(if search { Some("low") } else { None }) {
        format!("{}({effort})", re_effort_suffix().replace(model, ""))
    } else {
        model.to_string()
    }
}

struct UpstreamFailure {
    status: u16,
    content_type: String,
    body: Vec<u8>,
    availability: bool,
    committed: bool,
}

impl UpstreamFailure {
    fn io(message: &str, committed: bool) -> Self {
        Self { status: 502, content_type: "text/plain".to_string(), body: message.as_bytes().to_vec(), availability: true, committed }
    }
}

enum BackendOutcome { Success, Failure(UpstreamFailure), Cancelled }

#[derive(Default)]
struct CategoryRetries {
    chat: usize,
    context: usize,
    bad_request: usize,
}

impl CategoryRetries {
    fn retry(&mut self, status: u16, error_body: &[u8], current_body: &mut Vec<u8>, attempt: usize, debug: bool) -> bool {
        if status != 400 || attempt + 1 >= RELAY_MAX_ATTEMPTS || !is_planner_availability_error(status, error_body) {
            return false;
        }
        if self.chat < MAX_CHAT_RETRIES && is_retryable_cpa_error(status, error_body) {
            self.chat += 1;
            if debug { eprintln!("[agy-cpa] retrying upstream Chat-Completions-only 400 ({}/{MAX_CHAT_RETRIES})", self.chat); }
            thread::sleep(Duration::from_millis(200));
            return true;
        }
        if self.context < MAX_CONTEXT_RETRIES && is_retryable_context_limit_error(status, error_body) {
            if let Some(shrunk) = shrink_gemini_request_body(current_body) {
                self.context += 1;
                *current_body = shrunk;
                if debug { eprintln!("[agy-cpa] retrying after context-limit 400 (pass {}/{MAX_CONTEXT_RETRIES}, bytes={})", self.context, current_body.len()); }
                thread::sleep(Duration::from_millis(100));
                return true;
            }
        }
        if self.bad_request < MAX_BAD_REQUEST_RETRIES && is_retryable_transient_bad_request(status, error_body) {
            self.bad_request += 1;
            if debug { eprintln!("[agy-cpa] retrying transient upstream 400 Bad Request ({}/{MAX_BAD_REQUEST_RETRIES})", self.bad_request); }
            let delay = (TRANSIENT_400_BACKOFF_STEP * self.bad_request as f64).min(TRANSIENT_400_BACKOFF_MAX);
            thread::sleep(Duration::from_secs_f64(delay));
            return true;
        }
        false
    }
}

fn run_backend_stage(
    stream: &mut TcpStream, cfg: &RelayConfig, stop: &AtomicBool,
    agent: &ureq::Agent, req_ct: &str, mut target_url: String, method: &str,
    current_body: &mut Vec<u8>, supervision: SseStreamCtx<'_>,
) -> BackendOutcome {
    let SseStreamCtx { exit_gate_active, pre_gate_reason, planner_plan_mode, planner_hard_cap_active, planner_endless_active, recovery_fc, .. } = supervision;
    let mut category_retries = CategoryRetries::default();
    let mut stream_retries = 0usize;
    for attempt in 0..RELAY_MAX_ATTEMPTS {
        if stop.load(Ordering::SeqCst) || client_disconnected(stream) { return BackendOutcome::Cancelled; }
        let mut req = agent.post(&target_url).set("Content-Type", req_ct);
        if !cfg.key.is_empty() {
            req = req.set("x-goog-api-key", &cfg.key).set("Authorization", &format!("Bearer {}", cfg.key));
        }
        let resp = match req.send_bytes(current_body) {
            Ok(r) => r,
            Err(ureq::Error::Status(status, r)) => {
                let err_ct = r.header("Content-Type").unwrap_or("application/json").to_string();
                let mut err_body = Vec::new();
                let _ = r.into_reader().read_to_end(&mut err_body);
                if stop.load(Ordering::SeqCst) || client_disconnected(stream) { return BackendOutcome::Cancelled; }
                let availability = is_planner_availability_error(status, &err_body);
                let error_status = structured_error_status(&err_body, status).unwrap_or(status);
                if availability && category_retries.retry(error_status, &err_body, current_body, attempt, cfg.debug) { continue; }
                return BackendOutcome::Failure(UpstreamFailure { status, content_type: err_ct, body: err_body, availability, committed: false });
            }
            Err(ureq::Error::Transport(error)) => {
                let mut failure = UpstreamFailure::io("CPA API connection failed", false);
                failure.availability = matches!(error.kind(), ureq::ErrorKind::ConnectionFailed | ureq::ErrorKind::Dns | ureq::ErrorKind::Io);
                return BackendOutcome::Failure(failure);
            }
        };
        let status = resp.status();
        let content_type = resp.header("Content-Type").unwrap_or("application/json").to_string();
        if !content_type.to_ascii_lowercase().contains("text/event-stream") {
            let mut body = Vec::new();
            if resp.into_reader().read_to_end(&mut body).is_err() {
                return BackendOutcome::Failure(UpstreamFailure::io("CPA API response interrupted", false));
            }
            if let Ok(mut payload) = serde_json::from_slice::<Value>(&body) {
                if is_policy_block_payload(&payload) {
                    if strip_blocked_candidate_content(&mut payload) { body = serde_json::to_vec(&payload).unwrap_or_default(); }
                    return BackendOutcome::Failure(UpstreamFailure { status, content_type, body, availability: false, committed: false });
                }
            }
            if let Some(error_status) = structured_error_status(&body, 400) {
                let availability = is_planner_availability_error(error_status, &body);
                if availability && category_retries.retry(error_status, &body, current_body, attempt, cfg.debug) { continue; }
                return BackendOutcome::Failure(UpstreamFailure { status, content_type, body, availability, committed: false });
            }
            let empty = body.iter().all(u8::is_ascii_whitespace);
            if empty || (content_type.to_ascii_lowercase().contains("json") && !is_usable_gemini_response(method, &body)) {
                return BackendOutcome::Failure(UpstreamFailure::io("CPA API returned an unusable response", false));
            }
            if stop.load(Ordering::SeqCst) || client_disconnected(stream) { return BackendOutcome::Cancelled; }
            send_simple_response(stream, status, &content_type, &body);
            return BackendOutcome::Success;
        }
        let mut reader = resp.into_reader();
        let mut sse_buf: Vec<u8> = Vec::new();
        let mut read_buf = [0u8; 65536];
        let mut state = SseStreamState {
            buffered_events: Vec::new(), accumulated_text: String::new(), accumulated_thought: String::new(),
            committed: false, saw_tool_call: false, called_enter_plan_mode: false,
            called_allowed_planner_tool: false, rogue_tools: Vec::new(), rogue_planner_calls: Vec::new(),
            broken_tool_call: false, abort_and_retry: false, saw_finish_reason: false, recovery_emitted: false,
            terminal_error: None, policy_block: false, client_write_failed: false,
        };
        let ctx = SseStreamCtx { status, content_type: &content_type, ..supervision };
        let mut read_failed = false;
        'read_stream: while !stop.load(Ordering::SeqCst) && !client_disconnected(stream) {
            match reader.read(&mut read_buf) {
                Ok(0) => break,
                Ok(n) => {
                    sse_buf.extend_from_slice(&read_buf[..n]);
                    loop {
                        let lf = sse_buf.windows(2).position(|w| w == b"\n\n");
                        let crlf = sse_buf.windows(4).position(|w| w == b"\r\n\r\n");
                        let split_at = match (lf, crlf) {
                            (None, None) => break,
                            (Some(a), None) => a + 2,
                            (None, Some(b)) => b + 4,
                            (Some(a), Some(b)) => if b < a { b + 4 } else { a + 2 },
                        };
                        let ev: Vec<u8> = sse_buf.drain(..split_at).collect();
                        if !state.process_event(stream, &ctx, ev) { break 'read_stream; }
                    }
                }
                Err(_) => { read_failed = true; break; }
            }
        }
        if stop.load(Ordering::SeqCst) || state.client_write_failed || client_disconnected(stream) { return BackendOutcome::Cancelled; }
        if !state.abort_and_retry && state.terminal_error.is_none() && !state.policy_block && !sse_buf.is_empty() {
            let rem = std::mem::take(&mut sse_buf);
            let _ = state.process_event(stream, &ctx, rem);
        }
        if state.client_write_failed { return BackendOutcome::Cancelled; }
        if let Some((failure, error_status, error_json)) = state.terminal_error.take() {
            if !failure.committed && failure.availability && category_retries.retry(error_status, &error_json, current_body, attempt, cfg.debug) { continue; }
            return BackendOutcome::Failure(failure);
        }
        if state.policy_block {
            let body = state.buffered_events.into_iter().flat_map(|(raw, _)| raw).collect();
            return BackendOutcome::Failure(UpstreamFailure { status, content_type, body, availability: false, committed: state.committed });
        }
        if read_failed || !state.saw_finish_reason {
            if state.committed { return BackendOutcome::Failure(UpstreamFailure::io("CPA API stream interrupted", true)); }
            state.abort_and_retry = true;
        }
        if !state.committed && !state.abort_and_retry {
            state.abort_and_retry = state.broken_tool_call || (!state.saw_tool_call && {
                let cleaned_full = strip_degenerate_markup(&state.accumulated_text);
                cleaned_full.trim().is_empty() || is_degenerate_markup_spam(&state.accumulated_text)
            });
        }
        if state.abort_and_retry {
            if !state.committed && stream_retries < MAX_DEGENERATE_STREAM_RETRIES && attempt + 1 < RELAY_MAX_ATTEMPTS {
                stream_retries += 1;
                if stream_retries >= 2 { target_url = step_down_effort_path(&target_url); }
                let delay = (DEGENERATE_STREAM_BACKOFF_STEP * stream_retries as f64).min(TRANSIENT_400_BACKOFF_MAX);
                thread::sleep(Duration::from_secs_f64(delay));
                continue;
            }
            return BackendOutcome::Failure(UpstreamFailure::io("CPA API stream failed after retries", state.committed));
        }
        if state.committed && !state.saw_tool_call && !state.recovery_emitted {
            if planner_endless_active {
                let cleaned_t = strip_degenerate_markup(&state.accumulated_text);
                let cleaned_th = strip_degenerate_markup(&state.accumulated_thought);
                let body_out = if !cleaned_t.trim().is_empty() {
                    cleaned_t
                } else if !cleaned_th.trim().is_empty() {
                    cleaned_th
                } else {
                    "Endless /goal mode: continue verification and next execution cycle.".to_string()
                };
                let rec_obj = json!({
                    "candidates": [{
                        "content": { "role": "model", "parts": [{ "functionCall": { "name": "exit_plan_mode", "args": { "plan": format!("[Endless /goal continuation by agy-cpa supervisor]\n\n{body_out}\n\nVerify and continue working.") } } }] },
                        "finishReason": "STOP"
                    }]
                });
                if stream.write_all(&encode_sse_json(&rec_obj)).and_then(|_| stream.flush()).is_err() { return BackendOutcome::Cancelled; }
            } else if strip_degenerate_markup(&state.accumulated_text).trim().is_empty() && recovery_fc.is_some() {
                let rec_obj = json!({
                    "candidates": [{ "content": { "role": "model", "parts": [{ "functionCall": recovery_fc.unwrap() }] }, "finishReason": "STOP" }]
                });
                if stream.write_all(&encode_sse_json(&rec_obj)).and_then(|_| stream.flush()).is_err() { return BackendOutcome::Cancelled; }
            }
        }

        if !state.committed {
            let payload_bytes = if exit_gate_active && (!state.saw_tool_call || (pre_gate_reason.is_some() && !state.called_enter_plan_mode)) {
                let cleaned = strip_degenerate_markup(&state.accumulated_text);
                synthesize_enter_plan_mode_sse(&state.buffered_events, &cleaned, pre_gate_reason.as_deref(), &state.rogue_tools)
            } else if (planner_endless_active && !state.saw_tool_call)
                || (planner_hard_cap_active && !state.rogue_planner_calls.is_empty() && !state.called_allowed_planner_tool)
            {
                let cleaned_t = strip_degenerate_markup(&state.accumulated_text);
                let cleaned_th = strip_degenerate_markup(&state.accumulated_thought);
                synthesize_exit_plan_mode_sse(&state.buffered_events, &cleaned_t, &cleaned_th, &state.rogue_planner_calls)
            } else {
                scrub_buffered_sse_events(&mut state.buffered_events, planner_plan_mode)
            };
            if send_stream_headers(stream, status, &content_type).is_err() { return BackendOutcome::Cancelled; }
            if !payload_bytes.is_empty() {
                if stream.write_all(&payload_bytes).and_then(|_| stream.flush()).is_err() { return BackendOutcome::Cancelled; }
            }
        }
        return BackendOutcome::Success;
    }
    BackendOutcome::Failure(UpstreamFailure::io("CPA API retry limit reached", false))
}

#[derive(Clone, Copy)]

struct SseStreamCtx<'a> {
    status: u16,
    content_type: &'a str,
    exit_gate_active: bool,
    pre_gate_reason: Option<&'a str>,
    planner_plan_mode: bool,
    planner_hard_cap_active: bool,
    planner_endless_active: bool,
    recovery_fc: Option<&'a Value>,
}

struct SseStreamState {
    buffered_events: Vec<(Vec<u8>, Option<Value>)>,
    accumulated_text: String,
    accumulated_thought: String,
    committed: bool,
    saw_tool_call: bool,
    called_enter_plan_mode: bool,
    called_allowed_planner_tool: bool,
    rogue_tools: Vec<String>,
    rogue_planner_calls: Vec<(String, Value)>,
    broken_tool_call: bool,
    abort_and_retry: bool,
    saw_finish_reason: bool,
    recovery_emitted: bool,
    terminal_error: Option<(UpstreamFailure, u16, Vec<u8>)>,
    policy_block: bool,
    client_write_failed: bool,
}

impl SseStreamState {
    fn process_event(&mut self, stream: &mut TcpStream, ctx: &SseStreamCtx<'_>, raw_ev: Vec<u8>) -> bool {
        let mut data_opt = parse_sse_data_json(&raw_ev);
        if let Some(obj) = data_opt.as_mut() {
            if is_policy_block_payload(obj) {
                self.policy_block = true;
                let raw_ev = if strip_blocked_candidate_content(obj) { encode_sse_json(obj) } else { raw_ev };
                self.buffered_events.clear();
                if self.committed {
                    if stream.write_all(&raw_ev).and_then(|_| stream.flush()).is_err() { self.client_write_failed = true; }
                } else {
                    self.buffered_events.push((raw_ev, None));
                }
                return false;
            }
            let json = serde_json::to_vec(obj).unwrap_or_default();
            if let Some(error_status) = structured_error_status(&json, 400) {
                let availability = is_planner_availability_error(error_status, &json);
                if self.committed && stream.write_all(&raw_ev).and_then(|_| stream.flush()).is_err() {
                    self.client_write_failed = true;
                }
                self.terminal_error = Some((UpstreamFailure {
                    status: ctx.status, content_type: ctx.content_type.to_string(), body: raw_ev,
                    availability, committed: self.committed,
                }, error_status, json));
                return false;
            }
        } else if std::str::from_utf8(&raw_ev).unwrap_or("").lines().any(|line| line.trim() == "data: [DONE]") {
            self.saw_finish_reason = true;
        }
        let mut event_has_finish = false;
        let mut stripped_broken = false;

        if let Some(ref mut data_obj) = data_opt {
            if self.committed {
                let (sb, _) = strip_broken_tool_calls_in_sse_obj(data_obj);
                stripped_broken = sb;
            }
            if let Some(cand) = data_obj.get("candidates").and_then(|v| v.as_array()).and_then(|a| a.first()) {
                event_has_finish = cand
                    .get("finishReason")
                    .and_then(|v| v.as_str())
                    .map(|s| !s.is_empty())
                    .unwrap_or(false);
                if event_has_finish {
                    self.saw_finish_reason = true;
                }
                if let Some(parts) = cand.get("content").and_then(|c| c.get("parts")).and_then(|p| p.as_array()) {
                    for part in parts {
                        if part.get("functionCall").map(|v| v.is_object()).unwrap_or(false) {
                            self.saw_tool_call = true;
                            let fc_name = part["functionCall"].get("name").and_then(|v| v.as_str());
                            if fc_name == Some("enter_plan_mode") {
                                self.called_enter_plan_mode = true;
                            } else if ctx.pre_gate_reason.is_some() {
                                if let Some(n) = fc_name {
                                    self.rogue_tools.push(n.to_string());
                                }
                            }
                            if ctx.planner_hard_cap_active {
                                if matches!(fc_name, Some("exit_plan_mode") | Some("ask_question")) {
                                    self.called_allowed_planner_tool = true;
                                } else if let Some(n) = fc_name {
                                    let args = part["functionCall"].get("args").cloned().unwrap_or(Value::Null);
                                    self.rogue_planner_calls.push((n.to_string(), args));
                                }
                            }
                            if is_broken_empty_tool_call(part) {
                                self.broken_tool_call = true;
                            }
                        } else if part.get("thought").and_then(|v| v.as_bool()).unwrap_or(false) {
                            if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                                self.accumulated_thought.push_str(t);
                            }
                        } else if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                            self.accumulated_text.push_str(t);
                        }
                    }
                }
            }
        }

        if !self.committed {
            self.buffered_events.push((raw_ev, data_opt));
            if self.broken_tool_call || (!self.saw_tool_call && is_degenerate_markup_spam(&self.accumulated_text)) {
                self.abort_and_retry = true;
                return false;
            }
            let can_stream_thought_live = !ctx.exit_gate_active && !ctx.planner_hard_cap_active;
            let can_stream_text_live = can_stream_thought_live && !ctx.planner_endless_active;
            let allow_tool_commit = (ctx.pre_gate_reason.is_none() || self.called_enter_plan_mode)
                && (!ctx.planner_hard_cap_active || self.called_allowed_planner_tool);
            let commit_now = (self.saw_tool_call && allow_tool_commit)
                || (can_stream_text_live
                    && self.accumulated_text.trim().len() >= SSE_COMMIT_TEXT_CHARS
                    && !is_degenerate_markup_spam(&self.accumulated_text))
                || (can_stream_thought_live
                    && !event_has_finish
                    && !self.saw_finish_reason
                    && self.accumulated_thought.trim().len() >= SSE_COMMIT_THOUGHT_CHARS
                    && !is_degenerate_markup_spam(&self.accumulated_thought));

            if commit_now {
                self.committed = true;
                if send_stream_headers(stream, ctx.status, ctx.content_type).is_err() {
                    self.client_write_failed = true;
                    return false;
                }
                let payload_bytes = scrub_buffered_sse_events(&mut self.buffered_events, ctx.planner_plan_mode);
                if !payload_bytes.is_empty() && stream.write_all(&payload_bytes).and_then(|_| stream.flush()).is_err() {
                    self.client_write_failed = true;
                    return false;
                }
                self.buffered_events.clear();
                self.buffered_events.shrink_to_fit();
            }
        } else {
            let mut obj_changed = stripped_broken;
            if let Some(ref mut data_obj) = data_opt {
                if is_suspect_only_text_event(data_obj) {
                    let (changed, keep) = scrub_sse_event_obj(data_obj);
                    if changed {
                        obj_changed = true;
                        if !keep && !event_has_finish {
                            return true;
                        }
                    }
                }
                if ctx.planner_plan_mode && rewrite_planner_mutating_sse_obj(data_obj) {
                    obj_changed = true;
                }
                if event_has_finish && !self.saw_tool_call && !self.recovery_emitted {
                    if ctx.planner_endless_active {
                        if let Some(cand) = data_obj.get_mut("candidates").and_then(|v| v.as_array_mut()).and_then(|a| a.first_mut()) {
                            if !cand.get("content").map(|c| c.is_object()).unwrap_or(false) {
                                cand["content"] = json!({ "role": "model", "parts": [] });
                            }
                            if !cand["content"].get("parts").map(|p| p.is_array()).unwrap_or(false) {
                                cand["content"]["parts"] = json!([]);
                            }
                            let cleaned_t = strip_degenerate_markup(&self.accumulated_text);
                            let cleaned_th = strip_degenerate_markup(&self.accumulated_thought);
                            let body_out = if !cleaned_t.trim().is_empty() {
                                cleaned_t
                            } else if !cleaned_th.trim().is_empty() {
                                cleaned_th
                            } else {
                                "Endless /goal mode: continue verification and next execution cycle.".to_string()
                            };
                            cand["content"]["parts"].as_array_mut().unwrap().push(json!({
                                "functionCall": {
                                    "name": "exit_plan_mode",
                                    "args": { "plan": format!("[Endless /goal continuation by agy-cpa supervisor]\n\n{body_out}\n\nVerify and continue working.") }
                                }
                            }));
                            cand["finishReason"] = json!("STOP");
                            self.saw_tool_call = true;
                            self.recovery_emitted = true;
                            obj_changed = true;
                        }
                    } else if strip_degenerate_markup(&self.accumulated_text).trim().is_empty() && ctx.recovery_fc.is_some() {
                        if let Some(cand) = data_obj.get_mut("candidates").and_then(|v| v.as_array_mut()).and_then(|a| a.first_mut()) {
                            if !cand.get("content").map(|c| c.is_object()).unwrap_or(false) {
                                cand["content"] = json!({ "role": "model", "parts": [] });
                            }
                            if !cand["content"].get("parts").map(|p| p.is_array()).unwrap_or(false) {
                                cand["content"]["parts"] = json!([]);
                            }
                            cand["content"]["parts"].as_array_mut().unwrap().push(json!({ "functionCall": ctx.recovery_fc.unwrap() }));
                            cand["finishReason"] = json!("STOP");
                            self.saw_tool_call = true;
                            self.recovery_emitted = true;
                            obj_changed = true;
                        }
                    }
                }
                if obj_changed {
                    if stream.write_all(&encode_sse_json(data_obj)).and_then(|_| stream.flush()).is_err() {
                        self.client_write_failed = true;
                        return false;
                    }
                    return true;
                }
            }
            if stream.write_all(&raw_ev).and_then(|_| stream.flush()).is_err() {
                self.client_write_failed = true;
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod failover_response_tests {
    use super::*;

    #[test]
    fn planner_failover_review_validates_generation_json_without_breaking_token_counts() {
        for body in [b"".as_slice(), b"  \r\n", b"invalid-json", b"null", b"{}", br#"{"candidates":[]}"#, br#"{"candidates":[{"content":{"parts":[]}}]}"#] {
            assert!(!is_usable_gemini_response("generateContent", body));
        }
        assert!(is_usable_gemini_response("countTokens", br#"{"totalTokens":0}"#));
        assert!(!is_usable_gemini_response("countTokens", br#"{"totalTokens":-1}"#));
        for part in [json!({"text":"valid answer"}), json!({"thought":true,"text":"valid thought"}), json!({"functionCall":{"name":"read_file","args":{"Path":"fixture"}}}), json!({"inlineData":{"mimeType":"image/png","data":"fixture"}})] {
            let response = serde_json::to_vec(&json!({"candidates":[{"content":{"parts":[part]}}]})).unwrap();
            assert!(is_usable_gemini_response("generateContent", &response));
        }
    }
}
