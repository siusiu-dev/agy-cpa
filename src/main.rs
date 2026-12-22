mod compatibility;
mod injector;
mod relay;
mod repair_signatures;
mod skills;

use compatibility::inspect_binary;
use injector::spawn_and_run_patched;
use relay::{
    DEFAULT_SUPERVISOR_MAX_PLAN_STEPS, DEFAULT_SUPERVISOR_PLAN_STEPS, DEFAULT_SUPERVISOR_REVIEW_STEPS,
    RelayConfig, start_relay,
};
use repair_signatures::{repair_profile, selected_conversations, snapshot_db_state};
use skills::register_skills;
use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

struct CliArgs {
    agy: PathBuf,
    base_url: String,
    planner: String,
    executor: String,
    search_model: Option<String>,
    effort: Option<String>,
    debug: bool,
    review_steps: usize,
    plan_steps: usize,
    max_plan_steps: Option<usize>,
    no_supervise: bool,
    endless_goal: bool,
    skills_dir: Vec<PathBuf>,
    agy_args: Vec<String>,
}

fn print_help() {
    println!(
        "Launch agy's native Orchestrator through a CPA Gemini-compatible API (Rust -O3).\n\n\
         Usage: agy-cpa --planner MODEL --executor MODEL [OPTIONS] [-- AGY_ARGS...]\n\n\
         Options:\n  \
         --agy PATH              Select the installed, supported agy executable\n  \
         --base-url URL          CPA API root (default: http://127.0.0.1:8317)\n  \
         --planner MODEL         Required CPA model ID for the planner\n  \
         --executor MODEL        Required CPA model ID for the executor\n  \
         --search-model MODEL    Optional CPA model ID for web search (googleSearch) requests\n  \
         --effort LEVEL          low | medium | high | xhigh | max\n  \
         --review-steps N        Executor steps before forced planner review (default: 12, 0=agy default)\n  \
         --plan-steps N          Planner steps before soft handoff reminder (default: 15, 0=disable)\n  \
         --max-plan-steps N      Hard cap on planner steps before closing investigation tools (0=disable)\n  \
         --no-supervise          Disable relay-enforced executor-to-planner review gates\n  \
         --endless-goal          Never allow AI to stop when running /goal (continuous loop)\n  \
         --skills-dir PATH       Additional directory of skill bundles (repeatable)\n  \
         --debug                 Print CPA request routing diagnostics\n  \
         -h, --help              Show this help"
    );
}

fn parse_args() -> Result<CliArgs, String> {
    let raw_args: Vec<String> = env::args().skip(1).collect();
    let local_app_data = env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".to_string());
    let mut agy = PathBuf::from(local_app_data).join("agy").join("bin").join("agy.exe");
    let mut base_url = "http://127.0.0.1:8317".to_string();
    let mut planner: Option<String> = None;
    let mut executor: Option<String> = None;
    let mut search_model: Option<String> = None;
    let mut effort: Option<String> = None;
    let mut debug = false;
    let mut review_steps = DEFAULT_SUPERVISOR_REVIEW_STEPS;
    let mut plan_steps = DEFAULT_SUPERVISOR_PLAN_STEPS;
    let mut max_plan_steps: Option<usize> = None;
    let mut no_supervise = false;
    let mut endless_goal = false;
    let mut skills_dir = Vec::new();
    let mut agy_args = Vec::new();

    let mut i = 0;
    while i < raw_args.len() {
        let a = &raw_args[i];
        if a == "--" {
            agy_args.extend_from_slice(&raw_args[i + 1..]);
            break;
        }
        if a == "-h" || a == "--help" {
            print_help();
            std::process::exit(0);
        }
        let next_val = |idx: &mut usize, flag: &str| -> Result<String, String> {
            if let Some((_, val)) = flag.split_once('=') {
                Ok(val.to_string())
            } else if *idx + 1 < raw_args.len() {
                *idx += 1;
                Ok(raw_args[*idx].clone())
            } else {
                Err(format!("Missing value for {flag}"))
            }
        };
        let key = a.split('=').next().unwrap_or(a.as_str());
        match key {
            "--agy" => agy = PathBuf::from(next_val(&mut i, a)?),
            "--base-url" => base_url = next_val(&mut i, a)?,
            "--planner" => planner = Some(next_val(&mut i, a)?),
            "--executor" => executor = Some(next_val(&mut i, a)?),
            "--search-model" | "--websearch-model" => search_model = Some(next_val(&mut i, a)?),
            "--effort" => {
                let v = next_val(&mut i, a)?;
                if !matches!(v.as_str(), "low" | "medium" | "high" | "xhigh" | "max") {
                    return Err(format!("Invalid --effort '{v}' (expected low|medium|high|xhigh|max)"));
                }
                effort = Some(v);
            }
            "--debug" => debug = true,
            "--no-supervise" => no_supervise = true,
            "--endless-goal" | "--goal-endless" | "--forever-goal" => endless_goal = true,
            "--review-steps" => {
                let v = next_val(&mut i, a)?;
                review_steps = v.parse::<usize>().map_err(|_| "--review-steps must be >= 0".to_string())?;
            }
            "--plan-steps" => {
                let v = next_val(&mut i, a)?;
                plan_steps = v.parse::<usize>().map_err(|_| "--plan-steps must be >= 0".to_string())?;
            }
            "--max-plan-steps" => {
                let v = next_val(&mut i, a)?;
                let parsed = v.parse::<usize>().map_err(|_| "--max-plan-steps must be >= 0".to_string())?;
                max_plan_steps = Some(parsed);
            }
            "--skills-dir" => skills_dir.push(PathBuf::from(next_val(&mut i, a)?)),
            "--settings" | "--model" => {
                return Err("Set models with --planner/--executor; API settings are managed by this launcher.".to_string());
            }
            _ => agy_args.push(a.clone()),
        }
        i += 1;
    }

    let planner = planner.ok_or_else(|| "the following arguments are required: --planner".to_string())?;
    let executor = executor.ok_or_else(|| "the following arguments are required: --executor".to_string())?;
    for m in [&planner, &executor] {
        if m.is_empty() || m.chars().any(|c| c.is_whitespace() || (c as u32) < 32) {
            return Err("Model IDs must be nonempty and contain no whitespace".to_string());
        }
    }
    if let Some(ref sm) = search_model {
        if sm.is_empty() || sm.chars().any(|c| c.is_whitespace() || (c as u32) < 32) {
            return Err("Model IDs must be nonempty and contain no whitespace".to_string());
        }
    }

    if !(base_url.starts_with("http://") || base_url.starts_with("https://"))
        || base_url.contains('@')
        || base_url.contains('?')
        || base_url.contains('#')
    {
        return Err("--base-url must be an HTTP(S) API root without credentials, query or fragment".to_string());
    }
    if let Some(rest) = base_url.strip_prefix("http://") {
        let host_port = rest.split('/').next().unwrap_or("");
        let host = if host_port.starts_with('[') {
            host_port.split(']').next().unwrap_or("").trim_start_matches('[')
        } else {
            host_port.split(':').next().unwrap_or("")
        };
        if !matches!(host, "localhost" | "127.0.0.1" | "::1") {
            return Err("Use HTTPS for a remote CPA endpoint".to_string());
        }
    }

    let effective_max_plan_steps = Some(match max_plan_steps {
        None => {
            if plan_steps == 0 {
                0
            } else {
                DEFAULT_SUPERVISOR_MAX_PLAN_STEPS.max(plan_steps * 2)
            }
        }
        Some(v) => v,
    });

    Ok(CliArgs {
        agy,
        base_url,
        planner,
        executor,
        search_model,
        effort,
        debug,
        review_steps,
        plan_steps,
        max_plan_steps: effective_max_plan_steps,
        no_supervise,
        endless_goal,
        skills_dir,
        agy_args,
    })
}

fn gen_token() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id() as u128;
    format!("agycpa-{nanos:x}-{pid:x}")
}

fn home_dir() -> PathBuf {
    env::var("USERPROFILE")
        .or_else(|_| env::var("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

fn cleanup_signatures(profile_dir: &Path, candidates: &[PathBuf], debug: bool, label: &str) {
    if candidates.is_empty() {
        return;
    }
    let summary = repair_profile(candidates);
    if debug && summary.changed_rows > 0 {
        eprintln!(
            "[agy-cpa] {label}cleaned CPA thought signatures ({} rows across {} db)",
            summary.changed_rows,
            summary.repaired_databases.len()
        );
    }
    let _ = profile_dir;
}

fn canonical_clean(path: &Path) -> Result<PathBuf, String> {
    let c = fs::canonicalize(path).map_err(|e| format!("Failed resolving agy binary: {e}"))?;
    let s = c.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        Ok(PathBuf::from(rest))
    } else {
        Ok(c)
    }
}

fn run() -> Result<u32, String> {
    let args = parse_args()?;
    let key = env::var("CPA_API_KEY").unwrap_or_default();
    let exe = canonical_clean(&args.agy)?;
    let layout = inspect_binary(&exe)?;

    let orig_home = home_dir();
    let mut skill_roots: Vec<PathBuf> = [
        ".gemini/config/skills",
        ".gemini/skills",
        ".gemini/antigravity-cli/skills",
        ".agents/skills",
        ".codex/skills",
        ".codex/skills/.system",
        ".claude/skills",
    ]
    .iter()
    .map(|rel| orig_home.join(rel))
    .collect();

    let plugin_root = orig_home.join(".gemini/config/plugins");
    if plugin_root.is_dir() {
        if let Ok(entries) = fs::read_dir(&plugin_root) {
            let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path().join("skills")).filter(|p| p.is_dir()).collect();
            dirs.sort();
            skill_roots.extend(dirs);
        }
    }
    for folder in &args.skills_dir {
        if !folder.is_dir() {
            return Err(format!("Skill directory does not exist: {}", folder.display()));
        }
        skill_roots.push(fs::canonicalize(folder).unwrap_or_else(|_| folder.clone()));
    }
    register_skills(&orig_home, &skill_roots)?;

    let profile_dir = orig_home.join(".gemini/antigravity-cli");
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let pre_targets: Vec<PathBuf> = selected_conversations(&profile_dir, &args.agy_args, &cwd)
        .into_iter()
        .filter(|p| p.is_file() && fs::metadata(p).map(|m| m.len() <= 100 * 1024 * 1024).unwrap_or(false))
        .collect();
    cleanup_signatures(&profile_dir, &pre_targets, args.debug, "pre-launch ");

    let before_dbs = snapshot_db_state(&profile_dir);
    let token = gen_token();
    let relay = start_relay(RelayConfig {
        upstream_base: args.base_url.trim_end_matches('/').to_string(),
        key,
        token: token.clone(),
        planner: args.planner.clone(),
        executor: args.executor.clone(),
        search_model: args.search_model.clone(),
        effort: args.effort.clone(),
        debug: args.debug,
        supervise: !args.no_supervise,
        review_steps: args.review_steps,
        plan_steps: args.plan_steps,
        max_plan_steps: args.max_plan_steps,
        endless_goal: args.endless_goal,
    })?;

    let mut env_list: Vec<(String, String)> = env::vars()
        .filter(|(k, _)| {
            let u = k.to_ascii_uppercase();
            !["TOKEN", "API_KEY", "AUTH", "GOOGLE", "GEMINI", "AGY", "ANTIGRAVITY", "OPENAI", "ANTHROPIC"]
                .iter()
                .any(|x| u.contains(x))
        })
        .collect();
    env_list.push(("GEMINI_API_KEY".to_string(), token));
    env_list.push(("GOOGLE_GEMINI_BASE_URL".to_string(), format!("http://127.0.0.1:{}", relay.port)));
    env_list.push(("AGY_CLI_DISABLE_AUTO_UPDATE".to_string(), "true".to_string()));

    let mut final_args = vec![
        "--settings".to_string(),
        r#"{"modelProvider":"gemini"}"#.to_string(),
        "--model".to_string(),
        "gemini-pro-orchestrator".to_string(),
    ];
    final_args.extend(args.agy_args);

    let eff_str = args.effort.as_ref().map(|e| format!(" | effort={e}")).unwrap_or_default();
    let search_str = args.search_model.as_ref().map(|s| format!(" | search={s}")).unwrap_or_default();
    let endless_str = if args.endless_goal { " | endless-goal" } else { "" };
    eprintln!("[agy-cpa] native Orchestrator (Rust -O3) | planner={} | executor={}{}{}{}", args.planner, args.executor, search_str, eff_str, endless_str);

    let code_res = spawn_and_run_patched(&exe, &final_args, &env_list, &layout);
    relay.shutdown();

    let after_dbs = snapshot_db_state(&profile_dir);
    let mut touched: HashSet<PathBuf> = selected_conversations(&profile_dir, &final_args, &cwd);
    for (p, st) in after_dbs {
        if before_dbs.get(&p) != Some(&st) {
            touched.insert(p);
        }
    }
    let post_targets: Vec<PathBuf> = touched
        .into_iter()
        .filter(|p| p.is_file() && fs::metadata(p).map(|m| m.len() <= 100 * 1024 * 1024).unwrap_or(false))
        .collect();
    cleanup_signatures(&profile_dir, &post_targets, args.debug, "");

    code_res
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from((code & 0xff) as u8),
        Err(err) => {
            eprintln!("agy-cpa: {err}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::compatibility::inspect_binary;
    use super::relay::*;
    use serde_json::json;
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::path::PathBuf;

    #[test]
    fn test_inspect_installed_agy_binary() {
        let local = std::env::var("LOCALAPPDATA").unwrap();
        let exe = PathBuf::from(local).join("agy/bin/agy.exe");
        let layout = inspect_binary(&exe).expect("installed agy.exe should pass inspection");
        assert!(layout.catalog < layout.catalog_target);
        assert_eq!(layout.patches.len(), 5);
        assert!(layout.child_offset > 0 && layout.child_offset % 8 == 0);
    }

    #[test]
    fn test_classify_role_and_retry_helpers() {
        assert_eq!(classify_model_role("gemini-2.5-pro-worker"), "executor");
        assert_eq!(classify_model_role("gemini-4-hydrogen-medium"), "executor");
        assert_eq!(classify_model_role("gemini-4-carbon-medium"), "planner");
        assert!(is_retryable_cpa_error(400, br#"{"error":{"message":"gpt-6.1-sol requires Responses for tool calls"}}"#));
        assert!(is_retryable_context_limit_error(400, br#"{"error":{"message":"Please reduce the number of tokens"}}"#));
        assert!(is_retryable_transient_bad_request(400, br#"{"error":{"message":"Upstream detail: Bad Request"}}"#));
        assert!(!is_retryable_transient_bad_request(400, br#"{"error":{"message":"invalid model"}}"#));
    }

    #[test]
    fn test_planner_two_tier_supervision_and_effort_cap() {
        let tools = json!([{
            "functionDeclarations": [
                {"name": "exit_plan_mode", "parameters": {"type": "OBJECT", "properties": {"plan": {"type": "STRING"}}}},
                {"name": "ask_question", "parameters": {"type": "OBJECT", "properties": {"questions": {"type": "ARRAY"}}}},
                {"name": "run_command", "parameters": {"type": "OBJECT", "properties": {"CommandLine": {"type": "STRING"}}, "required": ["CommandLine"]}},
                {"name": "read_file", "parameters": {"type": "OBJECT", "properties": {"Path": {"type": "STRING"}}}}
            ]
        }]);
        let mut contents = vec![json!({"role": "user", "parts": [{"text": "<USER_REQUEST>\nFix.\n</USER_REQUEST>"}]})];
        for i in 0..2 {
            contents.push(json!({"role": "model", "parts": [{"functionCall": {"name": "read_file", "args": {"Path": format!("f{i}.py")}}}]}));
            contents.push(json!({"role": "user", "parts": [{"functionResponse": {"name": "read_file", "response": {"output": "ok"}}}]}));
        }
        let body = serde_json::to_vec(&json!({"tools": tools, "contents": contents})).unwrap();
        let soft = analyze_planner_supervision(&body, 2, Some(4), false);
        assert!(soft.eligible && !soft.hard_cap_active);
        let soft_json: serde_json::Value = serde_json::from_slice(&soft.body).unwrap();
        assert_eq!(soft_json["tools"][0]["functionDeclarations"].as_array().unwrap().len(), 4);

        let hard = analyze_planner_supervision(&body, 1, Some(2), false);
        assert!(hard.eligible && hard.hard_cap_active);
        let hard_json: serde_json::Value = serde_json::from_slice(&hard.body).unwrap();
        assert_eq!(hard_json["tools"][0]["functionDeclarations"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn test_relay_roundtrip_blocks_mutating_run_command_in_plan_mode() {
        let upstream = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let u_port = upstream.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = upstream.accept() {
                let mut buf = [0u8; 8192];
                let _ = s.read(&mut buf);
                let ev = json!({
                    "candidates": [{
                        "content": {
                            "role": "model",
                            "parts": [
                                {"functionCall": {"name": "read_file", "args": {"Path": "a.py"}}},
                                {"functionCall": {"name": "run_command", "args": {"CommandLine": "python -c \"open('x.py','w').write('1')\""}}}
                            ]
                        },
                        "finishReason": "STOP"
                    }]
                });
                let sse = format!("data: {}\n\n", serde_json::to_string(&ev).unwrap());
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}", sse.len());
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
                let _ = s.shutdown(std::net::Shutdown::Write);
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        });

        let relay = start_relay(RelayConfig {
            upstream_base: format!("http://127.0.0.1:{u_port}"),
            key: "k".to_string(),
            token: "tok".to_string(),
            planner: "gpt-6.1-sol".to_string(),
            executor: "deepseek-v4-1-flash-1017".to_string(),
            search_model: None,
            effort: Some("xhigh".to_string()),
            debug: false,
            supervise: true,
            review_steps: 12,
            plan_steps: 15,
            max_plan_steps: Some(30),
            endless_goal: false,
        }).unwrap();

        let payload = serde_json::to_vec(&json!({
            "tools": [{"functionDeclarations": [
                {"name": "exit_plan_mode"},
                {"name": "read_file"},
                {"name": "run_command"}
            ]}],
            "contents": [{"role": "user", "parts": [{"text": "<USER_REQUEST>\nInspect.\n</USER_REQUEST>"}]}]
        })).unwrap();

        let mut c = TcpStream::connect(("127.0.0.1", relay.port)).unwrap();
        let req = format!(
            "POST /v1beta/models/gemini-4-carbon-medium:streamGenerateContent?alt=sse HTTP/1.1\r\nHost: 127.0.0.1\r\nx-goog-api-key: tok\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            payload.len()
        );
        c.write_all(req.as_bytes()).unwrap();
        c.write_all(&payload).unwrap();
        let mut resp = String::new();
        c.read_to_string(&mut resp).unwrap();
        relay.shutdown();

        assert!(resp.contains("read_file"));
        assert!(resp.contains("Refused mutating run_command in Plan mode"));
    }

    #[test]
    fn test_live_thought_with_null_finish_reason_does_not_inject_truncation_recovery() {
        let upstream = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let u_port = upstream.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = upstream.accept() {
                let mut buf = [0u8; 8192];
                let _ = s.read(&mut buf);
                let ev1 = json!({
                    "candidates": [{
                        "content": {"role": "model", "parts": [{"thought": true, "text": "T".repeat(250)}]},
                        "finishReason": null
                    }]
                });
                let ev2 = json!({
                    "candidates": [{
                        "content": {"role": "model", "parts": [{"thought": true, "text": "More thinking"}]},
                        "finishReason": null
                    }]
                });
                let ev3 = json!({
                    "candidates": [{
                        "content": {"role": "model", "parts": [{"functionCall": {"name": "run_command", "args": {"CommandLine": "Get-ChildItem"}}}]},
                        "finishReason": "STOP"
                    }]
                });
                let sse = format!(
                    "data: {}\n\ndata: {}\n\ndata: {}\n\n",
                    serde_json::to_string(&ev1).unwrap(),
                    serde_json::to_string(&ev2).unwrap(),
                    serde_json::to_string(&ev3).unwrap(),
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
                let _ = s.shutdown(std::net::Shutdown::Write);
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        });

        let relay = start_relay(RelayConfig {
            upstream_base: format!("http://127.0.0.1:{u_port}"),
            key: "k".to_string(),
            token: "tok".to_string(),
            planner: "gpt-6.1-sol".to_string(),
            executor: "deepseek-v4-1-flash-1017".to_string(),
            search_model: None,
            effort: None,
            debug: false,
            supervise: true,
            review_steps: 12,
            plan_steps: 15,
            max_plan_steps: Some(30),
            endless_goal: false,
        }).unwrap();

        let payload = serde_json::to_vec(&json!({
            "tools": [{"functionDeclarations": [
                {"name": "exit_plan_mode"},
                {"name": "run_command"}
            ]}],
            "contents": [{"role": "user", "parts": [{"text": "<USER_REQUEST>\nInspect.\n</USER_REQUEST>"}]}]
        })).unwrap();

        let mut c = TcpStream::connect(("127.0.0.1", relay.port)).unwrap();
        let req = format!(
            "POST /v1beta/models/gemini-4-carbon-medium:streamGenerateContent?alt=sse HTTP/1.1\r\nHost: 127.0.0.1\r\nx-goog-api-key: tok\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            payload.len()
        );
        c.write_all(req.as_bytes()).unwrap();
        c.write_all(&payload).unwrap();
        let mut resp = String::new();
        c.read_to_string(&mut resp).unwrap();
        relay.shutdown();

        assert!(resp.contains("Get-ChildItem"), "unexpected resp: {resp}");
        assert!(!resp.contains("Reasoning output hit limit"), "unexpected truncation in resp: {resp}");
    }

    #[test]
    fn test_search_model_flag_routes_web_search_only_when_set() {
        let capture_path = |search_model: Option<&str>| -> String {
            let upstream = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let u_port = upstream.local_addr().unwrap().port();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                if let Ok((mut s, _)) = upstream.accept() {
                    let mut buf = [0u8; 4096];
                    let n = s.read(&mut buf).unwrap_or(0);
                    let first_line = String::from_utf8_lossy(&buf[..n]).lines().next().unwrap_or("").to_string();
                    let _ = tx.send(first_line);
                    let sse = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                        sse.len()
                    );
                    let _ = s.write_all(resp.as_bytes());
                    let _ = s.flush();
                    let _ = s.shutdown(std::net::Shutdown::Write);
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            });

            let relay = start_relay(RelayConfig {
                upstream_base: format!("http://127.0.0.1:{u_port}"),
                key: "k".to_string(),
                token: "tok".to_string(),
                planner: "deepseek-v4-1-flash-1017".to_string(),
                executor: "deepseek-v4-1-flash-1017".to_string(),
                search_model: search_model.map(str::to_string),
                effort: Some("xhigh".to_string()),
                debug: false,
                supervise: true,
                review_steps: 12,
                plan_steps: 15,
                max_plan_steps: Some(30),
                endless_goal: false,
            }).unwrap();

            let payload = serde_json::to_vec(&json!({
                "tools": [{"googleSearch": {}}],
                "contents": [{"role": "user", "parts": [{"text": "search news"}]}]
            })).unwrap();

            let mut c = TcpStream::connect(("127.0.0.1", relay.port)).unwrap();
            let req = format!(
                "POST /v1beta/models/gemini-2.5-flash:generateContent HTTP/1.1\r\nHost: 127.0.0.1\r\nx-goog-api-key: tok\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                payload.len()
            );
            c.write_all(req.as_bytes()).unwrap();
            c.write_all(&payload).unwrap();
            let mut resp = String::new();
            let _ = c.read_to_string(&mut resp);
            relay.shutdown();
            rx.recv().unwrap()
        };

        let with_flag = capture_path(Some("gemini-2.5-flash"));
        assert!(with_flag.contains("/models/gemini-2.5-flash:generateContent"), "got: {with_flag}");

        let without_flag = capture_path(None);
        assert!(without_flag.contains("deepseek-v4-1-flash-1017%28xhigh%29"), "got: {without_flag}");
    }

    #[test]
    fn test_endless_goal_flag_prevents_stopping_only_when_goal_used() {
        let run_case = |endless_goal: bool, role_alias: &str, prompt_text: &str| -> String {
            let upstream = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let u_port = upstream.local_addr().unwrap().port();
            std::thread::spawn(move || {
                if let Ok((mut s, _)) = upstream.accept() {
                    let mut buf = [0u8; 8192];
                    let _ = s.read(&mut buf);
                    let sse = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"All tasks finished cleanly.\"}]},\"finishReason\":\"STOP\"}]}\n\n";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                        sse.len()
                    );
                    let _ = s.write_all(resp.as_bytes());
                    let _ = s.flush();
                    let _ = s.shutdown(std::net::Shutdown::Write);
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            });

            let relay = start_relay(RelayConfig {
                upstream_base: format!("http://127.0.0.1:{u_port}"),
                key: "k".to_string(),
                token: "tok".to_string(),
                planner: "deepseek-v4-1-flash-1017".to_string(),
                executor: "deepseek-v4-1-flash-1017".to_string(),
                search_model: None,
                effort: None,
                debug: false,
                supervise: true,
                review_steps: 12,
                plan_steps: 15,
                max_plan_steps: Some(30),
                endless_goal,
            }).unwrap();

            let payload = serde_json::to_vec(&json!({
                "tools": [{"functionDeclarations": [
                    {"name": "exit_plan_mode"},
                    {"name": "enter_plan_mode"},
                    {"name": "read_file"}
                ]}],
                "contents": [{"role": "user", "parts": [{"text": prompt_text}]}]
            })).unwrap();
            // Note: planner has exit_plan_mode only, executor has enter_plan_mode only
            let mut p: serde_json::Value = serde_json::from_slice(&payload).unwrap();
            if role_alias.contains("worker") {
                p["tools"][0]["functionDeclarations"] = json!([{"name": "enter_plan_mode"}, {"name": "read_file"}]);
            } else {
                p["tools"][0]["functionDeclarations"] = json!([{"name": "exit_plan_mode"}, {"name": "read_file"}]);
            }
            let body = serde_json::to_vec(&p).unwrap();

            let mut c = TcpStream::connect(("127.0.0.1", relay.port)).unwrap();
            let req = format!(
                "POST /v1beta/models/{role_alias}:streamGenerateContent?alt=sse HTTP/1.1\r\nHost: 127.0.0.1\r\nx-goog-api-key: tok\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            c.write_all(req.as_bytes()).unwrap();
            c.write_all(&body).unwrap();
            let mut resp = String::new();
            let _ = c.read_to_string(&mut resp);
            relay.shutdown();
            resp
        };

        // 1) Planner with --endless-goal + /goal -> cannot stop with plain text; forced into exit_plan_mode
        let planner_goal = run_case(true, "gemini-4-carbon-medium", "<USER_REQUEST>\n/goal audit everything\n</USER_REQUEST>");
        assert!(planner_goal.contains("exit_plan_mode"), "got: {planner_goal}");

        // 2) Planner with --endless-goal WITHOUT /goal -> normal plain-text stop allowed
        let planner_normal = run_case(true, "gemini-4-carbon-medium", "<USER_REQUEST>\nJust answer this question.\n</USER_REQUEST>");
        assert!(planner_normal.contains("All tasks finished cleanly."), "got: {planner_normal}");
        assert!(!planner_normal.contains("exit_plan_mode"), "got: {planner_normal}");

        // 3) Executor with --endless-goal + /goal -> forced back via enter_plan_mode
        let exec_goal = run_case(true, "gemini-2.5-pro-worker", "<USER_REQUEST>\n/goal keep improving\n</USER_REQUEST>");
        assert!(exec_goal.contains("enter_plan_mode"), "got: {exec_goal}");
    }
}
