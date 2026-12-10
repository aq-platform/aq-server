//! GitHub CLI proxy. Only the isolated GitHub child receives the selected token.
//! The native agent receives redacted output and never inherits GH_TOKEN.
mod queue_cleanup;
mod rest_usage;

use crate::{credentials::SecretFile, service::ServiceConfig};
use anyhow::{Result, ensure};
use aq_responses_transport::RetainedUpstreamCredential;
use aq_role_settings::supervisor::SupervisorLimits;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{PgPool, Row};
use std::{os::unix::fs::PermissionsExt, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
};
use uuid::Uuid;

const SOCKET: &str = "/tmp/aq-github.sock";
const DISABLED: &str = "GitHub CLI access is disabled. The owner must select an installed github_profile in supervisor Settings; project supervisors also require github_projects_enabled.";
const MAX_OUTPUT: u64 = 4 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Reply {
    stdout: String,
    stderr: String,
    code: i32,
}

fn selected(limits: &SupervisorLimits, project: bool) -> Option<&str> {
    limits
        .github_profile
        .as_deref()
        .filter(|_| !project || limits.github_projects_enabled)
}
fn scrub(text: &str, token: &str) -> String {
    aq_server::platform_diagnostics::scrub(&text.replace(token, "[REDACTED]"))
}
fn permitted(args: &[String]) -> bool {
    // gh can execute extensions, aliases, browsers and credential-writing auth
    // operations. Keep those out of the credential-bearing identity.
    matches!(
        args.first().map(String::as_str),
        Some(
            "api"
                | "repo"
                | "pr"
                | "issue"
                | "run"
                | "workflow"
                | "release"
                | "search"
                | "status"
                | "ruleset"
                | "queue-cleanup"
        )
    ) || (args.len() == 2 && args[0] == "auth" && args[1] == "status")
}

pub struct Broker(tokio::task::JoinHandle<()>);
impl Drop for Broker {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub async fn start(config: ServiceConfig, pool: PgPool) -> Result<Broker> {
    // The private container admits only its native UID to this socket.
    if Path::new(SOCKET).exists() {
        std::fs::remove_file(SOCKET)?;
    }
    let listener = UnixListener::bind(SOCKET)?;
    std::os::unix::fs::chown(SOCKET, Some(10001), Some(10001))?;
    std::fs::set_permissions(SOCKET, std::fs::Permissions::from_mode(0o600))?;
    Ok(Broker(tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            if !stream.peer_cred().is_ok_and(|p| p.uid() == 10001) {
                continue;
            }
            let response = match request(&mut stream, &config, &pool).await {
                Ok(reply) => reply,
                Err(_) => Reply { stdout: String::new(), stderr: "GitHub CLI unavailable; check owner profile configuration and supervisor action log.\n".into(), code: 1 },
            };
            if let Ok(bytes) = serde_json::to_vec(&response) {
                let _ = stream.write_all(&bytes).await;
            }
        }
    })))
}

async fn request(stream: &mut UnixStream, config: &ServiceConfig, pool: &PgPool) -> Result<Reply> {
    rest_usage::REQUESTS
        .scope(
            std::cell::Cell::new(0),
            request_measured(stream, config, pool),
        )
        .await
}

async fn request_measured(
    stream: &mut UnixStream,
    config: &ServiceConfig,
    pool: &PgPool,
) -> Result<Reply> {
    let mut bytes = Vec::new();
    (&mut *stream).take(65537).read_to_end(&mut bytes).await?;
    ensure!(bytes.len() <= 65536, "GitHub request too large");
    let args: Vec<String> = serde_json::from_slice(&bytes)?;
    let row = sqlx::query("SELECT c.actor_id,c.enabled,i.project_id FROM supervisor_controls c JOIN supervisor_conversation_ids i USING(conversation_id) WHERE c.conversation_id=$1")
        .bind(config.conversation_id).fetch_one(pool).await?;
    let project: Option<Uuid> = row.get("project_id");
    let (limits, _) = aq_role_settings::supervisor_limits(pool).await?;
    let profile = selected(&limits, project.is_some());
    let enabled = row.get::<bool, _>("enabled") && profile.is_some();
    let token = if enabled {
        config
            .github_profiles
            .get(profile.unwrap())
            .and_then(|path| SecretFile::open(path.clone()).ok())
            .and_then(|file| file.read_current().ok())
    } else {
        None
    };
    let token = token
        .as_ref()
        .map(|b| std::str::from_utf8(b))
        .transpose()?
        .unwrap_or("");
    let available = !token.is_empty();
    let allowed = enabled && available && permitted(&args);
    let cleanup = args.first().is_some_and(|arg| arg == "queue-cleanup");
    let actor = row.get::<Uuid, _>("actor_id");
    // Keep one audit identity from intent through completion, even if execution fails.
    let id = Uuid::new_v4();
    let argv: Vec<_> = args
        .iter()
        .map(|s| {
            if token.is_empty() {
                aq_server::platform_diagnostics::scrub(s)
            } else {
                scrub(s, token)
            }
        })
        .collect();
    let target = json!({"argv":argv,"exit_code":null});
    sqlx::query("INSERT INTO command_audit(audit_id,recorded_at_ms,caller_kind,caller_id,project_id,command,target,decision,reason_code,request_id) VALUES($1,$2,'supervisor',$3,$4,'gh',$5,$6,$7,$1)")
        .bind(id).bind(chrono::Utc::now().timestamp_millis()).bind(actor)
        .bind(project).bind(target).bind(if allowed { "allow" } else { "deny" })
        .bind(if allowed { None } else { Some("github_access_refused") }).execute(pool).await?;
    let reply = if !enabled {
        Reply {
            stdout: String::new(),
            stderr: format!("{DISABLED}\n"),
            code: 1,
        }
    } else if !available {
        Reply { stdout: String::new(), stderr: "Selected GitHub credential profile is unavailable; ask the owner to check its installation.\n".into(), code: 1 }
    } else if !allowed {
        Reply { stdout: String::new(), stderr: "This gh operation is unavailable through the supervisor proxy. Use auth status, api, repo, pr, issue, run, workflow, release, search, status, ruleset or queue-cleanup.\n".into(), code: 1 }
    } else if cleanup {
        queue_cleanup::run(&args, token, pool, actor, project).await
    } else {
        execute(Path::new("/usr/local/libexec/gh"), &args, token)
            .await
            .unwrap_or_else(|_| Reply {
                stdout: String::new(),
                stderr: "GitHub CLI execution failed.\n".into(),
                code: 1,
            })
    };
    let mut result = json!({"exit_code":reply.code,"rest_requests":rest_usage::REQUESTS.with(std::cell::Cell::get)});
    if cleanup && reply.code != 0 {
        result["cleanup_error"] = json!(reply.stderr.trim());
    }
    sqlx::query("UPDATE command_audit SET target=target || $2::jsonb WHERE audit_id=$1")
        .bind(id)
        .bind(result)
        .execute(pool)
        .await?;
    Ok(reply)
}

const GITHUB_IDENTITY: crate::subscription::Identity = crate::subscription::Identity {
    run_as: 10002,
    ..crate::subscription::Identity::NATIVE
};
async fn execute(binary: &Path, args: &[String], token: &str) -> Result<Reply> {
    let args = rest_usage::poll_args(args);
    execute_as(binary, &args, token, GITHUB_IDENTITY, None).await
}
async fn execute_as(
    binary: &Path,
    args: &[String],
    token: &str,
    identity: crate::subscription::Identity,
    deadline: Option<Duration>,
) -> Result<Reply> {
    let mut reply = execute_raw(binary, args, token, identity, deadline).await?;
    reply.stdout = aq_server::platform_diagnostics::scrub(&reply.stdout);
    Ok(reply)
}

/// Like [`execute_as`], but stdout only loses the selected token. The generic
/// credential scrubber works on lines of text and cuts or rewrites parts of a
/// line, which corrupts JSON (a one-line body, or a string holding escaped
/// source code). Callers that parse stdout use this and must not show it.
async fn execute_raw(
    binary: &Path,
    args: &[String],
    token: &str,
    identity: crate::subscription::Identity,
    deadline: Option<Duration>,
) -> Result<Reply> {
    let home = Path::new("/tmp").join(format!("aq-gh-{}", Uuid::new_v4()));
    std::fs::create_dir(&home)?;
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700))?;
    if identity.drop_privileges {
        std::os::unix::fs::chown(&home, Some(identity.run_as), Some(identity.run_as))?;
    }
    let run = async {
        let mut command = tokio::process::Command::new(binary);
        command
            .args(args)
            .env_clear()
            .env("HOME", &home)
            .env("GH_CONFIG_DIR", &home)
            .env("GH_TOKEN", token)
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_DEBUG", "api")
            .env("GH_BROWSER", "/bin/false")
            .env("GH_PAGER", "cat")
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // Clear inherited supplementary groups before entering the GitHub UID.
        unsafe {
            command.pre_exec(move || {
                if identity.drop_privileges
                    && (libc::setgroups(0, std::ptr::null()) != 0
                        || libc::setgid(identity.run_as) != 0
                        || libc::setuid(identity.run_as) != 0)
                {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) != 0
                    || libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn()?;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut out = child.stdout.take().unwrap().take(MAX_OUTPUT + 1);
        let mut err = child.stderr.take().unwrap().take(MAX_OUTPUT + 1);
        let reads = tokio::try_join!(
            async {
                out.read_to_end(&mut stdout).await?;
                ensure!(stdout.len() as u64 <= MAX_OUTPUT, "GitHub output limit");
                Ok::<_, anyhow::Error>(())
            },
            async {
                err.read_to_end(&mut stderr).await?;
                ensure!(stderr.len() as u64 <= MAX_OUTPUT, "GitHub output limit");
                Ok::<_, anyhow::Error>(())
            }
        );
        if reads.is_err() {
            let _ = child.kill().await;
        }
        reads?;
        let status = child.wait().await?;
        let (stderr, rest_requests) = rest_usage::extract(&String::from_utf8_lossy(&stderr));
        let _ = rest_usage::REQUESTS.try_with(|count| count.set(count.get() + rest_requests));
        Ok(Reply {
            stdout: String::from_utf8_lossy(&stdout).replace(token, "[REDACTED]"),
            stderr: scrub(&stderr, token),
            code: status.code().unwrap_or(1),
        })
    };
    let result = match deadline {
        Some(duration) => tokio::time::timeout(duration, run)
            .await
            .unwrap_or_else(|error| Err(error.into())),
        None => run.await,
    };
    let _ = std::fs::remove_dir_all(home);
    result
}

pub async fn client(args: &[String]) -> Result<()> {
    let mut stream = match UnixStream::connect(SOCKET).await {
        Ok(stream) => stream,
        Err(_) => {
            eprintln!("{DISABLED}");
            std::process::exit(1);
        }
    };
    stream.write_all(&serde_json::to_vec(args)?).await?;
    stream.shutdown().await?;
    let mut bytes = Vec::new();
    stream.take(MAX_OUTPUT * 16).read_to_end(&mut bytes).await?;
    let reply: Reply = serde_json::from_slice(&bytes)?;
    use std::io::Write;
    std::io::stdout().write_all(reply.stdout.as_bytes())?;
    std::io::stderr().write_all(reply.stderr.as_bytes())?;
    std::process::exit(reply.code);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn database_audit_records_denials_and_redacts_selected_token() {
        let db = aq_server::test_support::TestDb::create().await;
        drop(db.store().await);
        let pool = db.pool().await;
        let owner = Uuid::new_v4();
        sqlx::query("INSERT INTO users(id,email,role,created_at) VALUES($1,'github-owner@localhost','owner',now())")
            .bind(owner).execute(&pool).await.unwrap();
        let conversation: Uuid = sqlx::query_scalar("UPDATE supervisor_controls c SET enabled=true,approved_by=$1,profile='{}'::jsonb FROM supervisor_conversation_ids i WHERE c.conversation_id=i.conversation_id AND i.project_id IS NULL RETURNING c.conversation_id")
            .bind(owner).fetch_one(&pool).await.unwrap();
        let directory = tempfile::tempdir().unwrap();
        let secret = directory.path().join("github");
        let token = format!("{}{}", "ghp_", Uuid::new_v4().simple());
        std::fs::write(&secret, &token).unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        let config: ServiceConfig = serde_json::from_value(json!({
            "database_url":"postgres://unused/test", "conversation_id":conversation,
            "authority_id":Uuid::new_v4(), "root":"/host", "workspace":"/workspace",
            "homes":"/native-homes", "helper":"/bin/true", "tmux":"/usr/bin/tmux",
            "tmux_version":"fixture", "image_digest":"fixture", "server_origin":"http://localhost",
            "github_profiles":{"owner-github":secret}
        }))
        .unwrap();
        for configured in [false, true] {
            if configured {
                let (mut limits, revision) =
                    aq_role_settings::supervisor_limits(&pool).await.unwrap();
                limits.github_profile = Some("owner-github".into());
                aq_role_settings::save_supervisor_limits(
                    aq_role_settings::Writer::new(&pool, owner, 1).edit(revision, Uuid::new_v4()),
                    &limits,
                )
                .await
                .unwrap();
            }
            // auth token must never run, even after a profile is enabled.
            let args = vec!["auth", "token", &token];
            let (mut writer, mut reader) = UnixStream::pair().unwrap();
            writer
                .write_all(&serde_json::to_vec(&args).unwrap())
                .await
                .unwrap();
            writer.shutdown().await.unwrap();
            let reply = request(&mut reader, &config, &pool).await.unwrap();
            assert_eq!(reply.code, 1);
            let audit: serde_json::Value = sqlx::query_scalar("SELECT to_jsonb(a) FROM supervisor_actions a WHERE conversation_id=$1 ORDER BY recorded_at_ms DESC LIMIT 1")
                .bind(conversation).fetch_one(&pool).await.unwrap();
            assert_eq!(audit["command"], "gh");
            assert_eq!(audit["decision"], "deny");
            assert_eq!(audit["target"]["exit_code"], 1);
            assert!(!audit.to_string().contains(&token));
        }
    }
    #[tokio::test]
    async fn execution_redacts_both_streams_and_preserves_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let binary = dir.path().join("gh");
        std::fs::write(
            &binary,
            r#"#!/bin/sh
[ -n "$GH_TOKEN" ] || exit 92
[ -z "$AQ_SUPERVISOR_CREDENTIAL_FILE" ] || exit 93
printf '%s\n' "$GH_TOKEN"
printf '%s\n' "$GH_TOKEN" >&2
case "$1" in auth|repo) exit 0;; *) exit 7;; esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        let token = Uuid::new_v4().to_string();
        for (args, code) in [
            (vec!["auth", "status"], 0),
            (vec!["repo", "view", "owner/repo"], 0),
            (vec!["run", "view"], 7),
        ] {
            let reply = execute_as(
                &binary,
                &args.into_iter().map(str::to_owned).collect::<Vec<_>>(),
                &token,
                crate::subscription::Identity::current(),
                None,
            )
            .await
            .unwrap();
            assert_eq!(reply.code, code);
            assert!(!reply.stdout.contains(&token));
            assert!(!reply.stderr.contains(&token));
            assert!(reply.stdout.contains("REDACTED"));
            assert!(reply.stderr.contains("REDACTED"));
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        std::fs::write(&binary, "#!/bin/sh\nhead -c 5000000 /dev/zero\n").unwrap();
        assert!(
            execute_as(
                &binary,
                &[],
                &token,
                crate::subscription::Identity::current(),
                None,
            )
            .await
            .is_err()
        );
    }
    #[tokio::test]
    async fn execution_counts_rest_exchanges_and_strips_http_traces() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("gh");
        std::fs::write(&binary, r#"#!/bin/sh
[ "$GH_DEBUG" = api ] || exit 94
printf 'result\n'
printf '* Request at now\n> GET /repos/a/b HTTP/1.1\nprivate body\n* Request took 1ms\nnormal error\n' >&2
"#).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        rest_usage::REQUESTS
            .scope(std::cell::Cell::new(0), async {
                let reply = execute_as(
                    &binary,
                    &[],
                    &Uuid::new_v4().to_string(),
                    crate::subscription::Identity::current(),
                    None,
                )
                .await
                .unwrap();
                assert_eq!(reply.code, 0);
                assert_eq!(reply.stdout, "result\n");
                assert_eq!(reply.stderr, "normal error\n");
                assert_eq!(rest_usage::REQUESTS.with(std::cell::Cell::get), 1);
            })
            .await;
    }

    #[test]
    fn opt_in_and_scope() {
        let mut limits = SupervisorLimits::default();
        assert_eq!(selected(&limits, false), None);
        limits.github_profile = Some("owner-github".into());
        assert_eq!(selected(&limits, false), Some("owner-github"));
        assert_eq!(selected(&limits, true), None);
        limits.github_projects_enabled = true;
        assert_eq!(selected(&limits, true), Some("owner-github"));
        limits.github_profile = None;
        assert_eq!(selected(&limits, true), None);
    }
    #[test]
    fn token_output_and_command_redaction() {
        let token = Uuid::new_v4().to_string();
        for text in [
            format!("Token: {token}"),
            format!("--header=Authorization: Bearer {token}"),
        ] {
            assert!(!scrub(&text, &token).contains(&token));
        }
        for args in [
            vec!["auth", "token"],
            vec!["auth", "login"],
            vec!["extension", "exec"],
            vec!["alias", "set"],
            vec!["--help"],
        ] {
            assert!(!permitted(
                &args.into_iter().map(str::to_owned).collect::<Vec<_>>()
            ));
        }
        for args in [
            vec!["auth", "status"],
            vec!["repo", "view", "owner/repo"],
            vec!["run", "view", "--log"],
        ] {
            assert!(permitted(
                &args.into_iter().map(str::to_owned).collect::<Vec<_>>()
            ));
        }
    }
}
