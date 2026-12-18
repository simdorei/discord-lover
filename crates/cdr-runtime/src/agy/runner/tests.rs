use super::*;

fn config(executable: std::path::PathBuf, cwd: &Path) -> AgyConfig {
    AgyConfig {
        executable,
        projects: vec![crate::agy::config::Project {
            name: "test".into(),
            cwd: cwd.into(),
            channel_id: None,
        }],
        category_id: None,
        model: None,
        thought_level: None,
        auto_approve: false,
    }
}

#[test]
fn acp_arguments_add_every_project_and_optional_permission_bypass() {
    let mut config = config("agy.exe".into(), Path::new("C:/workspace with spaces"));
    assert_eq!(
        acp_arguments(&config),
        ["acp", "--stdio", "--add-dir", "C:/workspace with spaces"]
    );
    config.auto_approve = true;
    assert_eq!(
        acp_arguments(&config).last().unwrap(),
        "--dangerously-skip-permissions"
    );
}

#[test]
fn permission_requests_are_approved_only_with_auto_approve() {
    let params = json!({"options":[
        {"optionId":"no","kind":"reject_once"},
        {"optionId":"yes","kind":"allow_once"}
    ]});
    let approved = permission_reply(true, &json!(7), &params);
    assert_eq!(approved["id"], 7);
    assert_eq!(approved["result"]["outcome"]["optionId"], "yes");
    let denied = permission_reply(false, &json!(7), &params);
    assert!(denied.get("error").is_some() && denied.get("result").is_none());
    assert_eq!(denied["error"]["code"], -32000);
}

#[cfg(windows)]
pub(in crate::agy) mod persistent {
    use super::*;
    use crate::agy::processes::{ACP_KEY, Processes};
    use std::{
        path::PathBuf,
        sync::{Arc, Mutex},
        time::Duration,
    };

    /// Minimal ACP stdio stub: logs every received line; `session/new` hands
    /// out `acp-conv-1`, `acp-conv-2`, ...; a prompt of `hang` answers only
    /// after `session/cancel`; `wedge` never answers; `hold` answers on the
    /// next `session/resume`; `perm` asks permission mid-turn; `big` streams
    /// past the output limit; `think` streams a thought and a tool call, waits
    /// 2.5s, completes the tool and answers `done` with usage; `__EXIT__` lets
    /// one variant exit after its first prompt.
    const STUB: &str = r#"
$log = Join-Path $PSScriptRoot 'acp.log'
function Log($text) {
  # Shared append so the test can read the log while the stub writes it.
  $f = [System.IO.File]::Open($log, 'Append', 'Write', 'ReadWrite')
  $b = [System.Text.Encoding]::UTF8.GetBytes($text + "`n")
  $f.Write($b, 0, $b.Length)
  $f.Close()
}
function Chunk($sid, $text) {
  [Console]::Out.WriteLine('{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"' + $sid + '","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"' + $text + '"}}}}')
}
function Update($sid, $body) {
  [Console]::Out.WriteLine('{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"' + $sid + '","update":' + $body + '}}')
}
$count = 0
$hang = $null
$hold = $null
while ($true) {
  $line = [Console]::In.ReadLine()
  if ($null -eq $line) { break }
  Log $line
  $m = $line | ConvertFrom-Json
  $head = '{"jsonrpc":"2.0","id":' + $m.id + ','
  $sid = $m.params.sessionId
  switch ($m.method) {
    'initialize' { [Console]::Out.WriteLine($head + '"result":{"protocolVersion":1}}') }
    'session/new' {
      $count++
      [Console]::Out.WriteLine($head + '"result":{"sessionId":"acp-conv-' + $count + '"}}')
    }
    'session/resume' {
      [Console]::Out.WriteLine($head + '"result":{}}')
      if ($null -ne $hold) {
        Chunk $hold[1] ('held pid=' + $PID)
        [Console]::Out.WriteLine($hold[0] + '"result":{"stopReason":"end_turn"}}')
        $hold = $null
      }
    }
    'session/cancel' {
      if ($null -ne $hang) {
        Chunk $sid 'late'
        [Console]::Out.WriteLine($hang + '"result":{"stopReason":"cancelled"}}')
        $hang = $null
      }
    }
    'session/set_model' { [Console]::Out.WriteLine($head + '"result":{}}') }
    'session/set_config_option' { [Console]::Out.WriteLine($head + '"result":{}}') }
    'session/prompt' {
      $text = $m.params.prompt[0].text
      if ($text -eq 'hang') { $hang = $head; break }
      if ($text -eq 'wedge') { break }
      if ($text -eq 'hold') { $hold = @($head, $sid); break }
      if ($text -eq 'think') {
        Update $sid '{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"checking the workspace"}}'
        Update $sid '{"sessionUpdate":"tool_call","toolCallId":"t1","name":"read_file","title":"README.md","status":"in_progress"}'
        Start-Sleep -Milliseconds 2500
        Update $sid '{"sessionUpdate":"tool_call_update","toolCallId":"t1","status":"completed"}'
        Chunk $sid 'done'
        [Console]::Out.WriteLine($head + '"result":{"stopReason":"end_turn","usage":{"thoughtTokens":42}}}')
        break
      }
      if ($text -eq 'stream') {
        Chunk $sid '\uc911\uac04 \ubcf4\uace0\uc785\ub2c8\ub2e4.'
        Update $sid '{"sessionUpdate":"tool_call","toolCallId":"t1","name":"run_command","title":"stage1","status":"in_progress"}'
        Start-Sleep -Milliseconds 2000
        Update $sid '{"sessionUpdate":"tool_call_update","toolCallId":"t1","status":"completed"}'
        Chunk $sid '\ucd5c\uc885 \uc644\ub8cc \ubcf4\uace0\uc785\ub2c8\ub2e4.'
        [Console]::Out.WriteLine($head + '"result":{"stopReason":"end_turn"}}')
        break
      }
      if ($text -eq 'big') {
        $big = 'x' * 400000
        1..3 | ForEach-Object { Chunk $sid $big }
        [Console]::Out.WriteLine($head + '"result":{"stopReason":"end_turn"}}')
        break
      }
      if ($text -eq 'perm') {
        [Console]::Out.WriteLine('{"jsonrpc":"2.0","id":900,"method":"session/request_permission","params":{"sessionId":"' + $sid + '","options":[{"optionId":"no","kind":"reject_once"},{"optionId":"yes","kind":"allow_once"}]}}')
        $reply = [Console]::In.ReadLine()
        Log $reply
        $verdict = if ($reply -match '"optionId":"yes"') { 'approved' } elseif ($reply -match '-32000') { 'denied' } else { 'unexpected' }
        Chunk $sid ($verdict + ' pid=' + $PID)
        [Console]::Out.WriteLine($head + '"result":{"stopReason":"end_turn"}}')
        break
      }
      Chunk $sid '\uccab '
      Chunk $sid ('\ub2f5\ubcc0 pid=' + $PID)
      [Console]::Out.WriteLine($head + '"result":{"stopReason":"end_turn"}}')
      __EXIT__
    }
  }
}
"#;

    pub(in crate::agy) fn stub(dir: &Path, exit_after_prompt: bool) -> PathBuf {
        let path = dir.join("fake-acp.ps1");
        let exit = if exit_after_prompt { "exit 0" } else { "" };
        std::fs::write(&path, STUB.replace("__EXIT__", exit)).unwrap();
        path
    }

    pub(in crate::agy) fn log(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("acp.log")).unwrap_or_default()
    }

    pub(in crate::agy) async fn wait_for_log(dir: &Path, needle: &str) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !log(dir).contains(needle) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("stub never received {needle}: {}", log(dir)));
    }

    fn recorder(
        saved: &Arc<Mutex<Vec<String>>>,
    ) -> impl FnMut(String) -> std::future::Ready<Result<()>> + Send + use<> {
        let saved = Arc::clone(saved);
        move |id| {
            saved.lock().unwrap().push(id);
            std::future::ready(Ok(()))
        }
    }

    fn pid(text: &str) -> u32 {
        text.rsplit('=').next().unwrap().parse().unwrap()
    }

    fn alive(pid: u32) -> bool {
        let output = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).contains(&format!(" {pid} "))
    }

    #[tokio::test]
    async fn persistent_acp_reuses_single_server_process_across_new_and_resumed_turns() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(stub(temp.path(), false), temp.path());
        let processes = Processes::default();
        let (_sender, stop) = watch::channel(false);
        let saved = Arc::new(Mutex::new(Vec::new()));
        let first = execute(
            &config,
            "hello",
            None,
            temp.path(),
            stop.clone(),
            &processes,
            recorder(&saved),
            |_| {},
        )
        .await
        .unwrap();
        assert!(first.starts_with("첫 답변 pid="), "{first}");
        assert_eq!(*saved.lock().unwrap(), ["acp-conv-1"]);
        // The worker's per-job cleanup must not touch the shared server.
        processes.cleanup("message:1").await.unwrap();
        let second = execute(
            &config,
            "again",
            Some("acp-conv-1"),
            temp.path(),
            stop,
            &processes,
            recorder(&saved),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(second, first, "both turns must be served by one server PID");
        assert_eq!(*saved.lock().unwrap(), ["acp-conv-1", "acp-conv-1"]);
        let log = log(temp.path());
        assert_eq!(log.matches(r#""method":"initialize""#).count(), 1, "{log}");
        assert!(!log.contains("session/resume"), "{log}");
        processes.cleanup_all().await.unwrap();
        assert!(!alive(pid(&first)));
    }

    #[tokio::test]
    async fn idle_server_relaunches_with_add_dir_for_a_newly_added_project() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = config(stub(temp.path(), false), temp.path());
        let processes = Processes::default();
        let (_sender, stop) = watch::channel(false);
        let ok = |_| std::future::ready(Ok(()));
        let first = execute(
            &config,
            "a",
            None,
            temp.path(),
            stop.clone(),
            &processes,
            ok,
            |_| {},
        )
        .await
        .unwrap();
        let added = temp.path().join("added");
        std::fs::create_dir(&added).unwrap();
        config.projects.push(crate::agy::config::Project {
            name: "added".into(),
            cwd: added.clone(),
            channel_id: None,
        });
        let second = execute(
            &config,
            "b",
            None,
            &added,
            stop.clone(),
            &processes,
            ok,
            |_| {},
        )
        .await
        .unwrap();
        assert_ne!(pid(&first), pid(&second), "idle server must relaunch");
        assert!(!alive(pid(&first)), "the replaced server is reaped");
        let third = execute(
            &config,
            "c",
            None,
            temp.path(),
            stop,
            &processes,
            ok,
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(
            pid(&third),
            pid(&second),
            "known workspaces reuse the server"
        );
        let log = log(temp.path());
        assert_eq!(log.matches(r#""method":"initialize""#).count(), 2, "{log}");
        processes.cleanup_all().await.unwrap();
    }

    #[tokio::test]
    async fn a_turn_still_opening_its_session_keeps_the_server_from_relaunching() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = config(stub(temp.path(), false), temp.path());
        let processes = Processes::default();
        let (_sender, mut stop) = watch::channel(false);
        // Connected but not yet registered in `sessions`: the old `idle()` race.
        let opening = connect(&config, temp.path(), &processes, &mut stop)
            .await
            .unwrap();
        assert_eq!(opening.active_turns.load(Ordering::Acquire), 1);
        let added = temp.path().join("added");
        std::fs::create_dir(&added).unwrap();
        config.projects.push(crate::agy::config::Project {
            name: "added".into(),
            cwd: added.clone(),
            channel_id: None,
        });
        let ok = |_| std::future::ready(Ok(()));
        let served = execute(
            &config,
            "b",
            None,
            &added,
            stop.clone(),
            &processes,
            ok,
            |_| {},
        )
        .await
        .unwrap();
        assert!(
            !opening.closed.load(Ordering::Acquire),
            "the opening turn's server must not be killed: {}",
            log(temp.path())
        );
        assert_eq!(opening.active_turns.load(Ordering::Acquire), 1);
        let text = log(temp.path());
        assert_eq!(
            text.matches(r#""method":"initialize""#).count(),
            1,
            "{text}"
        );
        drop(opening);
        let relaunched = execute(&config, "c", None, &added, stop, &processes, ok, |_| {})
            .await
            .unwrap();
        assert_ne!(
            pid(&served),
            pid(&relaunched),
            "once no turn holds it, the server relaunches with the new --add-dir"
        );
        processes.cleanup_all().await.unwrap();
    }

    #[tokio::test]
    async fn per_job_stop_sends_session_cancel_without_killing_persistent_acp_server() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(stub(temp.path(), false), temp.path());
        let processes = Processes::default();
        let (stop_sender, stop) = watch::channel(false);
        let task = tokio::spawn({
            let (config, processes) = (config.clone(), processes.clone());
            let cwd = temp.path().to_path_buf();
            async move {
                execute(
                    &config,
                    "hang",
                    None,
                    &cwd,
                    stop,
                    &processes,
                    |_| std::future::ready(Ok(())),
                    |_| {},
                )
                .await
            }
        });
        wait_for_log(temp.path(), "session/prompt").await;
        stop_sender.send(true).unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(outcome, Err(AgyError::Stopped)), "{outcome:?}");
        wait_for_log(
            temp.path(),
            r#""method":"session/cancel","params":{"sessionId":"acp-conv-1"}"#,
        )
        .await;
        let (_sender, stop) = watch::channel(false);
        let text = execute(
            &config,
            "again",
            Some("acp-conv-1"),
            temp.path(),
            stop,
            &processes,
            |_| std::future::ready(Ok(())),
            |_| {},
        )
        .await
        .unwrap();
        let log = log(temp.path());
        assert_eq!(log.matches(r#""method":"initialize""#).count(), 1, "{log}");
        assert!(!log.contains("session/resume"), "{log}");
        assert!(alive(pid(&text)));
        processes.cleanup_all().await.unwrap();
        assert_eq!(processes.count(), 0);
        assert!(!alive(pid(&text)), "cleanup_all must reap the server tree");
    }

    #[tokio::test]
    async fn persistent_acp_automatically_respawns_and_resumes_after_unexpected_server_exit() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(stub(temp.path(), true), temp.path());
        let processes = Processes::default();
        let (_sender, stop) = watch::channel(false);
        let first = execute(
            &config,
            "hello",
            None,
            temp.path(),
            stop.clone(),
            &processes,
            |_| std::future::ready(Ok(())),
            |_| {},
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !matches!(processes.try_wait(ACP_KEY), Ok(Some(_))) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        let second = execute(
            &config,
            "again",
            Some("acp-conv-1"),
            temp.path(),
            stop,
            &processes,
            |_| std::future::ready(Ok(())),
            |_| {},
        )
        .await
        .unwrap();
        assert_ne!(
            pid(&first),
            pid(&second),
            "a fresh server must serve turn 2"
        );
        let log = log(temp.path());
        assert_eq!(log.matches(r#""method":"initialize""#).count(), 2, "{log}");
        assert_eq!(
            log.matches(r#""method":"session/resume""#).count(),
            1,
            "{log}"
        );
        processes.cleanup_all().await.unwrap();
    }

    #[tokio::test]
    async fn wedged_cancel_isolates_sibling_session_and_retires_server_only_when_alone() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(stub(temp.path(), false), temp.path());
        let processes = Processes::default();
        let spawn = |prompt: &'static str,
                     conversation: Option<&'static str>,
                     stop: watch::Receiver<bool>| {
            let (config, processes) = (config.clone(), processes.clone());
            let cwd = temp.path().to_path_buf();
            tokio::spawn(async move {
                execute(
                    &config,
                    prompt,
                    conversation,
                    &cwd,
                    stop,
                    &processes,
                    |_| std::future::ready(Ok(())),
                    |_| {},
                )
                .await
            })
        };
        let (stop_first, stop) = watch::channel(false);
        let wedged = spawn("wedge", None, stop);
        wait_for_log(temp.path(), r#""text":"wedge""#).await;
        let (_keep, stop) = watch::channel(false);
        let held = spawn("hold", None, stop);
        wait_for_log(temp.path(), r#""text":"hold""#).await;
        // acp-conv-1 never answers its cancel; acp-conv-2 is still mid-turn.
        stop_first.send(true).unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(5), wedged)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(outcome, Err(AgyError::Stopped)), "{outcome:?}");
        // The cancelled session is forgotten, so this turn resumes it, which releases acp-conv-2.
        let (_sender, stop) = watch::channel(false);
        let resumed = execute(
            &config,
            "again",
            Some("acp-conv-1"),
            temp.path(),
            stop,
            &processes,
            |_| std::future::ready(Ok(())),
            |_| {},
        )
        .await
        .unwrap();
        let sibling = tokio::time::timeout(Duration::from_secs(5), held)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(sibling.starts_with("held pid="), "{sibling}");
        assert_eq!(
            pid(&sibling),
            pid(&resumed),
            "both sessions share one server"
        );
        let text = log(temp.path());
        assert_eq!(
            text.matches(r#""method":"initialize""#).count(),
            1,
            "{text}"
        );
        assert!(text.contains(r#""method":"session/resume""#), "{text}");
        let server = pid(&resumed);
        assert!(alive(server));
        // Alone, a wedged turn retires the server so the next turn starts clean.
        let (stop_alone, stop) = watch::channel(false);
        let alone = spawn("wedge", Some("acp-conv-1"), stop);
        tokio::time::timeout(Duration::from_secs(10), async {
            while log(temp.path()).matches(r#""text":"wedge""#).count() < 2 {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        stop_alone.send(true).unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(5), alone)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(outcome, Err(AgyError::Stopped)), "{outcome:?}");
        tokio::time::timeout(Duration::from_secs(5), async {
            while alive(server) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("a wedged server with no sibling turns must be killed");
        processes.cleanup_all().await.unwrap();
    }

    #[tokio::test]
    async fn mid_prompt_permission_requests_follow_auto_approve() {
        for (auto_approve, verdict) in [(true, "approved"), (false, "denied")] {
            let temp = tempfile::tempdir().unwrap();
            let mut config = config(stub(temp.path(), false), temp.path());
            config.auto_approve = auto_approve;
            let processes = Processes::default();
            let (_sender, stop) = watch::channel(false);
            let text = execute(
                &config,
                "perm",
                None,
                temp.path(),
                stop,
                &processes,
                |_| std::future::ready(Ok(())),
                |_| {},
            )
            .await
            .unwrap();
            assert!(
                text.starts_with(&format!("{verdict} pid=")),
                "{text}: {}",
                log(temp.path())
            );
            processes.cleanup_all().await.unwrap();
        }
    }

    #[tokio::test]
    async fn streamed_chunks_beyond_output_limit_fail_the_turn_and_cancel_it() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(stub(temp.path(), false), temp.path());
        let processes = Processes::default();
        let (_sender, stop) = watch::channel(false);
        let outcome = execute(
            &config,
            "big",
            None,
            temp.path(),
            stop,
            &processes,
            |_| std::future::ready(Ok(())),
            |_| {},
        )
        .await;
        assert!(
            matches!(&outcome, Err(AgyError::Protocol(m)) if m.contains("output limit")),
            "{outcome:?}"
        );
        wait_for_log(temp.path(), r#""method":"session/cancel""#).await;
        processes.cleanup_all().await.unwrap();
    }

    #[tokio::test]
    async fn progress_sees_thoughts_tool_calls_and_final_usage_of_the_turn() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(stub(temp.path(), false), temp.path());
        let processes = Processes::default();
        let (_sender, stop) = watch::channel(false);
        let mut seen = Vec::new();
        let text = execute(
            &config,
            "think",
            None,
            temp.path(),
            stop,
            &processes,
            |_| std::future::ready(Ok(())),
            |update: &Value| seen.push(update.clone()),
        )
        .await
        .unwrap();
        assert_eq!(text, "done");
        let kinds: Vec<_> = seen
            .iter()
            .map(|u| u["sessionUpdate"].as_str().unwrap())
            .collect();
        assert_eq!(
            kinds,
            [
                "agent_thought_chunk",
                "tool_call",
                "tool_call_update",
                "agent_message_chunk",
                "usage_update"
            ]
        );
        assert_eq!(seen[4]["usage"]["thoughtTokens"], 42);
        processes.cleanup_all().await.unwrap();
    }

    #[tokio::test]
    async fn model_and_thought_level_reach_an_already_loaded_session_once_per_change() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = config(stub(temp.path(), false), temp.path());
        config.model = Some("gemini-4-neon-high".into());
        let processes = Processes::default();
        let (_sender, stop) = watch::channel(false);
        for conversation in [None, Some("acp-conv-1")] {
            execute(
                &config,
                "hello",
                conversation,
                temp.path(),
                stop.clone(),
                &processes,
                |_| std::future::ready(Ok(())),
                |_| {},
            )
            .await
            .unwrap();
        }
        let text = log(temp.path());
        let set_model = r#""method":"session/set_model""#;
        assert_eq!(text.matches(set_model).count(), 1, "unchanged: {text}");
        assert!(text.contains(r#""modelId":"gemini-4-neon-high""#), "{text}");
        assert!(!text.contains("session/set_config_option"), "{text}");
        // `!model` / `!thinking` mid-thread: the loaded session gets both.
        config.model = Some("claude-opus-5-5-high".into());
        config.thought_level = Some("xhigh".into());
        execute(
            &config,
            "again",
            Some("acp-conv-1"),
            temp.path(),
            stop,
            &processes,
            |_| std::future::ready(Ok(())),
            |_| {},
        )
        .await
        .unwrap();
        let text = log(temp.path());
        assert_eq!(text.matches(set_model).count(), 2, "{text}");
        assert!(
            text.contains(r#""modelId":"claude-opus-5-5-high""#),
            "{text}"
        );
        assert!(text.contains(r#""configId":"thought_level""#), "{text}");
        assert!(text.contains(r#""value":"xhigh""#), "{text}");
        assert!(!text.contains("session/resume"), "{text}");
        let set_model_at = text.rfind(set_model).unwrap();
        assert!(
            set_model_at < text.rfind(r#""text":"again""#).unwrap(),
            "settings precede the prompt: {text}"
        );
        processes.cleanup_all().await.unwrap();
    }

    /// Mirrors live `agy acp`: `session/new` reports the CLI defaults
    /// (`gemini-4-neon-high` + `high`) and `session/resume` accepts any id.
    const TIERED_STUB: &str = r#"
$log = Join-Path $PSScriptRoot 'acp.log'
function Log($text) {
  $f = [System.IO.File]::Open($log, 'Append', 'Write', 'ReadWrite')
  $b = [System.Text.Encoding]::UTF8.GetBytes($text + "`n")
  $f.Write($b, 0, $b.Length)
  $f.Close()
}
while ($true) {
  $line = [Console]::In.ReadLine()
  if ($null -eq $line) { break }
  Log $line
  $m = $line | ConvertFrom-Json
  $head = '{"jsonrpc":"2.0","id":' + $m.id + ','
  $sid = $m.params.sessionId
  switch ($m.method) {
    'initialize' { [Console]::Out.WriteLine($head + '"result":{"protocolVersion":1}}') }
    'session/new' {
      [Console]::Out.WriteLine($head + '"result":{"sessionId":"tier-1","models":{"availableModels":[{"modelId":"gemini-4-neon-high"},{"modelId":"gemini-4-neon-xhigh"}],"currentModelId":"gemini-4-neon-high"},"configOptions":[{"id":"thought_level","currentValue":"high","options":[{"value":"low"},{"value":"high"},{"value":"xhigh"}]}]}}')
    }
    'session/resume' { [Console]::Out.WriteLine($head + '"result":{}}') }
    'session/set_model' { [Console]::Out.WriteLine($head + '"result":{}}') }
    'session/set_config_option' { [Console]::Out.WriteLine($head + '"result":{}}') }
    'session/prompt' {
      [Console]::Out.WriteLine('{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"' + $sid + '","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ok"}}}}')
      [Console]::Out.WriteLine($head + '"result":{"stopReason":"end_turn"}}')
    }
  }
}
"#;

    async fn run_tiered(
        config: &AgyConfig,
        conversation: Option<&str>,
        cwd: &Path,
        processes: &Processes,
    ) {
        let (_sender, stop) = watch::channel(false);
        let ok = |_| std::future::ready(Ok(()));
        execute(
            config,
            "turn",
            conversation,
            cwd,
            stop,
            processes,
            ok,
            |_| {},
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn resumed_tiered_model_without_effort_never_resets_thought_level() {
        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("tiered-acp.ps1");
        std::fs::write(&script, TIERED_STUB).unwrap();
        let mut config = config(script, temp.path());
        let processes = Processes::default();
        // Turn 1 learns the live CLI default effort (`high`) from `session/new`.
        run_tiered(&config, None, temp.path(), &processes).await;
        // Dec 14 regression: a resumed thread pinned to `-xhigh` without an explicit
        // effort was reset to the CLI default `high`, which downgrades it to `-high`.
        config.model = Some("gemini-4-neon-xhigh".into());
        run_tiered(&config, Some("old-conv"), temp.path(), &processes).await;
        let text = log(temp.path());
        assert!(text.contains(r#""method":"session/resume""#), "{text}");
        assert!(
            text.contains(r#""modelId":"gemini-4-neon-xhigh""#),
            "{text}"
        );
        assert!(!text.contains("session/set_config_option"), "{text}");
        processes.cleanup_all().await.unwrap();
    }

    #[tokio::test]
    async fn resetting_effort_on_a_tiered_model_restores_its_embedded_tier() {
        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("tiered-acp.ps1");
        std::fs::write(&script, TIERED_STUB).unwrap();
        let mut config = config(script, temp.path());
        config.model = Some("gemini-4-neon-xhigh".into());
        config.thought_level = Some("low".into());
        let processes = Processes::default();
        run_tiered(&config, None, temp.path(), &processes).await;
        config.thought_level = None;
        run_tiered(&config, Some("tier-1"), temp.path(), &processes).await;
        let text = log(temp.path());
        let levels: Vec<_> = text
            .lines()
            .filter(|line| line.contains("session/set_config_option"))
            .collect();
        assert_eq!(levels.len(), 2, "{text}");
        assert!(levels[0].contains(r#""value":"low""#), "{text}");
        assert!(
            levels[1].contains(r#""value":"xhigh""#),
            "the model's own tier, not the CLI default: {text}"
        );
        processes.cleanup_all().await.unwrap();
    }

    #[tokio::test]
    async fn acp_session_new_populates_catalog_and_resets_default_without_hardcoding() {
        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("dynamic-acp.ps1");
        std::fs::write(
            &script,
            r#"
$log = Join-Path $PSScriptRoot 'acp.log'
function Log($text) {
  $f = [System.IO.File]::Open($log, 'Append', 'Write', 'ReadWrite')
  $b = [System.Text.Encoding]::UTF8.GetBytes($text + "`n")
  $f.Write($b, 0, $b.Length)
  $f.Close()
}
while ($true) {
  $line = [Console]::In.ReadLine()
  if ($null -eq $line) { break }
  Log $line
  $m = $line | ConvertFrom-Json
  $head = '{"jsonrpc":"2.0","id":' + $m.id + ','
  $sid = $m.params.sessionId
  switch ($m.method) {
    'initialize' { [Console]::Out.WriteLine($head + '"result":{"protocolVersion":1}}') }
    'session/new' {
      [Console]::Out.WriteLine($head + '"result":{"sessionId":"dyn-1","models":{"availableModels":[{"modelId":"future-9-nova-high","name":"Future 9 Nova (High)"},{"modelId":"claude-opus-9-high","name":"Claude Opus 9 (High)"}],"currentModelId":"future-9-nova-high"},"configOptions":[{"id":"model","currentValue":"future-9-nova","options":[{"value":"future-9-nova","name":"Future 9 Nova"},{"value":"claude-opus-9","name":"Claude Opus 9"}]},{"id":"thought_level","currentValue":"medium","options":[{"value":"low","name":"Low"},{"value":"medium","name":"Medium"},{"value":"high","name":"High"},{"value":"xhigh","name":"Extra"}]}]}}')
    }
    'session/set_model' { [Console]::Out.WriteLine($head + '"result":{}}') }
    'session/set_config_option' { [Console]::Out.WriteLine($head + '"result":{}}') }
    'session/prompt' {
      [Console]::Out.WriteLine('{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"' + $sid + '","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ok"}}}}')
      [Console]::Out.WriteLine($head + '"result":{"stopReason":"end_turn"}}')
    }
  }
}
"#,
        )
        .unwrap();
        let mut config = config(script, temp.path());
        let processes = Processes::default();
        let catalog = ModelCatalog::new();
        let (_sender, stop) = watch::channel(false);

        // Turn 1: `session/new` dynamically populates catalog and default settings.
        execute_with_catalog(
            &config,
            "first",
            None,
            temp.path(),
            stop.clone(),
            &processes,
            Some(&catalog),
            |_| std::future::ready(Ok(())),
            |_| {},
        )
        .await
        .unwrap();
        let snap = catalog.snapshot();
        assert_eq!(snap.default_model.as_deref(), Some("future-9-nova-high"));
        assert_eq!(snap.default_thought_level.as_deref(), Some("medium"));
        assert!(snap.contains_model("claude-opus-9-high"));

        // Turn 2: switch to explicit model and effort.
        config.model = Some("claude-opus-9-high".into());
        config.thought_level = Some("xhigh".into());
        execute_with_catalog(
            &config,
            "second",
            Some("dyn-1"),
            temp.path(),
            stop.clone(),
            &processes,
            Some(&catalog),
            |_| std::future::ready(Ok(())),
            |_| {},
        )
        .await
        .unwrap();

        // Turn 3: reset to CLI default -> sends dynamically observed ACP defaults, not hardcoded IDs.
        config.model = None;
        config.thought_level = None;
        execute_with_catalog(
            &config,
            "third",
            Some("dyn-1"),
            temp.path(),
            stop,
            &processes,
            Some(&catalog),
            |_| std::future::ready(Ok(())),
            |_| {},
        )
        .await
        .unwrap();

        let text = log(temp.path());
        assert!(text.contains(r#""modelId":"future-9-nova-high""#), "{text}");
        assert!(text.contains(r#""value":"medium""#), "{text}");
        assert!(
            !text.contains("gemini-4-neon-high"),
            "no hardcoded fallback model must be sent: {text}"
        );
        processes.cleanup_all().await.unwrap();
    }

    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "multi-turn ACP fixture verifies default effort resolution and retry after transient RPC failure"
    )]
    async fn failed_or_unknown_default_reset_is_not_cached_as_applied() {
        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("reset-fail-acp.ps1");
        let mode_file = temp.path().join("effort_mode.txt");
        std::fs::write(&mode_file, "ok").unwrap();
        std::fs::write(
            &script,
            r#"
$log = Join-Path $PSScriptRoot 'acp.log'
$modePath = Join-Path $PSScriptRoot 'effort_mode.txt'
function Log($text) {
  $f = [System.IO.File]::Open($log, 'Append', 'Write', 'ReadWrite')
  $b = [System.Text.Encoding]::UTF8.GetBytes($text + "`n")
  $f.Write($b, 0, $b.Length)
  $f.Close()
}
if ($args.Count -ge 2 -and $args[0] -eq '-p' -and $args[1] -eq '/model') {
  [Console]::Out.WriteLine('{"status":"SUCCESS","command":{"name":"model","data":{"id":"future-9-nova-high","effort":"medium"}}}')
  exit 0
}
while ($true) {
  $line = [Console]::In.ReadLine()
  if ($null -eq $line) { break }
  Log $line
  $m = $line | ConvertFrom-Json
  $head = '{"jsonrpc":"2.0","id":' + $m.id + ','
  $sid = $m.params.sessionId
  switch ($m.method) {
    'initialize' { [Console]::Out.WriteLine($head + '"result":{"protocolVersion":1}}') }
    'session/new' {
      # Intentionally omit default thought_level so reset must resolve it via CLI.
      [Console]::Out.WriteLine($head + '"result":{"sessionId":"dyn-2","models":{"availableModels":[{"modelId":"future-9-nova-high","name":"Future 9 Nova"}],"currentModelId":"future-9-nova-high"}}}')
    }
    'session/set_model' { [Console]::Out.WriteLine($head + '"result":{}}') }
    'session/set_config_option' {
      $mode = (Get-Content $modePath -Raw).Trim()
      if ($mode -eq 'fail') {
        [Console]::Out.WriteLine($head + '"error":{"code":-32000,"message":"transient"}}')
      } else {
        [Console]::Out.WriteLine($head + '"result":{}}')
      }
    }
    'session/prompt' {
      [Console]::Out.WriteLine('{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"' + $sid + '","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ok"}}}}')
      [Console]::Out.WriteLine($head + '"result":{"stopReason":"end_turn"}}')
    }
  }
}
"#,
        )
        .unwrap();
        let mut config = config(script, temp.path());
        config.thought_level = Some("xhigh".into());
        let processes = Processes::default();
        let catalog = ModelCatalog::new();
        let (_sender, stop) = watch::channel(false);

        // Turn 1: apply xhigh successfully; default_model is known, default_thought_level is None.
        execute_with_catalog(
            &config,
            "first",
            None,
            temp.path(),
            stop.clone(),
            &processes,
            Some(&catalog),
            |_| std::future::ready(Ok(())),
            |_| {},
        )
        .await
        .unwrap();

        // Turn 2: reset thought_level to default while RPC fails -> must NOT cache None as applied.
        std::fs::write(&mode_file, "fail").unwrap();
        config.thought_level = None;
        execute_with_catalog(
            &config,
            "second",
            Some("dyn-2"),
            temp.path(),
            stop.clone(),
            &processes,
            Some(&catalog),
            |_| std::future::ready(Ok(())),
            |_| {},
        )
        .await
        .unwrap();

        // Turn 3: RPC recovers -> because Turn 2 failure was not cached, Turn 3 retries reset!
        std::fs::write(&mode_file, "ok").unwrap();
        execute_with_catalog(
            &config,
            "third",
            Some("dyn-2"),
            temp.path(),
            stop.clone(),
            &processes,
            Some(&catalog),
            |_| std::future::ready(Ok(())),
            |_| {},
        )
        .await
        .unwrap();

        let text = log(temp.path());
        assert_eq!(
            text.matches(r#""value":"medium""#).count(),
            2,
            "reset to CLI default effort must be attempted on Turn 2 and retried on Turn 3: {text}"
        );

        // M15: switch model while keeping explicit effort `xhigh` — if set_config_option
        // fails on the new model, it must NOT stay cached as applied and must retry next turn.
        config.model = Some("model-a".into());
        config.thought_level = Some("xhigh".into());
        std::fs::write(&mode_file, "ok").unwrap();
        execute_with_catalog(
            &config,
            "fourth",
            Some("dyn-2"),
            temp.path(),
            stop.clone(),
            &processes,
            Some(&catalog),
            |_| std::future::ready(Ok(())),
            |_| {},
        )
        .await
        .unwrap();
        config.model = Some("model-b".into());
        std::fs::write(&mode_file, "fail").unwrap();
        execute_with_catalog(
            &config,
            "fifth",
            Some("dyn-2"),
            temp.path(),
            stop.clone(),
            &processes,
            Some(&catalog),
            |_| std::future::ready(Ok(())),
            |_| {},
        )
        .await
        .unwrap();
        std::fs::write(&mode_file, "ok").unwrap();
        execute_with_catalog(
            &config,
            "sixth",
            Some("dyn-2"),
            temp.path(),
            stop,
            &processes,
            Some(&catalog),
            |_| std::future::ready(Ok(())),
            |_| {},
        )
        .await
        .unwrap();
        let text = log(temp.path());
        assert_eq!(
            text.matches(r#""value":"xhigh""#).count(),
            4,
            "Turn 1, Turn 4 (model-a), Turn 5 (model-b fail), and Turn 6 (model-b retry) must all send xhigh: {text}"
        );
        processes.cleanup_all().await.unwrap();
    }
}
