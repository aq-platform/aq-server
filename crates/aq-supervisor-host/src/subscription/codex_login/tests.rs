use super::*;
use crate::subscription::{Identity, copy_back, recover_login, redact_login, stage_login};
use serde_json::json;
use std::{fs, os::unix::fs::PermissionsExt};

fn legacy() -> Value {
    json!({
        "auth_mode": "chatgpt", "OPENAI_API_KEY": null,
        "tokens": {
            "id_token": "fake-id", "access_token": "fake-access",
            "refresh_token": "fake-refresh", "account_id": "fixture-account"
        },
        "last_refresh": "2026-11-12T00:00:00Z"
    })
}

fn modern() -> Value {
    let mut login = legacy();
    login["tokens"]["login_owner_id"] = json!(format!("{}_-9", "Ab".repeat(20)));
    login["tokens"]["oauth_provenance"] = json!({
        "issuer":"https://auth.openai.com", "client_id":"app_EMoamEEZ73f0CkXaXp7hrann"
    });
    login
}

fn document(value: &Value) -> Vec<u8> {
    format!("  {value:#}\n").into_bytes()
}

#[test]
fn only_complete_metadata_from_the_public_cli_is_accepted() {
    validate(&document(&legacy())).unwrap();
    assert!(validate(br#"{"auth_mode":"chatgpt","tokens":["id","acc","ref","user"]}"#).is_err());
    let login = modern();
    validate(&document(&login)).unwrap();
    let mut no_optionals = login.clone();
    no_optionals
        .as_object_mut()
        .unwrap()
        .remove("OPENAI_API_KEY");
    no_optionals.as_object_mut().unwrap().remove("last_refresh");
    validate(&document(&no_optionals)).unwrap();
    for (pointer, invalid) in [
        ("/auth_mode", json!("apikey")),
        ("/OPENAI_API_KEY", json!("fake-api-key")),
        ("/tokens/refresh_token", json!("bad token")),
        ("/tokens/access_token", json!("x".repeat(32769))),
        ("/tokens/id_token", json!(null)),
        ("/tokens/account_id", json!("")),
        ("/last_refresh", json!("bad time")),
        ("/tokens/login_owner_id", json!("x".repeat(42))),
        ("/tokens/login_owner_id", json!("x".repeat(44))),
        (
            "/tokens/login_owner_id",
            json!(format!("{}=", "x".repeat(42))),
        ),
        (
            "/tokens/login_owner_id",
            json!(format!("{}é", "x".repeat(41))),
        ),
        ("/tokens/login_owner_id", json!(null)),
        ("/tokens/oauth_provenance", json!([ISSUER, CLIENT_ID])),
        ("/tokens/oauth_provenance", json!(null)),
        (
            "/tokens/oauth_provenance/issuer",
            json!(format!("{ISSUER}/")),
        ),
        (
            "/tokens/oauth_provenance/issuer",
            json!("https://auth.openai.com.example"),
        ),
        ("/tokens/oauth_provenance/client_id", json!("other-client")),
    ] {
        let mut value = login.clone();
        *value.pointer_mut(pointer).unwrap() = invalid;
        assert!(validate(&document(&value)).is_err(), "{pointer}");
    }
    for field in ["login_owner_id", "oauth_provenance"] {
        let mut value = login.clone();
        value["tokens"].as_object_mut().unwrap().remove(field);
        assert!(validate(&document(&value)).is_err());
    }
    let mut oversized = document(&login);
    oversized.resize(65537, b' ');
    assert!(validate(&oversized).is_err());
}

#[test]
fn unknown_and_duplicate_keys_are_refused_without_echoing_private_material() {
    for field in [
        "auth_mode",
        "OPENAI_API_KEY",
        "access_token",
        "login_owner_id",
        "oauth_provenance",
        "issuer",
        "client_id",
    ] {
        let key = format!(r#""{field}":"#);
        for extra in [field, "unexpected-private-field"] {
            let inserted = format!(r#""{extra}":"never-print-this",{key}"#);
            let bad = modern().to_string().replacen(&key, &inserted, 1);
            let error = validate(bad.as_bytes()).unwrap_err();
            let detail = format!("{error:#}");
            assert!(!detail.contains("never-print-this"));
            assert!(!detail.contains("unexpected-private-field"));
            assert!(!detail.contains("fake-"));
        }
    }
}

#[test]
fn stage_refresh_and_recover_preserve_original_bytes_and_redact_both_logins() {
    let dir = tempfile::tempdir().unwrap();
    let secret = dir.path().join("fixture");
    let home = dir.path().join("home");
    fs::create_dir(&home).unwrap();
    let auth = home.join("auth.json");
    let identity = Identity::current();
    let original = document(&modern());
    fs::write(&secret, &original).unwrap();
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();
    let staged = stage_login(&secret, &home, identity).unwrap();
    assert_eq!(fs::read(&auth).unwrap(), original);
    assert_eq!(*staged, original);

    let mut login = modern();
    login["tokens"]["refresh_token"] = json!("rotated-fixture");
    login["last_refresh"] = json!("2026-11-13T00:00:00Z");
    let new = document(&login);
    fs::write(&auth, &new).unwrap();
    let copied = copy_back(&secret, &auth, &staged, identity)
        .unwrap()
        .unwrap();
    assert_eq!(*copied, new);
    assert_eq!(fs::read(&secret).unwrap(), new);
    let owner = login["tokens"]["login_owner_id"].as_str().unwrap();
    let text = format!("fake-id fake-access fake-refresh rotated-fixture {owner}");
    assert_eq!(
        redact_login(text, &[&staged, &copied]).unwrap(),
        ["[credential redacted]"; 5].join(" ")
    );

    // Another writer replaced the exact staged bytes. A late refresh loses.
    login["last_refresh"] = json!("2026-11-14T00:00:00Z");
    let latest = document(&login);
    fs::write(&auth, &latest).unwrap();
    copy_back(&secret, &auth, &staged, identity).unwrap();
    assert_eq!(fs::read(&secret).unwrap(), new);
    assert!(recover_login(&secret, &auth, identity));
    assert_eq!(fs::read(&secret).unwrap(), latest);
}

#[test]
fn another_login_or_an_invalid_refresh_cannot_replace_the_staged_owner() {
    let dir = tempfile::tempdir().unwrap();
    let secret = dir.path().join("fixture");
    let leftover = dir.path().join("leftover");
    let identity = Identity::current();
    let original = document(&modern());
    for path in [&secret, &leftover] {
        fs::write(path, &original).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let mut different_owner = modern();
    different_owner["tokens"]["login_owner_id"] = json!("x".repeat(43));
    let mut different_account = modern();
    different_account["tokens"]["account_id"] = json!("another-account");
    let mut invalid = modern();
    invalid["tokens"]["oauth_provenance"]["issuer"] = json!("https://example.invalid");
    for mut login in [different_owner, different_account, invalid, legacy()] {
        login["last_refresh"] = json!("2026-11-14T00:00:00Z");
        fs::write(&leftover, document(&login)).unwrap();
        copy_back(&secret, &leftover, &original, identity).unwrap();
        assert_eq!(fs::read(&secret).unwrap(), original);
        assert!(recover_login(&secret, &leftover, identity));
        assert_eq!(fs::read(&secret).unwrap(), original);
    }
}
