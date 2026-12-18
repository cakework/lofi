//! Registry semantics and the four sandbox bindings.

#![allow(clippy::unwrap_used)]

use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime};

use serde_json::{json, Value};

use super::bindings::MAX_TIMERS_PER_OWNER;
use super::*;
use crate::tools::BuiltinTools;

fn tools() -> (tempfile::TempDir, BuiltinTools) {
    let dir = tempfile::tempdir().unwrap();
    let tmp = dir.path().join("lofi-tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    let tools = BuiltinTools::with_skills_dir(
        dir.path().to_path_buf(),
        None,
        tmp,
        crate::BashEnv::default(),
        crate::policy::defaults::resolve(&lofi_types::ShellPolicyConfig::default()),
        None,
        None,
        None,
    );
    (dir, tools)
}

fn past() -> SystemTime {
    SystemTime::now() - Duration::from_secs(1)
}

#[test]
fn notify_at_fires_once_with_message() {
    let registry = TimerRegistry::new();
    registry.schedule_at(None, past(), Some("check the build".into()));
    assert_eq!(
        registry.take_notices(),
        vec!["notifyAt fired: check the build"]
    );
    assert!(registry.take_notices().is_empty(), "a one-shot fires once");
}

#[test]
fn notify_at_without_message_uses_the_default_text() {
    let registry = TimerRegistry::new();
    registry.schedule_at(None, past(), None);
    assert_eq!(registry.take_notices(), vec!["notifyAt fired"]);
}

#[test]
fn notices_leave_oldest_first() {
    let registry = TimerRegistry::new();
    let now = SystemTime::now();
    registry.schedule_at(None, now - Duration::from_secs(3), Some("one".into()));
    registry.schedule_at(None, now - Duration::from_secs(1), Some("two".into()));
    assert_eq!(
        registry.take_notices(),
        vec!["notifyAt fired: one", "notifyAt fired: two"]
    );
}

#[test]
fn notify_every_rearms_and_coalesces_missed_intervals() {
    let registry = TimerRegistry::new();
    registry.schedule_every(None, Duration::from_millis(20), Some("tick".into()));
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(registry.take_notices(), vec!["notifyEvery fired: tick"]);
    // Five intervals late: one notice, not five.
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(registry.take_notices(), vec!["notifyEvery fired: tick"]);
}

#[test]
fn cancel_owner_cancels_both_kinds_for_one_owner() {
    let registry = TimerRegistry::new();
    registry.schedule_at(Some("sub"), past(), None);
    registry.schedule_every(Some("sub"), Duration::from_mins(1), None);
    registry.schedule_at(Some("other"), past(), None);
    registry.schedule_at(None, past(), None);
    assert_eq!(registry.pending_for(Some("sub")), 2);
    assert_eq!(registry.cancel_owner(Some("sub")), 2);
    assert_eq!(registry.pending_for(Some("sub")), 0);
    // The other owner's timer and the session's own survive.
    assert_eq!(registry.take_notices().len(), 2);
}

#[test]
fn reset_clears_every_owner() {
    let registry = TimerRegistry::new();
    registry.schedule_at(Some("sub"), past(), None);
    registry.schedule_at(None, past(), None);
    registry.reset();
    assert_eq!(registry.take_notices().len(), 0);
    assert_eq!(registry.cancel_owner(None), 0);
}

#[test]
fn records_round_trip_through_restore() {
    let registry = TimerRegistry::new();
    registry.schedule_every(Some("sub"), Duration::from_secs(5), Some("tick".into()));
    registry.schedule_at(None, past(), None);
    let records = registry.records();
    assert_eq!(records.len(), 2);
    let resumed = TimerRegistry::new();
    resumed.restore(&records);
    assert_eq!(resumed.records(), records);
    assert_eq!(resumed.pending_for(Some("sub")), 1);
}

#[test]
fn a_restored_timer_fires_once_and_keeps_its_id() {
    let record = TimerRecord {
        id: 7,
        due_ms: 1,
        every_ms: None,
        message: Some("wake".into()),
        owner: None,
    };
    let registry = TimerRegistry::new();
    registry.restore(&[record]);
    assert_eq!(registry.listing()[0].id, 7);
    assert_eq!(registry.take_notices(), vec!["notifyAt fired: wake"]);
    assert_eq!(registry.take_notices().len(), 0);
}

#[test]
fn a_new_timer_takes_an_id_above_the_restored_ones() {
    let registry = TimerRegistry::new();
    registry.restore(&[TimerRecord {
        id: 41,
        due_ms: 1,
        every_ms: None,
        message: None,
        owner: None,
    }]);
    registry.schedule_at(None, past(), None);
    let ids: Vec<u64> = registry.listing().iter().map(|timer| timer.id).collect();
    assert!(ids.contains(&41));
    assert!(ids.iter().any(|id| *id > 41), "ids are {ids:?}");
}

#[tokio::test]
async fn sleep_blocks_for_the_requested_time() {
    let (_dir, tools) = tools();
    let started = std::time::Instant::now();
    let res = tools.sleep(json!(0.05), None).await.unwrap();
    assert_eq!(res["ok"], json!(true));
    assert!(
        started.elapsed() >= Duration::from_millis(40),
        "slept too little"
    );
    assert!(
        tools.sleep(json!(0), None).await.is_ok(),
        "a zero sleep resolves"
    );
}

#[tokio::test]
async fn sleep_validates_seconds() {
    let (_dir, tools) = tools();
    let err = tools.sleep(json!("5s"), None).await.unwrap_err();
    assert!(err.to_string().contains("must be a number"), "got: {err}");
    let err = tools.sleep(json!(-1), None).await.unwrap_err();
    assert!(err.to_string().contains("non-negative"), "got: {err}");
    let err = tools.sleep(json!(1e9), None).await.unwrap_err();
    assert!(err.to_string().contains("at most 86400"), "got: {err}");
}

#[tokio::test]
async fn sleep_stops_on_run_cancellation() {
    let dir = tempfile::tempdir().unwrap();
    let tmp = dir.path().join("lofi-tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    let tools = BuiltinTools::with_skills_dir(
        dir.path().to_path_buf(),
        None,
        tmp,
        crate::BashEnv::default(),
        crate::policy::defaults::resolve(&lofi_types::ShellPolicyConfig::default()),
        None,
        None,
        None,
    )
    .with_cancel(Some(std::sync::Arc::new(AtomicBool::new(true))));
    let started = std::time::Instant::now();
    let err = tools.sleep(json!(30), None).await.unwrap_err();
    assert!(err.to_string().contains("run cancelled"), "got: {err}");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "cancel did not stop the wait"
    );
}

fn live_job_tools() -> (tempfile::TempDir, BuiltinTools) {
    let (dir, mut tools) = tools();
    let auto: crate::AutoModeFn = std::sync::Arc::new(|_| {
        Box::pin(async { crate::AutoModeOutcome::Allow { reason: "t".into() } })
    });
    std::sync::Arc::make_mut(&mut tools.session).auto_mode = Some(auto);
    (dir, tools)
}

async fn spawn_sleeper(tools: &BuiltinTools, notify: bool) -> String {
    let spawned = tools
        .job_spawn(json!({ "cmd": "sleep 60", "notify": notify }))
        .await
        .unwrap();
    assert_eq!(spawned["ok"], json!(true), "{spawned}");
    spawned["id"].as_str().unwrap().to_owned()
}

async fn assert_sleep_steers(tools: &BuiltinTools, options: Option<Value>) -> String {
    let err = tools
        .sleep(json!(1), options)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("Steering: "), "{err}");
    err
}

#[tokio::test]
async fn a_steered_sleep_names_the_running_job() {
    let (_dir, tools) = live_job_tools();
    let id = spawn_sleeper(&tools, false).await;
    let started = std::time::Instant::now();
    let err = assert_sleep_steers(&tools, None).await;
    assert!(err.contains(&format!("job {id}")), "{err}");
    assert!(
        err.contains("lofi.sleep(seconds, { steer: false })"),
        "{err}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "the steered sleep waited"
    );
    tools.job_kill(json!({ "id": id })).await.unwrap();
}

#[tokio::test]
async fn steer_false_waits_with_a_running_job() {
    let (_dir, tools) = live_job_tools();
    let id = spawn_sleeper(&tools, false).await;
    let started = std::time::Instant::now();
    let res = tools
        .sleep(json!(0.05), Some(json!({ "steer": false })))
        .await
        .unwrap();
    assert_eq!(res["ok"], json!(true));
    assert!(
        started.elapsed() >= Duration::from_millis(40),
        "slept too little"
    );
    tools.job_kill(json!({ "id": id })).await.unwrap();
}

#[tokio::test]
async fn an_empty_steer_object_steers_like_no_argument() {
    let (_dir, tools) = live_job_tools();
    let id = spawn_sleeper(&tools, false).await;
    assert_sleep_steers(&tools, Some(json!({}))).await;
    tools.job_kill(json!({ "id": id })).await.unwrap();
    let res = tools.sleep(json!(0.01), Some(json!({}))).await.unwrap();
    assert_eq!(res["ok"], json!(true));
}

#[tokio::test]
async fn steer_true_steers_like_no_argument() {
    let (_dir, tools) = live_job_tools();
    let id = spawn_sleeper(&tools, false).await;
    assert_sleep_steers(&tools, Some(json!({ "steer": true }))).await;
    tools.job_kill(json!({ "id": id })).await.unwrap();
}

#[tokio::test]
async fn a_zero_sleep_never_steers() {
    let (_dir, tools) = live_job_tools();
    let id = spawn_sleeper(&tools, false).await;
    let res = tools.sleep(json!(0), None).await.unwrap();
    assert_eq!(res["ok"], json!(true));
    tools.job_kill(json!({ "id": id })).await.unwrap();
}

#[tokio::test]
async fn a_notifying_job_asks_to_end_the_turn() {
    let (_dir, tools) = live_job_tools();
    let id = spawn_sleeper(&tools, true).await;
    let err = assert_sleep_steers(&tools, None).await;
    assert!(
        err.contains("End the turn and let the completion notice wake you."),
        "{err}"
    );
    assert!(!err.contains("notify: false"), "{err}");
    tools.job_kill(json!({ "id": id })).await.unwrap();
}

#[tokio::test]
async fn a_silent_job_asks_for_job_read() {
    let (_dir, tools) = live_job_tools();
    let id = spawn_sleeper(&tools, false).await;
    let err = assert_sleep_steers(&tools, None).await;
    assert!(
        err.contains(&format!("job {id}, which has notify: false")),
        "{err}"
    );
    assert!(err.contains("lofi.jobRead"), "{err}");
    assert!(!err.contains("End the turn"), "{err}");
    tools.job_kill(json!({ "id": id })).await.unwrap();
}

#[tokio::test]
async fn a_child_steers_on_the_job_it_owns() {
    let (_dir, tools) = live_job_tools();
    let child = tools.clone().with_job_owner(Some("sub-1".to_string()));
    let id = spawn_sleeper(&child, false).await;
    let err = assert_sleep_steers(&child, None).await;
    assert!(err.contains(&format!("job {id}")), "{err}");
    let res = tools.sleep(json!(0.01), None).await.unwrap();
    assert_eq!(res["ok"], json!(true));
    child.job_kill(json!({ "id": id })).await.unwrap();
}

#[tokio::test]
async fn a_finished_job_does_not_steer_a_sleep() {
    let (_dir, tools) = live_job_tools();
    let spawned = tools
        .job_spawn(json!({ "cmd": "true", "notify": false }))
        .await
        .unwrap();
    let id = spawned["id"].as_str().unwrap().to_owned();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let status = tools.job_status(json!({ "id": id })).await.unwrap();
        if status["state"] != json!("running") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "job {id} did not finish"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let res = tools.sleep(json!(0.01), None).await.unwrap();
    assert_eq!(res["ok"], json!(true));
}

#[tokio::test]
async fn a_live_subagent_steers_a_sleep_with_its_id() {
    let (_dir, tools) = live_job_tools();
    let tools = tools.with_live_subagents(Some(std::sync::Arc::new(|| vec!["a1b2".to_string()])));
    let err = assert_sleep_steers(&tools, None).await;
    assert!(err.contains("subagent a1b2 is still running"), "{err}");
    assert!(!err.contains("job "), "{err}");
}

#[tokio::test]
async fn a_job_and_a_subagent_share_one_refusal() {
    let (_dir, tools) = live_job_tools();
    let id = spawn_sleeper(&tools, false).await;
    let tools = tools.with_live_subagents(Some(std::sync::Arc::new(|| vec!["a1b2".to_string()])));
    let err = assert_sleep_steers(&tools, None).await;
    assert!(
        err.contains(&format!("job {id}, subagent a1b2 are still running")),
        "{err}"
    );
    tools.job_kill(json!({ "id": id })).await.unwrap();
}

#[tokio::test]
async fn a_job_owned_by_another_run_does_not_steer_a_sleep() {
    let (_dir, tools) = live_job_tools();
    let id = spawn_sleeper(&tools, false).await;
    let child = tools.clone().with_job_owner(Some("sub-1".to_string()));
    let res = child.sleep(json!(0.01), None).await.unwrap();
    assert_eq!(res["ok"], json!(true));
    tools.job_kill(json!({ "id": id })).await.unwrap();
}

#[tokio::test]
async fn invalid_seconds_never_steer() {
    let (_dir, tools) = live_job_tools();
    let id = spawn_sleeper(&tools, false).await;
    for bad in [json!(-1), json!("5s")] {
        let err = tools.sleep(bad, None).await.unwrap_err().to_string();
        assert!(!err.contains("Steering"), "{err}");
    }
    tools.job_kill(json!({ "id": id })).await.unwrap();
}

#[tokio::test]
async fn sleep_options_reject_any_other_shape() {
    let (_dir, tools) = live_job_tools();
    for (options, expected) in [
        (json!({ "steer": "no" }), "'steer' must be true or false"),
        (
            json!({ "steer": false, "force": true }),
            "unknown option 'force'",
        ),
        (json!(1), "must be an object"),
    ] {
        let err = tools
            .sleep(json!(1), Some(options))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains(expected), "{err}");
    }
}

#[tokio::test]
async fn notify_at_is_never_steered_by_a_running_job() {
    let (_dir, tools) = live_job_tools();
    let id = spawn_sleeper(&tools, false).await;
    let res = tools
        .notify_at(json!("2026-01-01T00:00:00Z"), None)
        .await
        .unwrap();
    assert_eq!(res["ok"], json!(true), "{res}");
    tools.job_kill(json!({ "id": id })).await.unwrap();
}

#[tokio::test]
async fn notify_at_schedules_and_fires() {
    let (_dir, tools) = tools();
    let res = tools
        .notify_at(json!("2020-01-01T00:00:00Z"), Some(json!("hi")))
        .await
        .unwrap();
    assert_eq!(res["ok"], json!(true));
    assert_eq!(res["message"], json!("hi"));
    assert_eq!(
        tools.session.timers.take_notices(),
        vec!["notifyAt fired: hi"]
    );
}

#[tokio::test]
async fn notify_at_accepts_an_offset_without_a_colon() {
    let (_dir, tools) = tools();
    let res = tools
        .notify_at(json!("2020-01-01T05:00:00+0900"), None)
        .await
        .unwrap();
    assert_eq!(res["ok"], json!(true));
}

#[tokio::test]
async fn notify_at_rejects_bad_input() {
    let (_dir, tools) = tools();
    let err = tools.notify_at(json!("tomorrow"), None).await.unwrap_err();
    assert!(err.to_string().contains("RFC 3339"), "got: {err}");
    let err = tools
        .notify_at(json!("2020-01-01T00:00:00Z"), Some(json!(7)))
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("'message' must be a string"),
        "got: {err}"
    );
}

#[tokio::test]
async fn notify_every_validates_the_interval() {
    let (_dir, tools) = tools();
    let err = tools.notify_every(json!("5"), None).await.unwrap_err();
    assert!(err.to_string().contains("duration like"), "got: {err}");
    let err = tools.notify_every(json!("500ms"), None).await.unwrap_err();
    assert!(err.to_string().contains("at least 1s"), "got: {err}");
    let err = tools.notify_every(json!("5x"), None).await.unwrap_err();
    assert!(err.to_string().contains("duration like"), "got: {err}");
}

#[tokio::test]
async fn notify_cancel_cancels_both_kinds() {
    let (_dir, tools) = tools();
    tools
        .notify_at(json!("2030-01-01T00:00:00Z"), None)
        .await
        .unwrap();
    tools
        .notify_every(json!("5m"), Some(json!("tick")))
        .await
        .unwrap();
    let res = tools.notify_cancel(Value::Null).await.unwrap();
    assert_eq!(res["ok"], json!(true));
    assert_eq!(res["cancelled"], json!(2));
    assert_eq!(tools.session.timers.take_notices().len(), 0);
}

#[tokio::test]
async fn owner_cap_bounds_subagent_timers_only() {
    let (_dir, root) = tools();
    let (_sub_dir, sub) = tools();
    let sub = sub.with_job_owner(Some("sub".to_string()));
    for _ in 0..MAX_TIMERS_PER_OWNER {
        let res = sub
            .notify_at(json!("2030-01-01T00:00:00Z"), None)
            .await
            .unwrap();
        assert_eq!(res["ok"], json!(true));
    }
    let res = sub
        .notify_at(json!("2030-01-01T00:00:00Z"), None)
        .await
        .unwrap();
    assert_eq!(res["ok"], json!(false));
    assert!(res["error"].as_str().unwrap().contains("cap reached"));
    // The session's own timers are not capped.
    for _ in 0..=MAX_TIMERS_PER_OWNER {
        let res = root
            .notify_at(json!("2030-01-01T00:00:00Z"), None)
            .await
            .unwrap();
        assert_eq!(res["ok"], json!(true));
    }
}
