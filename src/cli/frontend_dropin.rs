use super::*;

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct FrontendDropinParsed {
    pub(crate) targets: Vec<String>,
    pub(crate) k: Option<String>,
    pub(crate) no_cache: bool,
    pub(crate) extra_args: Vec<String>,
    pub(crate) usage_error: Option<(i32, String)>,
}

pub(crate) fn parse_frontend_dropin_args(root: &Path, raw_args: &[String]) -> FrontendDropinParsed {
    let mut parsed = FrontendDropinParsed::default();
    let mut i = usize::from(matches!(
        raw_args.first().map(String::as_str),
        Some("run" | "watch")
    ));
    let mut after_double_dash = false;
    let mut emitted_extra_double_dash = false;
    while i < raw_args.len() {
        let arg = &raw_args[i];
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }
        if !after_double_dash
            && let Some(val) = arg
                .strip_prefix("--testNamePattern=")
                .or_else(|| arg.strip_prefix("-t="))
                .or_else(|| arg.strip_prefix("-k="))
        {
            if val.is_empty() {
                parsed.usage_error = Some((1, format!("error: option {arg} requires a value")));
                return parsed;
            }
            parsed.k = Some(val.to_string());
            i += 1;
            continue;
        }
        if !after_double_dash {
            match arg.as_str() {
                "-t" | "--testNamePattern" | "-k" => {
                    if i + 1 < raw_args.len() && !raw_args[i + 1].starts_with('-') {
                        parsed.k = Some(raw_args[i + 1].clone());
                        i += 2;
                        continue;
                    }
                    parsed.usage_error = Some((1, format!("error: option {arg} requires a value")));
                    return parsed;
                }
                "--no-cache" | "--clearCache" => {
                    parsed.no_cache = true;
                    i += 1;
                    continue;
                }
                "--runTestsByPath" | "--watch=false" => {
                    i += 1;
                    continue;
                }
                "--bail" | "-b" => {
                    // Jest/Vitest accept `--bail` / `-b` both as a boolean flag and with an optional
                    // numeric/boolean value (`--bail 1`, `--bail true`). Never consume a test path!
                    parsed.extra_args.push(arg.clone());
                    if i + 1 < raw_args.len() {
                        let nxt = raw_args[i + 1].as_str();
                        if matches!(nxt, "true" | "false") || nxt.parse::<u64>().is_ok() {
                            parsed.extra_args.push(raw_args[i + 1].clone());
                            i += 2;
                            continue;
                        }
                    }
                    i += 1;
                    continue;
                }
                // Two-token Vitest/Jest CLI options whose value must NOT be mistaken for a test target!
                "-c" | "--config" | "--root" | "--dir" | "--maxWorkers" | "-w"
                | "--maxConcurrency" | "--pool" | "--reporter" | "--reporters"
                | "--testPathPattern" | "--testPathIgnorePatterns" | "--setupFilesAfterEnv"
                | "--environment" | "--testEnvironment" | "--project" | "--shard"
                | "--outputFile" | "--coverageDirectory" | "--mode" | "--testTimeout"
                | "--hookTimeout" | "--retry" => {
                    if i + 1 >= raw_args.len() || raw_args[i + 1] == "--" {
                        parsed.usage_error =
                            Some((2, format!("ERROR: argument {arg}: expected one argument")));
                        return parsed;
                    }
                    parsed.extra_args.push(arg.clone());
                    parsed.extra_args.push(raw_args[i + 1].clone());
                    i += 2;
                    continue;
                }
                _ if arg.starts_with('-') => {
                    parsed.extra_args.push(arg.clone());
                    i += 1;
                    continue;
                }
                _ => {}
            }
        }
        // Vitest and Jest treat positional arguments like `Button` as filename substring
        // patterns rather than exact paths. Only route existing in-root paths or safe in-root
        // `file::node` selectors into `targets`; forward filename patterns directly to the runner!
        let file_part = arg.split("::").next().unwrap_or(arg);
        let fp = Path::new(file_part);
        let has_parent_dir = fp
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir));
        let in_root_safe = !has_parent_dir && (!fp.is_absolute() || fp.starts_with(root));
        let exists_in_root = in_root_safe
            && (arg.contains("::")
                || if fp.is_absolute() {
                    fp.exists()
                } else {
                    root.join(fp).exists()
                });
        if exists_in_root {
            parsed.targets.push(arg.clone());
        } else {
            if after_double_dash && arg.starts_with('-') && !emitted_extra_double_dash {
                parsed.extra_args.push("--".to_string());
                emitted_extra_double_dash = true;
            }
            parsed.extra_args.push(arg.clone());
        }
        i += 1;
    }
    parsed
}

pub(crate) fn run_frontend_dropin(root: PathBuf, raw_args: &[String], requested_runner: &str) -> Result<i32> {
    let root = root.canonicalize()?;
    let parsed = parse_frontend_dropin_args(&root, raw_args);
    if let Some((code, msg)) = parsed.usage_error {
        eprintln!("{msg}");
        return Ok(code);
    }

    let res = daemon::request_or_local_cli(&daemon::Request {
        root: Some(root),
        name: "test_run".to_string(),
        arguments: json!({
            "targets": parsed.targets,
            "k": parsed.k,
            "no_cache": parsed.no_cache,
            "rerun_failed": true,
            "full_suite": true,
            "language_filter": requested_runner,
            "pytest_args": parsed.extra_args,
        }),
        compact: false,
    })?;

    if let Some(summary) = res.get("stdout_summary").and_then(Value::as_str) {
        println!("{summary}");
    } else {
        print_json(&res)?;
    }

    if let Some(code) = res
        .get("runner_exit_code")
        .and_then(Value::as_i64)
        .and_then(|c| i32::try_from(c).ok())
        && code != 0
    {
        return Ok(code);
    }

    match res["status"].as_str() {
        Some("passed" | "ok" | "cached") => Ok(0),
        Some("failed" | "no_tests") => Ok(1),
        _ => Ok(1),
    }
}

