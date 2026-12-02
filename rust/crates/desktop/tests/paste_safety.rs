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
fn tiered_binding_requires_both_window_identity_and_exact_ax_element() {
    let original = Foreground::cg(10, 20);
    let terminal = TargetBinding::<u32>::PidAndWindow(original.clone());
    for switched in [Foreground::cg(11, 20), Foreground::cg(10, 21)] {
        assert!(
            terminal
                .transport(
                    || TargetBinding::PidAndWindow(switched.clone()),
                    u32::eq,
                    |_| false,
                )
                .is_err()
        );
    }
    assert_eq!(
        terminal.transport(
            || TargetBinding::PidAndWindow(original.clone()),
            u32::eq,
            |_| false,
        ),
        Ok(PasteTransport::Directed(10))
    );

    let editor = TargetBinding::AxTextElement {
        foreground: original.clone(),
        element_ref: 7,
    };
    for (foreground, element_ref) in [
        (Foreground::cg(11, 20), 7),
        (Foreground::cg(10, 21), 7),
        (original.clone(), 8),
    ] {
        assert!(
            editor
                .transport(
                    || TargetBinding::AxTextElement {
                        foreground: foreground.clone(),
                        element_ref
                    },
                    u32::eq,
                    |_| false,
                )
                .is_err()
        );
    }
    assert!(
        editor
            .transport(
                || TargetBinding::PidAndWindow(original.clone()),
                u32::eq,
                |_| false,
            )
            .is_err()
    );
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
fn ax_window_identity_requires_the_same_pid_and_matching_ax_object() {
    let original = Foreground::ax(10, (20, 1));
    let equal = |a: &(u32, u32), b: &(u32, u32)| a.0 == b.0;
    let verify = |actual: Foreground<_>, expected| {
        let window = TargetBinding::PidAndWindow(original.clone());
        assert_eq!(
            window.transport(
                || TargetBinding::PidAndWindow(actual.clone()),
                equal,
                |_| { false }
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
    verify(
        Foreground::ax(10, (20, 2)),
        Ok(PasteTransport::Directed(10)),
    );
    for changed in [
        Foreground::ax(10, (21, 1)),
        Foreground::ax(11, (20, 1)),
        Foreground::cg(10, 20),
    ] {
        verify(changed, Err("Paste target changed"));
    }
}

#[test]
fn global_compatibility_rechecks_after_the_transport_is_selected() {
    let original = Foreground::cg(10, 20);
    let terminal = TargetBinding::<u32>::PidAndWindow(original.clone());
    let reads = Cell::new(0);
    let verify = |second: Foreground| {
        reads.set(0);
        terminal.transport(
            || {
                reads.set(reads.get() + 1);
                TargetBinding::PidAndWindow(if reads.get() == 1 {
                    original.clone()
                } else {
                    second.clone()
                })
            },
            u32::eq,
            |_| {
                assert_eq!(reads.get(), 1);
                true
            },
        )
    };
    assert_eq!(verify(original.clone()), Ok(PasteTransport::Global));
    assert_eq!(reads.get(), 2);
    assert!(verify(Foreground::cg(10, 21)).is_err());
    assert_eq!(reads.get(), 2);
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
