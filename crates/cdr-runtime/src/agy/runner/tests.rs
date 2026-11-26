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
mod persistent {
    use super::*;
    use crate::agy::processes::{ACP_KEY, Processes};
    use std::{
        path::PathBuf,
        sync::{Arc, Mutex},
        time::Duration,
    };

    /// Minimal ACP stdio stub: logs every received line; a prompt of `hang`
    /// answers only after `session/cancel`; `perm` asks permission mid-turn;
    /// `big` streams past the output limit; `__EXIT__` lets one variant exit
    /// after its first prompt.
    const STUB: &str = r#"
$log = Join-Path $PSScriptRoot 'acp.log'
function Log($text) {
  # Shared append so the test can read the log while the stub writes it.
  $f = [System.IO.File]::Open($log, 'Append', 'Write', 'ReadWrite')
  $b = [System.Text.Encoding]::UTF8.GetBytes($text + "`n")
  $f.Write($b, 0, $b.Length)
  $f.Close()
}
$u = '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"acp-conv-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"'
$hang = $null
while ($true) {
  $line = [Console]::In.ReadLine()
  if ($null -eq $line) { break }
  Log $line
  $m = $line | ConvertFrom-Json
  $head = '{"jsonrpc":"2.0","id":' + $m.id + ','
  switch ($m.method) {
    'initialize' { [Console]::Out.WriteLine($head + '"result":{"protocolVersion":1}}') }
    'session/new' { [Console]::Out.WriteLine($head + '"result":{"sessionId":"acp-conv-1"}}') }
    'session/resume' { [Console]::Out.WriteLine($head + '"result":{}}') }
    'session/cancel' {
      if ($null -ne $hang) {
        [Console]::Out.WriteLine($u + 'late"}}}}')
        [Console]::Out.WriteLine($hang + '"result":{"stopReason":"cancelled"}}')
        $hang = $null
      }
    }
    'session/prompt' {
      $text = $m.params.prompt[0].text
      if ($text -eq 'hang') { $hang = $head; break }
      if ($text -eq 'big') {
        $big = 'x' * 400000
        1..3 | ForEach-Object { [Console]::Out.WriteLine($u + $big + '"}}}}') }
        [Console]::Out.WriteLine($head + '"result":{"stopReason":"end_turn"}}')
        break
      }
      if ($text -eq 'perm') {
        [Console]::Out.WriteLine('{"jsonrpc":"2.0","id":900,"method":"session/request_permission","params":{"sessionId":"acp-conv-1","options":[{"optionId":"no","kind":"reject_once"},{"optionId":"yes","kind":"allow_once"}]}}')
        $reply = [Console]::In.ReadLine()
        Log $reply
        $verdict = if ($reply -match '"optionId":"yes"') { 'approved' } elseif ($reply -match '-32000') { 'denied' } else { 'unexpected' }
        [Console]::Out.WriteLine($u + $verdict + ' pid=' + $PID + '"}}}}')
        [Console]::Out.WriteLine($head + '"result":{"stopReason":"end_turn"}}')
        break
      }
      [Console]::Out.WriteLine($u + '\uccab "}}}}')
      [Console]::Out.WriteLine($u + '\ub2f5\ubcc0 pid=' + $PID + '"}}}}')
      [Console]::Out.WriteLine($head + '"result":{"stopReason":"end_turn"}}')
      __EXIT__
    }
  }
}
"#;

    fn stub(dir: &Path, exit_after_prompt: bool) -> PathBuf {
        let path = dir.join("fake-acp.ps1");
        let exit = if exit_after_prompt { "exit 0" } else { "" };
        std::fs::write(&path, STUB.replace("__EXIT__", exit)).unwrap();
        path
    }

    fn log(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("acp.log")).unwrap_or_default()
    }

    async fn wait_for_log(dir: &Path, needle: &str) {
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
    async fn per_job_stop_sends_session_cancel_without_killing_persistent_acp_server() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(stub(temp.path(), false), temp.path());
        let processes = Processes::default();
        let (stop_sender, stop) = watch::channel(false);
        let task = tokio::spawn({
            let (config, processes) = (config.clone(), processes.clone());
            let cwd = temp.path().to_path_buf();
            async move {
                execute(&config, "hang", None, &cwd, stop, &processes, |_| {
                    std::future::ready(Ok(()))
                })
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
    async fn mid_prompt_permission_requests_follow_auto_approve() {
        for (auto_approve, verdict) in [(true, "approved"), (false, "denied")] {
            let temp = tempfile::tempdir().unwrap();
            let mut config = config(stub(temp.path(), false), temp.path());
            config.auto_approve = auto_approve;
            let processes = Processes::default();
            let (_sender, stop) = watch::channel(false);
            let text = execute(&config, "perm", None, temp.path(), stop, &processes, |_| {
                std::future::ready(Ok(()))
            })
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
        let outcome = execute(&config, "big", None, temp.path(), stop, &processes, |_| {
            std::future::ready(Ok(()))
        })
        .await;
        assert!(
            matches!(&outcome, Err(AgyError::Protocol(m)) if m.contains("output limit")),
            "{outcome:?}"
        );
        wait_for_log(temp.path(), r#""method":"session/cancel""#).await;
        processes.cleanup_all().await.unwrap();
    }
}
