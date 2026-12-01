// SPDX-License-Identifier: GPL-3.0-only
use serde_json::json;
use std::cell::Cell;
use vocal_more_desktop::delivery::{
    FinalPasteFence, Foreground, PasteTransport, TargetBinding, ordered_pending_pastes,
};

fn window(pid: i32, window_id: u32) -> Foreground {
    Foreground { pid, window_id }
}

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
    let original = window(10, 20);
    let terminal = TargetBinding::<u32>::PidAndWindow(original);
    for switched in [window(11, 20), window(10, 21)] {
        assert!(
            terminal
                .transport(|| TargetBinding::PidAndWindow(switched), u32::eq, |_| false,)
                .is_err()
        );
    }
    assert_eq!(
        terminal.transport(|| TargetBinding::PidAndWindow(original), u32::eq, |_| false),
        Ok(PasteTransport::Directed(10))
    );

    let editor = TargetBinding::AxTextElement {
        foreground: original,
        element_ref: 7,
    };
    for (foreground, element_ref) in [(window(11, 20), 7), (window(10, 21), 7), (original, 8)] {
        assert!(
            editor
                .transport(
                    || TargetBinding::AxTextElement {
                        foreground,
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
            .transport(|| TargetBinding::PidAndWindow(original), u32::eq, |_| false)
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
fn global_compatibility_rechecks_after_the_transport_is_selected() {
    let original = window(10, 20);
    let terminal = TargetBinding::<u32>::PidAndWindow(original);
    let reads = Cell::new(0);
    let verify = |second| {
        reads.set(0);
        terminal.transport(
            || {
                reads.set(reads.get() + 1);
                TargetBinding::PidAndWindow(if reads.get() == 1 { original } else { second })
            },
            u32::eq,
            |_| {
                assert_eq!(reads.get(), 1);
                true
            },
        )
    };
    assert_eq!(verify(original), Ok(PasteTransport::Global));
    assert_eq!(reads.get(), 2);
    assert!(verify(window(10, 21)).is_err());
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
