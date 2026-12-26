mod compatibility;
mod injector;
mod planner_failover;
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

    fn swarm_worker_system(name: &str) -> String {
        format!(
            "<user_information>\nFixture workspace.\n</user_information>\n<swarm_worker>\nYou are {name}, one agent in a swarm working together on one task.\nUse the shared board.\n</swarm_worker>"
        )
    }

    fn capture_swarm_routing(
        alias: &str,
        method: &str,
        body: &[u8],
        search_model: Option<&str>,
        supervise: bool,
    ) -> (String, Vec<u8>) {
        use std::io::{BufRead, BufReader};
        use std::sync::mpsc;
        use std::time::Duration;

        let upstream = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = upstream.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = upstream.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            stream.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            let mut content_length = None;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0, "incomplete headers");
                if line.trim().is_empty() {
                    break;
                }
                if let Some((key, value)) = line.split_once(':') {
                    if key.eq_ignore_ascii_case("content-length") {
                        content_length = Some(value.trim().parse::<usize>().unwrap());
                    }
                }
            }
            let length = content_length.expect("upstream request must specify Content-Length");
            assert!(length < 1_000_000, "oversized test fixture");
            let mut request_body = vec![0; length];
            reader.read_exact(&mut request_body).unwrap();
            tx.send((request_line.trim().to_string(), request_body)).unwrap();
            let response = br#"{"candidates":[{"content":{"role":"model","parts":[{"text":"fixture reply"}]},"finishReason":"STOP"}]}"#;
            let mut response_body = b"data: ".to_vec();
            response_body.extend_from_slice(response);
            response_body.extend_from_slice(b"\n\n");
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response_body.len()
            ).unwrap();
            stream.write_all(&response_body).unwrap();
            stream.flush().unwrap();
            stream.shutdown(std::net::Shutdown::Write).unwrap();
        });
        let relay = start_relay(RelayConfig {
            upstream_base: format!("http://127.0.0.1:{port}"),
            key: "fixture-key".to_string(),
            token: "fixture-token".to_string(),
            planner: "planner-fixture".to_string(),
            executor: "executor-fixture".to_string(),
            search_model: search_model.map(str::to_string),
            effort: Some("high".to_string()),
            debug: true,
            supervise,
            review_steps: 12,
            plan_steps: 15,
            max_plan_steps: Some(30),
            endless_goal: false,
        }).unwrap();
        let mut client = TcpStream::connect(("127.0.0.1", relay.port)).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(8))).unwrap();
        client.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(
            client,
            "POST /v1beta/models/{alias}:{method}?alt=sse HTTP/1.1\r\nHost: 127.0.0.1\r\nx-goog-api-key: fixture-token\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        ).unwrap();
        client.write_all(body).unwrap();
        let mut response = String::new();
        let read_result = client.read_to_string(&mut response);
        relay.shutdown();
        read_result.expect("relay response timed out or failed");
        assert!(response.starts_with("HTTP/1.1 200"), "unexpected response: {response}");
        let captured = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        server.join().unwrap();
        captured
    }

    #[test]
    fn test_swarm_worker_identity_detection_preserves_alias_fallback() {
        let block = "<swarm_worker>\nYou are monitor, one agent in a swarm working together on one task.\n</swarm_worker>";
        let snake_case = serde_json::to_vec(&json!({
            "system_instruction": {"parts": [{"text": block}]}
        })).unwrap();
        assert!(is_swarm_worker_request(&snake_case));
        assert_eq!(classify_request_role("gemini-4-neon-high", &snake_case), "executor");

        let normal = br#"{"contents":[{"role":"user","parts":[{"text":"Inspect the fixture."}]}]}"#;
        for (alias, expected) in [
            ("gemini-4-neon-high", "planner"),
            ("gemini-4-carbon-medium", "planner"),
            ("gemini-4-argon-high", "planner"),
            ("gemini-4-hydrogen-medium", "executor"),
            ("gemini-flash-worker-agy", "executor"),
            ("gemini-flash-lite", "executor"),
        ] {
            assert_eq!(classify_request_role(alias, normal), expected, "alias: {alias}");
        }
        for body in [b"null".as_slice(), b"[]", b"{invalid-json", br#"{"systemInstruction":{"parts":[{"text":42}]}}"#] {
            assert!(!is_swarm_worker_request(body));
            assert_eq!(classify_request_role("gemini-4-neon-high", body), "planner");
        }
    }

    #[test]
    fn test_swarm_workers_use_executor_model_over_inherited_alias() {
        let coordinator = "<user_information>\nFixture workspace.\n</user_information>\nCoordinate the team.".to_string();
        let verifier = swarm_worker_system("verifier");
        let monitor = swarm_worker_system("monitor").replace('\n', "\r\n");
        let worker_with_later_example = format!("{verifier}\n<skills>\n```text\n<user_information>\nExample.\n</user_information>\nCoordinator example.\n```\n</skills>");
        let worker_after_skill_example = format!("<skills>\n{verifier}\n</skills>\n{verifier}");
        let split_worker = json!({"parts": [
            {"text": "<user_information>\nFixture workspace.\n</user_information>"},
            {"text": "  \r\n<swarm_worker>\r\nYou are qa-review-2, one agent in a swarm working together on one task.\r\n</swarm_worker>"}
        ]});
        let minimal_worker = "<swarm_worker>\nYou are indexer-7, one agent in a swarm working together on one task.\n</swarm_worker>";
        let cases = vec![
            ("minimal worker role", "gemini-4-neon-high", "generateContent", json!({"parts": [{"text": minimal_worker}]}), false, None, true, "executor-fixture%28high%29"),
            ("coordinator", "gemini-4-neon-high", "streamGenerateContent", json!({"parts": [{"text": coordinator}]}), false, None, true, "planner-fixture%28high%29"),
            ("inherited neon worker", "gemini-4-neon-high", "streamGenerateContent", json!({"parts": [{"text": verifier}]}), false, None, true, "executor-fixture%28high%29"),
            ("worker before later quoted example", "gemini-4-neon-high", "generateContent", json!({"parts": [{"text": worker_with_later_example}]}), false, None, true, "executor-fixture%28high%29"),
            ("worker after quoted skill example", "gemini-4-neon-high", "generateContent", json!({"parts": [{"text": worker_after_skill_example}]}), false, None, true, "executor-fixture%28high%29"),
            ("worker non-stream method", "gemini-4-neon-high", "generateContent", json!({"parts": [{"text": verifier}]}), false, None, true, "executor-fixture%28high%29"),
            ("worker carbon alias", "gemini-4-carbon-medium", "streamGenerateContent", split_worker, false, None, true, "executor-fixture%28high%29"),
            ("worker argon alias", "gemini-4-argon-high", "streamGenerateContent", json!({"parts": [{"text": monitor}]}), false, None, true, "executor-fixture%28high%29"),
            ("worker with supervision off", "gemini-4-neon-high", "streamGenerateContent", json!({"parts": [{"text": verifier}]}), false, None, false, "executor-fixture%28high%29"),
            ("worker search override", "gemini-4-neon-high", "generateContent", json!({"parts": [{"text": verifier}]}), true, Some("search-fixture"), true, "search-fixture"),
            ("worker search fallback", "gemini-4-neon-high", "generateContent", json!({"parts": [{"text": verifier}]}), true, None, true, "executor-fixture%28high%29"),
            ("legacy worker alias", "gemini-flash-worker-agy", "generateContent", json!({"parts": [{"text": coordinator}]}), false, None, true, "executor-fixture%28high%29"),
        ];
        for (name, alias, method, system, search, override_model, supervise, model) in cases {
            let body = serde_json::to_vec(&json!({
                "systemInstruction": system,
                "tools": if search { json!([{"googleSearch": {}}]) } else { json!([{"functionDeclarations": [{"name": "read_file"}]}]) },
                "contents": [{"role": "user", "parts": [{"text": "Inspect the fixture."}]}]
            })).unwrap();
            let (request_line, captured_body) = capture_swarm_routing(alias, method, &body, override_model, supervise);
            assert_eq!(request_line, format!("POST /v1beta/models/{model}:{method}?alt=sse HTTP/1.1"), "case: {name}");
            assert_eq!(captured_body, body, "routing must not change prompts or tools: {name}");
        }
    }

    #[test]
    fn test_swarm_routing_ignores_quoted_history_and_invalid_role_blocks() {
        let block = "<swarm_worker>\nYou are verifier, one agent in a swarm working together on one task.\n</swarm_worker>";
        let mut cases = vec![
            json!({"contents": [{"role": "user", "parts": [{"text": block}]}]}),
            json!({"contents": [{"role": "user", "parts": [{"functionResponse": {"name": "read_file", "response": {"output": block}}}]}]}),
            json!({"systemInstruction": {"parts": [{"text": format!("<skills>\nExample:\n{block}\n</skills>")}]}}),
            json!({"systemInstruction": {"parts": [{"text": format!("```text\n{block}\n```")}]}}),
            json!({"systemInstruction": {"parts": [{"text": format!("<skills>\n```text\n<user_information>\nExample.\n</user_information>\n{block}\n```\n</skills>")}]}}),
            json!({"systemInstruction": {"parts": [{"text": format!("```text\n<user_information>\nExample.\n</user_information>\n{block}\n```")}]}}),
            json!({"systemInstruction": {"parts": [{"text": format!("<skills>\n<user_information>\nExample.\n</user_information>\n{block}\n</skills>")}]}}),
            json!({"systemInstruction": {"parts": [{"text": format!("<user_information>\nFixture.\n</user_information>\n<skills>\n{block}\n</skills>")}]}}),
            json!({"systemInstruction": {"parts": [{"text": format!("<skills>\n{block}\n</skills>\n<user_information>\nFixture.\n</user_information>")}]}}),
            json!({"systemInstruction": {"parts": [{"text": "<swarm_worker>\nYou are , one agent in a swarm working together on one task.\n</swarm_worker>"}]}}),
            json!({"systemInstruction": {"parts": [{"text": "<swarm_worker>\nYou are monitor, one agent in a swarm working together on one task."}]}}),
            json!({"systemInstruction": {"parts": [{"text": "<swarm_worker>\nYou coordinate a swarm.\n</swarm_worker>"}]}}),
            json!({"systemInstruction": {"text": block}}),
            json!({"systemInstruction": {"parts": block}}),
            json!({"systemInstruction": null, "swarm_worker": true, "role": "worker"}),
        ];
        // Use a large body to ensure the fixture reads all Content-Length bytes.
        cases.push(json!({"contents": [{"role": "user", "parts": [{"text": "fixture ".repeat(3000)}]}]}));
        let mut bodies: Vec<_> = cases.iter().map(|case| serde_json::to_vec(case).unwrap()).collect();
        bodies.push(b"{invalid-json".to_vec());
        for (idx, body) in bodies.iter().enumerate() {
            let (request_line, captured_body) = capture_swarm_routing("gemini-4-neon-high", "generateContent", body, None, true);
            assert!(request_line.contains("/models/planner-fixture%28high%29:"), "case {idx}: {request_line}");
            assert_eq!(&captured_body, body, "unexpected payload rewrite in case {idx}");
        }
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
            "systemInstruction": {"parts": [{"text": swarm_worker_system("verifier")}]},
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

    struct FailoverFixture {
        relay: RelayHandle,
        captured: std::sync::Arc<std::sync::Mutex<Vec<(String, Vec<u8>)>>>,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        server: Option<std::thread::JoinHandle<()>>,
    }

    impl FailoverFixture {
        fn new(responses: Vec<(u16, &str, String)>) -> Self {
            Self::configured(responses, |_| {})
        }

        fn configured(responses: Vec<(u16, &str, String)>, configure: impl FnOnce(&mut RelayConfig)) -> Self {
            Self::with_state(responses, configure, std::sync::Arc::new(super::planner_failover::PlannerFailover::default()))
        }

        fn with_state(responses: Vec<(u16, &str, String)>, configure: impl FnOnce(&mut RelayConfig), state: std::sync::Arc<super::planner_failover::PlannerFailover>) -> Self {
            use std::io::{BufRead, BufReader};
            use std::sync::{Arc, Mutex};
            use std::sync::atomic::{AtomicBool, Ordering};
            use std::time::Duration;
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            listener.set_nonblocking(true).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let captured = Arc::new(Mutex::new(Vec::new()));
            let thread_stop = Arc::clone(&stop);
            let thread_captured = Arc::clone(&captured);
            let responses: Vec<_> = responses.into_iter().map(|(s, ct, b)| (s, ct.to_string(), b)).collect();
            let server = std::thread::spawn(move || {
                let mut responses = responses.into_iter();
                while !thread_stop.load(Ordering::SeqCst) {
                    let mut stream = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::park_timeout(Duration::from_millis(5));
                            continue;
                        }
                        Err(e) => panic!("fixture accept: {e}"),
                    };
                    stream.set_nonblocking(false).unwrap();
                    stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                    stream.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut request_line = String::new();
                    reader.read_line(&mut request_line).unwrap();
                    let mut length = None;
                    loop {
                        let mut line = String::new();
                        assert!(reader.read_line(&mut line).unwrap() > 0);
                        if line.trim().is_empty() { break; }
                        if let Some((name, value)) = line.split_once(':') {
                            if name.eq_ignore_ascii_case("content-length") {
                                length = Some(value.trim().parse::<usize>().unwrap());
                            }
                        }
                    }
                    let length = length.expect("fixture Content-Length");
                    assert!(length < 1_000_000);
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).unwrap();
                    thread_captured.lock().unwrap().push((request_line.trim().to_string(), body));
                    if let Some((status, ct, body)) = responses.next() {
                        if status == 0 { continue; } // Simulate an upstream transport disconnect.
                        write!(stream, "HTTP/1.1 {status} Fixture\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                        stream.flush().unwrap();
                        stream.shutdown(std::net::Shutdown::Write).unwrap();
                    } else {
                        panic!("unexpected extra upstream request");
                    }
                }
            });
            let mut cfg = RelayConfig {
                upstream_base: format!("http://127.0.0.1:{port}"),
                key: "fixture-key".to_string(), token: "fixture-token".to_string(),
                planner: "planner-fixture".to_string(), executor: "executor-fixture".to_string(),
                search_model: None, effort: Some("high".to_string()), debug: true,
                supervise: true, review_steps: 12, plan_steps: 15, max_plan_steps: Some(30), endless_goal: false,
            };
            configure(&mut cfg);
            let relay = start_relay_with_failover(cfg, state).unwrap();
            Self { relay, captured, stop, server: Some(server) }
        }

        fn request(&self, alias: &str, method: &str, body: &[u8]) -> String {
            use std::time::Duration;
            let mut client = TcpStream::connect(("127.0.0.1", self.relay.port)).unwrap();
            client.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
            client.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
            write!(client, "POST /v1beta/models/{alias}:{method}?alt=sse&key=discard HTTP/1.1\r\nHost: localhost\r\nx-goog-api-key: fixture-token\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n", body.len()).unwrap();
            client.write_all(body).unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            response
        }

        fn requests(&self) -> Vec<(String, Vec<u8>)> {
            self.captured.lock().unwrap().clone()
        }
    }

    impl Drop for FailoverFixture {
        fn drop(&mut self) {
            self.relay.shutdown();
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(server) = self.server.take() {
                let result = server.join();
                if !std::thread::panicking() { result.unwrap(); }
            }
        }
    }

    fn failover_quota() -> (u16, &'static str, String) {
        (403, "application/json", r#"{"error":{"code":"insufficient_quota","message":"Insufficient balance"}}"#.to_string())
    }

    fn failover_ok() -> (u16, &'static str, String) {
        (200, "application/json", r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"fixture success"}]},"finishReason":"STOP"}]}"#.to_string())
    }

    #[test]
    fn test_planner_failover_only_classifies_technical_and_billing_errors() {
        assert!(is_planner_availability_error(403, br#"{"error":{"code":"insufficient_quota","message":"Insufficient balance"}}"#));
        assert!(is_planner_availability_error(403, br#"{"error":{"message":"insufficient funds"}}"#));
        assert!(is_planner_availability_error(402, b"payment required"));
        assert!(is_planner_availability_error(429, b"rate limited"));
        assert!(is_planner_availability_error(503, b"temporarily unavailable"));
        assert!(is_planner_availability_error(404, br#"{"error":{"message":"model not found"}}"#));
        assert!(is_planner_availability_error(400, br#"{"error":{"message":"only supports chat completions"}}"#));
        assert!(!is_planner_availability_error(401, br#"{"error":{"message":"invalid API key"}}"#));
        assert!(!is_planner_availability_error(403, br#"{"error":{"status":"PERMISSION_DENIED","message":"access denied"}}"#));
        assert!(!is_planner_availability_error(400, br#"{"error":{"message":"invalid request"}}"#));
        assert!(!is_planner_availability_error(403, br#"{"error":{"message":"account suspended: quota exceeded"}}"#));
        assert!(!is_planner_availability_error(200, br#"{"candidates":[{"content":{"parts":[{"text":"HTTP 403 insufficient_quota"}]}}]}"#));
        assert!(!is_planner_availability_error(200, br#"{"promptFeedback":{"blockReason":"SAFETY"}}"#));
        assert!(!is_planner_availability_error(503, br#"{"error":{"code":"UNAUTHENTICATED","message":"unavailable"}}"#));
        assert!(!is_planner_availability_error(500, br#"{"error":{"status":"PERMISSION_DENIED","message":"model unavailable"}}"#));
        assert!(!is_planner_availability_error(503, br#"{"error":{"type":"ACCOUNT_SUSPENDED","message":"insufficient balance"}}"#));
        assert!(is_planner_availability_error(403, br#"{"error":{"status":"PERMISSION_DENIED","message":"insufficient balance"}}"#));
    }

    #[test]
    fn test_planner_failover_rescues_quota_then_retries_planner_next_request() {
        let fixture = FailoverFixture::new(vec![failover_quota(), failover_ok(), failover_ok()]);
        let body = br#"{"contents":[{"role":"user","parts":[{"text":"Inspect fixture"}]}]}"#;
        let first = fixture.request("gemini-4-neon-high", "generateContent", body);
        assert!(first.contains("fixture success"), "{first}");
        assert!(fixture.request("gemini-4-neon-high", "generateContent", body).contains("fixture success"));
        let requests = fixture.requests();
        assert_eq!(requests.iter().map(|(line, _)| line.as_str()).collect::<Vec<_>>(), vec![
            "POST /v1beta/models/planner-fixture%28high%29:generateContent?alt=sse HTTP/1.1",
            "POST /v1beta/models/executor-fixture%28high%29:generateContent?alt=sse HTTP/1.1",
            "POST /v1beta/models/planner-fixture%28high%29:generateContent?alt=sse HTTP/1.1",
        ]);
        assert!(requests.iter().all(|(_, captured)| captured == body));
    }

    #[test]
    fn test_planner_failover_waits_for_existing_chat_retries() {
        let error = (400, "application/json", r#"{"error":{"message":"only supports chat completions"}}"#.to_string());
        let fixture = FailoverFixture::new(vec![error.clone(), error.clone(), error.clone(), error, failover_ok()]);
        let response = fixture.request("gemini-4-neon-high", "generateContent", b"{}");
        assert!(response.contains("fixture success"), "{response}");
        let requests = fixture.requests();
        assert_eq!(requests.len(), 5);
        assert!(requests[..4].iter().all(|(line, _)| line.contains("/models/planner-fixture%28high%29:")));
        assert!(requests[4].0.contains("/models/executor-fixture%28high%29:"));
    }

    #[test]
    fn test_planner_failover_opens_after_three_requests_not_attempts() {
        let fixture = FailoverFixture::new(vec![
            failover_quota(), failover_ok(), failover_quota(), failover_ok(),
            failover_quota(), failover_ok(), failover_ok(),
        ]);
        for _ in 0..4 {
            let response = fixture.request("gemini-4-neon-high", "generateContent", b"{}");
            assert!(response.contains("fixture success"), "{response}");
        }
        let requests = fixture.requests();
        assert_eq!(requests.len(), 7);
        assert_eq!(requests.iter().filter(|(line, _)| line.contains("/models/planner-fixture")).count(), 3);
        assert!(requests.last().unwrap().0.contains("/models/executor-fixture"));
    }

    #[test]
    fn test_planner_failover_success_resets_consecutive_failures() {
        let fixture = FailoverFixture::new(vec![
            failover_quota(), failover_ok(), failover_quota(), failover_ok(), failover_ok(),
            failover_quota(), failover_ok(), failover_ok(),
        ]);
        for _ in 0..5 {
            assert!(fixture.request("gemini-4-neon-high", "generateContent", b"{}").contains("fixture success"));
        }
        let requests = fixture.requests();
        assert_eq!(requests.len(), 8);
        assert!(requests.last().unwrap().0.contains("/models/planner-fixture"));
    }

    #[test]
    fn test_planner_failover_handles_http_envelopes_and_transport_once() {
        let errors = vec![
            (503, "application/json", r#"{"error":{"message":"temporarily unavailable"}}"#.to_string()),
            (200, "application/json", r#"{"error":{"code":403,"message":"insufficient balance"}}"#.to_string()),
            (0, "application/json", String::new()),
            (200, "text/event-stream", "data: {\"error\":{\"status\":\"UNAVAILABLE\",\"message\":\"temporarily unavailable\"}}\n\n".to_string()),
        ];
        for error in errors {
            let fixture = FailoverFixture::new(vec![error, failover_ok()]);
            let response = fixture.request("gemini-4-neon-high", "streamGenerateContent", b"{}");
            assert!(response.contains("fixture success"), "{response}");
            let requests = fixture.requests();
            assert_eq!(requests.len(), 2);
            assert!(requests[1].0.contains("/models/executor-fixture"));
        }
        let error = (503, "application/json", "{\"error\":{\"message\":\"executor unavailable\"}}".to_string());
        let fixture = FailoverFixture::new(vec![failover_quota(), error]);
        let response = fixture.request("gemini-4-neon-high", "generateContent", b"{}");
        assert!(response.contains("executor unavailable"), "{response}");
        assert_eq!(fixture.requests().len(), 2);
    }

    #[test]
    fn test_planner_failover_does_not_override_auth_policy_or_answer_text() {
        let cases = vec![
            (401, "application/json", "{\"error\":{\"message\":\"invalid API key\"}}".to_string()),
            (403, "application/json", "{\"error\":{\"message\":\"permission denied\"}}".to_string()),
            (200, "text/event-stream", "data: {\"promptFeedback\":{\"blockReason\":\"SAFETY\"}}\n\n".to_string()),
            (200, "application/json", "{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"403 insufficient balance: example text\"}]},\"finishReason\":\"STOP\"}]}".to_string()),
        ];
        for response in cases {
            let body = response.2.clone();
            let fixture = FailoverFixture::new(vec![response]);
            let actual = fixture.request("gemini-4-neon-high", "streamGenerateContent", b"{}");
            assert!(actual.ends_with(&body), "{actual}");
            assert_eq!(fixture.requests().len(), 1);
        }
    }

    #[test]
    fn test_planner_failover_skips_worker_search_same_model_and_count_tokens() {
        let worker_body = serde_json::to_vec(&json!({"systemInstruction":{"parts":[{"text":swarm_worker_system("monitor")}]}})).unwrap();
        let worker = FailoverFixture::new(vec![failover_quota()]);
        assert!(worker.request("gemini-4-neon-high", "generateContent", &worker_body).contains("insufficient_quota"));
        assert_eq!(worker.requests().len(), 1);
        assert!(worker.requests()[0].0.contains("/models/executor-fixture"));

        let search = FailoverFixture::configured(vec![failover_quota()], |cfg| cfg.search_model = Some("search-fixture".to_string()));
        assert!(search.request("gemini-4-neon-high", "generateContent", br#"{"tools":[{"googleSearch":{}}]}"#).contains("insufficient_quota"));
        assert_eq!(search.requests().len(), 1);
        assert!(search.requests()[0].0.contains("/models/search-fixture:"));

        let same = FailoverFixture::configured(vec![failover_quota()], |cfg| cfg.executor = "planner-fixture(low)".to_string());
        assert!(same.request("gemini-4-neon-high", "generateContent", b"{}").contains("insufficient_quota"));
        assert_eq!(same.requests().len(), 1);

        let count = FailoverFixture::new(vec![failover_quota()]);
        assert!(count.request("gemini-4-neon-high", "countTokens", b"{}").contains("insufficient_quota"));
        assert_eq!(count.requests().len(), 1);
    }

    #[test]
    fn test_planner_failover_preserves_plan_mode_and_executor_effort() {
        let sse = format!("data: {}\n\n", json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"run_command","args":{"CommandLine":"Set-Content -Path fixture -Value 1"}}}]},"finishReason":"STOP"}]}));
        let fixture = FailoverFixture::configured(vec![failover_quota(), (200, "text/event-stream", sse)], |cfg| {
            cfg.executor = "executor-fixture(low)".to_string(); cfg.effort = Some("xhigh".to_string());
        });
        let body = serde_json::to_vec(&json!({"tools":[{"functionDeclarations":[{"name":"exit_plan_mode"},{"name":"run_command"}]}],"contents":[{"role":"user","parts":[{"text":"<USER_REQUEST>Inspect</USER_REQUEST>"}]}]})).unwrap();
        let response = fixture.request("gemini-4-carbon-medium", "streamGenerateContent", &body);
        assert!(response.contains("Refused mutating run_command in Plan mode"), "{response}");
        assert!(!response.contains("Set-Content"));
        let requests = fixture.requests();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].0.contains("executor-fixture%28xhigh%29"));
        assert_eq!(requests[0].1, requests[1].1);
    }

    #[test]
    fn test_planner_failover_does_not_replay_committed_stream() {
        let sse = format!("data: {}\n\n", json!({"candidates":[{"content":{"role":"model","parts":[{"thought":true,"text":"T".repeat(250)}]},"finishReason":null}]}));
        let fixture = FailoverFixture::new(vec![(200, "text/event-stream", sse)]);
        let response = fixture.request("gemini-4-neon-high", "streamGenerateContent", b"{}");
        assert_eq!(response.matches("HTTP/1.1").count(), 1);
        assert!(response.contains(&"T".repeat(250)));
        assert_eq!(fixture.requests().len(), 1);
    }

    #[test]
    fn test_planner_failover_preserves_effort_caps_during_cooldown() {
        let reply = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"fixture success\"}]},\"finishReason\":\"STOP\"}]}\n\n";
        let sse_ok = || (200, "text/event-stream", reply.to_string());
        let fixture = FailoverFixture::configured(vec![failover_quota(),sse_ok(),failover_quota(),sse_ok(),failover_quota(),sse_ok(),sse_ok()], |cfg| {
            cfg.executor = "executor-fixture(low)".to_string(); cfg.effort = Some("xhigh".to_string());
            cfg.plan_steps = 1; cfg.max_plan_steps = Some(2);
        });
        let body = serde_json::to_vec(&json!({"tools":[{"functionDeclarations":[{"name":"exit_plan_mode"},{"name":"read_file"}]}],"contents":[
            {"role":"user","parts":[{"text":"<USER_REQUEST>Inspect</USER_REQUEST>"}]},
            {"role":"model","parts":[{"functionCall":{"name":"read_file","args":{"Path":"fixture"}}}]},
            {"role":"user","parts":[{"functionResponse":{"name":"read_file","response":{"output":"ok"}}}]}
        ]})).unwrap();
        for _ in 0..4 { assert!(fixture.request("gemini-4-neon-high", "streamGenerateContent", &body).contains("fixture success")); }
        let requests = fixture.requests();
        assert_eq!(requests.len(), 7);
        assert!(requests.iter().all(|(line, _)| line.contains("%28high%29:")), "{requests:?}");
        assert!(requests.last().unwrap().0.contains("executor-fixture%28high%29:"));
    }

    #[test]
    fn test_planner_failover_keeps_committed_tools_when_later_sse_error_arrives() {
        let sse = format!("data: {}\n\ndata: {}\n\n", json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"read_file","args":{"Path":"fixture"}}}]},"finishReason":null}]}), json!({"error":{"code":503,"message":"temporarily unavailable"}}));
        let fixture = FailoverFixture::new(vec![(200,"text/event-stream",sse)]);
        let response = fixture.request("gemini-4-neon-high", "streamGenerateContent", b"{}");
        assert_eq!(response.matches("HTTP/1.1").count(), 1);
        assert!(response.contains("read_file") && response.contains("temporarily unavailable"), "{response}");
        assert_eq!(fixture.requests().len(), 1);
    }

    #[test]
    fn test_planner_failover_retries_empty_stream_then_uses_executor() {
        let empty = (200,"text/event-stream",String::new());
        let fixture = FailoverFixture::new(vec![empty.clone(),empty.clone(),empty.clone(),empty.clone(),empty,failover_ok()]);
        assert!(fixture.request("gemini-4-neon-high", "streamGenerateContent", b"{}").contains("fixture success"));
        let requests = fixture.requests();
        assert_eq!(requests.len(), 6);
        assert!(requests[..5].iter().all(|(line, _)| line.contains("/models/planner-fixture")));
        assert!(requests[5].0.contains("/models/executor-fixture"));
    }

    #[test]
    fn test_planner_failover_rejects_canonical_denials_wrapped_as_server_errors() {
        for (code, message) in [("UNAUTHENTICATED","unavailable"),("PERMISSION_DENIED","unavailable"),("ACCOUNT_SUSPENDED","insufficient balance")] {
            let response = serde_json::to_string(&json!({"error":{"code":code,"message":message}})).unwrap();
            let fixture = FailoverFixture::new(vec![(503,"application/json",response.clone())]);
            assert!(fixture.request("gemini-4-neon-high", "generateContent", b"{}").ends_with(&response));
            assert_eq!(fixture.requests().len(), 1);
        }
        let response = r#"{"error":{"code":"insufficient_quota","message":"quota exceeded"}}"#.to_string();
        let fixture = FailoverFixture::new(vec![(200,"application/json",response),failover_ok()]);
        assert!(fixture.request("gemini-4-neon-high", "generateContent", b"{}").contains("fixture success"));
    }

    #[test]
    fn test_planner_failover_review_policy_block_discards_held_tools() {
        let rogue = json!({"functionCall":{"name":"run_command","args":{"CommandLine":"Set-Content -Path fixture -Value 1"}}});
        let first = json!({"candidates":[{"content":{"parts":[rogue.clone()]},"finishReason":null}]});
        let body = serde_json::to_vec(&json!({"tools":[{"functionDeclarations":[{"name":"exit_plan_mode"},{"name":"read_file"},{"name":"run_command"}]}],"contents":[
            {"role":"user","parts":[{"text":"<USER_REQUEST>Inspect</USER_REQUEST>"}]},
            {"role":"model","parts":[{"functionCall":{"name":"read_file","args":{"Path":"fixture"}}}]},
            {"role":"user","parts":[{"functionResponse":{"name":"read_file","response":{"output":"ok"}}}]}
        ]})).unwrap();
        for block in [json!({"promptFeedback":{"blockReason":"SAFETY"}}),json!({"candidates":[{"content":{"parts":[rogue.clone()]},"finishReason":"SAFETY"}]})] {
            let sse = format!("data: {first}\n\ndata: {block}\n\n");
            let fixture = FailoverFixture::configured(vec![(200,"text/event-stream",sse)], |cfg| { cfg.plan_steps=1; cfg.max_plan_steps=Some(1); });
            let response = fixture.request("gemini-4-neon-high", "streamGenerateContent", &body);
            assert!(response.contains("SAFETY"), "{response}");
            assert_eq!(response.matches("HTTP/1.1").count(), 1);
            assert!(!response.contains("functionCall") && !response.contains("Set-Content") && !response.contains("exit_plan_mode") && !response.contains("enter_plan_mode"), "{response}");
            assert_eq!(fixture.requests().len(), 1);
        }
    }

    #[test]
    fn test_planner_failover_review_numeric_denials_override_server_status() {
        for code in [json!(401),json!(403),json!(407),json!("401")] {
            let body = json!({"error":{"code":code,"message":"Unauthorized or Forbidden"}}).to_string();
            let fixture = FailoverFixture::new(vec![(503,"application/json",body.clone()),failover_ok()]);
            let response = fixture.request("gemini-4-neon-high", "generateContent", b"{}");
            assert!(response.ends_with(&body), "{response}");
            assert_eq!(fixture.requests().len(), 1);
        }
        let body = json!({"error":{"code":403,"message":"Insufficient balance"}}).to_string();
        let fixture = FailoverFixture::new(vec![(503,"application/json",body),failover_ok()]);
        assert!(fixture.request("gemini-4-neon-high", "generateContent", b"{}").contains("fixture success"));
        assert_eq!(fixture.requests().len(), 2);
    }

    #[test]
    fn test_planner_failover_review_model_armor_and_image_recitation_stop() {
        for reason in ["MODEL_ARMOR","IMAGE_RECITATION"] {
            let block = format!("data: {}\n\n",json!({"candidates":[{"finishReason":reason}]}));
            let mut replies = vec![(200,"text/event-stream",block.clone());5];
            replies.push(failover_ok());
            let fixture = FailoverFixture::new(replies);
            let response = fixture.request("gemini-4-neon-high", "streamGenerateContent", b"{}");
            assert!(response.ends_with(&block), "{response}");
            assert_eq!(fixture.requests().len(), 1);
        }
    }

    #[test]
    fn test_planner_failover_review_header_only_probe_keeps_circuit_open() {
        use super::planner_failover::{PlannerFailover,PlannerRoute};
        use std::time::{Instant,Duration};
        let state = std::sync::Arc::new(PlannerFailover::default());
        let old = Instant::now()-Duration::from_secs(601);
        for _ in 0..3 {
            match PlannerFailover::acquire(&state,old) {
                PlannerRoute::Planner(lease) => lease.failure(old),
                PlannerRoute::Executor => panic!("expected planner during seed"),
            }
        }
        let fixture = FailoverFixture::with_state(vec![(200,"application/json",String::new()),failover_ok(),failover_ok()], |_| {},state);
        assert!(fixture.request("gemini-4-neon-high","generateContent",b"{}").contains("fixture success"));
        assert!(fixture.request("gemini-4-neon-high","generateContent",b"{}").contains("fixture success"));
        let requests = fixture.requests();
        assert_eq!(requests.len(), 3);
        assert!(requests[0].0.contains("/models/planner-fixture"));
        assert!(requests[1..].iter().all(|(line,_)|line.contains("/models/executor-fixture")));
    }

    #[test]
    fn test_planner_failover_review_chat_error_envelopes_keep_retry_budget() {
        let json = json!({"error":{"code":400,"message":"only supports chat completions"}}).to_string();
        for (ct,body) in [("application/json",json.clone()),("text/event-stream",format!("data: {json}\n\n"))] {
            let mut responses = vec![(200,ct,body);4];
            responses.push(failover_ok());
            let fixture = FailoverFixture::new(responses);
            let response = fixture.request("gemini-4-neon-high","streamGenerateContent",b"{}");
            assert!(response.contains("fixture success"), "{response}");
            let requests=fixture.requests();
            assert_eq!(requests.len(),5);
            assert!(requests[..4].iter().all(|(line,_)|line.contains("/models/planner-fixture")));
            assert!(requests[4].0.contains("/models/executor-fixture"));
        }
    }

    #[test]
    fn test_planner_failover_review_context_error_envelopes_shrink_before_retry() {
        let json = json!({"error":{"code":400,"message":"context_length_exceeded"}}).to_string();
        let payload = json!({"tools":[{"functionDeclarations":[{"name":"read_file"}]}],"contents":[{"role":"user","parts":[{"text":"Inspect"}]}]});
        let body = serde_json::to_vec(&payload).unwrap();
        for (ct,error) in [("application/json",json.clone()),("text/event-stream",format!("data: {json}\n\n"))] {
            let fixture = FailoverFixture::new(vec![(200,ct,error),failover_ok()]);
            assert!(fixture.request("gemini-4-neon-high","streamGenerateContent",&body).contains("fixture success"));
            let requests=fixture.requests();
            assert_eq!(requests.len(),2);
            assert!(requests.iter().all(|(line,_)|line.contains("/models/planner-fixture")), "{requests:?}");
            let shrunk:serde_json::Value=serde_json::from_slice(&requests[1].1).unwrap();
            assert_eq!(shrunk["generationConfig"]["maxOutputTokens"],4096);
            assert_eq!(shrunk["contents"],payload["contents"]);
            assert_eq!(shrunk["tools"],payload["tools"]);
        }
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
