use std::collections::HashMap;

use cdr_remote_agent::config::{ConfigError, load_remote_mcp_config};

fn environment(url: &str) -> HashMap<String, String> {
    HashMap::from([
        ("CODEX_REMOTE_MCP_ENABLED".into(), "true".into()),
        ("CODEX_REMOTE_MCP_BRIDGE_URL".into(), url.into()),
        ("CODEX_REMOTE_MCP_DEVICE_ID".into(), "device-a".into()),
        (
            "CODEX_REMOTE_MCP_DEVICE_TOKEN".into(),
            "device-secret-never-print".into(),
        ),
    ])
}

#[test]
fn cfg1_disabled_is_none_and_secure_or_exact_loopback_urls_pass() {
    assert_eq!(
        load_remote_mcp_config(&HashMap::new()).expect("disabled"),
        None
    );
    for url in [
        "ws://localhost:8030/bridge",
        "ws://127.0.0.1:8030/bridge",
        "ws://[::1]:8030/bridge",
        "wss://simdorei.duckdns.org/bridge",
    ] {
        let config = load_remote_mcp_config(&environment(url))
            .expect("valid config")
            .expect("enabled");
        assert_eq!(config.bridge_url.as_str(), url);
        assert_eq!(config.binding_ttl_seconds, 1_800);
        assert!(!format!("{config:?}").contains("device-secret-never-print"));
    }
}

#[test]
fn cfg2_deceptive_plaintext_fragments_credentials_and_bad_ttl_fail_closed() {
    for url in [
        "ws://localhost@evil.example/bridge",
        "ws://localhost.evil.example/bridge",
        "ws://127.0.0.1.evil.example/bridge",
        "ws://[::1]@evil.example/bridge",
        "wss://example.test/bridge#ignored",
        "ws://localhost:8030/bridge#ignored",
    ] {
        assert!(matches!(
            load_remote_mcp_config(&environment(url)),
            Err(ConfigError::InvalidBridgeUrl)
        ));
    }
    let mut values = environment("wss://example.test/bridge");
    values.insert("CODEX_REMOTE_MCP_BINDING_TTL_SECONDS".into(), "59".into());
    assert!(matches!(
        load_remote_mcp_config(&values),
        Err(ConfigError::InvalidInteger { .. })
    ));
}

#[test]
fn cfg3_missing_required_values_never_leak_token_material() {
    let mut values = environment("wss://example.test/bridge");
    values.insert("CODEX_REMOTE_MCP_DEVICE_ID".into(), String::new());
    let error = load_remote_mcp_config(&values).expect_err("device id required");
    let text = error.to_string();
    assert!(text.contains("CODEX_REMOTE_MCP_DEVICE_ID"));
    assert!(!text.contains("device-secret-never-print"));
}

#[test]
fn persistent_project_requires_absolute_existing_workspace_and_defaults_empty_name() {
    let mut values = environment("wss://example.test/bridge");
    values.insert(
        "CODEX_REMOTE_MCP_PROJECT_SCOPE".into(),
        "valid-project-scope".into(),
    );
    values.insert("CODEX_REMOTE_MCP_WORKSPACE".into(), "relative".into());
    assert!(matches!(
        load_remote_mcp_config(&values),
        Err(ConfigError::InvalidProjectWorkspace)
    ));
    let directory = tempfile::tempdir().unwrap();
    values.insert(
        "CODEX_REMOTE_MCP_WORKSPACE".into(),
        directory.path().to_string_lossy().into_owned(),
    );
    values.insert("CODEX_REMOTE_MCP_PROJECT_NAME".into(), "  ".into());
    let project = load_remote_mcp_config(&values)
        .unwrap()
        .unwrap()
        .persistent_project
        .unwrap();
    assert_eq!(project.name, "valid-project-scope");
    assert_eq!(project.root, directory.path());
}

#[test]
fn cfg4_project_scope_length_and_reserved_identifier_are_validated() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().to_string_lossy().into_owned();
    for (scope, expected) in [
        ("a".repeat(11), Err(ConfigError::InvalidProjectScopeLength)),
        ("a".repeat(12), Ok(())),
        ("項".repeat(200), Ok(())),
        (
            "項".repeat(201),
            Err(ConfigError::InvalidProjectScopeLength),
        ),
        (
            " codex-device-control ".to_string(),
            Err(ConfigError::ReservedProjectScope),
        ),
    ] {
        let mut values = environment("wss://example.test/bridge");
        values.insert("CODEX_REMOTE_MCP_PROJECT_SCOPE".into(), scope);
        values.insert("CODEX_REMOTE_MCP_WORKSPACE".into(), workspace.clone());
        match load_remote_mcp_config(&values) {
            Ok(Some(config)) => {
                assert!(expected.is_ok(), "unexpected success: {config:?}");
                let project = config.persistent_project.expect("project");
                assert_eq!(project.name, project.scope);
                assert_eq!(project.root, directory.path());
            }
            Ok(None) => panic!("persistence unexpectedly disabled"),
            Err(error) => {
                let text = error.to_string();
                assert!(!text.contains("device-secret-never-print"));
                match expected {
                    Ok(()) => panic!("unexpected error: {text}"),
                    Err(ConfigError::InvalidProjectScopeLength) => {
                        assert!(matches!(error, ConfigError::InvalidProjectScopeLength));
                        assert!(text.contains("CODEX_REMOTE_MCP_PROJECT_SCOPE"));
                    }
                    Err(ConfigError::ReservedProjectScope) => {
                        assert!(matches!(error, ConfigError::ReservedProjectScope));
                        assert!(text.contains("reserved"));
                    }
                    Err(other) => panic!("unexpected variant: {other:?}"),
                }
            }
        }
    }
}

#[test]
fn cfg5_project_name_length_and_blank_name_fall_back_to_scope() {
    let directory = tempfile::tempdir().unwrap();
    let mut values = environment("wss://example.test/bridge");
    values.insert(
        "CODEX_REMOTE_MCP_PROJECT_SCOPE".into(),
        "fallback-project-scope".into(),
    );
    values.insert(
        "CODEX_REMOTE_MCP_WORKSPACE".into(),
        directory.path().to_string_lossy().into_owned(),
    );
    for (name, expected) in [
        ("n".to_string(), Ok("n".to_string())),
        ("項".repeat(200), Ok("項".repeat(200))),
        ("項".repeat(201), Err(ConfigError::InvalidProjectNameLength)),
        ("   ".to_string(), Ok("fallback-project-scope".to_string())),
    ] {
        values.insert("CODEX_REMOTE_MCP_PROJECT_NAME".into(), name);
        match load_remote_mcp_config(&values) {
            Ok(Some(config)) => {
                let project = config.persistent_project.expect("project");
                match expected {
                    Ok(expected_name) => assert_eq!(project.name, expected_name),
                    Err(other) => panic!("unexpected success: {other:?}"),
                }
            }
            Ok(None) => panic!("persistence unexpectedly disabled"),
            Err(error) => {
                let text = error.to_string();
                assert!(!text.contains("device-secret-never-print"));
                match expected {
                    Ok(expected_name) => panic!("unexpected error: {expected_name}"),
                    Err(ConfigError::InvalidProjectNameLength) => {
                        assert!(matches!(error, ConfigError::InvalidProjectNameLength));
                        assert!(text.contains("CODEX_REMOTE_MCP_PROJECT_NAME"));
                    }
                    Err(other) => panic!("unexpected variant: {other:?}"),
                }
            }
        }
    }
}

#[test]
fn cfg6_absent_or_blank_scope_disables_persistence_and_disabled_mcp_ignores_invalid_project() {
    let directory = tempfile::tempdir().unwrap();
    for scope in [None, Some(String::new()), Some("   ".to_string())] {
        let mut values = environment("wss://example.test/bridge");
        values.insert(
            "CODEX_REMOTE_MCP_WORKSPACE".into(),
            directory.path().to_string_lossy().into_owned(),
        );
        if let Some(scope) = scope {
            values.insert("CODEX_REMOTE_MCP_PROJECT_SCOPE".into(), scope);
        }
        let config = load_remote_mcp_config(&values)
            .expect("valid config")
            .expect("enabled");
        assert_eq!(config.persistent_project, None);
    }
    let mut disabled = environment("wss://example.test/bridge");
    disabled.insert("CODEX_REMOTE_MCP_ENABLED".into(), "false".into());
    disabled.insert("CODEX_REMOTE_MCP_PROJECT_SCOPE".into(), "x".into());
    disabled.insert("CODEX_REMOTE_MCP_PROJECT_NAME".into(), "項".repeat(201));
    disabled.remove("CODEX_REMOTE_MCP_WORKSPACE");
    assert_eq!(load_remote_mcp_config(&disabled).expect("disabled"), None);
}
