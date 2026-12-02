use super::*;

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct PytestDropinParsed {
    pub(crate) targets: Vec<String>,
    pub(crate) k: Option<String>,
    pub(crate) mark: Option<String>,
    pub(crate) no_cache: bool,
    pub(crate) extra_args: Vec<String>,
    pub(crate) usage_error: Option<String>,
}

pub(crate) fn parse_pytest_dropin_args(raw_args: &[String]) -> PytestDropinParsed {
    let mut parsed = PytestDropinParsed::default();
    let mut after_double_dash = false;
    let mut i = 0usize;
    while i < raw_args.len() {
        let arg = &raw_args[i];
        if after_double_dash {
            parsed.targets.push(arg.clone());
            i += 1;
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }
        if let Some(expr) = arg.strip_prefix("-k=").or_else(|| arg.strip_prefix("--k=")) {
            if expr.is_empty() {
                parsed.usage_error = Some("ERROR: argument -k: expected one argument".to_string());
                return parsed;
            }
            parsed.k = Some(expr.to_string());
            i += 1;
            continue;
        }
        if let Some(expr) = arg.strip_prefix("-m=").or_else(|| arg.strip_prefix("--m=")) {
            if expr.is_empty() {
                parsed.usage_error = Some("ERROR: argument -m: expected one argument".to_string());
                return parsed;
            }
            parsed.mark = Some(expr.to_string());
            i += 1;
            continue;
        }
        match arg.as_str() {
            "-k" => {
                if i + 1 < raw_args.len() && !raw_args[i + 1].starts_with('-') {
                    parsed.k = Some(raw_args[i + 1].clone());
                    i += 2;
                    continue;
                }
                parsed.usage_error = Some("ERROR: argument -k: expected one argument".to_string());
                return parsed;
            }
            "-m" => {
                if i + 1 < raw_args.len() && !raw_args[i + 1].starts_with('-') {
                    parsed.mark = Some(raw_args[i + 1].clone());
                    i += 2;
                    continue;
                }
                parsed.usage_error = Some("ERROR: argument -m: expected one argument".to_string());
                return parsed;
            }
            "--cache-clear" | "--no-cache" => {
                parsed.no_cache = true;
            }
            "-q" | "--quiet" | "-v" | "--verbose" => {
                // Handled by tctx runner summary
            }
            "--cov" => {
                // `pytest-cov` supports both `--cov` (no value) and `--cov <module>`.
                parsed.extra_args.push(arg.clone());
                if i + 1 < raw_args.len() && !raw_args[i + 1].starts_with('-') {
                    parsed.extra_args.push(raw_args[i + 1].clone());
                    i += 2;
                    continue;
                }
            }
            "-c" | "-o" | "-p" | "-W" | "-n" | "--maxfail" | "--tb" | "--rootdir"
            | "--confcutdir" | "--import-mode" | "--basetemp" | "--durations"
            | "--durations-min" | "--cov-report" | "--cov-config" | "--log-level"
            | "--log-format" | "--log-cli-level" | "--color" | "--capture" => {
                if i + 1 >= raw_args.len() || raw_args[i + 1] == "--" {
                    parsed.usage_error =
                        Some(format!("ERROR: argument {arg}: expected one argument"));
                    return parsed;
                }
                parsed.extra_args.push(arg.clone());
                parsed.extra_args.push(raw_args[i + 1].clone());
                i += 2;
                continue;
            }
            _ if arg.starts_with('-') => {
                parsed.extra_args.push(arg.clone());
            }
            _ => {
                parsed.targets.push(arg.clone());
            }
        }
        i += 1;
    }
    parsed
}

pub(crate) fn run_pytest_dropin(root: PathBuf, raw_args: &[String]) -> Result<i32> {
    let root = root.canonicalize()?;
    let parsed = parse_pytest_dropin_args(raw_args);
    if let Some(err) = parsed.usage_error {
        eprintln!("{err}");
        return Ok(4);
    }

    let res = daemon::request_or_local_cli(&daemon::Request {
        root: Some(root),
        name: "test_run".to_string(),
        arguments: json!({
            "targets": parsed.targets,
            "k": parsed.k,
            "mark": parsed.mark,
            "no_cache": parsed.no_cache,
            "rerun_failed": true,
            "full_suite": true,
            "language_filter": "python",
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
        Some("failed") => Ok(1),
        Some("no_tests") => Ok(5),
        _ => Ok(1),
    }
}

