use anyhow::Result;
use serde_json::{Value, json};
use vocal_more_backend::{
    dictionary::{Dictionary, Entry},
    learning::{self, Decision},
    learning_store::LearningStore,
};

#[test]
fn correction_splitting_and_eligibility_match_python() -> Result<()> {
    let cases: Value = serde_json::from_str(include_str!("fixtures/learning-validation.json"))?;
    for case in cases.as_array().unwrap() {
        let decision = Decision::parse(case["decision"].clone())?;
        let entries: Vec<Entry> = serde_json::from_value(case["entries"].clone())?;
        assert_eq!(
            serde_json::to_value(learning::validate(&decision, &case["evidence"], &entries))?,
            case["expected"],
            "{case}"
        );
    }
    // Check all curated semantic cases from the baseline candidate fixture.
    let cases: Value = serde_json::from_str(include_str!("fixtures/learning-candidates.json"))?;
    for case in cases.as_array().unwrap().iter().take(9) {
        let before = case["evidence"]["baseline_text"].as_str().unwrap();
        let after = case["evidence"]["edited_text"].as_str().unwrap();
        let groups = learning::edit_groups(before, after);
        let stats = json!([
            groups.iter().map(|g| g[1] - g[0]).sum::<usize>(),
            groups.iter().map(|g| g[3] - g[2]).sum::<usize>(),
            groups.len()
        ]);
        assert_eq!(stats, case["statistics"], "{before:?} => {after:?}");
        assert_eq!(
            json!(learning::split(&case["evidence"], "fixture")),
            case["expected"],
            "{before:?} => {after:?}"
        );
    }
    Ok(())
}
fn evidence(before: &str, after: &str, recording: &str, observation: &str) -> Value {
    learning::evidence(
        &json!({"raw_text":before,"pasted_text":before,"baseline_text":before,
        "edited_text":after,"recording_id":recording,"observation_id":observation}),
    )
    .unwrap()
}
fn decision(term: &str, alias: &str) -> Decision {
    Decision::parse(json!({"decision":"add","term":term,"aliases":[alias],"term_type":"proper_name","confidence":0.01})).unwrap()
}
fn identity(before: &str, after: &str) -> bool {
    learning::identity(before) == learning::identity(after)
}

#[test]
fn independent_confirmation_persists_and_undo_preserves_manual_edits() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let db = temp.path().join("learning.sqlite3");
    let dict = temp.path().join("dictionary.yaml");
    let mut dictionary = Dictionary::open(&dict)?;
    let mut store = LearningStore::open(&db, 0.0)?;
    let first = evidence("阿里云白练", "阿里云百炼", "recording-1", "observation-1");
    let candidates = learning::split(&first, "observation-1");
    store.enqueue(&candidates, 1.0)?;
    assert!(store.enqueue(&candidates, 1.0)?.is_empty());
    let job = store.claim(1.0)?.unwrap();
    let classified = learning::validate(
        &decision("阿里云百炼", "阿里云白练"),
        &job.evidence,
        &dictionary.entries,
    );
    let authorized = store.authorize(&job, classified.clone(), 1.0, identity)?;
    assert_eq!(authorized.action, "review");
    store.finish(&job.id, "review", &authorized, None, 1.0)?;
    assert_eq!(store.get(&job.id)?.unwrap().evidence["pasted_text"], "");
    drop(store);
    let mut store = LearningStore::open(&db, 2.0)?;
    for (recording, observation, expected) in [
        ("recording-1", "observation-2", "review"),
        ("recording-2", "observation-3", "add"),
    ] {
        store.enqueue(
            &learning::split(
                &evidence("阿里云白练", "阿里云百炼", recording, observation),
                observation,
            ),
            2.0,
        )?;
        let job = store.claim(2.0)?.unwrap();
        let authorized = store.authorize(&job, classified.clone(), 2.0, identity)?;
        assert_eq!(authorized.action, expected);
        if expected == "add" {
            store.apply(&job, &authorized, &mut dictionary, "automatic", 2.0)?;
            dictionary.add("阿里云百炼", &json!(["用户新加的别名"]))?;
            assert!(store.undo(&job.id, &mut dictionary, 3.0)?);
            assert_eq!(dictionary.entries[0].aliases, vec!["用户新加的别名"]);
            assert_eq!(store.get(&job.id)?.unwrap().status, "reverted");
        } else {
            store.finish(&job.id, "review", &authorized, None, 2.0)?;
        }
    }
    store.enqueue(
        &learning::split(
            &evidence("阿里云白练", "阿里云百炼", "recording-3", "observation-4"),
            "observation-4",
        ),
        4.0,
    )?;
    let job = store.claim(4.0)?.unwrap();
    let authorized = store.authorize(&job, classified, 4.0, identity)?;
    assert_eq!(authorized.reason_code, "previously_rejected");
    store.finish(&job.id, "review", &authorized, None, 4.0)?;
    assert!(store.approve(&job.id, &mut dictionary, 5.0)?);
    assert!(dictionary.entries[0].aliases.contains(&"阿里云白练".into()));
    assert!(!store.approve(&job.id, &mut dictionary, 5.0)?);
    Ok(())
}

#[test]
fn interrupted_legacy_journal_preserves_existing_entries_and_retry_deadlines() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let db = temp.path().join("learning.sqlite3");
    let mut dictionary = Dictionary::open(&temp.path().join("dictionary.yaml"))?;
    let mut store = LearningStore::open(&db, 0.0)?;
    store.enqueue(
        &learning::split(&evidence("github", "GitHub", "r1", "o1"), "o1"),
        0.0,
    )?;
    let job = store.claim(0.0)?.unwrap();
    let d = store.authorize(&job, decision("GitHub", "github"), 0.0, identity)?;
    assert_eq!(d.reason_code, "same_term_correction");
    dictionary.add_journaled("GitHub", &json!(["github"]), |mutation| {
        store.journal(&job.id, &d, mutation, "automatic", 0.0)
    })?;
    drop(store);
    let mut store = LearningStore::open(&db, 1.0)?;
    let recovered = store.claim(1.0)?.unwrap();
    assert!(recovered.term_created);
    store.apply(&recovered, &d, &mut dictionary, "automatic", 1.0)?;
    assert_eq!(store.claim_notification("o1")?, Some(vec![]));
    assert_eq!(store.claim_notification("o1")?, None);
    assert!(store.undo(&job.id, &mut dictionary, 2.0)?);
    assert_eq!(dictionary.entries[0].term, "GitHub");
    assert_eq!(dictionary.entries[0].aliases, ["github"]);
    store.enqueue(
        &learning::split(&evidence("github", "GitHub", "r2", "o2"), "o2"),
        3.0,
    )?;
    let mut now = 3.0;
    for attempt in 1..=5 {
        let job = store.claim(now)?.unwrap();
        assert_eq!(job.attempt_count, attempt);
        store.failure(&job, "provider HTTP 429", true, now)?;
        if attempt < 5 {
            assert!(store.claim(now + 1.0)?.is_none());
            now = store.next_due()?.unwrap();
        } else {
            assert_eq!(store.get(&job.id)?.unwrap().status, "failed");
            assert_eq!(store.get(&job.id)?.unwrap().evidence["raw_text"], "");
        }
    }
    Ok(())
}

#[test]
fn ui_listing_override_approve_rename_supersede_and_safe_history_clear() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let db = temp.path().join("learning.sqlite3");
    let mut dictionary = Dictionary::open(&temp.path().join("dictionary.yaml"))?;
    let mut store = LearningStore::open(&db, 0.0)?;

    // 1. Seed one early review item and 105 later ignored items; review must never be truncated.
    store.enqueue(
        &learning::split(
            &evidence("百练", "百炼", "r-early", "obs-early"),
            "obs-early",
        ),
        1.0,
    )?;
    let early = store.claim(1.0)?.unwrap();
    let early_decision = store.authorize(&early, decision("百炼", "百练"), 1.0, identity)?;
    assert_eq!(early_decision.action, "review");
    store.finish(&early.id, "review", &early_decision, None, 1.0)?;

    for i in 0..105 {
        let obs = format!("obs-noise-{i}");
        store.enqueue(
            &learning::split(&evidence("旧词", "新词", &format!("r-{i}"), &obs), &obs),
            10.0 + i as f64,
        )?;
        let job = store.claim(10.0 + i as f64)?.unwrap();
        store.finish(
            &job.id,
            "ignored",
            &Decision::ignore("not_a_reusable_term"),
            None,
            10.0 + i as f64,
        )?;
    }

    let ui_jobs = store.list_for_ui(100)?;
    assert!(
        ui_jobs
            .iter()
            .any(|job| job.id == early.id && job.status == "review"),
        "early review item was truncated behind 105 ignored rows"
    );

    // 2. Approve with edited term & aliases, then rename term, recreate old name, and verify undo does not delete new unrelated entry.
    assert!(store.approve_with_override(
        &early.id,
        &mut dictionary,
        Some("阿里云百炼"),
        Some(&json!(["百练", "白练"])),
        200.0
    )?);
    assert_eq!(dictionary.entries[0].term, "阿里云百炼");
    assert_eq!(dictionary.entries[0].aliases, vec!["百练", "白练"]);

    dictionary.update(
        "阿里云百炼",
        "百炼平台",
        &json!(["百练"]),
        Some(&["百练".into(), "白练".into()]),
    )?;
    assert_eq!(store.supersede_renamed_term("阿里云百炼", 201.0)?, 1);
    dictionary.add("阿里云百炼", &json!(["手动新建别名"]))?;
    assert!(store.undo(&early.id, &mut dictionary, 202.0)?);
    let recreated = dictionary
        .entries
        .iter()
        .find(|entry| entry.term == "阿里云百炼")
        .expect("recreated entry must not be deleted by superseded undo");
    assert_eq!(recreated.aliases, vec!["手动新建别名"]);

    // 3. Mixed-status sibling observation: ignored sibling must stay until processing sibling completes.
    let sibling_a = json!({
        "raw_text": "foo bar", "pasted_text": "foo bar", "baseline_text": "foo bar",
        "edited_text": "Foo Bar", "recording_id": "r-mix", "observation_id": "obs-mix"
    });
    let sibling_b = json!({
        "raw_text": "foo bar", "pasted_text": "foo bar", "baseline_text": "foo bar",
        "edited_text": "Foo Baz", "recording_id": "r-mix", "observation_id": "obs-mix"
    });
    let mixed = store.enqueue(&[sibling_a, sibling_b], 300.0)?;
    assert_eq!(mixed.len(), 2);
    let first_mix = store.claim(300.0)?.unwrap();
    store.finish(
        &first_mix.id,
        "ignored",
        &Decision::ignore("not_a_reusable_term"),
        None,
        301.0,
    )?;

    let cleared = store.clear_history()?;
    assert_eq!(
        cleared, 106,
        "105 noise rows + 1 reverted row should be cleared"
    );
    assert!(
        store.get(&first_mix.id)?.is_some(),
        "ignored sibling of active observation must not be cleared"
    );

    // Finish second sibling -> now group can claim notification and later be cleared.
    let second_mix = store.claim(302.0)?.unwrap();
    store.finish(
        &second_mix.id,
        "ignored",
        &Decision::ignore("not_a_reusable_term"),
        None,
        303.0,
    )?;
    assert_eq!(store.claim_notification("obs-mix")?, Some(vec![]));
    assert_eq!(store.clear_history()?, 2);
    Ok(())
}

#[test]
fn upgraded_splitting_explains_numerals_fast_path_and_model_response_parsing() -> Result<()> {
    // 1. Multi-word English casing fixes stay as ONE candidate and pass explains + fast path.
    for (before, after, term, alias) in [
        (
            "今天测试 vocal more 很好用",
            "今天测试 Vocal More 很好用",
            "Vocal More",
            "vocal more",
        ),
        (
            "打开 visual studio 调试",
            "打开 Visual Studio 调试",
            "Visual Studio",
            "visual studio",
        ),
        (
            "使用 cyber punk 配色",
            "使用 CyberPunk 配色",
            "CyberPunk",
            "cyber punk",
        ),
        (
            "组件用 Shadcn UI 实现",
            "组件用 Shadcn/UI 实现",
            "Shadcn/UI",
            "Shadcn UI",
        ),
        (
            "框架用 Next js 搭建",
            "框架用 Next.js 搭建",
            "Next.js",
            "Next js",
        ),
    ] {
        let ev = evidence(before, after, "r-en", "obs-en");
        let split = learning::split(&ev, "obs-en");
        assert_eq!(
            split.len(),
            1,
            "expected 1 candidate for {before} -> {after}"
        );
        let validated = learning::validate(&decision(term, alias), &split[0], &[]);
        assert_eq!(
            validated.action, "add",
            "expected validate add for {alias} -> {term}, got {:?}",
            validated
        );
        assert!(
            learning::same_identity(alias, term, None),
            "expected fast path for {alias} -> {term}"
        );
    }

    // 2. Independent edits stay separate: English conjunction & Chinese particle.
    let two_en = learning::split(
        &evidence(
            "github and gitlab",
            "GitHub and GitLab",
            "r-two-en",
            "obs-two-en",
        ),
        "obs-two-en",
    );
    assert_eq!(
        two_en.len(),
        2,
        "GitHub and GitLab must split into 2 candidates"
    );
    let two_zh = learning::split(
        &evidence(
            "把范UI和白练都测一下",
            "把FanUI和百炼都测一下",
            "r-two-zh",
            "obs-two-zh",
        ),
        "obs-two-zh",
    );
    assert_eq!(
        two_zh.len(),
        2,
        "Chinese edits separated by 和 must split into 2 candidates"
    );
    assert!(
        learning::split(&evidence("你好。", "你好！", "r-p", "obs-p"), "obs-p").is_empty(),
        "sentence-final punctuation change must produce 0 candidates"
    );

    // 3. Exterior whitespace & prose punctuation tolerance in explains(),
    //    while keeping technical symbols (C++, C#, .NET) strictly protected.
    let spaced = learning::split(
        &evidence("我们用范UI开发", "我们用 FanUI 开发", "r-sp", "obs-sp"),
        "obs-sp",
    );
    assert_eq!(spaced.len(), 1);
    assert_eq!(
        learning::validate(&decision("FanUI", "范UI"), &spaced[0], &[]).action,
        "add"
    );
    let punct_adj = learning::split(
        &evidence(
            "打开阿里云白练，看看",
            "打开阿里云百炼看看",
            "r-pa",
            "obs-pa",
        ),
        "obs-pa",
    );
    assert_eq!(punct_adj.len(), 1);
    assert_eq!(
        learning::validate(&decision("阿里云百炼", "阿里云白练"), &punct_adj[0], &[]).action,
        "add"
    );
    assert!(!learning::same_identity("C++", "C#", None));
    assert!(learning::same_identity("deep seek", "DeepSeek", None));

    // 4. Chinese-Arabic numeric equivalence & brand-character protection.
    assert_eq!(learning::numeric_components("千问三点八"), vec!["3.8"]);
    assert_eq!(learning::numeric_components("Qwen3.8"), vec!["3.8"]);
    assert_eq!(learning::numeric_components("v3.10"), vec!["3.10"]);
    assert_eq!(learning::numeric_components("v31.0"), vec!["31.0"]);
    assert_eq!(
        learning::numeric_components("阿里云百炼"),
        Vec::<String>::new()
    );
    assert_eq!(
        learning::numeric_components("Qwen二三十"),
        Vec::<String>::new()
    );

    // Mid-identifier ASCII slice (`load -> Load` from `preload -> preLoad`) is rejected
    // because dictionary word-boundary normalization would not even reproduce this edit.
    let preload = learning::split(
        &evidence("preload", "preLoad", "r-pre", "obs-pre"),
        "obs-pre",
    );
    assert_eq!(preload.len(), 1);
    assert_eq!(
        learning::validate(&decision("Load", "load"), &preload[0], &[]).reason_code,
        "mapping_does_not_explain_edit"
    );

    // Common-word guard catches prefixed/suffixed phrases too.
    assert!(learning::is_common_homophone_pair("用户登录", "用户登陆"));
    assert!(learning::is_common_homophone_pair("权限权利", "权限权力"));

    for (before, after, term, alias, expected_fast) in [
        (
            "试试千问三点八模型",
            "试试Qwen3.8模型",
            "Qwen3.8",
            "千问三点八",
            false,
        ),
        ("部署K八s集群", "部署K8s集群", "K8s", "K八s", true),
        (
            "调用Qwen三点八接口",
            "调用Qwen3.8接口",
            "Qwen3.8",
            "Qwen三点八",
            true,
        ),
    ] {
        let split = learning::split(&evidence(before, after, "r-num", "obs-num"), "obs-num");
        assert_eq!(split.len(), 1);
        assert!(
            learning::prefilter(&split[0], &[]).is_none(),
            "prefilter must not discard {before} -> {after}"
        );
        let validated = learning::validate(&decision(term, alias), &split[0], &[]);
        assert_eq!(
            validated.action, "add",
            "numeric equivalence failed for {alias}->{term}: {validated:?}"
        );
        assert_eq!(learning::same_identity(alias, term, None), expected_fast);
    }
    let bad_ver = learning::split(
        &evidence("千问三点五模型", "Qwen3.7模型", "r-badv", "obs-badv"),
        "obs-badv",
    );
    assert_eq!(
        learning::validate(&decision("Qwen3.7", "千问三点五"), &bad_ver[0], &[]).reason_code,
        "numeric_identifier_change"
    );

    // 5. Syllable-aligned fuzzy & near-homophone matching.
    assert!(learning::pinyin_syllables_match(
        &["chen", "ming"],
        &["cheng", "ming"]
    ));
    assert!(learning::pinyin_syllables_match(
        &["zhi", "pu"],
        &["zi", "pu"]
    ));
    assert!(learning::pinyin_syllables_match(
        &["a", "li", "yun", "bai", "lian"],
        &["a", "li", "yun", "pai", "lian"]
    ));
    assert!(!learning::pinyin_syllables_match(
        &["a", "li", "yun", "bei", "lian"],
        &["a", "li", "yun", "bu", "lian"]
    ));
    assert!(!learning::pinyin_syllables_match(
        &["huan", "le"],
        &["qu", "diao"]
    ));
    assert!(!learning::pinyin_syllables_match(
        &["ke", "lao", "de"],
        &["claude"]
    ));

    // 6. Defensive Markdown fence stripping on model response.
    let fenced = "```json\n{\"decision\":\"add\",\"term\":\"GitHub\",\"aliases\":[\"github\"],\"confidence\":0.9,\"reason_code\":\"casing\",\"term_type\":\"proper_name\"}\n```";
    assert_eq!(learning::parse_model_response(fenced)?.term, "GitHub");
    assert!(learning::parse_model_response("{\"decision\":\"add\" trailing").is_err());
    assert!(learning::parse_model_response("```json\n{\"decision\":\"add\"}").is_err());
    Ok(())
}

#[test]
fn common_homophone_guard_review_dedup_conflicts_and_notification_isolation() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let db = temp.path().join("learning.sqlite3");
    let mut dictionary = Dictionary::open(&temp.path().join("dictionary.yaml"))?;
    let mut store = LearningStore::open(&db, 0.0)?;

    // 1. Common Chinese homophone swaps (both directions) never auto-promote even after 2 recordings.
    for (idx, (alias, term)) in [
        ("权利", "权力"),
        ("权利", "权力"),
        ("权力", "权利"),
        ("权力", "权利"),
        ("登录", "登陆"),
        ("登录", "登陆"),
    ]
    .into_iter()
    .enumerate()
    {
        let obs = format!("obs-guard-{idx}");
        let rec = format!("rec-guard-{idx}");
        let ev = evidence(alias, term, &rec, &obs);
        store.enqueue(&learning::split(&ev, &obs), idx as f64 + 1.0)?;
        let job = store.claim(idx as f64 + 1.0)?.unwrap();
        let auth = store.authorize(&job, decision(term, alias), idx as f64 + 1.0, |_, _| true)?;
        assert_eq!(auth.action, "review");
        assert_eq!(auth.reason_code, "common_word_guard");
        store.finish(&job.id, "review", &auth, None, idx as f64 + 1.0)?;
    }
    // Duplicate reviews for identical mapping were deduplicated (retired as ignored, never deleted).
    let active_reviews: Vec<_> = store
        .list_for_ui(100)?
        .into_iter()
        .filter(|j| j.status == "review")
        .collect();
    assert_eq!(
        active_reviews.len(),
        3,
        "duplicate review rows for identical mappings must be superseded"
    );

    // Batch reject all visible reviews.
    let ids: Vec<String> = active_reviews.iter().map(|j| j.id.clone()).collect();
    assert_eq!(store.reject_many(&ids, 50.0)?, 3);
    assert!(
        store
            .list_for_ui(100)?
            .into_iter()
            .all(|j| j.status != "review")
    );

    // 2. Second independent confirmation auto-applies and automatically retires the first review row.
    let ev1 = learning::evidence(&json!({
        "raw_text": "克劳德", "pasted_text": "克劳德", "baseline_text": "克劳德",
        "edited_text": "Claude", "recording_id": "r-c1", "observation_id": "obs-c1", "app_name": "Cursor"
    }))?;
    store.enqueue(&learning::split(&ev1, "obs-c1"), 60.0)?;
    let j1 = store.claim(60.0)?.unwrap();
    assert_eq!(j1.app_name, "Cursor");
    let d1 = store.authorize(&j1, decision("Claude", "克劳德"), 60.0, identity)?;
    assert_eq!(d1.action, "review");
    store.finish(&j1.id, "review", &d1, None, 60.0)?;
    let (count, conflict) = store.review_metadata(&store.get(&j1.id)?.unwrap())?;
    assert_eq!(count, 1);
    assert_eq!(conflict, None);

    let ev2 = evidence("克劳德", "Claude", "r-c2", "obs-c2");
    store.enqueue(&learning::split(&ev2, "obs-c2"), 61.0)?;
    let j2 = store.claim(61.0)?.unwrap();
    let d2 = store.authorize(&j2, decision("Claude", "克劳德"), 61.0, identity)?;
    assert_eq!(d2.action, "add");
    assert_eq!(d2.reason_code, "repeated_correction");
    store.apply(&j2, &d2, &mut dictionary, "automatic", 61.0)?;
    assert_eq!(
        store.get(&j1.id)?.unwrap().status,
        "ignored",
        "older review row must auto-close once mapping is applied"
    );
    assert_eq!(
        store.claim_notification("obs-c2")?,
        Some(vec!["Claude".into()])
    );

    // 3. Conflicting correction reports the existing target in review_metadata,
    //    and manual approve must NOT be reported as an automatic notification.
    let ev3 = evidence("克劳德", "Cloud", "r-c3", "obs-c3");
    store.enqueue(&learning::split(&ev3, "obs-c3"), 70.0)?;
    let j3 = store.claim(70.0)?.unwrap();
    let d3 = store.authorize(&j3, decision("Cloud", "克劳德"), 70.0, identity)?;
    assert_eq!(d3.action, "review");
    assert_eq!(d3.reason_code, "conflicting_corrections");
    store.finish(&j3.id, "review", &d3, None, 70.0)?;
    let (_, conflict_target) = store.review_metadata(&store.get(&j3.id)?.unwrap())?;
    assert_eq!(conflict_target.as_deref(), Some("claude"));
    assert!(store.approve(&j3.id, &mut dictionary, 71.0)?);
    assert_eq!(
        store.claim_notification("obs-c3")?,
        Some(vec![]),
        "manual approval must not emit automatic-learning notification"
    );
    Ok(())
}
