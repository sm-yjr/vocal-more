use serde_json::{Value, json};
use vocal_more_backend::observation::{
    Observation, Progress, ProjectionOutcome, plausible, project, project_bounded,
};

#[test]
fn observation_project_bounded_completes_under_5ms_on_8000_char_repetitive_text() {
    let left = "界".repeat(3997);
    let right = "界".repeat(3997);
    let before = format!("{left}github{right}");
    let localized = format!("{left}GitHub{right}");
    let repetitive = format!("前{}GitHub{}后", &left[3..], &right[3..]);
    for (after, expected) in [
        (localized.as_str(), Some("GitHub")),
        (repetitive.as_str(), None),
    ] {
        assert_eq!(before.chars().count(), 8_000);
        assert_eq!(after.chars().count(), 8_000);
        let start = std::time::Instant::now();
        let outcome = project_bounded(&before, after, Some(3997..4003), 250_000);
        let elapsed = start.elapsed();
        assert!(elapsed < std::time::Duration::from_millis(5), "{elapsed:?}");
        match (outcome, expected) {
            (ProjectionOutcome::Projected(actual), Some(expected)) => assert_eq!(actual, expected),
            (ProjectionOutcome::Uncertain, None) => {}
            (actual, expected) => panic!("unexpected projection {actual:?}, expected {expected:?}"),
        }
    }
}

fn snapshot(value: &str) -> Value {
    json!({"pid":42,"target_id":"editor","value":value,"app_bundle_id":"com.example.editor","app_name":"Editor","is_secure":false,"selection_start":0,"selection_length":0})
}
fn start(original: Value, text: &str) -> Observation {
    Observation::prepare(
        "o1".into(),
        original,
        &json!({"text":text,"raw_text":text,"mode":"realtime_long","recording_id":"r1"}),
        0.0,
    )
    .unwrap()
}
fn result(progress: Progress) -> Option<Value> {
    match progress {
        Progress::Finished(value) => value,
        _ => panic!("expected finished observation"),
    }
}

#[test]
fn fast_focus_switch_reconstructs_paste_and_keeps_only_its_changed_span() {
    let mut observation = start(snapshot(""), "github");
    let corrected = snapshot("GitHub");
    let learned = result(observation.poll(&Value::Null, &corrected, 0.1, false, false)).unwrap();
    assert_eq!(learned["baseline_text"], "github");
    assert_eq!(learned["edited_text"], "GitHub");
    assert_eq!(
        project("before github after", "BEFORE GitHub AFTER", 7, 13),
        "GitHub"
    );
    assert_eq!(
        project("before github after", "BEFORE github AFTER", 7, 13),
        "github"
    );
}
#[test]
fn reverted_edits_secure_fields_and_unsettled_deadlines_do_not_learn() {
    let mut observation = start(snapshot(""), "github");
    assert!(matches!(
        observation.poll(&snapshot("github"), &Value::Null, 0.1, false, false),
        Progress::Pending
    ));
    observation.poll(&snapshot("GitHub"), &Value::Null, 1.0, false, false);
    assert!(
        result(observation.poll(&snapshot("github"), &Value::Null, 1.1, true, false)).is_none()
    );
    let mut observation = start(snapshot(""), "github");
    observation.poll(&snapshot("github"), &Value::Null, 0.1, false, false);
    observation.poll(&snapshot("GitHub"), &Value::Null, 14.9, false, false);
    assert!(result(observation.deadline(15.2)).is_none());
    let mut secure = snapshot("secret");
    secure["is_secure"] = json!(true);
    assert!(
        Observation::prepare("x".into(), secure.clone(), &json!({"text":"secret"}), 0.0).is_none()
    );
    assert!(result(observation.poll(&Value::Null, &secure, 15.0, false, false)).is_none());
}
#[test]
fn next_paste_commits_previous_edit_without_observing_new_paste() {
    let mut observation = start(snapshot(""), "github");
    observation.poll(&snapshot("github"), &Value::Null, 0.1, false, false);
    assert_eq!(
        result(observation.poll(&snapshot("GitHub"), &Value::Null, 0.15, true, false)).unwrap()["edited_text"],
        "GitHub"
    );
    assert!(plausible("露那", "Luna"));
    assert!(plausible("范 UI", "FanUI"));
    assert!(plausible("谷歌 杰米尼", "Google Gemini"));
    assert!(plausible("配置库伯内提斯集群", "配置 Kubernetes 集群"));
    assert!(!plausible(
        "一段需要保留的听写内容",
        "这已经变成完全不同的长句子"
    ));
    assert!(!plausible("一段需要保留的听写内容", ""));
}

#[test]
fn idle_commit_active_extension_ime_guard_and_unreadable_poll_safety() {
    // 1. Quiet stability (>= 2.5s) commits early without waiting for 15s deadline.
    let mut obs = start(snapshot(""), "阿里云白练");
    assert!(matches!(
        obs.poll(&snapshot("阿里云白练"), &Value::Null, 0.1, false, false),
        Progress::Pending
    ));
    assert!(matches!(
        obs.poll(&snapshot("阿里云百炼"), &Value::Null, 1.0, false, false),
        Progress::Pending
    ));
    assert!(matches!(
        obs.poll(&snapshot("阿里云百炼"), &Value::Null, 3.0, false, false),
        Progress::Pending
    ));
    let committed =
        result(obs.poll(&snapshot("阿里云百炼"), &Value::Null, 3.6, false, false)).unwrap();
    assert_eq!(committed["baseline_text"], "阿里云白练");
    assert_eq!(committed["edited_text"], "阿里云百炼");

    // 2. Unsettled Chinese IME composition pauses past 2.5s without premature commit,
    //    and once finalized commits cleanly; if timed out unsettled, it is discarded.
    let mut obs = start(snapshot(""), "阿里云白练");
    obs.poll(&snapshot("阿里云白练"), &Value::Null, 0.1, false, false);
    assert!(matches!(
        obs.poll(&snapshot("阿里云bai'lian"), &Value::Null, 1.0, false, false),
        Progress::Pending
    ));
    assert!(matches!(
        obs.poll(&snapshot("阿里云bai'lian"), &Value::Null, 4.0, false, false),
        Progress::Pending
    ));
    assert!(result(obs.deadline(20.0)).is_none());
    assert!(matches!(
        obs.poll(&snapshot("阿里云百炼"), &Value::Null, 5.0, false, false),
        Progress::Pending
    ));
    let committed =
        result(obs.poll(&snapshot("阿里云百炼"), &Value::Null, 7.6, false, false)).unwrap();
    assert_eq!(committed["edited_text"], "阿里云百炼");

    // 2b. Unspaced lowercase Latin immediately replacing CJK adjacent to CJK
    //     (e.g. `阿里云bailian`) defers the 2.5s early idle commit until finalized.
    let mut obs = start(snapshot(""), "阿里云白练");
    obs.poll(&snapshot("阿里云白练"), &Value::Null, 0.1, false, false);
    assert!(matches!(
        obs.poll(&snapshot("阿里云bailian"), &Value::Null, 1.0, false, false),
        Progress::Pending
    ));
    assert!(matches!(
        obs.poll(&snapshot("阿里云bailian"), &Value::Null, 4.0, false, false),
        Progress::Pending
    ));

    // 3. Active edits near the 15s boundary extend deadline by grace up to 30s cap.
    let mut obs = start(snapshot(""), "阿里云白练");
    obs.poll(&snapshot("阿里云白练"), &Value::Null, 0.1, false, false);
    obs.poll(&snapshot("阿里云百练"), &Value::Null, 14.5, false, false);
    assert!(
        !obs.expired(15.5),
        "active edit at 14.5s must extend beyond base 15s window"
    );
    assert!(obs.expired(30.2), "hard 30s cap from baseline must apply");

    // 4. Unreadable AX poll (focused=Null, retained=Null) must NOT commit stale edit
    //    either mid-window or when reaching deadline without a fresh read.
    let mut obs = start(snapshot(""), "阿里云白练");
    obs.poll(&snapshot("阿里云白练"), &Value::Null, 0.1, false, false);
    obs.poll(&snapshot("阿里云百炼"), &Value::Null, 1.0, false, false);
    assert!(matches!(
        obs.poll(&Value::Null, &Value::Null, 1.5, false, false),
        Progress::Pending
    ));
    assert!(result(obs.deadline(20.0)).is_none());

    // 5. Clearing the field after an intermediate edit discards the observation.
    let mut obs = start(snapshot(""), "阿里云白练");
    obs.poll(&snapshot("阿里云白练"), &Value::Null, 0.1, false, false);
    obs.poll(&snapshot("阿里云百炼"), &Value::Null, 1.0, false, false);
    assert!(result(obs.poll(&snapshot(""), &Value::Null, 1.5, false, false)).is_none());
}

#[test]
fn identical_8000_character_snapshot_backs_off_across_300_polls() {
    let context = "界".repeat(7995);
    let mut original = snapshot(&context);
    original["selection_start"] = json!(7995);
    let mut observation = start(original, "ghub1");
    let baseline = snapshot(&format!("{context}ghub1"));
    assert!(matches!(
        observation.poll(&baseline, &Value::Null, 0.1, false, false),
        Progress::Pending
    ));
    assert_eq!(observation.next_poll_delay(0.1).as_millis(), 100);
    for i in 1..=300 {
        let now = 0.1 + f64::from(i) / 100.0;
        assert!(matches!(
            observation.poll(&baseline, &Value::Null, now, false, false),
            Progress::Pending
        ));
        assert_eq!(
            observation.next_poll_delay(now).as_millis(),
            if i == 1 { 250 } else { 500 }
        );
    }
    let edited = snapshot(&format!("{context}GHub1"));
    assert!(matches!(
        observation.poll(&edited, &Value::Null, 4.0, false, false),
        Progress::Pending
    ));
    assert_eq!(observation.next_poll_delay(4.0).as_millis(), 100);
    assert!(matches!(
        observation.poll(&Value::Null, &Value::Null, 7.0, false, false),
        Progress::Pending
    ));
    assert!(result(observation.deadline(16.0)).is_none());
    let learned = result(observation.poll(&Value::Null, &edited, 7.1, false, false)).unwrap();
    assert_eq!(learned["edited_text"], "GHub1");
}

fn post_paste_snapshot(
    value: &str,
    selection_start: Option<u64>,
    selection_length: Option<u64>,
) -> Value {
    json!({
        "pid": 42,
        "target_id": "editor",
        "value": value,
        "app_bundle_id": "com.example.editor",
        "app_name": "Editor",
        "is_secure": false,
        "selection_start": selection_start,
        "selection_length": selection_length,
    })
}

fn start_post_paste(text: &str) -> Observation {
    Observation::prepare_post_paste(
        "pp1".into(),
        &json!({"text": text, "raw_text": text, "mode": "realtime_long", "recording_id": "r1"}),
        0.0,
    )
    .unwrap()
}

#[test]
fn post_paste_caret_remaps_crlf_and_zero_width_chars_and_tracks_mid_sentence_edit() {
    let mut obs = start_post_paste("github");
    assert!(!obs.has_baseline());

    // Poll #1 before Cmd+V has landed: stays Pending until paste appears.
    let before_paste = post_paste_snapshot("🦀\r\n\u{200b}before  after", Some(11), Some(0));
    assert!(matches!(
        obs.poll(&before_paste, &Value::Null, 0.1, false, true),
        Progress::Pending
    ));
    assert!(!obs.has_baseline());
    assert_eq!(obs.app_bundle_id(), "com.example.editor");
    assert_eq!(obs.target_id(), "editor");

    // Raw string: "🦀\r\n\u{200b}before github after"
    // Raw scalar indices:
    // 0:'🦀', 1:'\r', 2:'\n', 3:'\u{200b}', 4..10:"before", 10:' ', 11..17:"github", 17:' '
    // Caret right after "github" is raw scalar offset 17.
    let after_paste = post_paste_snapshot("🦀\r\n\u{200b}before github after", Some(17), Some(0));
    assert!(matches!(
        obs.poll(&after_paste, &Value::Null, 0.2, false, true),
        Progress::Pending
    ));
    assert!(obs.has_baseline());

    // User edits both outside and inside the pasted span; only the pasted span is projected.
    let edited = post_paste_snapshot("🦀\r\n\u{200b}BEFORE GitHub AFTER", Some(17), Some(0));
    assert!(matches!(
        obs.poll(&edited, &Value::Null, 1.0, false, true),
        Progress::Pending
    ));
    let learned = result(obs.poll(&edited, &Value::Null, 3.6, false, true)).unwrap();
    assert_eq!(learned["baseline_text"], "github");
    assert_eq!(learned["edited_text"], "GitHub");
    assert_eq!(learned["app_bundle_id"], "com.example.editor");
}

#[test]
fn post_paste_duplicate_and_overlapping_occurrences_fail_closed_without_caret_and_lock_with_caret()
{
    // 1. Overlapping "aa" in "aaa" WITHOUT selection_start -> 2 matches -> fail closed.
    let mut obs = start_post_paste("aa");
    let ambiguous_overlap = post_paste_snapshot("aaa", None, None);
    assert!(result(obs.poll(&ambiguous_overlap, &Value::Null, 0.1, false, true)).is_none());

    // 2. Overlapping CJK "啊啊" in "啊啊啊" WITHOUT selection_start -> fail closed.
    let mut obs = start_post_paste("啊啊");
    let ambiguous_cjk = post_paste_snapshot("啊啊啊", None, None);
    assert!(result(obs.poll(&ambiguous_cjk, &Value::Null, 0.1, false, true)).is_none());

    // 3. Non-overlapping duplicate "github" WITHOUT selection_start -> fail closed.
    let mut obs = start_post_paste("github");
    let duplicate = post_paste_snapshot("github and github", None, None);
    assert!(result(obs.poll(&duplicate, &Value::Null, 0.1, false, true)).is_none());

    // 4. Unique occurrence WITHOUT selection_start -> locks cleanly and learns edit.
    let mut obs = start_post_paste("github");
    let unique = post_paste_snapshot("prefix github suffix", None, None);
    assert!(matches!(
        obs.poll(&unique, &Value::Null, 0.1, false, true),
        Progress::Pending
    ));
    assert!(obs.has_baseline());
    let edited = post_paste_snapshot("prefix GitHub suffix", None, None);
    assert!(matches!(
        obs.poll(&edited, &Value::Null, 1.0, false, true),
        Progress::Pending
    ));
    let learned = result(obs.flush(1.1)).unwrap();
    assert_eq!(learned["baseline_text"], "github");
    assert_eq!(learned["edited_text"], "GitHub");

    // 5. Overlapping "aa" in "aaa" WITH caret at 3 -> uniquely anchors span 1..3!
    let mut obs = start_post_paste("aa");
    let anchored = post_paste_snapshot("aaa", Some(3), Some(0));
    assert!(matches!(
        obs.poll(&anchored, &Value::Null, 0.1, false, true),
        Progress::Pending
    ));
    assert!(obs.has_baseline());
    let edited = post_paste_snapshot("aAA", Some(3), Some(0));
    assert!(matches!(
        obs.poll(&edited, &Value::Null, 0.5, false, true),
        Progress::Pending
    ));
    let learned = result(obs.flush(0.6)).unwrap();
    assert_eq!(learned["baseline_text"], "aa");
    assert_eq!(learned["edited_text"], "AA");
}

#[test]
fn post_paste_focus_lost_secure_field_and_timeout_fail_closed() {
    // Focus lost before Poll #1 -> focused_matches_target == false -> Finished(None).
    let mut obs = start_post_paste("github");
    let other_field = post_paste_snapshot("github", Some(6), Some(0));
    assert!(result(obs.poll(&other_field, &Value::Null, 0.1, false, false)).is_none());

    // Secure field on Poll #1 -> Finished(None).
    let mut obs = start_post_paste("github");
    let mut secure = post_paste_snapshot("github", Some(6), Some(0));
    secure["is_secure"] = json!(true);
    assert!(result(obs.poll(&secure, &Value::Null, 0.1, false, true)).is_none());

    // Paste never appears before post_deadline (1.0s) -> Finished(None).
    let mut obs = start_post_paste("github");
    let empty = post_paste_snapshot("nothing yet", Some(11), Some(0));
    assert!(matches!(
        obs.poll(&empty, &Value::Null, 0.5, false, true),
        Progress::Pending
    ));
    assert!(result(obs.poll(&empty, &Value::Null, 1.0, false, true)).is_none());
}
