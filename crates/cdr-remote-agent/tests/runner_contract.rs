use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use cdr_remote_agent::config::load_remote_mcp_config;
use cdr_remote_agent::runner::{run_remote_agent, run_remote_agent_with_status};
use cdr_remote_agent::status::RemoteAgentStatus;
use cdr_remote_protocol::message::{GatewayInboundMessage, ProtocolV10, parse_bridge_message};
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;

#[tokio::test]
async fn configured_project_keeps_scope_and_binding_across_reconnects() {
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let expected_scope = "項".repeat(200);
    let expected_name = "名".repeat(200);
    let config = load_remote_mcp_config(&HashMap::from([
        ("CODEX_REMOTE_MCP_ENABLED".into(), "1".into()),
        (
            "CODEX_REMOTE_MCP_BRIDGE_URL".into(),
            format!("ws://{address}"),
        ),
        (
            "CODEX_REMOTE_MCP_DEVICE_ID".into(),
            "existing-device".into(),
        ),
        (
            "CODEX_REMOTE_MCP_DEVICE_TOKEN".into(),
            "existing-token".into(),
        ),
        (
            "CODEX_REMOTE_MCP_PROJECT_SCOPE".into(),
            expected_scope.clone(),
        ),
        (
            "CODEX_REMOTE_MCP_PROJECT_NAME".into(),
            expected_name.clone(),
        ),
        (
            "CODEX_REMOTE_MCP_WORKSPACE".into(),
            root.path().to_string_lossy().into_owned(),
        ),
        ("CODEX_REMOTE_MCP_RECONNECT_SECONDS".into(), "0".into()),
    ]))
    .unwrap()
    .unwrap();
    let binding = config
        .persistent_project
        .as_ref()
        .unwrap()
        .binding_id
        .clone();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let agent = tokio::spawn(run_remote_agent(config, shutdown_rx));
    tokio::time::timeout(Duration::from_secs(5), async {
        for _ in 0..2 {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            let _ = socket.next().await.unwrap().unwrap();
            socket
                .send(Message::Text(
                    serde_json::to_string(&GatewayInboundMessage::HelloAck {
                        protocol_version: ProtocolV10,
                    })
                    .unwrap()
                    .into(),
                ))
                .await
                .unwrap();
            let message = socket.next().await.unwrap().unwrap();
            let cdr_remote_protocol::message::BridgeInboundMessage::ProjectUpsert {
                project_scope,
                project_name,
                binding_id,
                thread_id,
                expires_at,
                ..
            } = parse_bridge_message(message.to_text().unwrap()).unwrap()
            else {
                panic!("project registration expected");
            };
            assert_eq!(project_scope, expected_scope);
            assert_eq!(project_name, expected_name);
            assert_eq!(thread_id, project_scope);
            assert_eq!(binding_id, binding);
            assert!(expires_at > chrono::Utc::now());
            socket.close(None).await.unwrap();
        }
    })
    .await
    .unwrap();
    shutdown_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(2), agent)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn handoff_keeps_configured_scope_in_configuration_and_restores_other_threads() {
    use cdr_remote_agent::config::PersistentProject;
    use cdr_remote_agent::dispatcher::LocalProjectDispatcher;
    use cdr_remote_agent::restart_handoff::RestartProject;

    let root = tempfile::tempdir().unwrap();
    let project = PersistentProject {
        scope: "configured".into(),
        name: "Fixture".into(),
        root: root.path().to_path_buf(),
        binding_id: "test-binding".into(),
        ttl_seconds: 60,
    };
    let dispatcher = LocalProjectDispatcher::new()
        .with_persistent_project(Some(project))
        .await
        .unwrap();
    let now = chrono::Utc::now();
    let expires_at = now + chrono::TimeDelta::minutes(5);
    let stale = RestartProject {
        thread_id: "configured".into(),
        root: root.path().join("old-removed-workspace"),
        expires_at,
    };
    let temporary = RestartProject {
        thread_id: "per-thread".into(),
        root: root.path().canonicalize().unwrap(),
        expires_at,
    };
    dispatcher
        .restore_restart_projects(&[stale, temporary.clone()])
        .await
        .unwrap();
    assert_eq!(dispatcher.restart_projects(now).await, vec![temporary]);
}

#[cfg(target_os = "macos")]
#[test]
fn macos_embedded_mcp_resolves_restart_state_from_home() {
    let root = tempfile::tempdir().unwrap();
    cdr_remote_agent::restart_handoff::RestartHandoffRuntime::system(root.path()).unwrap();
}

#[tokio::test]
async fn remote_agent_reconnects_and_stops_on_shutdown() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let server_count = Arc::clone(&accepted);
    let server = tokio::spawn(async move {
        while server_count.load(Ordering::SeqCst) < 2 {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            let hello = socket.next().await.unwrap().unwrap();
            parse_bridge_message(hello.to_text().unwrap()).unwrap();
            socket
                .send(Message::Text(
                    serde_json::to_string(&GatewayInboundMessage::HelloAck {
                        protocol_version: ProtocolV10,
                    })
                    .unwrap()
                    .into(),
                ))
                .await
                .unwrap();
            server_count.fetch_add(1, Ordering::SeqCst);
            socket.close(None).await.unwrap();
        }
    });
    let values = HashMap::from([
        ("CODEX_REMOTE_MCP_ENABLED".into(), "1".into()),
        (
            "CODEX_REMOTE_MCP_BRIDGE_URL".into(),
            format!("ws://{address}"),
        ),
        ("CODEX_REMOTE_MCP_DEVICE_ID".into(), "device-test".into()),
        (
            "CODEX_REMOTE_MCP_DEVICE_TOKEN".into(),
            "secret-test-token".into(),
        ),
    ]);
    let mut config = load_remote_mcp_config(&values).unwrap().unwrap();
    config.reconnect_delay_seconds = 0;
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let agent = tokio::spawn(run_remote_agent(config, shutdown_rx));

    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("agent reconnected")
        .unwrap();
    shutdown_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(2), agent)
        .await
        .expect("agent stopped")
        .unwrap();

    assert_eq!(accepted.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn remote_agent_status_is_connected_only_after_gateway_hello_ack() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        let _ = socket.next().await.unwrap().unwrap();
        socket
            .send(Message::Text(
                serde_json::to_string(&GatewayInboundMessage::HelloAck {
                    protocol_version: ProtocolV10,
                })
                .unwrap()
                .into(),
            ))
            .await
            .unwrap();
        ready_tx.send(()).unwrap();
        let _ = socket.next().await;
    });
    let values = HashMap::from([
        ("CODEX_REMOTE_MCP_ENABLED".into(), "1".into()),
        (
            "CODEX_REMOTE_MCP_BRIDGE_URL".into(),
            format!("ws://{address}"),
        ),
        ("CODEX_REMOTE_MCP_DEVICE_ID".into(), "device-test".into()),
        (
            "CODEX_REMOTE_MCP_DEVICE_TOKEN".into(),
            "secret-test-token".into(),
        ),
    ]);
    let config = load_remote_mcp_config(&values).unwrap().unwrap();
    let status = RemoteAgentStatus::default();
    let observed = status.clone();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let agent = tokio::spawn(run_remote_agent_with_status(config, shutdown_rx, status));

    ready_rx.await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while !observed.is_connected() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(observed.generation(), 1);
    shutdown_tx.send(true).unwrap();
    agent.await.unwrap();
    server.await.unwrap();
    assert!(!observed.is_connected());
}
