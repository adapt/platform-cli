use crate::support::*;
use serde_json::json;

#[test]
fn local_sandbox_and_runtime_options_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    for args in [
        &["--local", "sandbox", "create"][..],
        &["sandbox", "sh", "--local", "--", "true"],
        &["sandbox", "list", "--local-state-dir", "."],
        &["--runtime-dir", ".", "sandbox", "list"],
        &["runtime", "install"],
        &["runtime", "status"],
    ] {
        let output = run(dir.path(), "invalid-cloud-origin", args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty());
    }
}

#[test]
fn explicit_cloud_target_uses_the_platform_api() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(vec![Box::new(|r| {
        assert_eq!(r.target, "/v1/sandboxes?limit=50");
        assert_eq!(r.headers["authorization"], "Bearer test-token");
        Reply::json(200, json!({"sandboxes":[],"nextCursor":null}))
    })]);
    let output = command(dir.path(), &server.url)
        .env("ADAPT_TOKEN", "test-token")
        .args(["sandbox", "list", "--cloud"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    server.finish();
}

#[test]
fn local_logout_still_removes_only_the_saved_credential() {
    let dir = tempfile::tempdir().unwrap();
    let config = json!({"profiles":{"default":{"api_url":"http://localhost:3000","organization_id":ORG,"credential":{"kind":"session","token":"saved-secret"}}}});
    let path = dir.path().join("config.json");
    std::fs::write(&path, config.to_string()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    for args in [
        ["--cloud", "auth", "logout", "--local"],
        ["auth", "logout", "--local", "--cloud"],
    ] {
        let output = run(dir.path(), "http://localhost:3000", &args);
        assert_eq!(output.status.code(), Some(2));
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("saved-secret")
        );
    }
    let output = run(
        dir.path(),
        "http://localhost:3000",
        &["auth", "logout", "--local"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !std::fs::read_to_string(path)
            .unwrap()
            .contains("saved-secret")
    );
}
