mod support;
use serde_json::{Value, json};
use std::time::Duration;
use support::*;

mod backend;
mod endpoint_request;
mod image_list;
mod mcp_tools;
mod models;
mod resource_prefixes;
mod retries;
mod sandbox_list;
mod sandbox_prefixes;
mod sandbox_sh;
mod sandbox_usage;

#[test]
fn help_and_argument_validation() {
    let dir = tempfile::tempdir().unwrap();
    let output = run(dir.path(), "http://localhost:3000", &["--help"]);
    assert!(output.status.success());
    let help = String::from_utf8_lossy(&output.stdout);
    assert!(help.contains("Usage: adapt"));
    assert!(help.contains("auth"));
    for args in [
        vec!["connections", "list"],
        vec!["sandbox", "create", "--cpu", "0"],
        vec!["sandbox", "create", "--image", "alpine", "--image-id", ID],
        vec!["exec", ID],
        vec!["networks", "get", "a8f7"],
        vec!["sandbox", "create", "--network", "a8f7"],
        vec!["volumes", "quota", ID],
        vec!["sandbox", "usage", ID, "--hours", "6"],
        vec!["endpoints", "bind", ID, ID, "--port", "0"],
    ] {
        assert_eq!(
            run(dir.path(), "http://localhost:3000", &args)
                .status
                .code(),
            Some(2)
        );
    }
}

#[test]
fn sandbox_creation_preserves_literals_and_idempotency() {
    let server = Server::start(vec![Box::new(|r| {
        assert_eq!(r.method, "POST");
        assert_eq!(r.target, "/v1/sandboxes");
        assert_eq!(r.headers["idempotency-key"], KEY);
        assert_eq!(r.headers["x-organization-id"], ORG);
        assert_eq!(r.headers["authorization"], "Bearer test-token");
        assert!(r.headers["user-agent"].starts_with("adapt-cli/"));
        assert_eq!(
            r.json(),
            json!({"image":"alpine:latest","cpu":2,"memoryMiB":256,"diskMiB":128,"ttlSeconds":null,"env":{"SECRET":" a=b\n$HOME "},"labels":{"team":"dev"},"variableSetIds":[ID]})
        );
        Reply::json(202, json!({"id":ID,"status":"provisioning"}))
    })]);
    let dir = tempfile::tempdir().unwrap();
    let output = run(
        dir.path(),
        &server.url,
        &[
            "sandbox",
            "create",
            "--image",
            "alpine:latest",
            "--cpu",
            "2",
            "--memory",
            "256",
            "--disk",
            "128",
            "--no-expiry",
            "--env",
            "SECRET= a=b\n$HOME ",
            "--label",
            "team=dev",
            "--variable-set",
            ID,
            "--idempotency-key",
            KEY,
        ],
    );
    assert_eq!(success(&output)["status"], "provisioning");
    assert!(output.stderr.is_empty());
    server.finish();
}

#[test]
fn blocking_public_egress_keeps_private_membership_and_clears_public_grants() {
    let dir = tempfile::tempdir().unwrap();
    let policy = json!({"network": {
        "internal": {"networkId": ID}, "egress": "allowlist", "dns": "1.1.1.1",
        "hostnames": [{"hostname": "example.org", "port": 443}],
        "allow": [{"address": "8.8.8.8", "port": 53, "protocol": "udp"}]
    }})
    .to_string();
    let server = Server::start(vec![step(
        "POST",
        "/v1/sandboxes".into(),
        Some(
            json!({"network": {"internal": {"networkId": ID}, "egress": "allowlist", "allow": [], "dns": null}}),
        ),
        json!({"id": KEY}),
    )]);
    success(&run(
        dir.path(),
        &server.url,
        &["sandbox", "create", "--data", &policy, "--no-public-egress"],
    ));
    server.finish();
}

#[test]
fn follows_pages_and_retains_json_envelope() {
    let dir = tempfile::tempdir().unwrap();
    for (args, path, field) in [
        (vec!["sandbox", "list"], "/v1/sandboxes", "sandboxes"),
        (vec!["network", "ls"], "/v1/networks", "networks"),
    ] {
        let server = Server::start(vec![
            step(
                "GET",
                format!("{path}?limit=2"),
                None,
                json!({field:[{"id":ID}],"nextCursor":KEY}),
            ),
            step(
                "GET",
                format!("{path}?limit=2&cursor={KEY}"),
                None,
                json!({field:[{"id":ORG}],"nextCursor":null}),
            ),
        ]);
        let mut args = args;
        args.extend(["--limit", "2", "--all"]);
        let output = success(&run(dir.path(), &server.url, &args));
        assert_eq!(
            output,
            json!({field: [{"id":ID}, {"id":ORG}], "nextCursor":null})
        );
        server.finish();
    }
}

#[test]
fn refuses_pagination_cycles() {
    let server = Server::start(vec![
        step(
            "GET",
            "/v1/images?limit=50".into(),
            None,
            json!({"images":[],"nextCursor":KEY}),
        ),
        step(
            "GET",
            format!("/v1/images?limit=50&cursor={KEY}"),
            None,
            json!({"images":[],"nextCursor":KEY}),
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let output = run(dir.path(), &server.url, &["images", "list", "--all"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("repeated pagination cursor"));
    server.finish();
}

#[test]
fn reports_resource_error_without_retrying_a_creation() {
    let server = Server::start(vec![Box::new(|r| {
        uuid::Uuid::parse_str(&r.headers["idempotency-key"]).unwrap();
        let mut response = Reply::json(
            503,
            json!({"error":{"code":"SERVICE_UNAVAILABLE","message":"Backend unavailable","resourceId":ID}}),
        );
        response.headers.push(("Retry-After".into(), "10".into()));
        response
    })]);
    let dir = tempfile::tempdir().unwrap();
    let output = run(dir.path(), &server.url, &["volumes", "create"]);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    for text in ["SERVICE_UNAVAILABLE", ID, "retry after 10"] {
        assert!(error.contains(text), "{error}");
    }
    assert!(output.stdout.is_empty());
    let requests = server.finish();
    assert!(
        !error.contains(&requests[0].headers["idempotency-key"]),
        "{error}"
    );
}

#[test]
fn named_commands_match_platform_resource_contracts() {
    let cases = vec![
        (
            vec!["sandbox", "stop", ID],
            "POST",
            format!("/v1/sandboxes/{ID}/stop"),
            Some(json!({})),
        ),
        (
            vec!["sandbox", "start", ID],
            "POST",
            format!("/v1/sandboxes/{ID}/start"),
            Some(json!({})),
        ),
        (
            vec!["networks", "create", "PR preview"],
            "POST",
            "/v1/networks".into(),
            Some(json!({"name":"PR preview"})),
        ),
        (
            vec!["networks", "get", ID],
            "GET",
            format!("/v1/networks/{ID}"),
            None,
        ),
        (
            vec!["networks", "rename", ID, "New name"],
            "PATCH",
            format!("/v1/networks/{ID}"),
            Some(json!({"name":"New name"})),
        ),
        (
            vec!["networks", "delete", ID],
            "DELETE",
            format!("/v1/networks/{ID}"),
            None,
        ),
        (
            vec!["volumes", "quota", ID, "--unlimited"],
            "PUT",
            format!("/v1/volumes/{ID}/quota"),
            Some(json!({"quotaBytes":null})),
        ),
        (
            vec!["endpoints", "bind", ID, ORG, "--port", "3000"],
            "PUT",
            format!("/v1/ingresses/{ID}/binding"),
            Some(json!({"sandboxId":ORG,"port":3000})),
        ),
        (
            vec!["endpoints", "access", ID, "authenticated"],
            "PUT",
            format!("/v1/ingresses/{ID}/access"),
            Some(json!({"accessMode":"authenticated"})),
        ),
        (
            vec!["endpoints", "token", ID],
            "POST",
            format!("/v1/ingresses/{ID}/access-tokens"),
            Some(json!({})),
        ),
        (
            vec!["endpoints", "revoke-tokens", ID],
            "DELETE",
            format!("/v1/ingresses/{ID}/access-tokens"),
            None,
        ),
        (
            vec!["images", "pull", ID, "--public"],
            "POST",
            format!("/v1/images/{ID}/pull"),
            Some(json!({"registryCredentialId":null})),
        ),
        (
            vec!["sessions", "revoke", ID],
            "POST",
            "/v1/auth/sessions/revoke".into(),
            Some(json!({"id":ID})),
        ),
        (
            vec!["mcp", "list"],
            "GET",
            "/v1/auth/mcp/connections".into(),
            None,
        ),
        (
            vec!["mcp", "revoke", ID],
            "POST",
            "/v1/auth/mcp/revoke".into(),
            Some(json!({"id":ID})),
        ),
        (
            vec!["keys", "create", "automation"],
            "POST",
            "/v1/auth/api-key/create".into(),
            Some(json!({"configId":"platform","organizationId":ORG,"name":"automation"})),
        ),
        (
            vec!["org", "members", "role", ID, "admin"],
            "POST",
            "/v1/auth/organization/update-member-role".into(),
            Some(json!({"organizationId":ORG,"memberId":ID,"role":"admin"})),
        ),
        (
            vec![
                "org",
                "invitations",
                "create",
                "alice@example.com",
                "--link",
            ],
            "POST",
            "/v1/auth/organization/invite-member?delivery=link".into(),
            Some(
                json!({"organizationId":ORG,"email":"alice@example.com","role":"member","resend":false}),
            ),
        ),
    ];
    let dir = tempfile::tempdir().unwrap();
    for (args, method, path, body) in cases {
        let server = Server::start(vec![step(method, path, body, json!({"ok":true}))]);
        success(&run(dir.path(), &server.url, &args));
        server.finish();
    }
}

#[test]
fn json_file_and_stdin_are_supported_without_secret_echoes() {
    let dir = tempfile::tempdir().unwrap();
    let data = json!({"name":"secrets","env":{"KEY":"don't-print-me"}});
    std::fs::write(dir.path().join("input.json"), data.to_string()).unwrap();
    let server = Server::start(vec![step(
        "POST",
        "/v1/environment-variable-sets".into(),
        Some(data.clone()),
        json!({"id":ID,"environmentNames":["KEY"]}),
    )]);
    let source = format!("@{}", dir.path().join("input.json").display());
    let output = run(
        dir.path(),
        &server.url,
        &["env", "create", "--data", &source],
    );
    success(&output);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("don't-print-me"));
    server.finish();
    let server = Server::start(vec![step(
        "POST",
        "/v1/environment-variable-sets".into(),
        Some(data.clone()),
        json!({"id":ID}),
    )]);
    let mut cmd = command(dir.path(), &server.url);
    cmd.env("ADAPT_TOKEN", "test-token")
        .env("ADAPT_ORG_ID", ORG)
        .args(["env", "create", "--data", "-"]);
    success(&with_stdin(cmd, data.to_string().as_bytes()));
    server.finish();
}

#[test]
fn file_transfer_is_binary_and_query_paths_are_encoded() {
    let bytes = vec![0, 255, 128, b'\n', b'\r'];
    let expected = bytes.clone();
    let server = Server::start(vec![
        Box::new(move |r| {
            assert_eq!(r.method, "PUT");
            assert_eq!(
                r.target,
                format!("/v1/sandboxes/{ID}/files?path=%2Fapp%2Fa+b%3F%23")
            );
            assert_eq!(r.headers["content-type"], "application/octet-stream");
            assert_eq!(r.body, expected);
            Reply {
                status: 204,
                content_type: "application/json",
                headers: vec![],
                body: vec![],
            }
        }),
        Box::new(move |_| Reply::bytes("application/octet-stream", bytes.clone())),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = command(dir.path(), &server.url);
    cmd.env("ADAPT_TOKEN", "test-token")
        .args(["files", "put", ID, "-", "/app/a b?#"]);
    success(&with_stdin(cmd, &[0, 255, 128, b'\n', b'\r']));
    let out = run(
        dir.path(),
        &server.url,
        &["files", "get", ID, "/app/a b?#", "-"],
    );
    assert!(out.status.success());
    assert_eq!(out.stdout, [0, 255, 128, b'\n', b'\r']);
    server.finish();
}

#[test]
fn failed_download_does_not_replace_local_file() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("file.bin");
    std::fs::write(&dest, b"original").unwrap();
    let server = Server::start(vec![Box::new(|_| {
        Reply::json(
            404,
            json!({"error":{"code":"NOT_FOUND","message":"Missing file"}}),
        )
    })]);
    let output = run(
        dir.path(),
        &server.url,
        &[
            "files",
            "get",
            ID,
            "/missing",
            dest.to_str().unwrap(),
            "--force",
        ],
    );
    assert!(!output.status.success());
    assert_eq!(std::fs::read(dest).unwrap(), b"original");
    server.finish();
}

fn device_response() -> Reply {
    Reply::json(
        200,
        json!({"device_code":"private-device-secret","user_code":"ABCD-EFGH","verification_uri":"https://platform.example/device","verification_uri_complete":"https://platform.example/device?user_code=ABCD-EFGH","expires_in":30,"interval":1}),
    )
}

#[test]
fn browser_login_obeys_pending_and_slow_down_and_saves_private_profile() {
    let server = Server::start(vec![
        Box::new(|r| {
            assert_eq!(r.target, "/v1/auth/device/code");
            assert_eq!(r.json(), json!({"client_id":"adapt-cli"}));
            assert!(!r.headers.contains_key("authorization"));
            device_response()
        }),
        Box::new(|r| {
            assert_eq!(
                r.json(),
                json!({"client_id":"adapt-cli","device_code":"private-device-secret","grant_type":"urn:ietf:params:oauth:grant-type:device_code"})
            );
            Reply::json(400, json!({"error":"authorization_pending"}))
        }),
        Box::new(|_| Reply::json(400, json!({"error":"slow_down"}))),
        Box::new(|_| {
            Reply::json(
                200,
                json!({"access_token":"new-session-secret","token_type":"Bearer","expires_in":3600}),
            )
        }),
        Box::new(|r| {
            assert_eq!(r.target, "/v1/auth/get-session");
            assert_eq!(r.headers["authorization"], "Bearer new-session-secret");
            Reply::json(
                200,
                json!({"user":{"email":"alice@example.com"},"session":{"id":ID,"token":"must-not-print","expiresAt":"2030-01-01T00:00:00Z"}}),
            )
        }),
        Box::new(|r| {
            assert_eq!(r.target, "/v1/auth/organization/list");
            Reply::json(200, json!([{"id":ORG,"name":"Org","slug":"org"}]))
        }),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let output = command(dir.path(), &server.url)
        .env("ADAPT_TOKEN", "unrelated-env-token")
        .args(["auth", "login", "--no-browser"])
        .output()
        .unwrap();
    let identity = success(&output);
    assert_eq!(identity["organizationId"], ORG);
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    for secret in [
        "private-device-secret",
        "new-session-secret",
        "must-not-print",
        "unrelated-env-token",
    ] {
        assert!(!all.contains(secret));
    }
    assert!(all.contains("ABCD-EFGH"));
    let saved: Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("config.json")).unwrap()).unwrap();
    assert_eq!(
        saved["profiles"]["default"]["credential"]["token"],
        "new-session-secret"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(dir.path().join("config.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    let requests = server.finish();
    assert!(requests[2].at.duration_since(requests[1].at) >= Duration::from_millis(950));
    assert!(requests[3].at.duration_since(requests[2].at) >= Duration::from_millis(5900));
}

#[test]
fn denied_login_leaves_existing_profile_untouched() {
    let server = Server::start(vec![
        Box::new(|_| device_response()),
        Box::new(|_| Reply::json(400, json!({"error":"access_denied"}))),
    ]);
    let dir = tempfile::tempdir().unwrap();
    save_profile(dir.path(), &server.url);
    let before = std::fs::read(dir.path().join("config.json")).unwrap();
    let output = command(dir.path(), &server.url)
        .args(["auth", "login", "--no-browser"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("denied"));
    assert_eq!(
        std::fs::read(dir.path().join("config.json")).unwrap(),
        before
    );
    server.finish();
}

#[test]
fn login_expiry_stops_polling() {
    let server = Server::start(vec![Box::new(|_| {
        Reply::json(
            200,
            json!({"device_code":"private","user_code":"CODE","verification_uri":"https://platform.example/device","expires_in":1,"interval":2}),
        )
    })]);
    let dir = tempfile::tempdir().unwrap();
    let output = command(dir.path(), &server.url)
        .args(["auth", "login", "--no-browser"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("expired"));
    assert!(!dir.path().join("config.json").exists());
    server.finish();
}

#[test]
fn logout_revokes_saved_session_not_env_override() {
    let server = Server::start(vec![Box::new(|r| {
        assert_eq!(r.target, "/v1/auth/sign-out");
        assert_eq!(r.headers["authorization"], "Bearer saved-secret");
        Reply::json(200, json!({"success":true}))
    })]);
    let dir = tempfile::tempdir().unwrap();
    save_profile(dir.path(), &server.url);
    success(&run(dir.path(), &server.url, &["auth", "logout"]));
    let saved: Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("config.json")).unwrap()).unwrap();
    assert!(saved["profiles"]["default"].get("credential").is_none());
    server.finish();
}

#[test]
fn failed_logout_keeps_credential_for_retry() {
    let server = Server::start(vec![Box::new(|_| {
        Reply::json(503, json!({"message":"Unavailable"}))
    })]);
    let dir = tempfile::tempdir().unwrap();
    save_profile(dir.path(), &server.url);
    let output = command(dir.path(), &server.url)
        .args(["auth", "logout"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        std::fs::read_to_string(dir.path().join("config.json"))
            .unwrap()
            .contains("saved-secret")
    );
    server.finish();
}

#[test]
fn credentials_never_follow_origin_overrides_or_redirects() {
    let dir = tempfile::tempdir().unwrap();
    save_profile(dir.path(), "https://original.example");
    let out = command(dir.path(), "https://other.example")
        .args(["whoami"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Not signed in"));
    for path in [
        "https://other.example/v1/whoami",
        "//other.example/v1/whoami",
        "/\\other.example/v1/whoami",
    ] {
        let out = run(dir.path(), "http://localhost:3000", &["api", "GET", path]);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("absolute API path"));
    }
    let server = Server::start(vec![Box::new(|_| Reply {
        status: 302,
        content_type: "text/plain",
        body: vec![],
        headers: vec![("Location".into(), "https://other.example".into())],
    })]);
    let out = run(dir.path(), &server.url, &["whoami"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("302"));
    server.finish();
}

#[test]
fn api_key_stdin_validates_and_uses_key_organization() {
    let server = Server::start(vec![Box::new(|r| {
        assert_eq!(r.target, "/v1/whoami");
        assert_eq!(r.headers["authorization"], "Bearer imported-key");
        Reply::json(200, json!({"type":"apiKey","organizationId":ORG}))
    })]);
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = command(dir.path(), &server.url);
    cmd.args(["auth", "login", "--token-stdin"]);
    let output = with_stdin(cmd, b"imported-key\n");
    assert_eq!(success(&output)["organizationId"], ORG);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("imported-key"));
    server.finish();
}

#[test]
fn exec_forwards_only_remote_output_and_exit_code() {
    let server = Server::start(vec![
        step(
            "POST",
            format!("/v1/sandboxes/{ID}/exec"),
            None,
            json!({"id":KEY}),
        ),
        Box::new(|r| {
            assert_eq!(r.target, format!("/v1/execs/{KEY}/events?cursor=0"));
            let events = concat!(
                "event: stdout\ndata: {\"sequence\":1,\"data\":\"hello\"}\n\n",
                "event: stderr\ndata: {\"sequence\":2,\"data\":\"remote error\"}\n\n",
                "event: exit\ndata: {\"status\":\"exited\",\"exitCode\":7}\n\n",
            );
            Reply::bytes("text/event-stream", events.as_bytes().to_vec())
        }),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let out = run(dir.path(), &server.url, &["exec", ID, "--", "test-command"]);
    let requests = server.finish();
    uuid::Uuid::parse_str(&requests[0].headers["idempotency-key"]).unwrap();
    assert_eq!(out.status.code(), Some(7));
    assert_eq!(out.stdout, b"hello");
    assert_eq!(out.stderr, b"remote error");
}

#[test]
fn exec_recovered_attachment_stays_quiet() {
    let server = Server::start(vec![
        step(
            "POST",
            format!("/v1/sandboxes/{ID}/exec"),
            None,
            json!({"id":KEY}),
        ),
        Box::new(|_| Reply::json(502, json!({"message":"Not ready"}))),
        step(
            "GET",
            format!("/v1/execs/{KEY}"),
            None,
            json!({"id":KEY,"status":"exited"}),
        ),
        Box::new(|r| {
            assert_eq!(r.target, format!("/v1/execs/{KEY}/events?cursor=0"));
            Reply::bytes(
                "text/event-stream",
                b"event: exit\ndata: {\"status\":\"exited\",\"exitCode\":0}\n\n".to_vec(),
            )
        }),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let out = run(dir.path(), &server.url, &["exec", ID, "-i", "--", "true"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty());
    assert!(out.stderr.is_empty());
    server.finish();
}

#[test]
fn exec_attachment_failure_reports_the_execution_to_resume() {
    let server = Server::start(vec![
        step(
            "POST",
            format!("/v1/sandboxes/{ID}/exec"),
            None,
            json!({"id":KEY}),
        ),
        Box::new(|r| {
            assert!(r.target.starts_with(&format!("/v1/execs/{KEY}/stream?")));
            Reply::json(403, json!({"message":"Forbidden"}))
        }),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let out = run(dir.path(), &server.url, &["exec", ID, "-i", "--", "cat"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr.contains("403"), "{stderr}");
    assert!(
        stderr.contains(&format!("adapt execs attach {KEY}")),
        "{stderr}"
    );
    assert!(!stderr.contains("--idempotency-key"), "{stderr}");
    server.finish();
}

#[cfg(unix)]
#[test]
fn exec_ctrl_c_reports_the_pending_key_or_the_running_execution() {
    use std::{io::Read, process::Stdio, sync::mpsc};
    for started in [false, true] {
        let (pid_tx, pid_rx) = mpsc::channel::<u32>();
        let mut steps = vec![];
        if started {
            steps.push(http(step(
                "POST",
                format!("/v1/sandboxes/{ID}/exec"),
                None,
                json!({"id":KEY}),
            )));
        }
        steps.push(Box::new(move |mut socket| {
            let request = read_request(&mut socket);
            let pid = pid_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            // Signal only once the CLI is awaiting the POST or the log stream.
            assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGINT) }, 0);
            let _ = socket.read(&mut [0]);
            request
        }));
        let server = Server::script(steps);
        let dir = tempfile::tempdir().unwrap();
        let child = command(dir.path(), &server.url)
            .env("ADAPT_TOKEN", "test-token")
            .env("ADAPT_ORG_ID", ORG)
            .args(["exec", ID, "--", "sleep", "30"])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        pid_tx.send(child.id()).unwrap();
        let out = child.wait_with_output().unwrap();
        let requests = server.finish();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(130), "{stderr}");
        if started {
            assert!(
                stderr.contains(&format!("adapt execs cancel {KEY}")),
                "{stderr}"
            );
            assert!(!stderr.contains("--idempotency-key"), "{stderr}");
        } else {
            let key = &requests[0].headers["idempotency-key"];
            assert!(
                stderr.contains(&format!("--idempotency-key {key}")),
                "{stderr}"
            );
        }
    }
}

#[test]
fn exec_uses_argv_and_reconnects_logs_without_replaying_output() {
    let server = Server::start(vec![
        step(
            "POST",
            format!("/v1/sandboxes/{ID}/exec"),
            Some(json!({"argv":["/bin/sh","-lc","printf hi; exit 7"],"env":{},"stdin":false})),
            json!({"id":ID}),
        ),
        Box::new(|r| {
            assert_eq!(r.target, format!("/v1/execs/{ID}/events?cursor=0"));
            Reply::bytes("text/event-stream",b": heartbeat\r\n\r\nid: 1\r\nevent: stdout\r\ndata: {\"sequence\":1,\"stream\":\"stdout\",\"data\":\"hi\"}\r\n\r\n".to_vec())
        }),
        Box::new(|r| {
            assert_eq!(r.target, format!("/v1/execs/{ID}/events?cursor=1"));
            Reply::bytes("text/event-stream",b"event: stdout\ndata: {\"sequence\":1,\"data\":\"hi\"}\n\nevent: stderr\ndata: {\"sequence\":2,\"data\":\"remote error\"}\n\nevent: exit\ndata: {\"status\":\"exited\",\"exitCode\":7,\"sequence\":2}\n\n".to_vec())
        }),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let out = run(
        dir.path(),
        &server.url,
        &["exec", ID, "--", "/bin/sh", "-lc", "printf hi; exit 7"],
    );
    assert_eq!(out.status.code(), Some(7));
    assert_eq!(out.stdout, b"hi");
    assert!(String::from_utf8_lossy(&out.stderr).contains("remote error"));
    server.finish();
}

#[test]
fn login_keeps_redeemed_session_when_identity_discovery_fails() {
    let server = Server::start(vec![
        Box::new(|_| device_response()),
        Box::new(|_| {
            Reply::json(
                200,
                json!({"access_token":"redeemed-token","token_type":"Bearer","expires_in":3600}),
            )
        }),
        Box::new(|_| Reply::json(503, json!({"message":"Temporary outage"}))),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let out = command(dir.path(), &server.url)
        .args(["auth", "login", "--no-browser"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        std::fs::read_to_string(dir.path().join("config.json"))
            .unwrap()
            .contains("redeemed-token")
    );
    server.finish();
}

#[test]
fn auth_status_does_not_expose_session_tokens() {
    let server = Server::start(vec![Box::new(|_| {
        Reply::json(
            200,
            json!({"session":{"id":ID,"token":"hidden-token"},"user":{"email":"a@example.com"}}),
        )
    })]);
    let dir = tempfile::tempdir().unwrap();
    let out = run(dir.path(), &server.url, &["auth", "status"]);
    assert_eq!(success(&out)["user"]["email"], "a@example.com");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("hidden-token"));
    server.finish();
}

#[test]
fn browser_login_retries_transient_errors_but_stops_on_unknown_protocol_errors() {
    for protocol in [
        "unsupported_grant_type",
        "invalid_client",
        "invalid_grant",
        "expired_token",
    ] {
        let protocol = protocol.to_owned();
        let server = Server::start(vec![
            Box::new(|_| device_response()),
            Box::new(|_| Reply::json(503, json!({"message":"Temporary outage"}))),
            Box::new(move |_| Reply::json(400, json!({"error":protocol}))),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let out = command(dir.path(), &server.url)
            .args(["auth", "login", "--no-browser"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(!dir.path().join("config.json").exists());
        let requests = server.finish();
        assert!(requests[2].at.duration_since(requests[1].at) >= Duration::from_millis(1900));
    }
}

#[test]
#[allow(clippy::result_large_err)] // Tungstenite defines the handshake callback's error type.
fn websocket_streams_binary_stdin_and_separate_output_with_remote_exit_status() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let handle = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_hdr_async(
                socket,
                |request: &tokio_tungstenite::tungstenite::handshake::server::Request, response| {
                    assert_eq!(request.uri().path(), format!("/v1/execs/{ID}/stream"));
                    assert_eq!(request.uri().query(), Some("after=0&readOnly=false"));
                    assert_eq!(request.headers()["authorization"], "Bearer test-token");
                    assert_eq!(request.headers()["x-organization-id"], ORG);
                    Ok(response)
                },
            )
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({"kind":"attached","session":{"stdin_credit":32768}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            let mut input = Vec::new();
            loop {
                match ws.next().await.unwrap().unwrap() {
                    Message::Binary(data) => input.extend_from_slice(&data),
                    Message::Text(data) => {
                        assert_eq!(
                            serde_json::from_str::<Value>(&data).unwrap(),
                            json!({"kind":"stdin_eof"})
                        );
                        break;
                    }
                    other => panic!("Unexpected message: {other:?}"),
                }
            }
            assert_eq!(input, [0, 255, b'\n']);
            ws.send(Message::Ping(vec![1, 2].into())).await.unwrap();
            ws.send(Message::Text(
                json!({"kind":"stdout","sequence":1,"data_base64":"AP8K"})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({"kind":"stderr","sequence":2,"data_base64":"ZXJyb3IK"})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({"kind":"finished","exit":{"code":9,"signal":null,"timed_out":false}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            while let Some(Ok(message)) = ws.next().await {
                if matches!(message, Message::Close(_)) {
                    break;
                }
            }
        });
    });
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = command(dir.path(), &url);
    cmd.env("ADAPT_TOKEN", "test-token")
        .env("ADAPT_ORG_ID", ORG)
        .args(["execs", "attach", ID, "--stdin"]);
    let out = with_stdin(cmd, &[0, 255, b'\n']);
    assert_eq!(
        out.status.code(),
        Some(9),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, [0, 255, b'\n']);
    assert!(String::from_utf8_lossy(&out.stderr).contains("error\n"));
    handle.join().unwrap();
}

const STAGING_ORG: &str = "44444444-4444-4444-8444-444444444444";
const LOCAL_ORG: &str = "55555555-5555-4555-8555-555555555555";

/// `org current` makes no network request, so profile selection can be observed directly.
fn current(
    dir: &std::path::Path,
    env_profile: Option<&str>,
    flag_profile: Option<&str>,
) -> std::process::Output {
    let mut cmd = command(dir, "http://localhost:3000");
    if let Some(name) = env_profile {
        cmd.env("ADAPT_PROFILE", name);
    }
    if let Some(name) = flag_profile {
        cmd.args(["--profile", name]);
    }
    cmd.args(["org", "current"]).output().unwrap()
}

fn saved_profiles(dir: &std::path::Path) {
    save_profiles(
        dir,
        "http://localhost:3000",
        &[
            ("default", ORG),
            ("staging", STAGING_ORG),
            ("local", LOCAL_ORG),
        ],
    );
}

#[test]
fn adapt_profile_env_selects_the_saved_profile() {
    let dir = tempfile::tempdir().unwrap();
    saved_profiles(dir.path());
    let output = current(dir.path(), Some("staging"), None);
    let value = success(&output);
    assert_eq!(value["profile"], "staging");
    assert_eq!(value["organizationId"], STAGING_ORG);
    assert!(output.stderr.is_empty(), "{:?}", output.stderr);
}

#[test]
fn profile_flag_overrides_adapt_profile_env() {
    let dir = tempfile::tempdir().unwrap();
    saved_profiles(dir.path());
    let output = current(dir.path(), Some("staging"), Some("local"));
    let value = success(&output);
    assert_eq!(value["profile"], "local");
    assert_eq!(value["organizationId"], LOCAL_ORG);
    assert!(output.stderr.is_empty(), "{:?}", output.stderr);
}

#[test]
fn default_profile_is_used_without_flag_or_env() {
    let dir = tempfile::tempdir().unwrap();
    saved_profiles(dir.path());
    let output = current(dir.path(), None, None);
    let value = success(&output);
    assert_eq!(value["profile"], "default");
    assert_eq!(value["organizationId"], ORG);
    assert!(output.stderr.is_empty(), "{:?}", output.stderr);
}

#[test]
fn missing_profile_warns_whether_named_by_flag_or_env() {
    let dir = tempfile::tempdir().unwrap();
    saved_profiles(dir.path());
    for (env_profile, flag_profile) in [(Some("ghost"), None), (None, Some("ghost"))] {
        let output = current(dir.path(), env_profile, flag_profile);
        let value = success(&output);
        assert_eq!(value["profile"], "ghost");
        assert!(value["organizationId"].is_null());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("profile 'ghost' does not exist"),
            "{stderr}"
        );
        // The copyable hint must not embed the unquoted, user-controlled name.
        assert!(!stderr.contains("--profile ghost"), "{stderr}");
        assert!(stderr.contains("--profile <name> auth login"), "{stderr}");
    }
}

#[test]
fn flag_naming_a_saved_profile_silences_a_missing_env_profile() {
    let dir = tempfile::tempdir().unwrap();
    saved_profiles(dir.path());
    let output = current(dir.path(), Some("ghost"), Some("staging"));
    assert_eq!(success(&output)["profile"], "staging");
    assert!(output.stderr.is_empty(), "{:?}", output.stderr);
}

#[test]
fn missing_default_profile_and_profile_listing_do_not_warn() {
    let dir = tempfile::tempdir().unwrap();
    // A fresh install has no profiles at all.
    let output = current(dir.path(), None, None);
    assert_eq!(success(&output)["profile"], "default");
    assert!(output.stderr.is_empty(), "{:?}", output.stderr);
    let output = command(dir.path(), "http://localhost:3000")
        .args(["--profile", "ghost", "profiles"])
        .output()
        .unwrap();
    success(&output);
    assert!(output.stderr.is_empty(), "{:?}", output.stderr);
}
