use super::*;
use crate::mirror_transport::MirrorChannel;
use twilight_model::channel::ChannelType;
pub(in crate::agy) mod support;
use support::{fixture, message};

#[path = "tests/lifecycle_contract.rs"]
mod lifecycle_contract;
#[cfg(windows)]
#[path = "tests/live_turns.rs"]
mod live_turns;

#[test]
fn restart_retains_native_identity_and_never_reexecutes_uncertain_prompts() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("agy.sqlite");
    let store = Store::open(&path, 10).unwrap();
    store.create_session(100, "test", temp.path()).unwrap();
    assert!(store.claim("message:1", 100).unwrap());
    store.running("message:1", 100).unwrap();
    store.save_conversation(100, "native-conversation").unwrap();
    store.create_session(101, "test", temp.path()).unwrap();
    store.claim("message:2", 101).unwrap();
    store.running("message:2", 101).unwrap();
    drop(store);
    let reopened = Store::open(&path, 10).unwrap();
    assert_eq!(
        reopened
            .session(100)
            .unwrap()
            .unwrap()
            .conversation
            .as_deref(),
        Some("native-conversation")
    );
    assert!(!reopened.session(100).unwrap().unwrap().blocked);
    assert!(reopened.session(101).unwrap().unwrap().blocked);
    assert!(!reopened.claim("message:1", 100).unwrap());
    assert_eq!(reopened.last_result(100).unwrap().unwrap().0, "interrupted");
    assert!(Store::open(&path, 11).is_err());
}

#[test]
fn store_rejects_workspace_retargeting_identity_changes_and_corruption() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("agy.sqlite");
    let store = Store::open(&path, 10).unwrap();
    store.bind_project("test", temp.path()).unwrap();
    assert!(store.bind_project("test", Path::new("different")).is_err());
    store.create_session(100, "test", temp.path()).unwrap();
    store.save_conversation(100, "first").unwrap();
    assert!(store.save_conversation(100, "second").is_err());
    store
        .begin_container("category", None, "GuildCategory")
        .unwrap();
    assert_eq!(store.container("category").unwrap(), Some(None));
    assert!(
        store
            .begin_container("category", None, "GuildCategory")
            .is_err()
    );
    drop(store);
    let corrupt = temp.path().join("corrupt.sqlite");
    std::fs::write(&corrupt, b"corrupt database").unwrap();
    assert!(Store::open(&corrupt, 10).is_err());
}

#[test]
fn session_settings_migrate_legacy_rows_and_update_model_and_effort_together() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("agy.sqlite");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TABLE sessions (channel TEXT PRIMARY KEY, project TEXT NOT NULL, cwd TEXT NOT NULL, conversation TEXT, blocked INTEGER NOT NULL DEFAULT 0, model TEXT, archived INTEGER NOT NULL DEFAULT 0);
             INSERT INTO sessions(channel,project,cwd,model) VALUES('100','test','C:/w','gemini-4-neon-xhigh');",
        )
        .unwrap();
    let store = Store::open(&path, 10).unwrap();
    let legacy = store.session(100).unwrap().unwrap();
    assert_eq!(
        (legacy.model.as_deref(), legacy.thought_level),
        (Some("gemini-4-neon-xhigh"), None)
    );
    store
        .set_session_settings(100, Some("gemini-4-neon-high"), Some("high"))
        .unwrap();
    let listed = &store.sessions().unwrap()[0];
    assert_eq!(
        (listed.model.as_deref(), listed.thought_level.as_deref()),
        (Some("gemini-4-neon-high"), Some("high"))
    );
    store.set_session_settings(100, None, None).unwrap();
    let cleared = store.session(100).unwrap().unwrap();
    assert_eq!((cleared.model, cleared.thought_level), (None, None));
}

#[test]
fn disabled_configuration_has_no_cli_or_filesystem_dependency() {
    assert!(
        config::AgyConfig::from_environment(
            &std::collections::BTreeMap::new(),
            Path::new("missing")
        )
        .unwrap()
        .is_none()
    );
}

#[tokio::test]
async fn codex_traffic_keeps_the_fast_path_and_wrong_user_or_guild_cannot_submit() {
    let mut f = fixture().await;
    let reads = f.remote.reads.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        !f.service
            .handle_message(&message(1, 90, "codex prompt"), Some(50))
            .await
            .unwrap()
    );
    assert_eq!(
        f.remote.reads.load(std::sync::atomic::Ordering::SeqCst),
        reads,
        "known Codex rooms must not require Discord REST lookup"
    );
    let mut denied = message(2, f.thread, "not authorized");
    support::other_user(&mut denied);
    assert!(!f.service.handle_message(&denied, Some(50)).await.unwrap());
    let mut foreign = message(3, f.thread, "wrong guild");
    foreign.guild_id = Some(twilight_model::id::Id::new(2));
    assert!(!f.service.handle_message(&foreign, Some(50)).await.unwrap());
    assert!(f.receiver.try_recv().is_err());
    assert!(f.messages.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn agy_prompts_are_deduplicated_and_a_busy_conversation_is_steered_until_stop() {
    let mut f = fixture().await;
    let prompt = message(1, f.thread, "continue this conversation");
    assert!(f.service.handle_message(&prompt, Some(50)).await.unwrap());
    assert!(f.service.handle_message(&prompt, Some(50)).await.unwrap());
    let job = f.receiver.try_recv().unwrap();
    assert_eq!(job.room, Room::Session(f.thread));
    assert_eq!(
        f.service
            .store
            .session(f.thread)
            .await
            .unwrap()
            .unwrap()
            .conversation
            .as_deref(),
        Some("native-saved-id")
    );
    assert!(f.receiver.try_recv().is_err());
    assert!(!*job.stop.borrow());
    let steer = |f: &support::Fixture| f.service.active().unwrap()[&job.id].steer.clone();
    let second = message(2, f.thread, "second prompt");
    f.service.handle_message(&second, Some(50)).await.unwrap();
    assert!(
        *job.stop.borrow(),
        "a prompt to a busy conversation cancels the running turn"
    );
    assert_eq!(steer(&f).as_deref(), Some("second prompt"));
    assert_eq!(
        f.messages.0.lock().unwrap().last().unwrap(),
        &(f.thread, worker::STEERED.to_owned())
    );
    // A redelivered message is not applied twice; `!steer` adds to the pending steer.
    f.service.handle_message(&second, Some(50)).await.unwrap();
    f.service
        .handle_message(&message(3, f.thread, "!steer and then this"), Some(50))
        .await
        .unwrap();
    assert_eq!(steer(&f).as_deref(), Some("second prompt\n\nand then this"));
    assert!(
        f.receiver.try_recv().is_err(),
        "steering never queues a job"
    );
    f.service
        .handle_message(&message(4, f.thread, "!stop"), Some(50))
        .await
        .unwrap();
    assert!(*job.stop.borrow());
    assert_eq!(steer(&f), None, "!stop discards the pending steer");
    // A new conversation from a busy thread is still refused, not steered.
    f.service
        .handle_message(&message(5, f.thread, "!new elsewhere"), Some(50))
        .await
        .unwrap();
    assert!(f.receiver.try_recv().is_err());
    assert_eq!(steer(&f), None);
}

#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "one ordered scenario proves thread and global settings never leak into each other"
)]
async fn model_and_thinking_commands_scope_to_the_thread_or_the_global_default() {
    fn some(model: &str, level: &str) -> (Option<String>, Option<String>) {
        (Some(model.into()), Some(level.into()))
    }
    let f = fixture().await;
    let send = |id: u64, channel: u64, text: &'static str| {
        let service = Arc::clone(&f.service);
        async move {
            service
                .handle_message(&message(id, channel, text), Some(50))
                .await
                .unwrap();
        }
    };
    let reply = || f.messages.0.lock().unwrap().last().unwrap().1.clone();
    let global = || {
        let file = config::Settings::read(&f.temp.path().join("codex-agy.json"))
            .unwrap()
            .config;
        let live = f.service.config().unwrap();
        assert_eq!(
            (&live.model, &live.thought_level),
            (&file.model, &file.thought_level)
        );
        (file.model, file.thought_level)
    };
    let row = |channel: u64| {
        let service = Arc::clone(&f.service);
        async move {
            let session = service.store.session(channel).await.unwrap().unwrap();
            (session.model, session.thought_level)
        }
    };
    let thread_b = 201;
    f.service
        .store
        .create_session(thread_b, "test", f.temp.path())
        .await
        .unwrap();

    // Unseeded catalog with unavailable CLI lookup degrades gracefully without hardcoded lists.
    send(1, f.thread, "!model").await;
    let empty_view = reply();
    assert!(
        empty_view.contains("사용 가능한 모델 목록을 조회하지 못했습니다"),
        "{empty_view}"
    );
    f.service.models.seed(models::ModelSnapshot::parse_cli_tsv(
        "gemini-4-neon-xhigh\tGemini 4 Neon (XHigh)\n\
         gemini-4-neon-high\tGemini 4 Neon (High)\n\
         gemini-4-neon-low\tGemini 4 Neon (Low)\n\
         claude-opus-5-5-high\tClaude Opus 5.5 (High)\n\
         future-9-nova-medium\tFuture 9 Nova (Medium)\n",
    ));
    send(2, f.thread, "!model").await;
    let view = reply();
    for line in [
        "- 이 스레드: 전역 설정 사용",
        "- 전역 기본: AGY CLI 기본 · 추론 기본",
        "사용 가능한 모델 (동적 조회 · 5개):",
        "- gemini-4-neon-xhigh",
        "- claude-opus-5-5-high",
        "- future-9-nova-medium",
    ] {
        assert!(view.contains(line), "{line}: {view}");
    }

    // Thread A: only its own row changes, and the model tier becomes its effort.
    send(3, f.thread, "!model claude-opus-5-5-high").await;
    assert_eq!(
        reply(),
        "이 스레드의 AGY 모델을 claude-opus-5-5-high(으)로 변경했습니다 (전역 설정 유지). 다음 실행부터 적용됩니다."
    );
    assert_eq!(row(f.thread).await, some("claude-opus-5-5-high", "high"));
    assert_eq!(global(), (None, None));
    assert_eq!(row(thread_b).await, (None, None));

    // Project room: only the global default changes; Thread A keeps its override.
    send(4, f.project, "!model gemini-4-neon-high").await;
    assert_eq!(
        reply(),
        "전역 기본 AGY 모델을 gemini-4-neon-high(으)로 변경했습니다. 다음 실행부터 적용됩니다."
    );
    send(5, f.project, "!thinking xhigh").await;
    let set = reply();
    assert!(
        set.starts_with("전역 기본 AGY 추론 수준을 xhigh(으)로 변경했습니다."),
        "{set}"
    );
    assert_eq!(global(), some("gemini-4-neon-xhigh", "xhigh"));
    assert_eq!(row(f.thread).await, some("claude-opus-5-5-high", "high"));
    assert_eq!(row(thread_b).await, (None, None));

    // `!model default` in Thread A clears its override back to inheriting the global default.
    send(6, f.thread, "!model default").await;
    let set = reply();
    assert!(
        set.starts_with("이 스레드의 AGY 모델을 전역 설정(으)로 변경했습니다 (전역 설정 유지)."),
        "{set}"
    );
    assert_eq!(row(f.thread).await, (None, None));

    // Inheriting the global `-xhigh`, `!thinking high` retiers Thread A only.
    send(7, f.thread, "!thinking high").await;
    let set = reply();
    assert!(
        set.starts_with("이 스레드의 AGY 추론 수준을 high(으)로 변경했습니다 (전역 설정 유지).")
            && set.contains("적용 모델: gemini-4-neon-high"),
        "{set}"
    );
    assert_eq!(row(f.thread).await, some("gemini-4-neon-high", "high"));
    assert_eq!(global(), some("gemini-4-neon-xhigh", "xhigh"));
    assert_eq!(row(thread_b).await, (None, None));

    // A base family combines with this thread's effort (`high`), not the global `xhigh`.
    send(8, f.thread, "!model gemini-4-neon").await;
    assert_eq!(row(f.thread).await, some("gemini-4-neon-high", "high"));
    send(9, f.thread, "!thinking").await;
    let view = reply();
    assert!(
        view.starts_with("AGY 추론 수준")
            && view.contains("- 이 스레드: gemini-4-neon-high · 추론 high")
            && view.contains("- 전역 기본: gemini-4-neon-xhigh · 추론 xhigh"),
        "{view}"
    );
    send(10, f.thread, "!thought ultra").await;
    assert!(reply().starts_with("사용법: !thinking"));
    send(11, f.thread, "!model my-custom.model").await;
    assert!(reply().contains("⚠️ 조회된 모델 목록에 없는 ID입니다."));
    assert_eq!(row(f.thread).await, some("my-custom.model", "high"));
    send(12, f.thread, "!model gemini-4-neon xhigh").await;
    assert_eq!(
        reply(),
        "이 스레드의 AGY 모델을 gemini-4-neon-xhigh(으)로, 추론 수준을 xhigh(으)로 변경했습니다 (전역 설정 유지). 다음 실행부터 적용됩니다."
    );
    assert_eq!(row(f.thread).await, some("gemini-4-neon-xhigh", "xhigh"));
    send(13, f.thread, "!model default default").await;
    assert_eq!(row(f.thread).await, (None, None));
    assert_eq!(global(), some("gemini-4-neon-xhigh", "xhigh"));

    // L3: `max` is accepted, while an invalid config fails validation before
    // mutating in-memory state.
    send(14, f.project, "!thinking max").await;
    assert!(reply().starts_with("전역 기본 AGY 추론 수준을 max(으)로 변경했습니다."));
    assert_eq!(global().1.as_deref(), Some("max"));
    let invalid = f
        .service
        .update_config(|c| c.thought_level = Some("unsupported-tier".into()))
        .await;
    assert!(invalid.is_err(), "invalid thought_level must be rejected");
    assert_eq!(
        f.service.config().unwrap().thought_level.as_deref(),
        Some("max"),
        "failed validation must not mutate live in-memory config"
    );
    // Trust-boundary check: store rejects invalid session thought_level too, and
    // a legacy tiered thread (`model=Some(…-xhigh)`, `thought_level=None`) displays
    // its model-embedded tier rather than claiming global inheritance.
    assert!(
        f.service
            .store
            .set_session_settings(
                f.thread,
                Some("gemini-4-neon-xhigh".into()),
                Some("unsupported-tier".into()),
            )
            .await
            .is_err()
    );
    f.service
        .store
        .set_session_settings(f.thread, Some("gemini-4-neon-xhigh".into()), None)
        .await
        .unwrap();
    send(15, f.thread, "!thinking").await;
    let legacy_view = reply();
    assert!(
        legacy_view.contains("- 이 스레드: gemini-4-neon-xhigh · 추론 xhigh (모델 기본)"),
        "{legacy_view}"
    );
}

#[tokio::test]
async fn agy_list_runners_doctor_context_and_usage_commands_work_in_agy_rooms() {
    let f = fixture().await;
    for (id, cmd, prefix) in [
        (1, "!list", "AGY 대화 목록"),
        (2, "!runners", "AGY runners"),
        (3, "!doctor", "AGY doctor"),
        (4, "!context", "AGY context"),
        (5, "!usage 7", "AGY usage (7d local transcript)"),
        (6, "!archive", "AGY 대화를 보관(archive)"),
        (7, "!archived_list", "AGY 보관된 대화 목록"),
        (8, "!resume", "AGY 대화 보관을 해제"),
    ] {
        f.service
            .handle_message(&message(id, f.thread, cmd), Some(50))
            .await
            .unwrap();
        let last = f.messages.0.lock().unwrap().last().unwrap().1.clone();
        assert!(last.starts_with(prefix), "{cmd}: {last}");
    }
}

#[tokio::test]
async fn codex_commands_and_unregistered_old_agy_threads_never_start_a_cli() {
    let mut f = fixture().await;
    for (index, content) in [
        "!bridge_sync",
        "!settings --model gpt",
        "!use someone-elses-id",
    ]
    .iter()
    .enumerate()
    {
        assert!(
            f.service
                .handle_message(&message(10 + index as u64, f.thread, content), Some(50))
                .await
                .unwrap()
        );
    }
    let mut old = f.remote.channels.lock().unwrap()[&f.thread].clone();
    old.id = 201;
    f.remote.channels.lock().unwrap().insert(201, old);
    assert!(
        f.service
            .handle_message(&message(20, 201, "resume old AGY"), Some(50))
            .await
            .unwrap()
    );
    assert!(
        f.service.store.session(201).await.unwrap().is_none(),
        "unknown old native conversation must not be replaced"
    );
    assert!(f.receiver.try_recv().is_err());
}

#[tokio::test]
async fn new_in_a_thread_creates_an_independent_job_and_drain_waits_for_it() {
    let mut f = fixture().await;
    f.service
        .handle_message(&message(1, f.thread, "!new fresh task"), Some(50))
        .await
        .unwrap();
    let job = f.receiver.try_recv().unwrap();
    assert!(job.new);
    assert_eq!(job.prompt, "fresh task");
    let key =
        crate::restart_readiness::drain::DrainFenceKey::new("runtime", "12|34", "nonce").unwrap();
    f.service.admission.seal(&key).unwrap();
    assert!(!f.service.admission.is_drained_for(&key));
    f.service
        .handle_message(&message(2, f.project, "blocked during restart"), Some(50))
        .await
        .unwrap();
    assert!(f.receiver.try_recv().is_err());
    f.service
        .handle_message(&message(3, f.thread, "!stop"), Some(50))
        .await
        .unwrap();
    assert!(*job.stop.borrow());
    drop(job);
    assert!(f.service.admission.is_drained_for(&key));
}

#[tokio::test]
async fn overlapping_codex_ownership_and_uncertain_room_creation_are_rejected() {
    let f = fixture().await;
    cdr_store::mapping::upsert_project(
        &f.service.mirror_db,
        "C:/overlap",
        "overlap",
        i64::try_from(f.project).unwrap(),
        1.0,
        |a, b| a == b,
    )
    .unwrap();
    assert!(
        Rooms::prepare(
            &f.service.config().unwrap(),
            &f.service.store,
            &f.service.remote,
            1,
            &f.service.mirror_db,
            &f.service.ownership
        )
        .await
        .is_err()
    );
    let pending = Database::open(
        f.service.store.worker.clone(),
        f.temp.path().join("pending.sqlite"),
        1,
    )
    .await
    .unwrap();
    pending
        .begin_container("category", None, "GuildCategory")
        .await
        .unwrap();
    let before = f.remote.channels.lock().unwrap().len();
    assert!(
        Rooms::prepare(
            &f.service.config().unwrap(),
            &pending,
            &f.service.remote,
            1,
            &f.service.mirror_db,
            &f.service.ownership
        )
        .await
        .is_err()
    );
    assert_eq!(
        f.remote.channels.lock().unwrap().len(),
        before,
        "uncertain creation must not create duplicates"
    );
}

#[tokio::test]
async fn newly_created_thread_is_busy_before_its_first_prompt_can_race() {
    let mut f = fixture().await;
    f.service
        .handle_message(&message(1, f.project, "create a conversation"), Some(50))
        .await
        .unwrap();
    let job = f.receiver.try_recv().unwrap();
    let created = worker::create_thread(
        &f.service,
        &job,
        &f.service.config().unwrap().projects[0],
        f.project,
    )
    .await
    .unwrap();
    assert_eq!(f.service.active().unwrap()[&job.id].target, Some(created));
    assert_eq!(
        f.service.rooms.known(created).unwrap(),
        Some(Room::Session(created))
    );
    f.service
        .handle_message(&message(2, created, "another prompt"), Some(50))
        .await
        .unwrap();
    assert!(
        f.receiver.try_recv().is_err(),
        "a second native session must not race the first init event"
    );
    f.service
        .handle_message(&message(3, created, "!stop"), Some(50))
        .await
        .unwrap();
    assert!(*job.stop.borrow());
    assert!(f.service.store.session(created).await.unwrap().is_some());
    assert!(
        !cdr_store::mapping::is_mirrored_channel(
            &f.service.mirror_db,
            Some(i64::try_from(created).unwrap())
        )
        .unwrap()
    );
}

#[tokio::test]
async fn project_add_creates_folder_room_and_persists_then_serves_prompts() {
    let mut f = fixture().await;
    let folder = f.temp.path().join("new work").join("alpha");
    f.service
        .handle_message(
            &message(
                1,
                f.thread,
                &format!("!project add Alpha_Proj {}", folder.display()),
            ),
            Some(50),
        )
        .await
        .unwrap();
    let reply = f.messages.0.lock().unwrap().last().unwrap().1.clone();
    let id = f.service.rooms.project("alpha-proj").unwrap().unwrap();
    assert_eq!(
        reply,
        format!(
            "AGY 프로젝트 추가 완료: #agy-alpha-proj (<#{id}>)\n작업 폴더: {}",
            folder.display()
        )
    );
    assert!(folder.is_dir(), "missing project folder is created");
    let room = f.remote.channels.lock().unwrap()[&id].clone();
    assert_eq!(room.parent_id, Some(f.service.rooms.category));
    assert_eq!(room.kind, twilight_model::channel::ChannelType::GuildText);
    assert_eq!(room.name, "agy-alpha-proj");
    assert_eq!(
        room.topic.as_deref(),
        Some(format!("AGY CLI project: alpha-proj | cwd={}", folder.display()).as_str())
    );
    let live = f.service.config().unwrap();
    let added = live
        .projects
        .iter()
        .find(|p| p.name == "alpha-proj")
        .unwrap();
    assert_eq!(
        (added.cwd.as_path(), added.channel_id),
        (folder.as_path(), Some(id))
    );
    let saved = config::Settings::read(&f.temp.path().join("codex-agy.json")).unwrap();
    assert_eq!(saved.revision, 2);
    assert!(saved.enabled);
    assert_eq!(saved.config.projects.len(), 2);
    assert_eq!(saved.config.projects[1].channel_id, Some(id));
    assert_eq!(
        f.service.rooms.known(id).unwrap(),
        Some(Room::Project("alpha-proj".into()))
    );

    f.service
        .handle_message(&message(2, id, "first question"), Some(50))
        .await
        .unwrap();
    let job = f.receiver.try_recv().unwrap();
    assert_eq!(job.room, Room::Project("alpha-proj".into()));
    drop(job);

    f.service
        .handle_message(&message(3, f.project, "!project list"), Some(50))
        .await
        .unwrap();
    let list = f.messages.0.lock().unwrap().last().unwrap().1.clone();
    assert!(
        list.contains(&format!("- test · <#{}> · ", f.project)),
        "{list}"
    );
    assert!(
        list.contains(&format!("- alpha-proj · <#{id}> · {}", folder.display())),
        "{list}"
    );

    f.service
        .handle_message(&message(4, f.project, "!project add alpha-proj"), Some(50))
        .await
        .unwrap();
    let duplicate = f.messages.0.lock().unwrap().last().unwrap().1.clone();
    assert!(
        duplicate.starts_with("AGY 프로젝트 추가 실패"),
        "{duplicate}"
    );
    f.service
        .handle_message(
            &message(5, f.project, "!project add escape ../outside"),
            Some(50),
        )
        .await
        .unwrap();
    let unsafe_path = f.messages.0.lock().unwrap().last().unwrap().1.clone();
    assert!(
        unsafe_path.starts_with("AGY 프로젝트 추가 실패"),
        "{unsafe_path}"
    );
    assert!(f.service.rooms.project("escape").unwrap().is_none());
    assert_eq!(f.service.config().unwrap().projects.len(), 2);
}

#[tokio::test]
async fn manual_text_channel_under_agy_category_is_adopted_as_a_project() {
    let mut f = fixture().await;
    let category = f.service.rooms.category;
    let folder = f.temp.path().join("manual-dir");
    let manual = |id: u64, name: &str, kind, topic: Option<String>| MirrorChannel {
        id,
        guild_id: Some(1),
        parent_id: Some(category),
        kind,
        name: name.into(),
        topic,
        archived: false,
    };
    f.remote.channels.lock().unwrap().insert(
        300,
        manual(
            300,
            "agy-manual",
            ChannelType::GuildText,
            Some(format!(
                "AGY CLI project: manual | cwd={}",
                folder.display()
            )),
        ),
    );
    assert!(
        f.service
            .handle_message(&message(1, 300, "hello from a hand-made room"), Some(50))
            .await
            .unwrap()
    );
    let job = f.receiver.try_recv().unwrap();
    assert_eq!(job.room, Room::Project("manual".into()));
    assert_eq!(job.prompt, "hello from a hand-made room");
    drop(job);
    assert!(folder.is_dir(), "topic folder is created on adoption");
    assert_eq!(f.service.rooms.project("manual").unwrap(), Some(300));
    assert_eq!(
        f.service.rooms.known(300).unwrap(),
        Some(Room::Project("manual".into()))
    );
    let live = f.service.config().unwrap();
    let adopted = live.projects.iter().find(|p| p.name == "manual").unwrap();
    assert_eq!(
        (adopted.cwd.as_path(), adopted.channel_id),
        (folder.as_path(), Some(300))
    );
    assert_eq!(
        f.remote.creates.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "adoption reuses the hand-made room instead of creating another"
    );
    let saved = config::Settings::read(&f.temp.path().join("codex-agy.json")).unwrap();
    assert!(saved.config.projects.iter().any(|p| p.name == "manual"));

    // Voice/thread-like rooms under the category are never adopted.
    f.remote
        .channels
        .lock()
        .unwrap()
        .insert(301, manual(301, "voice", ChannelType::GuildVoice, None));
    f.service
        .handle_message(&message(2, 301, "not a project"), Some(50))
        .await
        .unwrap();
    assert!(f.receiver.try_recv().is_err());
    assert!(f.service.rooms.project("voice").unwrap().is_none());

    // A refused adoption replies in the room and never faults the runtime.
    let refused = [(302, "agy-escape", "cwd=../escape")]
        .into_iter()
        .chain(cfg!(windows).then_some((303, "agy-system", r"cwd=C:\Windows\agy")));
    for (index, (id, name, topic)) in refused.enumerate() {
        f.remote.channels.lock().unwrap().insert(
            id,
            manual(id, name, ChannelType::GuildText, Some(topic.into())),
        );
        let handled = f
            .service
            .handle_message(&message(3 + index as u64, id, "hi"), Some(50))
            .await;
        assert!(matches!(handled, Ok(true)), "{topic}: {handled:?}");
        let (channel, reply) = f.messages.0.lock().unwrap().last().unwrap().clone();
        assert_eq!(channel, id);
        assert!(reply.starts_with("AGY 프로젝트 연결 실패: "), "{reply}");
        assert!(f.service.rooms.known(id).unwrap().is_none());
        assert!(f.receiver.try_recv().is_err());
    }
    assert!(f.service.rooms.project("escape").unwrap().is_none());
    assert!(f.service.rooms.project("system").unwrap().is_none());
    assert!(!f.temp.path().join("escape").exists());
}

#[derive(Default)]
struct RecordedUpdates(Mutex<Vec<String>>);
impl transport::Interactions for RecordedUpdates {
    fn acknowledge<'a>(
        &'a self,
        _: &'a twilight_model::application::interaction::Interaction,
        _: &'a twilight_model::http::interaction::InteractionResponse,
    ) -> transport::SendFuture<'a> {
        Box::pin(async { Ok(()) })
    }
    fn update<'a>(
        &'a self,
        _: &'a twilight_model::application::interaction::Interaction,
        text: &'a str,
    ) -> transport::SendFuture<'a> {
        self.0.lock().unwrap().push(text.into());
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn refused_manual_adoption_answers_slash_commands_without_faulting() {
    let f = fixture().await;
    let category = f.service.rooms.category;
    // A bad name and an escaping topic path are both refusals, not faults.
    for (index, name) in ["일반", "agy-escape"].into_iter().enumerate() {
        let id = 310 + index as u64;
        f.remote.channels.lock().unwrap().insert(
            id,
            MirrorChannel {
                id,
                guild_id: Some(1),
                parent_id: Some(category),
                kind: ChannelType::GuildText,
                name: name.into(),
                topic: Some("cwd=../escape".into()),
                archived: false,
            },
        );
        let event: twilight_model::application::interaction::Interaction =
            serde_json::from_value(serde_json::json!({
                "id":(400 + index).to_string(),"application_id":"2","type":2,"token":"local-test","version":1,
                "authorizing_integration_owners":{},"entitlements":[],
                "channel_id":id.to_string(),"guild_id":"1",
                "user":{"id":"7","username":"tester","discriminator":"0001","avatar":null},
                "data":{"id":"5","name":"status","type":1,"options":[]}
            }))
            .unwrap();
        let updates = RecordedUpdates::default();
        f.service
            .complete_interaction(&event, ingress::Action::Status, &updates)
            .await
            .unwrap();
        let text = updates.0.lock().unwrap().pop().unwrap();
        assert!(
            text.starts_with("AGY 프로젝트 연결 실패: "),
            "{name}: {text}"
        );
        assert!(f.service.rooms.known(id).unwrap().is_none());
    }
    assert_eq!(f.service.config().unwrap().projects.len(), 1);
}

#[tokio::test]
async fn project_add_is_refused_once_admission_closes() {
    let f = fixture().await;
    let creates = f.remote.creates.load(std::sync::atomic::Ordering::SeqCst);
    f.service.close_admission().await;
    let folder = f.temp.path().join("late");
    let error = f
        .service
        .add_project("late", Some(&folder.to_string_lossy()), None)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, AgyError::Invalid(m) if m.contains("종료 중")),
        "{error}"
    );
    assert!(!folder.exists(), "no folder is made while draining");
    assert!(f.service.rooms.project("late").unwrap().is_none());
    assert_eq!(
        f.remote.creates.load(std::sync::atomic::Ordering::SeqCst),
        creates
    );
    assert_eq!(f.service.config().unwrap().projects.len(), 1);
}

#[tokio::test]
async fn project_cap_and_duplicates_are_refused_before_any_folder_or_room() {
    let f = fixture().await;
    let creates = f.remote.creates.load(std::sync::atomic::Ordering::SeqCst);
    {
        let mut live = f.service.config.write().unwrap();
        for index in 1..config::MAX_PROJECTS {
            live.projects.push(config::Project {
                name: format!("p{index}"),
                cwd: f.temp.path().into(),
                channel_id: None,
            });
        }
    }
    for (name, folder) in [("over", "over"), ("p1", "dup")] {
        let folder = f.temp.path().join(folder);
        let error = f
            .service
            .add_project(name, Some(&folder.to_string_lossy()), None)
            .await
            .unwrap_err();
        assert!(matches!(error, AgyError::Invalid(_)), "{error}");
        assert!(!folder.exists(), "{name}: refused before the folder");
    }
    assert!(f.service.rooms.project("over").unwrap().is_none());
    assert_eq!(
        f.remote.creates.load(std::sync::atomic::Ordering::SeqCst),
        creates
    );
}

#[tokio::test]
async fn projects_bound_in_sqlite_survive_a_failed_settings_save_on_restart() {
    let f = fixture().await;
    let kept = f.temp.path().join("kept");
    let gone = f.temp.path().join("gone");
    let (_, kept_id, _) = f
        .service
        .add_project("kept", Some(&kept.to_string_lossy()), None)
        .await
        .unwrap();
    f.service
        .add_project("gone", Some(&gone.to_string_lossy()), None)
        .await
        .unwrap();
    std::fs::remove_dir(&gone).unwrap();
    // Restart from the stale settings that never received either addition.
    let mut stale = f.service.config().unwrap();
    stale.projects.retain(|p| p.name == "test");
    let creates = f.remote.creates.load(std::sync::atomic::Ordering::SeqCst);
    let rooms = Rooms::prepare_cancellable(
        &mut stale,
        &f.service.store,
        &f.service.remote,
        1,
        &f.service.mirror_db,
        &f.service.ownership,
        &std::sync::atomic::AtomicBool::new(false),
    )
    .await
    .unwrap();
    assert_eq!(rooms.project("kept").unwrap(), Some(kept_id));
    assert_eq!(
        rooms.known(kept_id).unwrap(),
        Some(Room::Project("kept".into()))
    );
    let restored = stale.projects.iter().find(|p| p.name == "kept").unwrap();
    assert_eq!(
        (restored.cwd.as_path(), restored.channel_id),
        (kept.as_path(), Some(kept_id))
    );
    assert!(
        rooms.project("gone").unwrap().is_none()
            && !stale.projects.iter().any(|p| p.name == "gone"),
        "a bound project whose folder is gone stays retired"
    );
    assert_eq!(
        f.remote.creates.load(std::sync::atomic::Ordering::SeqCst),
        creates,
        "recovery reuses the saved room"
    );
}

fn strip_rust_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    let mut in_string = false;
    let mut block_depth: usize = 0;
    while i < bytes.len() {
        if block_depth > 0 {
            if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                block_depth += 1;
                i += 2;
            } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                block_depth -= 1;
                i += 2;
            } else {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            continue;
        }
        if in_string {
            let ch = src[i..].chars().next().unwrap();
            if ch == '\\' && i + 1 < bytes.len() {
                let next = src[i + 1..].chars().next().unwrap();
                out.push(ch);
                out.push(next);
                i += 1 + next.len_utf8();
                continue;
            }
            if ch == '"' {
                in_string = false;
            }
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            block_depth = 1;
            i += 2;
        } else if bytes[i] == b'\''
            && bytes.get(i + 1) == Some(&b'"')
            && bytes.get(i + 2) == Some(&b'\'')
        {
            out.push_str("'\"'");
            i += 3;
        } else if bytes[i] == b'\''
            && bytes.get(i + 1) == Some(&b'\\')
            && bytes.get(i + 2) == Some(&b'"')
            && bytes.get(i + 3) == Some(&b'\'')
        {
            out.push_str("'\\\"'");
            i += 4;
        } else {
            let ch = src[i..].chars().next().unwrap();
            if ch == '"' {
                in_string = true;
            }
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn prod_code_without_tests(path: &Path) -> String {
    let raw = std::fs::read_to_string(path).unwrap();
    let lines: Vec<&str> = raw.lines().collect();
    let mut cut = lines.len();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        let is_cfg_test = trimmed == "#[cfg(test)]"
            || (trimmed.starts_with("#[cfg(all(test") && trimmed.ends_with("))]"));
        if trimmed.starts_with("#[cfg(test)]") && trimmed.contains("mod ") {
            cut = idx;
            break;
        }
        if is_cfg_test
            && lines[idx + 1..]
                .iter()
                .map(|l| l.trim())
                .find(|l| !l.is_empty() && !l.starts_with("#[") && !l.starts_with("//"))
                .is_some_and(|next| {
                    next.starts_with("mod ") || (next.starts_with("pub") && next.contains(" mod "))
                })
        {
            cut = idx;
            break;
        }
    }
    strip_rust_comments(&lines[..cut].join("\n"))
}

fn contains_token_needle(code: &str, needle: &str) -> bool {
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let check_left = needle.as_bytes().first().is_some_and(|&b| is_ident(b));
    let check_right = needle.as_bytes().last().is_some_and(|&b| is_ident(b));
    let bytes = code.as_bytes();
    let mut start = 0;
    while let Some(rel) = code[start..].find(needle) {
        let pos = start + rel;
        let end = pos + needle.len();
        let left_ok = !check_left || pos == 0 || !is_ident(bytes[pos - 1]);
        let right_ok = !check_right || end == bytes.len() || !is_ident(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        start = pos + 1;
    }
    false
}

fn collect_prod_rs(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy();
        if path.is_dir() {
            if name != "tests" {
                collect_prod_rs(&path, out);
            }
        } else if path.extension().is_some_and(|ext| ext == "rs")
            && name != "tests.rs"
            && !name.ends_with("_tests.rs")
        {
            out.push(path);
        }
    }
}

const LAYERING_RULES: &[(&[&str], &[&str])] = &[
    // 1. No upward inversion into ingress from telemetry or worker.
    (
        &[
            "agy/telemetry.rs",
            "agy/worker.rs",
            "agy/worker/stream.rs",
            "agy/worker/card.rs",
        ],
        &["ingress"],
    ),
    // 2. No cycle back into runner from models, processes, or manager.
    (
        &[
            "agy/models.rs",
            "agy/models/snapshot.rs",
            "agy/models/cli.rs",
            "agy/processes.rs",
            "agy/manager.rs",
            "agy/manager/activation.rs",
            "agy/manager/startup.rs",
            "agy/manager/commands.rs",
            "agy/manager/advance.rs",
            "agy/manager/login.rs",
        ],
        &["runner"],
    ),
    // 3. Layer 0/1 purity: process, acp, ingress/parse, models/{snapshot,cli}.
    (
        &["agy/process.rs"],
        &[
            "super::",
            "crate::agy::config",
            "crate::agy::acp",
            "crate::agy::runner",
            "crate::agy::processes",
            "crate::agy::models",
            "crate::agy::store",
            "crate::agy::worker",
            "crate::agy::ingress",
            "crate::agy::manager",
        ],
    ),
    (
        &["agy/acp.rs"],
        &[
            "processes::",
            "models::",
            "runner::",
            "worker::",
            "ingress::",
            "manager::",
            "store::",
            "config::",
            "runner",
            "ingress",
        ],
    ),
    (
        &["agy/ingress/parse.rs"],
        &[
            "AgyRuntime",
            "store::",
            "telemetry::",
            "transport::",
            "progress::",
            "tokio::",
        ],
    ),
    (
        &["agy/models/snapshot.rs"],
        &["process::", "tokio::", "cli::"],
    ),
    (
        &["agy/models/cli.rs"],
        &["config::", "snapshot::", "ModelCatalog"],
    ),
];

#[test]
fn agy_layering_and_mirror_transport_boundaries_stay_acyclic() {
    assert!(contains_token_needle("use super::runner;", "runner"));
    assert!(contains_token_needle(
        "use super::{acp, ingress};",
        "ingress"
    ));
    assert!(!contains_token_needle("use subconfig::Foo;", "config::"));
    assert!(contains_token_needle(
        &strip_rust_comments(
            "let u = \"https://x\"; runner::go(); /* ingress */ let q = '\"'; // store::x"
        ),
        "runner"
    ));
    assert!(!contains_token_needle(
        &strip_rust_comments("let q = '\"'; /* /* nested runner */ */ // ingress"),
        "runner"
    ));

    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for (files, forbidden) in LAYERING_RULES {
        for rel in *files {
            let code = prod_code_without_tests(&src.join(rel));
            for needle in *forbidden {
                assert!(
                    !contains_token_needle(&code, needle),
                    "layering violation in {rel}: forbidden reference `{needle}`"
                );
            }
        }
    }
    // 4. Layer-0 leaf purity: mirror_transport never imports other crate modules (self-paths allowed).
    for rel in [
        "mirror_transport.rs",
        "mirror_transport/http.rs",
        "mirror_transport/http_cleanup.rs",
    ] {
        let code = prod_code_without_tests(&src.join(rel)).replace("crate::mirror_transport", "");
        assert!(
            !contains_token_needle(&code, "crate::"),
            "layering violation in {rel}: mirror_transport must not depend on other crate modules"
        );
    }
    // 5. Top-level domain isolation: AGY never imports Codex mirror_sync.
    let mut agy_prod_files = vec![src.join("agy.rs")];
    collect_prod_rs(&src.join("agy"), &mut agy_prod_files);
    for path in agy_prod_files {
        assert!(
            !contains_token_needle(&prod_code_without_tests(&path), "mirror_sync"),
            "top-level cycle risk: {} references `mirror_sync` instead of `mirror_transport`",
            path.display()
        );
    }
}
