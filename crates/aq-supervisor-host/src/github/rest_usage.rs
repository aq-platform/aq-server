//! Count actual gh REST exchanges, including pagination and watch polling.
//! HTTP traces (which can contain private bodies) never reach the agent.
tokio::task_local! { pub static REQUESTS: std::cell::Cell<u64>; }

pub(super) fn extract(stderr: &str) -> (String, u64) {
    let mut output = String::new();
    let mut tracing = false;
    let mut requests = 0;
    for line in stderr.split_inclusive('\n') {
        if line.starts_with("* Request at ") {
            tracing = true;
        }
        if tracing {
            if let Some(request) = line.strip_prefix("> ") {
                let mut parts = request.split_whitespace();
                if matches!(
                    parts.next(),
                    Some("GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD" | "OPTIONS")
                ) && let Some(path) = parts.next()
                    && path.starts_with('/')
                    && !path.split('?').next().unwrap_or("").ends_with("/graphql")
                {
                    requests += 1;
                }
            }
            if line.starts_with("* Request took ") {
                tracing = false;
            }
        } else {
            output.push_str(line);
        }
    }
    (output, requests)
}

// A watch is one CLI invocation but, by default, polls REST every three
// seconds. Supervisors normally need a much slower observation cadence.
pub(super) fn poll_args(args: &[String]) -> Vec<String> {
    let mut args = args.to_vec();
    if args.first().is_some_and(|arg| arg == "run")
        && args.get(1).is_some_and(|arg| arg == "watch")
        && !args.iter().any(|arg| {
            arg == "--interval" || arg.starts_with("--interval=") || arg.starts_with("-i")
        })
    {
        let at = args
            .iter()
            .position(|arg| arg == "--")
            .unwrap_or(args.len());
        args.splice(at..at, ["--interval".into(), "60".into()]);
    }
    args
}

#[cfg(test)]
mod tests {
    #[test]
    fn watch_uses_sixty_seconds_unless_an_interval_was_explicit() {
        let args = |values: &[&str]| values.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            super::poll_args(&args(&["run", "watch", "42"])),
            args(&["run", "watch", "42", "--interval", "60"])
        );
        assert_eq!(
            super::poll_args(&args(&["run", "watch", "--", "42"])),
            args(&["run", "watch", "--interval", "60", "--", "42"])
        );
        for values in [
            vec!["run", "view", "42"],
            vec!["run", "watch", "42", "--interval", "180"],
            vec!["run", "watch", "42", "--interval=180"],
            vec!["run", "watch", "42", "-i180"],
        ] {
            assert_eq!(super::poll_args(&args(&values)), args(&values));
        }
    }
    #[test]
    fn counts_paginated_rest_and_discards_private_traces() {
        let trace = "warning\n* Request at now\n> GET /repos/a/b HTTP/1.1\n> Authorization: private\n< HTTP/2.0 200 OK\nprivate body\n* Request took 1ms\n* Request at now\n> GET /repos/a/b?page=2 HTTP/1.1\n* Request took 1ms\n* Request at now\n> POST /graphql HTTP/1.1\n* Request took 1ms\nnormal error\n";
        assert_eq!(super::extract(trace), ("warning\nnormal error\n".into(), 2));
        assert_eq!(
            super::extract("* Request at now\n> GET /a HTTP/1.1\nprivate"),
            (String::new(), 1)
        );
    }
}
