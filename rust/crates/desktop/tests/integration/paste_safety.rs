// SPDX-License-Identifier: GPL-3.0-only
use serde_json::json;
use std::cell::Cell;
use vocal_more_desktop::delivery::{
    FinalPasteFence, Foreground, PasteTransport, TargetBinding, ordered_pending_pastes,
};

#[test]
fn protected_and_unreadable_bindings_do_not_capture_again_or_post() {
    for reason in ["secure field", "unreadable text-field subrole"] {
        let binding = TargetBinding::<u32>::Blocked(reason);
        let result = binding.transport(
            || panic!("Blocked binding must not read the focused target"),
            |_, _| panic!("Blocked binding must not compare any element"),
            |_| panic!("Blocked binding must not select a transport"),
        );
        assert_eq!(result, Err(reason));
    }
}

#[test]
fn tiered_binding_requires_same_foreground_pid_and_allows_same_app_focus_shifts() {
    let original = Foreground::cg(10, 20);
    let terminal = TargetBinding::<u32>::PidAndWindow(original.clone());
    // Different foreground PID is blocked.
    assert!(
        terminal
            .transport(
                || TargetBinding::PidAndWindow(Foreground::cg(11, 20)),
                u32::eq,
                |_| false,
            )
            .is_err()
    );
    // Same PID (including another window or re-rendered editor node in the same app) succeeds.
    for same_app in [original.clone(), Foreground::cg(10, 21)] {
        assert_eq!(
            terminal.transport(
                || TargetBinding::PidAndWindow(same_app.clone()),
                u32::eq,
                |_| false,
            ),
            Ok(PasteTransport::Directed(10))
        );
    }

    let editor = TargetBinding::AxTextElement {
        foreground: original.clone(),
        element_ref: 7,
    };
    assert!(
        editor
            .transport(
                || TargetBinding::AxTextElement {
                    foreground: Foreground::cg(11, 20),
                    element_ref: 7,
                },
                u32::eq,
                |_| false,
            )
            .is_err()
    );
    assert_eq!(
        editor.transport(
            || TargetBinding::AxTextElement {
                foreground: Foreground::cg(10, 21),
                element_ref: 8,
            },
            u32::eq,
            |_| false,
        ),
        Ok(PasteTransport::Directed(10))
    );
    assert_eq!(
        editor.transport(
            || TargetBinding::PidAndWindow(original.clone()),
            u32::eq,
            |_| false,
        ),
        Ok(PasteTransport::Directed(10))
    );
    // Switching into a password field in the same app is still blocked.
    assert!(
        terminal
            .transport(
                || TargetBinding::Blocked("secure field"),
                u32::eq,
                |_| false,
            )
            .is_err()
    );
}

#[test]
fn ax_window_identity_verifies_foreground_pid_without_brittle_ax_equality() {
    let original = Foreground::ax(10, (20, 1));
    let equal = |a: &(u32, u32), b: &(u32, u32)| a.0 == b.0;
    let verify = |actual: Foreground<_>, expected| {
        let window = TargetBinding::PidAndWindow(original.clone());
        assert_eq!(
            window.transport(
                || TargetBinding::PidAndWindow(actual.clone()),
                equal,
                |_| false
            ),
            expected
        );
        let editor = TargetBinding::AxTextElement {
            foreground: original.clone(),
            element_ref: (7, 1),
        };
        assert_eq!(
            editor.transport(
                || TargetBinding::AxTextElement {
                    foreground: actual.clone(),
                    element_ref: (7, 2),
                },
                equal,
                |_| false,
            ),
            expected
        );
    };
    for same_pid in [
        Foreground::ax(10, (20, 2)),
        Foreground::ax(10, (21, 1)),
        Foreground::cg(10, 20),
    ] {
        verify(same_pid, Ok(PasteTransport::Directed(10)));
    }
    verify(Foreground::ax(11, (20, 1)), Err("Paste target changed"));
}

#[test]
fn global_compatibility_performs_single_lightweight_target_check() {
    let original = Foreground::cg(10, 20);
    let terminal = TargetBinding::<u32>::PidAndWindow(original.clone());
    let reads = Cell::new(0);
    let result = terminal.transport(
        || {
            reads.set(reads.get() + 1);
            TargetBinding::PidAndWindow(original.clone())
        },
        u32::eq,
        |_| {
            assert_eq!(reads.get(), 1);
            true
        },
    );
    assert_eq!(result, Ok(PasteTransport::Global));
    assert_eq!(reads.get(), 1);
}

#[test]
fn resync_sort_uses_numeric_sequence_and_legacy_token_order() {
    let snapshot = json!([
        {"token":"first-alphabetically","paste_seq":100},
        {"token":"legacy-b"},
        {"token":"later","paste_seq":20},
        {"token":"legacy-a"},
        {"token":"earlier","paste_seq":3}
    ]);
    let ordered = ordered_pending_pastes(&snapshot);
    assert_eq!(
        ordered
            .into_iter()
            .map(|paste| paste["token"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "legacy-a",
            "legacy-b",
            "earlier",
            "later",
            "first-alphabetically"
        ]
    );
    let mut fence = FinalPasteFence::default();
    assert!(fence.claim(7));
    assert!(!fence.claim(7)); // Replayed or uncertain claim.
    assert!(fence.claim(8));
    assert!(!fence.claim(7)); // Stale snapshot after a newer generation.
}
