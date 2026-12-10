use super::*;
use serde_json::json;

fn request(id: i64, token: u128, thread: &str, turn: &str, method: &str) -> ServerRequest {
    ServerRequest {
        id: RequestId::Integer(id),
        occurrence: ServerRequestOccurrence::from_bytes(token.to_be_bytes()),
        method: method.into(),
        params: json!({"threadId": thread, "turnId": turn}),
    }
}

fn terminal(thread: &str, turn: &str, status: &str) -> Notification {
    Notification {
        method: "turn/completed".into(),
        params: json!({"threadId": thread, "turn": {"id": turn, "status": status}}),
    }
}

#[test]
fn terminal_expires_only_exact_turn_prompts_without_replying() {
    for status in ["completed", "interrupted", "failed"] {
        let mut state = RuntimeState::default();
        for (id, method) in [
            (1, "item/commandExecution/requestApproval"),
            (2, "item/tool/requestUserInput"),
            (3, "mcpServer/elicitation/request"),
        ] {
            let prompt = request(id, 1, "thread-a", "turn-a", method);
            state.record_server_request(prompt.clone()).unwrap();
            state.record_notification(terminal("thread-a", "turn-a", status));
            assert!(state.pending_server_requests(None).is_empty());
            assert!(!state.has_unsettled_server_requests());
            assert!(matches!(
                state.begin_server_response(&prompt.id, prompt.occurrence),
                Err(AppServerError::StaleServerRequest { .. })
            ));
        }
    }
}

#[test]
fn late_terminal_preserves_other_threads_new_turns_and_unknown_turns() {
    let mut state = RuntimeState::default();
    let method = "item/commandExecution/requestApproval";
    let old = request(1, 1, "thread-a", "old", method);
    state.record_server_request(old).unwrap();
    let mut unknown = request(4, 4, "thread-a", "old", method);
    unknown.params.as_object_mut().unwrap().remove("turnId");
    // An item/request id is not a turn identity.
    unknown.params["id"] = json!("old");
    let preserved = vec![
        request(2, 2, "thread-a", "new", method),
        request(3, 3, "thread-b", "old", method),
        unknown,
    ];
    for prompt in &preserved {
        state.record_server_request(prompt.clone()).unwrap();
    }
    state.record_notification(Notification {
        method: "turn/started".into(),
        params: json!({"threadId":"thread-a", "turn":{"id":"new"}}),
    });
    state.record_notification(terminal("thread-a", "old", "interrupted"));
    assert_eq!(state.pending_server_requests(None), preserved);
    assert_eq!(state.active_turn_id("thread-a").as_deref(), Some("new"));
    let reused = request(1, 5, "thread-a", "new", method);
    state.record_server_request(reused.clone()).unwrap();
    state.record_notification(terminal("thread-a", "old", "interrupted"));
    assert_eq!(state.latest_approval_request("thread-a"), Some(reused));
}

#[test]
fn missing_unknown_or_nonterminal_status_does_not_expire_prompts() {
    for status in [Value::Null, json!("inProgress"), json!("unknown")] {
        let mut state = RuntimeState::default();
        let prompt = request(1, 1, "thread-a", "turn-a", "item/tool/requestUserInput");
        state.record_server_request(prompt.clone()).unwrap();
        let mut event = terminal("thread-a", "turn-a", "interrupted");
        event.params["turn"]["status"] = status;
        state.record_notification(event);
        assert_eq!(state.pending_server_requests(None), vec![prompt]);
    }
}

#[test]
fn terminal_keeps_claimed_write_and_new_deferred_occurrence() {
    for indeterminate in [false, true] {
        let mut state = RuntimeState::default();
        let method = "item/commandExecution/requestApproval";
        let claimed = request(1, 1, "thread-a", "old", method);
        state.record_server_request(claimed.clone()).unwrap();
        state
            .begin_server_response(&claimed.id, claimed.occurrence)
            .unwrap();
        if indeterminate {
            state.mark_server_response_indeterminate(&claimed.id, claimed.occurrence);
        }
        let deferred = request(1, 2, "thread-a", "new", method);
        state.record_server_request(deferred.clone()).unwrap();
        state.record_notification(terminal("thread-a", "old", "interrupted"));
        assert_eq!(
            state.unsettled_server_requests(None),
            vec![claimed.clone(), deferred.clone()]
        );
        assert!(state.has_unsettled_server_requests());
        assert!(
            state
                .begin_server_response(&claimed.id, claimed.occurrence)
                .is_err()
        );
        assert_eq!(
            state
                .resolve_server_request(&claimed.id, claimed.occurrence)
                .unwrap(),
            Some(deferred.clone())
        );
        assert_eq!(state.pending_server_requests(None), vec![deferred]);
    }
}

#[test]
fn terminal_removes_old_deferred_prompt_before_write_completion_promotes_it() {
    let mut state = RuntimeState::default();
    let method = "item/commandExecution/requestApproval";
    let claimed = request(1, 1, "thread-a", "turn-a", method);
    state.record_server_request(claimed.clone()).unwrap();
    state
        .begin_server_response(&claimed.id, claimed.occurrence)
        .unwrap();
    let mut deferred = request(1, 2, "thread-a", "turn-a", method);
    deferred.params["command"] = json!("different");
    state.record_server_request(deferred).unwrap();
    state.record_notification(terminal("thread-a", "turn-a", "interrupted"));
    assert_eq!(state.unsettled_server_requests(None), vec![claimed.clone()]);
    assert_eq!(
        state
            .resolve_server_request(&claimed.id, claimed.occurrence)
            .unwrap(),
        None
    );
    assert!(state.pending_server_requests(None).is_empty());
    assert!(!state.has_unsettled_server_requests());
}
