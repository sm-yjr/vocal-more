// SPDX-License-Identifier: GPL-3.0-only
//! Personal Dictionary workbench: compact top auto-learning bar + three focused
//! segments (Terms, Suggestions, Privacy & File) with inline editing, search,
//! batch import, immediate delete with 8-second lossless restore, and preset
//! privacy exclusions.
use super::{
    Control, Settings,
    components::{
        ListPage, Tone, badge, banner, card, localized_learning_reason, localized_learning_status,
        localized_learning_term_type, readable_unix_timestamp, status_dot,
    },
    pages::titled,
    schema::{self, get},
};
use crate::bridge::{CommandSink, RequestError};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme, Disableable, Icon, Selectable, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    switch::Switch,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

const PRIVACY_PRESETS: &[(&str, &str, &str)] = &[
    ("com.1password.1password", "1Password", "1Password"),
    ("com.bitwarden.desktop", "Bitwarden", "Bitwarden"),
    ("com.apple.keychainaccess", "钥匙串访问", "Keychain Access"),
    ("com.apple.Terminal", "终端", "Terminal"),
    ("com.googlecode.iterm2", "iTerm2", "iTerm2"),
    ("dev.warp.Warp-Stable", "Warp", "Warp"),
    ("com.tencent.xinWeChat", "微信", "WeChat"),
    ("com.electron.lark", "飞书", "Lark"),
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum DictionaryTab {
    #[default]
    Terms,
    Suggestions,
    Privacy,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum LearningFilter {
    #[default]
    Review,
    Applied,
    History,
}

pub(super) struct TermEditor {
    pub old_term: String,
    pub original_aliases: Vec<String>,
    pub term: Entity<InputState>,
    pub aliases: Entity<InputState>,
    pub pending_request_id: Option<u64>,
}

pub(super) struct ReviewEditor {
    pub id: String,
    pub term: Entity<InputState>,
    pub aliases: Entity<InputState>,
    pub pending_request_id: Option<u64>,
}

pub(super) struct DeletedTermUndo {
    pub removed: Vec<Value>,
    pub label: String,
    pub epoch: u64,
    pub pending_restore_id: Option<u64>,
}

type BatchEntries = Vec<(String, Vec<String>)>;
const BATCH_RPC_LIMIT: usize = 10_000;
const BATCH_IMPORT_ACTION: &str = "batchAddDictEntries";

fn request_batch_import(
    commands: &CommandSink,
    entries: &[(String, Vec<String>)],
) -> Result<Option<u64>, RequestError> {
    if !(1..=BATCH_RPC_LIMIT).contains(&entries.len()) {
        return Ok(None);
    }
    let entries: Vec<Value> = entries
        .iter()
        .map(|(term, aliases)| json!({"term": term, "aliases": aliases}))
        .collect();
    commands
        .request_checked("batch_add_dict_entries", json!({"entries": entries}))
        .map(Some)
}

#[derive(Default)]
struct DictionaryIndex {
    exact: HashMap<String, HashSet<String>>,
    search: Vec<(String, Vec<String>)>,
}

impl DictionaryIndex {
    fn new(entries: &[Value]) -> Self {
        let mut index = Self::default();
        for entry in entries {
            let term = entry["term"].as_str().unwrap_or_default().trim();
            let aliases = entry["aliases"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::trim);
            index.search.push((
                term.to_lowercase(),
                aliases.clone().map(str::to_lowercase).collect(),
            ));
            index
                .exact
                .entry(term.to_owned())
                .or_insert_with(|| aliases.map(str::to_owned).collect());
        }
        index
    }

    fn preview(&self, entries: &[(String, Vec<String>)]) -> (usize, usize) {
        let mut new = 0;
        let mut updated = 0;
        for (term, aliases) in entries {
            if let Some(existing) = self.exact.get(term) {
                updated += usize::from(aliases.iter().any(|alias| !existing.contains(alias)));
            } else {
                new += 1;
            }
        }
        (new, updated)
    }
}

#[derive(Default)]
pub(super) struct State {
    pub sub_tab: DictionaryTab,
    search: Option<Entity<InputState>>,
    entries_revision: u64,
    index: Option<(u64, Arc<DictionaryIndex>)>,
    pub sort_alpha: bool,
    term_query: String,
    term_indices: Vec<usize>,
    terms_page: ListPage,
    suggestions_page: ListPage,
    review_records: Vec<usize>,
    applied_records: Vec<usize>,
    history_records: Vec<usize>,
    clearable_count: usize,
    batch_entries: BatchEntries,
    batch_revision: u64,
    batch_preview_task: Option<Task<()>>,
    batch_request: Option<u64>,
    batch_counts: (usize, usize),
    pub batch_open: bool,
    batch_input: Option<Entity<TextareaState>>,
    pub term_editor: Option<TermEditor>,
    pub review_editor: Option<ReviewEditor>,
    pub learning_filter: LearningFilter,
    pub learning_filter_explicit: bool,
    pub undo_deleted: Option<DeletedTermUndo>,
    pub undo_epoch: u64,
    pub notice: Option<(String, Tone, u64)>,
    pub notice_epoch: u64,
}

impl State {
    fn index_for_entries(&mut self, entries: &[Value]) -> &Arc<DictionaryIndex> {
        let revision = self.entries_revision;
        if self
            .index
            .as_ref()
            .is_none_or(|(indexed, _)| *indexed != revision)
        {
            self.index = Some((revision, Arc::new(DictionaryIndex::new(entries))));
        }
        &self.index.as_ref().unwrap().1
    }

    pub(super) fn ensure_search(&mut self, window: &mut Window, cx: &mut Context<Settings>) {
        if self.search.is_some() {
            return;
        }
        let search = cx.new(|cx| InputState::new(window, cx));
        cx.subscribe(&search, |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                let query = input.read(cx).value().trim().to_lowercase();
                if this.dict.term_query != query {
                    this.dict.term_query = query;
                    this.dict.terms_page.reset();
                    this.refresh_dictionary_terms();
                }
                cx.notify();
            }
        })
        .detach();
        self.search = Some(search);
    }

    fn ensure_batch_input(&mut self, window: &mut Window, cx: &mut Context<Settings>) {
        if self.batch_input.is_some() {
            return;
        }
        let batch_input = cx.new(|cx| TextareaState::new(window, cx));
        cx.subscribe(&batch_input, |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) && this.dict.batch_request.is_none() {
                let text = input.read(cx).value().to_string();
                this.prepare_batch_preview(text, cx);
                cx.notify();
            }
        })
        .detach();
        self.batch_input = Some(batch_input);
    }
    pub(super) fn sync_placeholders(
        &self,
        english: bool,
        window: &mut Window,
        cx: &mut Context<Settings>,
    ) {
        let search_placeholder = if english {
            "Search terms or aliases…"
        } else {
            "搜索词条或别名…"
        };
        if let Some(search) = &self.search {
            search.update(cx, |input, cx| {
                input.set_placeholder(search_placeholder, window, cx)
            });
        }
        let batch_placeholder = if english {
            "One term per line. Optional aliases after ':'\nKubernetes\nVocal More: vocal more, vocalmore"
        } else {
            "每行一条词条，可选用冒号填写误识别别名：\nKubernetes\n阿里云百炼: 阿里云白练, 阿里百炼"
        };
        if let Some(input) = &self.batch_input {
            input.update(cx, |input, cx| {
                input.set_placeholder(batch_placeholder, window, cx)
            });
        }
    }
}

#[cfg(feature = "ui-test")]
impl State {
    pub(super) fn testing_term_editor_ids(&self) -> Option<(ElementId, ElementId)> {
        let editor = self.term_editor.as_ref()?;
        Some((
            ("input", editor.term.entity_id()).into(),
            ("input", editor.aliases.entity_id()).into(),
        ))
    }

    pub(super) fn testing_batch_input_id(&self) -> ElementId {
        (
            "input",
            self.batch_input.as_ref().expect("batch editor").entity_id(),
        )
            .into()
    }

    pub(super) fn testing_review_editor_ids(&self) -> Option<(ElementId, ElementId)> {
        let editor = self.review_editor.as_ref()?;
        Some((
            ("input", editor.term.entity_id()).into(),
            ("input", editor.aliases.entity_id()).into(),
        ))
    }
}

pub(super) fn parse_batch_lines(text: &str) -> BatchEntries {
    // Match the backend's identity rules: trim surrounding whitespace and
    // retain case. Keep the first occurrence's order for terms and aliases.
    let mut positions = HashMap::<&str, usize>::new();
    let mut entries = Vec::<(&str, Vec<&str>, HashSet<&str>)>::new();
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (term, aliases) = split_batch_line(line);
        let term = term.trim();
        if term.is_empty() {
            continue;
        }
        let position = *positions.entry(term).or_insert_with(|| {
            let position = entries.len();
            entries.push((term, Vec::new(), HashSet::new()));
            position
        });
        let (_, ordered, seen) = &mut entries[position];
        for alias in aliases
            .into_iter()
            .flat_map(|value| value.split([',', '，', '、', ';', '；']))
            .map(str::trim)
            .filter(|alias| !alias.is_empty() && *alias != term)
        {
            if seen.insert(alias) {
                ordered.push(alias);
            }
        }
    }
    entries
        .into_iter()
        .map(|(term, aliases, _)| {
            (
                term.to_owned(),
                aliases.into_iter().map(str::to_owned).collect(),
            )
        })
        .collect()
}

fn split_batch_line(line: &str) -> (&str, Option<&str>) {
    let mut best: Option<(usize, usize)> = None;
    for sep in ["\t", "：", ":"] {
        if let Some(pos) = line.find(sep) {
            let candidate = (pos, sep.len());
            if best.is_none_or(|(best_pos, _)| pos < best_pos) {
                best = Some(candidate);
            }
        }
    }
    if let Some((pos, len)) = best {
        (&line[..pos], Some(&line[pos + len..]))
    } else {
        (line, None)
    }
}

pub(super) fn remove_alias_from_csv(raw: &str, target: &str) -> String {
    raw.split([',', '，', '\n'])
        .map(str::trim)
        .filter(|alias| !alias.is_empty() && *alias != target)
        .collect::<Vec<_>>()
        .join(", ")
}

pub(super) fn merge_excluded_ids(current_input: &str, toggle_bundle_id: &str) -> Vec<String> {
    let mut items: Vec<String> = Vec::new();
    for piece in current_input
        .split([',', '，', '\n'])
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if !items.iter().any(|existing| existing == piece) {
            items.push(piece.to_owned());
            if items.len() == 100 {
                break;
            }
        }
    }
    if let Some(pos) = items.iter().position(|item| item == toggle_bundle_id) {
        items.remove(pos);
    } else if items.len() < 100 {
        items.push(toggle_bundle_id.to_owned());
    }
    items
}

pub(super) fn preset_label(bundle_id: &str, english: bool) -> Option<&'static str> {
    PRIVACY_PRESETS
        .iter()
        .find(|(id, _, _)| *id == bundle_id)
        .map(|(_, zh, en)| if english { *en } else { *zh })
}

fn entry_aliases(entry: &Value) -> Vec<String> {
    entry["aliases"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn is_actionable_review(record: &Value) -> bool {
    record["status"].as_str() == Some("review")
        && record["term"]
            .as_str()
            .is_some_and(|term| !term.trim().is_empty())
}

fn is_applied_record(record: &Value) -> bool {
    matches!(record["status"].as_str(), Some("applied" | "approved"))
}

fn is_clearable_history_record(record: &Value) -> bool {
    matches!(
        record["status"].as_str(),
        Some("ignored" | "reverted" | "failed")
    )
}

impl Settings {
    pub(super) fn rebuild_dictionary_index(&mut self) {
        self.dict.entries_revision += 1;
        if self.dict.search.is_some() {
            self.refresh_dictionary_terms();
            self.refresh_dictionary_preview();
        }
    }

    fn dictionary_index(&mut self) -> &Arc<DictionaryIndex> {
        let entries = self.snapshot["dictionary"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        self.dict.index_for_entries(entries)
    }

    pub(super) fn refresh_dictionary_terms(&mut self) {
        self.dictionary_index();
        let dict = &mut self.dict;
        let search = &dict.index.as_ref().unwrap().1.search;
        dict.term_indices.clear();
        dict.term_indices
            .extend(
                search
                    .iter()
                    .enumerate()
                    .filter_map(|(index, (term, aliases))| {
                        (dict.term_query.is_empty()
                            || term.contains(&dict.term_query)
                            || aliases.iter().any(|alias| alias.contains(&dict.term_query)))
                        .then_some(index)
                    }),
            );
        if dict.sort_alpha {
            dict.term_indices
                .sort_by(|&a, &b| search[a].0.cmp(&search[b].0));
        }
    }

    fn clear_dictionary_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(search) = &self.dict.search {
            search.update(cx, |input, cx| input.set_value("", window, cx));
        }
        self.dict.term_query.clear();
        self.dict.terms_page.reset();
        self.refresh_dictionary_terms();
        cx.notify();
    }

    pub(super) fn refresh_dictionary_suggestions(&mut self) {
        let dict = &mut self.dict;
        dict.review_records.clear();
        dict.applied_records.clear();
        dict.history_records.clear();
        dict.clearable_count = 0;
        if let Some(records) = self.snapshot["dictionary_learning_records"].as_array() {
            for (index, record) in records.iter().enumerate() {
                let group = if is_actionable_review(record) {
                    &mut dict.review_records
                } else if is_applied_record(record) {
                    &mut dict.applied_records
                } else {
                    &mut dict.history_records
                };
                group.push(index);
                dict.clearable_count += usize::from(is_clearable_history_record(record));
            }
        }
    }

    pub(super) fn pending_learning_count(&self) -> usize {
        self.dict.review_records.len()
    }

    fn refresh_dictionary_preview(&mut self) {
        if !self.dict.batch_entries.is_empty() {
            self.dict.batch_counts = self
                .dict
                .index
                .as_ref()
                .unwrap()
                .1
                .preview(&self.dict.batch_entries);
        }
    }

    fn prepare_batch_preview(&mut self, text: String, cx: &mut Context<Self>) {
        self.dict.batch_revision += 1;
        self.dict.batch_preview_task = None;
        self.dict.batch_entries.clear();
        self.dict.batch_counts = (0, 0);
        let index = self.dictionary_index().clone();
        if text.len() <= 4096 {
            self.dict.batch_entries = parse_batch_lines(&text);
            self.dict.batch_counts = index.preview(&self.dict.batch_entries);
            return;
        }
        let draft_revision = self.dict.batch_revision;
        let entries_revision = self.dict.entries_revision;
        self.dict.batch_preview_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(90))
                .await;
            let (entries, counts) = cx
                .background_executor()
                .spawn(async move {
                    let entries = parse_batch_lines(&text);
                    let counts = index.preview(&entries);
                    (entries, counts)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.closed || this.dict.batch_revision != draft_revision {
                    return;
                }
                this.dict.batch_entries = entries;
                if entries_revision == this.dict.entries_revision {
                    this.dict.batch_counts = counts;
                } else {
                    this.refresh_dictionary_preview();
                }
                this.dict.batch_preview_task = None;
                cx.notify();
            });
        }));
    }

    fn submit_batch_import(&mut self, cx: &mut Context<Self>) {
        if self.dict.batch_request.is_some() {
            return;
        }
        match request_batch_import(&self.commands, &self.dict.batch_entries) {
            Ok(Some(request)) => {
                self.pending.insert(request, BATCH_IMPORT_ACTION.into());
                self.dict.batch_request = Some(request);
            }
            Ok(None) => return,
            Err(error) => self.error = Some(error.to_string()),
        }
        cx.notify();
    }

    pub(super) fn show_dictionary_notice(
        &mut self,
        message: impl Into<String>,
        tone: Tone,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dict.notice_epoch = self.dict.notice_epoch.wrapping_add(1);
        let epoch = self.dict.notice_epoch;
        self.dict.notice = Some((message.into(), tone, epoch));
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(4)).await;
            _ = this.update_in(cx, |this, _, cx| {
                if this
                    .dict
                    .notice
                    .as_ref()
                    .is_some_and(|(_, _, current)| *current == epoch)
                {
                    this.dict.notice = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn start_dictionary_undo(
        &mut self,
        removed: Vec<Value>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(first_term) = removed.first().and_then(|item| item["term"].as_str()) else {
            return;
        };
        let label = first_term.to_owned();
        self.dict.undo_epoch = self.dict.undo_epoch.wrapping_add(1);
        let epoch = self.dict.undo_epoch;
        self.dict.undo_deleted = Some(DeletedTermUndo {
            removed,
            label,
            epoch,
            pending_restore_id: None,
        });
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(8)).await;
            _ = this.update_in(cx, |this, _, cx| {
                if this
                    .dict
                    .undo_deleted
                    .as_ref()
                    .is_some_and(|undo| undo.epoch == epoch)
                {
                    this.dict.undo_deleted = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn submit_quick_add_term(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(term_input) = self.term.clone() else {
            return;
        };
        let aliases_input = self.aliases.clone().expect("dictionary aliases");
        let term = term_input.read(cx).value().trim().to_owned();
        if term.is_empty() {
            return;
        }
        let aliases = schema::list_from_text(&aliases_input.read(cx).value());
        if self.action(
            "addDictEntry",
            json!({"term": term, "aliases": aliases}),
            cx,
        ) == 0
        {
            return;
        }
        term_input.update(cx, |input, cx| input.set_value("", window, cx));
        aliases_input.update(cx, |input, cx| input.set_value("", window, cx));
    }

    fn begin_term_edit(
        &mut self,
        term_value: String,
        aliases_value: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let term_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(term_value.clone())
                .placeholder(self.text("标准词条", "Standard term"))
        });
        let aliases_text = aliases_value.join(", ");
        let aliases_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(aliases_text)
                .placeholder(self.text(
                    "误识别别名，逗号分隔（选填）",
                    "Misrecognition aliases, comma-separated",
                ))
        });
        cx.subscribe_in(
            &term_input,
            window,
            |this, _, event: &InputEvent, _, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.submit_term_edit(cx),
                _ => {}
            },
        )
        .detach();
        cx.subscribe_in(
            &aliases_input,
            window,
            |this, _, event: &InputEvent, _, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.submit_term_edit(cx),
                _ => {}
            },
        )
        .detach();
        self.dict.term_editor = Some(TermEditor {
            old_term: term_value,
            original_aliases: aliases_value,
            term: term_input,
            aliases: aliases_input,
            pending_request_id: None,
        });
        cx.notify();
    }

    fn submit_term_edit(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &self.dict.term_editor else {
            return;
        };
        if editor.pending_request_id.is_some() {
            return;
        }
        let new_term = editor.term.read(cx).value().trim().to_owned();
        if new_term.is_empty() {
            return;
        }
        let aliases = schema::list_from_text(&editor.aliases.read(cx).value());
        let old_term = editor.old_term.clone();
        let expected_aliases = editor.original_aliases.clone();
        let request = self.action(
            "updateDictEntry",
            json!({
                "old_term": old_term,
                "term": new_term,
                "aliases": aliases,
                "expected_aliases": expected_aliases,
            }),
            cx,
        );
        if request != 0
            && let Some(editor) = self.dict.term_editor.as_mut()
        {
            editor.pending_request_id = Some(request);
            cx.notify();
        }
    }

    fn begin_review_edit(
        &mut self,
        id: String,
        term_value: String,
        aliases_value: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let term_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(term_value)
                .placeholder(self.text("标准词条", "Standard term"))
        });
        let aliases_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(aliases_value)
                .placeholder(self.text(
                    "误识别别名，逗号分隔",
                    "Misrecognition aliases, comma-separated",
                ))
        });
        cx.subscribe_in(
            &term_input,
            window,
            |this, _, event: &InputEvent, _, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.submit_review_edit(cx),
                _ => {}
            },
        )
        .detach();
        cx.subscribe_in(
            &aliases_input,
            window,
            |this, _, event: &InputEvent, _, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.submit_review_edit(cx),
                _ => {}
            },
        )
        .detach();
        self.dict.review_editor = Some(ReviewEditor {
            id,
            term: term_input,
            aliases: aliases_input,
            pending_request_id: None,
        });
        cx.notify();
    }

    fn submit_review_edit(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &self.dict.review_editor else {
            return;
        };
        if editor.pending_request_id.is_some() {
            return;
        }
        let term = editor.term.read(cx).value().trim().to_owned();
        if term.is_empty() {
            return;
        }
        let aliases = schema::list_from_text(&editor.aliases.read(cx).value());
        let id = editor.id.clone();
        let request = self.action(
            "approveDictionaryLearning",
            json!({"id": id, "term": term, "aliases": aliases}),
            cx,
        );
        if request != 0
            && let Some(editor) = self.dict.review_editor.as_mut()
        {
            editor.pending_request_id = Some(request);
            cx.notify();
        }
    }

    fn toggle_excluded_bundle_id(
        &mut self,
        bundle_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current_draft = match self.controls.get("dictionary_learning.excluded_bundle_ids") {
            Some(Control::Input(input)) => input.read(cx).value().to_string(),
            _ => schema::display_value(get(
                self.config(),
                "dictionary_learning.excluded_bundle_ids",
            )),
        };
        let next = merge_excluded_ids(&current_draft, bundle_id);
        let formatted = next.join(", ");
        if let Some(Control::Input(input)) =
            self.controls.get("dictionary_learning.excluded_bundle_ids")
        {
            input.update(cx, |input, cx| input.set_value(formatted, window, cx));
        }
        self.set_config(
            "dictionary_learning.excluded_bundle_ids",
            json!(next),
            window,
            cx,
        );
    }

    fn current_excluded_ids(&self, cx: &Context<Self>) -> Vec<String> {
        let raw = match self.controls.get("dictionary_learning.excluded_bundle_ids") {
            Some(Control::Input(input)) => input.read(cx).value().to_string(),
            _ => schema::display_value(get(
                self.config(),
                "dictionary_learning.excluded_bundle_ids",
            )),
        };
        raw.split([',', '，', '\n'])
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .fold(Vec::new(), |mut list, item| {
                if list.len() < 100 && !list.iter().any(|existing| existing == item) {
                    list.push(item.to_owned());
                }
                list
            })
    }

    pub(super) fn on_dictionary_rpc_response(
        &mut self,
        request_id: u64,
        action: &str,
        result: &Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            "updateDictEntry" => {
                if self
                    .dict
                    .term_editor
                    .as_ref()
                    .is_some_and(|editor| editor.pending_request_id == Some(request_id))
                {
                    self.dict.term_editor = None;
                }
                let message = self.text("词条已更新", "Term updated").to_owned();
                self.show_dictionary_notice(message, Tone::Success, window, cx);
            }
            BATCH_IMPORT_ACTION => {
                if self
                    .dict
                    .batch_request
                    .take_if(|id| *id == request_id)
                    .is_none()
                {
                    return;
                }
                let added = result["summary"]["added_terms"].as_u64().unwrap_or(0);
                let updated = result["summary"]["updated_terms"].as_u64().unwrap_or(0);
                self.dict.batch_open = false;
                self.dict.batch_entries.clear();
                self.dict.batch_counts = (0, 0);
                if let Some(input) = &self.dict.batch_input {
                    input.update(cx, |input, cx| input.set_value("", window, cx));
                }
                let message = if self.english() {
                    format!("Imported {added} new, updated {updated}")
                } else {
                    format!("已导入 {added} 条新词，更新 {updated} 条已有词条")
                };
                self.show_dictionary_notice(message, Tone::Success, window, cx);
            }
            "removeDictEntry" => {
                if let Some(removed) = result["removed"].as_array()
                    && !removed.is_empty()
                {
                    if let Some(editor) = &self.dict.term_editor
                        && removed
                            .iter()
                            .any(|item| item["term"].as_str() == Some(editor.old_term.as_str()))
                    {
                        self.dict.term_editor = None;
                    }
                    self.start_dictionary_undo(removed.clone(), window, cx);
                }
            }
            "restoreDictEntries" => {
                if self
                    .dict
                    .undo_deleted
                    .as_ref()
                    .is_some_and(|undo| undo.pending_restore_id == Some(request_id))
                {
                    self.dict.undo_deleted = None;
                }
                let message = self
                    .text("已恢复词条与别名", "Restored term and aliases")
                    .to_owned();
                self.show_dictionary_notice(message, Tone::Success, window, cx);
            }
            "reloadDict" => {
                let count = result["count"].as_u64().unwrap_or(0);
                let message = if self.english() {
                    format!("Reloaded {count} terms from dictionary.yaml")
                } else {
                    format!("已从本地文件重新加载 {count} 条词条")
                };
                self.show_dictionary_notice(message, Tone::Success, window, cx);
            }
            "approveDictionaryLearning" => {
                let ok = result["ok"] == true;
                if let Some(editor) = self.dict.review_editor.as_mut()
                    && editor.pending_request_id == Some(request_id)
                {
                    if ok {
                        self.dict.review_editor = None;
                    } else {
                        editor.pending_request_id = None;
                    }
                }
                if ok {
                    let message = self
                        .text("已加入个人词典", "Added to dictionary")
                        .to_owned();
                    self.show_dictionary_notice(message, Tone::Success, window, cx);
                } else {
                    let message = self
                        .text(
                            "该建议已处理或已失效，请刷新列表",
                            "This suggestion is no longer pending review",
                        )
                        .to_owned();
                    self.show_dictionary_notice(message, Tone::Warning, window, cx);
                }
            }
            "rejectAllDictionaryLearning" => {
                let rejected = result["rejected"].as_u64().unwrap_or(0);
                if self.dict.review_editor.is_some() && rejected > 0 {
                    self.dict.review_editor = None;
                }
                let message = if self.english() {
                    format!("Ignored {rejected} pending suggestions")
                } else {
                    format!("已忽略 {rejected} 条待审核建议")
                };
                self.show_dictionary_notice(message, Tone::Success, window, cx);
            }
            "clearDictionaryLearningHistory" => {
                let cleared = result["cleared"].as_u64().unwrap_or(0);
                let message = if self.english() {
                    format!("Cleared {cleared} history records")
                } else {
                    format!("已清理 {cleared} 条历史记录")
                };
                self.show_dictionary_notice(message, Tone::Success, window, cx);
            }
            _ => {}
        }
    }

    pub(super) fn on_dictionary_rpc_error(&mut self, request_id: u64, action: Option<&str>) {
        self.dict.batch_request.take_if(|id| *id == request_id);

        if let Some(editor) = self.dict.term_editor.as_mut()
            && (editor.pending_request_id == Some(request_id) || action == Some("updateDictEntry"))
        {
            editor.pending_request_id = None;
        }
        if let Some(editor) = self.dict.review_editor.as_mut()
            && (editor.pending_request_id == Some(request_id)
                || action == Some("approveDictionaryLearning"))
        {
            editor.pending_request_id = None;
        }
        if let Some(undo) = self.dict.undo_deleted.as_mut()
            && (undo.pending_restore_id == Some(request_id) || action == Some("restoreDictEntries"))
        {
            undo.pending_restore_id = None;
        }
    }

    pub(super) fn dictionary_page(&self, cx: &mut Context<Self>) -> Div {
        let entries = self.array("dictionary");
        let review_count = self.dict.review_records.len();
        let excluded_count = self.current_excluded_ids(cx).len();
        let learning_on = get(self.config(), "dictionary_learning.enabled") == true;
        let auto_paste_on = get(self.config(), "auto_paste") != false;
        let api_key_set = get(self.config(), "_api_key_set") == true;
        let accessibility_missing = self
            .array("environment_checks")
            .iter()
            .any(|check| check["key"] == "accessibility" && check["status"] == "error");
        let applied_count = self.dict.applied_records.len();

        let (top_tone, top_subtitle, show_ax_button) = if !learning_on {
            (
                Tone::Neutral,
                self.text(
                    "本地观察粘贴后的手动修正，自动跳过密码框与隐私排除应用。",
                    "Observes local post-paste edits; skips password fields and excluded apps.",
                )
                .to_owned(),
                false,
            )
        } else if !api_key_set {
            (
                Tone::Warning,
                self.text(
                    "尚未配置 DashScope API Key，自动学习暂不会运行。",
                    "DashScope API key is not configured; automatic learning is paused.",
                )
                .to_owned(),
                false,
            )
        } else if !auto_paste_on {
            (
                Tone::Warning,
                self.text(
                    "自动粘贴已关闭；开启自动粘贴后才会观察粘贴后的手动修正。",
                    "Auto-paste is off; enable auto-paste to observe post-paste edits.",
                )
                .to_owned(),
                false,
            )
        } else if accessibility_missing {
            (
                Tone::Warning,
                self.text(
                    "需授予辅助功能权限才能观察粘贴后的手动修正。",
                    "Accessibility permission is required to observe post-paste edits.",
                )
                .to_owned(),
                true,
            )
        } else {
            let summary = if applied_count > 0 || review_count > 0 {
                if self.english() {
                    format!(
                        "Active · {applied_count} learned, {review_count} waiting for review. Skips password fields & excluded apps."
                    )
                } else {
                    format!(
                        "运行中 · 已学 {applied_count} 条，{review_count} 条待审核；自动跳过密码框与排除应用。"
                    )
                }
            } else {
                self.text(
                    "运行中 · 本地观察粘贴后的手动修正，同音与格式纠错自动生效，自动跳过密码框。",
                    "Active · Observes post-paste edits locally; phonetic & formatting fixes apply automatically.",
                )
                .to_owned()
            };
            (Tone::Success, summary, false)
        };

        // 1. Compact shared Auto-Learning control strip
        let top_bar =
            card(cx).py_2p5().px_4().gap_0().child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .justify_between()
                    .items_center()
                    .gap_3()
                    .when(self.narrow, |row| row.flex_col().items_start().gap_2())
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(status_dot(top_tone, cx))
                                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(
                                        self.text("启用自动学习", "Enable automatic learning"),
                                    )),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .whitespace_normal()
                                    .text_color(if matches!(top_tone, Tone::Warning) {
                                        cx.theme().warning
                                    } else {
                                        cx.theme().muted_foreground
                                    })
                                    .child(top_subtitle),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap_2()
                            .when(show_ax_button, |row| {
                                row.child(
                                    Button::new("dict-learning-open-accessibility")
                                        .xsmall()
                                        .label(self.text("前往授权", "Grant access"))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.action("openAccessibilitySettings", json!({}), cx);
                                        })),
                                )
                            })
                            .child(
                                Switch::new("dictionary_learning.enabled")
                                    .accessibility_label(
                                        self.text("自动学习词典", "Automatic dictionary learning"),
                                    )
                                    .checked(learning_on)
                                    .on_change(cx.listener(|this, checked, window, cx| {
                                        this.set_config(
                                            "dictionary_learning.enabled",
                                            json!(checked),
                                            window,
                                            cx,
                                        )
                                    })),
                            ),
                    ),
            );

        // 2. Segmented control bar (Terms / Suggestions / Privacy & File)
        let segment = |id: &'static str,
                       tab: DictionaryTab,
                       label: String,
                       count_badge: Option<(String, Tone)>,
                       cx: &mut Context<Self>| {
            let active = self.dict.sub_tab == tab;
            let mut inner = h_flex().items_center().justify_center().gap_1p5().child(
                div()
                    .text_xs()
                    .font_weight(if active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .child(label),
            );
            if let Some((text, tone)) = count_badge {
                inner = inner.child(badge(text, tone, cx));
            }
            Button::new(id)
                .small()
                .ghost()
                .flex_1()
                .rounded(cx.theme().radius)
                .selected(active)
                .when(active, |button| {
                    button
                        .bg(cx.theme().group_box)
                        .border_1()
                        .border_color(cx.theme().border)
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.dict.sub_tab = tab;
                    cx.notify();
                }))
                .child(inner)
        };

        let segmented_bar = h_flex()
            .w_full()
            .min_w_0()
            .p_1()
            .gap_1()
            .rounded(cx.theme().radius_lg)
            .bg(cx.theme().secondary.opacity(0.65))
            .border_1()
            .border_color(cx.theme().border.opacity(0.75))
            .child(segment(
                "dict-tab-terms",
                DictionaryTab::Terms,
                format!("{} · {}", self.text("词条库", "Terms"), entries.len()),
                None,
                cx,
            ))
            .child(segment(
                "dict-tab-suggestions",
                DictionaryTab::Suggestions,
                self.text("学习建议", "Suggestions").to_owned(),
                if review_count > 0 {
                    Some((format!("{review_count}"), Tone::Primary))
                } else {
                    None
                },
                cx,
            ))
            .child(segment(
                "dict-tab-privacy",
                DictionaryTab::Privacy,
                if excluded_count > 0 {
                    format!(
                        "{} · {}",
                        self.text("隐私与文件", "Privacy & File"),
                        excluded_count
                    )
                } else {
                    self.text("隐私与文件", "Privacy & File").to_owned()
                },
                None,
                cx,
            ));

        let mut page = v_flex()
            .w_full()
            .min_w_0()
            .gap_3()
            .child(titled(
                self.text("自动学习词典", "Automatic Dictionary Learning"),
                top_bar,
                cx,
            ))
            .child(segmented_bar);

        if let Some((message, tone, _)) = &self.dict.notice {
            page = page.child(banner(message.clone(), *tone, cx));
        }

        let body = match self.dict.sub_tab {
            DictionaryTab::Terms => self.dictionary_terms_view(cx),
            DictionaryTab::Suggestions => self.dictionary_suggestions_view(cx),
            DictionaryTab::Privacy => self.dictionary_privacy_view(cx),
        };

        page.child(body)
    }

    fn dictionary_terms_view(&self, cx: &mut Context<Self>) -> Div {
        let entries = self.array("dictionary");
        let search = self.dict.search.as_ref().expect("dictionary search");
        let query_raw = search.read(cx).value();
        let term_input = self.term.as_ref().expect("dictionary term");
        let aliases_input = self.aliases.as_ref().expect("dictionary aliases");
        let draft = term_input.read(cx).value();
        let draft_term = draft.trim();
        let draft_exists = self
            .dict
            .index
            .as_ref()
            .is_some_and(|(_, index)| index.exact.contains_key(draft_term));

        // Toolbar: search + sort + batch toggle
        let mut search_box = h_flex().flex_1().min_w_0().items_center().gap_1p5().child(
            div().flex_1().min_w_0().child(
                Input::new(search)
                    .id("dictionary-search")
                    .aria_label(self.text("搜索词条或别名", "Search terms or aliases")),
            ),
        );
        if !query_raw.is_empty() {
            search_box = search_box.child(
                Button::new("dictionary-search-clear")
                    .xsmall()
                    .ghost()
                    .icon(IconName::X)
                    .accessibility_label(self.text("清除搜索", "Clear search"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.clear_dictionary_search(window, cx);
                    })),
            );
        }

        let toolbar = h_flex()
            .w_full()
            .min_w_0()
            .gap_2()
            .items_center()
            .when(self.narrow, |row| row.flex_col().items_stretch())
            .child(search_box)
            .child(
                h_flex()
                    .gap_1p5()
                    .flex_shrink_0()
                    .child(
                        Button::new("dictionary-sort")
                            .small()
                            .ghost()
                            .icon(IconName::ArrowUpDown)
                            .selected(self.dict.sort_alpha)
                            .label(if self.dict.sort_alpha {
                                self.text("A-Z", "A-Z")
                            } else {
                                self.text("默认顺序", "Default order")
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.dict.sort_alpha = !this.dict.sort_alpha;
                                this.dict.terms_page.reset();
                                this.refresh_dictionary_terms();
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("dictionary-batch-toggle")
                            .small()
                            .icon(IconName::ListPlus)
                            .selected(self.dict.batch_open)
                            .label(self.text("批量添加", "Batch add"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.dict.batch_open = !this.dict.batch_open;
                                if this.dict.batch_open {
                                    this.dict.ensure_batch_input(window, cx);
                                    this.dict.sync_placeholders(this.english(), window, cx);
                                }
                                cx.notify();
                            })),
                    ),
            );

        // Compact inline Quick-Add strip (no nested heavy box, Enter submits)
        let quick_add_row = h_flex()
            .w_full()
            .min_w_0()
            .gap_2()
            .items_center()
            .when(self.narrow, |row| row.flex_col().items_stretch())
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(term_input)
                        .id("dictionary-term")
                        .aria_label(self.text("标准词条", "Standard term")),
                ),
            )
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(aliases_input)
                        .id("dictionary-aliases")
                        .aria_label(self.text("误识别别名，逗号分隔", "Aliases, comma-separated")),
                ),
            )
            .child(
                Button::new("add-term")
                    .small()
                    .primary()
                    .icon(IconName::Plus)
                    .disabled(draft_term.is_empty())
                    .label(if draft_exists {
                        self.text("追加别名", "Merge aliases")
                    } else {
                        self.text("添加词条", "Add term")
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.submit_quick_add_term(window, cx);
                    })),
            );

        let mut quick_add = v_flex().w_full().min_w_0().gap_1p5().child(quick_add_row);
        if draft_exists {
            quick_add = quick_add.child(div().text_xs().text_color(cx.theme().primary).child(
                self.text(
                    "词条已存在：按回车或点击“追加别名”将合并新别名。",
                    "Term already exists: submitting will merge any new aliases.",
                ),
            ));
        }

        let mut container = v_flex().w_full().min_w_0().gap_3().child(toolbar);

        // Collapsible batch import card
        if self.dict.batch_open {
            let (new_count, updated_count) = self.dict.batch_counts;
            let total_parsed = self.dict.batch_entries.len();
            let importing = self.dict.batch_request.is_some();
            let over_limit = total_parsed > BATCH_RPC_LIMIT;
            let can_import = !importing && !over_limit && (new_count > 0 || updated_count > 0);
            let preview = if over_limit {
                self.text(
                    "每次最多批量导入 10,000 条词典记录",
                    "You can import up to 10,000 dictionary entries at a time.",
                )
                .into()
            } else if importing {
                self.text("正在导入…", "Importing…").into()
            } else if self.dict.batch_preview_task.is_some() {
                self.text("正在解析词条…", "Parsing terms…").into()
            } else if total_parsed == 0 {
                self.text(
                    "每行一条：纯词条或「标准词条: 别名1, 别名2」",
                    "One per line: term or 'Term: alias1, alias2'",
                )
                .to_owned()
            } else if self.english() {
                format!(
                    "Parsed {total_parsed} entries ({new_count} new, {updated_count} alias updates)"
                )
            } else {
                format!(
                    "已识别 {total_parsed} 条（{new_count} 条新增，{updated_count} 条追加别名）"
                )
            };
            let batch_card = card(cx)
                .gap_2()
                .child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .gap_2()
                        .flex_wrap()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(self.text("批量导入词条", "Batch Import Terms")),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(if over_limit {
                                    cx.theme().danger
                                } else {
                                    cx.theme().muted_foreground
                                })
                                .child(preview),
                        ),
                )
                .child(
                    Textarea::new(self.dict.batch_input.as_ref().expect("batch editor"))
                        .disabled(importing)
                        .aria_label(self.text("批量词条列表", "Batch terms list"))
                        .h(px(108.)),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("dictionary-batch-import")
                                .small()
                                .primary()
                                .disabled(!can_import)
                                .label(self.text("导入词条", "Import terms"))
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.submit_batch_import(cx)),
                                ),
                        )
                        .child(
                            Button::new("dictionary-batch-cancel")
                                .small()
                                .disabled(importing)
                                .ghost()
                                .label(self.text("取消", "Cancel"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.dict.batch_open = false;
                                    cx.notify();
                                })),
                        ),
                );
            container = container.child(batch_card);
        }

        // 8-second lossless undo banner after delete
        if let Some(undo) = &self.dict.undo_deleted {
            let undo_entries = undo.removed.clone();
            let undo_text = if self.english() {
                format!("Removed \"{}\". Restore within 8 seconds.", undo.label)
            } else {
                format!("已移除词条「{}」，8 秒内可一键原位恢复。", undo.label)
            };
            container = container.child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .px_3()
                    .py_2p5()
                    .rounded(cx.theme().radius)
                    .bg(cx.theme().yellow_light)
                    .border_1()
                    .border_color(cx.theme().yellow.opacity(0.4))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .whitespace_normal()
                            .child(undo_text),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .flex_shrink_0()
                            .child(
                                Button::new("dictionary-undo-delete")
                                    .xsmall()
                                    .primary()
                                    .disabled(undo.pending_restore_id.is_some())
                                    .label(self.text("撤销移除", "Undo remove"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let request = this.action(
                                            "restoreDictEntries",
                                            json!({"entries": undo_entries}),
                                            cx,
                                        );
                                        if request != 0
                                            && let Some(undo) = this.dict.undo_deleted.as_mut()
                                        {
                                            undo.pending_restore_id = Some(request);
                                            cx.notify();
                                        }
                                    })),
                            )
                            .child(
                                Button::new("dictionary-dismiss-undo")
                                    .xsmall()
                                    .ghost()
                                    .icon(IconName::X)
                                    .accessibility_label(self.text("关闭提示", "Dismiss"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.dict.undo_deleted = None;
                                        cx.notify();
                                    })),
                            ),
                    ),
            );
        }

        // Main Terms card: inline quick-add at top + filtered/sorted list below
        let mut terms_card = card(cx).gap_3().child(quick_add);

        let visible = &self.dict.term_indices;

        if entries.is_empty() {
            terms_card = terms_card.child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_1()
                    .pt_3()
                    .border_t_1()
                    .border_color(cx.theme().border.opacity(0.7))
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .child(self.text("还没有自定义词条", "No custom terms yet")),
                    )
                    .child(
                        div()
                            .text_xs()
                            .whitespace_normal()
                            .text_color(cx.theme().muted_foreground)
                            .child(self.text(
                                "在上方输入专有名词、人名或项目代号并按回车即可添加；误识别别名可留空，单独词条也能提升语音识别命中率。",
                                "Type a domain term, name, or acronym above and press Enter. Aliases are optional—standalone terms still boost recognition.",
                            )),
                    ),
            );
        } else if visible.is_empty() {
            let add_query = query_raw.trim().to_owned();
            let add_label = if self.english() {
                format!("Add \"{add_query}\"")
            } else {
                format!("添加「{add_query}」到词典")
            };
            terms_card = terms_card.child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .pt_3()
                    .border_t_1()
                    .border_color(cx.theme().border.opacity(0.7))
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(if self.english() {
                                format!("No matching terms for \"{add_query}\".")
                            } else {
                                format!("未找到匹配「{add_query}」的词条。")
                            }),
                    )
                    .child(
                        Button::new("dictionary-quick-add-search")
                            .xsmall()
                            .primary()
                            .icon(IconName::Plus)
                            .label(add_label)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this.action(
                                    "addDictEntry",
                                    json!({"term": add_query, "aliases": []}),
                                    cx,
                                ) != 0
                                {
                                    this.clear_dictionary_search(window, cx);
                                }
                            })),
                    ),
            );
        } else {
            let mut list = v_flex()
                .w_full()
                .min_w_0()
                .border_t_1()
                .border_color(cx.theme().border.opacity(0.7));

            let range = self.dict.terms_page.range(visible.len());
            for (row_idx, &orig_index) in (range.start..).zip(&visible[range.clone()]) {
                let entry = &entries[orig_index];
                let term = entry["term"].as_str().unwrap_or_default().to_owned();
                let aliases = entry_aliases(entry);
                let is_editing = self
                    .dict
                    .term_editor
                    .as_ref()
                    .is_some_and(|editor| editor.old_term == term);

                if is_editing && let Some(editor) = &self.dict.term_editor {
                    list = list.child(self.dictionary_term_editor_row(row_idx, editor, cx));
                    continue;
                }

                let edit_term = term.clone();
                let edit_aliases = aliases.clone();
                let remove_term = term.clone();
                let mut meta = h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(term));
                if aliases.is_empty() {
                    meta = meta.child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(self.text("热词提升", "Hotword")),
                    );
                } else {
                    meta = meta
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child("←"),
                        )
                        .children(
                            aliases
                                .into_iter()
                                .map(|alias| badge(alias, Tone::Neutral, cx)),
                        );
                }

                list = list.child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .justify_between()
                        .items_center()
                        .gap_3()
                        .py_2()
                        .when(row_idx > 0, |row| {
                            row.border_t_1()
                                .border_color(cx.theme().border.opacity(0.55))
                        })
                        .child(meta)
                        .child(
                            h_flex()
                                .gap_1()
                                .flex_shrink_0()
                                .child(
                                    Button::new(("edit-term", row_idx))
                                        .xsmall()
                                        .ghost()
                                        .icon(IconName::Pencil)
                                        .label(self.text("编辑", "Edit"))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.begin_term_edit(
                                                edit_term.clone(),
                                                edit_aliases.clone(),
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                                .child(
                                    Button::new(("remove-term", row_idx))
                                        .xsmall()
                                        .ghost()
                                        .label(self.text("移除", "Remove"))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.action(
                                                "removeDictEntry",
                                                json!({"term": remove_term}),
                                                cx,
                                            );
                                        })),
                                ),
                        ),
                );
            }
            list = list.child(self.list_navigation(
                range,
                visible.len(),
                "dictionary-terms-load-more",
                "dictionary-terms-previous-page",
                |this, start, forward| this.dict.terms_page.step(start, forward),
                cx,
            ));
            terms_card = terms_card.child(list);
        }

        container.child(terms_card)
    }

    fn dictionary_term_editor_row(
        &self,
        row_idx: usize,
        editor: &TermEditor,
        cx: &mut Context<Self>,
    ) -> Div {
        let busy = editor.pending_request_id.is_some();
        let term_draft = editor.term.read(cx).value().trim().to_owned();
        let aliases_draft = editor.aliases.read(cx).value().to_string();
        let parsed_aliases: Vec<String> = aliases_draft
            .split([',', '，', '\n'])
            .map(str::trim)
            .filter(|alias| !alias.is_empty() && *alias != term_draft.as_str())
            .fold(Vec::new(), |mut list, alias| {
                if !list.iter().any(|existing| existing == alias) {
                    list.push(alias.to_owned());
                }
                list
            });

        let mut form = v_flex()
            .w_full()
            .min_w_0()
            .gap_2()
            .my_1()
            .p_3()
            .rounded(cx.theme().radius)
            .bg(cx.theme().secondary.opacity(0.5))
            .border_1()
            .border_color(cx.theme().primary.opacity(0.35))
            .when(row_idx > 0, |row| row.mt_2())
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .when(self.narrow, |row| row.flex_col())
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(cx.theme().muted_foreground)
                                    .child(self.text("标准词条", "Standard term")),
                            )
                            .child(
                                Input::new(&editor.term)
                                    .aria_label(self.text("编辑标准词条", "Edit standard term"))
                                    .disabled(busy),
                            ),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(cx.theme().muted_foreground)
                                    .child(self.text(
                                        "误识别别名（逗号分隔）",
                                        "Aliases (comma-separated)",
                                    )),
                            )
                            .child(
                                Input::new(&editor.aliases)
                                    .aria_label(self.text("编辑别名", "Edit aliases"))
                                    .disabled(busy),
                            ),
                    ),
            );

        if !parsed_aliases.is_empty() {
            form =
                form.child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .gap_1p5()
                        .flex_wrap()
                        .items_center()
                        .children(parsed_aliases.into_iter().enumerate().map(
                            |(alias_idx, alias)| {
                                let remove_target = alias.clone();
                                h_flex()
                                    .items_center()
                                    .gap_1()
                                    .pl_2()
                                    .pr_1()
                                    .py_0p5()
                                    .rounded_full()
                                    .bg(cx.theme().group_box)
                                    .border_1()
                                    .border_color(cx.theme().border)
                                    .child(div().text_xs().child(alias))
                                    .child(
                                        Button::new(("dictionary-edit-remove-alias", alias_idx))
                                            .xsmall()
                                            .ghost()
                                            .icon(IconName::X)
                                            .disabled(busy)
                                            .accessibility_label(
                                                self.text("删除此别名", "Remove alias"),
                                            )
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                if let Some(editor) = &this.dict.term_editor {
                                                    let next = remove_alias_from_csv(
                                                        &editor.aliases.read(cx).value(),
                                                        &remove_target,
                                                    );
                                                    editor.aliases.update(cx, |input, cx| {
                                                        input.set_value(next, window, cx)
                                                    });
                                                    cx.notify();
                                                }
                                            })),
                                    )
                            },
                        )),
                );
        }

        form.child(
            h_flex()
                .gap_2()
                .child(
                    Button::new("dictionary-edit-save")
                        .xsmall()
                        .primary()
                        .disabled(busy || term_draft.is_empty())
                        .label(self.text("保存", "Save"))
                        .on_click(cx.listener(|this, _, _, cx| this.submit_term_edit(cx))),
                )
                .child(
                    Button::new("dictionary-edit-cancel")
                        .xsmall()
                        .ghost()
                        .disabled(busy)
                        .label(self.text("取消", "Cancel"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.dict.term_editor = None;
                            cx.notify();
                        })),
                ),
        )
    }

    fn dictionary_suggestions_view(&self, cx: &mut Context<Self>) -> Div {
        let records = self.array("dictionary_learning_records");
        let learning_on = get(self.config(), "dictionary_learning.enabled") == true;
        let review_records = &self.dict.review_records;
        let applied_records = &self.dict.applied_records;
        let history_records = &self.dict.history_records;
        let clearable_count = self.dict.clearable_count;
        let active_filter = if self.dict.learning_filter_explicit {
            self.dict.learning_filter
        } else if !review_records.is_empty() {
            LearningFilter::Review
        } else if !applied_records.is_empty() {
            LearningFilter::Applied
        } else {
            LearningFilter::Review
        };

        let mut filter_bar = h_flex()
            .w_full()
            .min_w_0()
            .justify_between()
            .items_center()
            .gap_2()
            .flex_wrap()
            .child(
                h_flex()
                    .gap_1()
                    .flex_wrap()
                    .child(
                        Button::new("dict-learning-review")
                            .small()
                            .ghost()
                            .selected(active_filter == LearningFilter::Review)
                            .label(format!(
                                "{} ({})",
                                self.text("待审核", "Needs review"),
                                review_records.len()
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.dict.learning_filter = LearningFilter::Review;
                                this.dict.suggestions_page.reset();
                                this.dict.learning_filter_explicit = true;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("dict-learning-applied")
                            .small()
                            .ghost()
                            .selected(active_filter == LearningFilter::Applied)
                            .label(format!(
                                "{} ({})",
                                self.text("已加入", "Added"),
                                applied_records.len()
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.dict.learning_filter = LearningFilter::Applied;
                                this.dict.suggestions_page.reset();
                                this.dict.learning_filter_explicit = true;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("dict-learning-history")
                            .small()
                            .ghost()
                            .selected(active_filter == LearningFilter::History)
                            .label(format!(
                                "{} ({})",
                                self.text("处理中与历史", "Activity & History"),
                                history_records.len()
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.dict.learning_filter = LearningFilter::History;
                                this.dict.suggestions_page.reset();
                                this.dict.learning_filter_explicit = true;
                                cx.notify();
                            })),
                    ),
            );

        if active_filter == LearningFilter::Review && review_records.len() >= 2 {
            let review_ids: Vec<String> = review_records
                .iter()
                .filter_map(|&index| records[index]["id"].as_str().map(str::to_owned))
                .collect();
            filter_bar = filter_bar.child(
                Button::new("dict-learning-reject-all")
                    .xsmall()
                    .ghost()
                    .label(self.text("全部忽略", "Ignore all"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.action(
                            "rejectAllDictionaryLearning",
                            json!({"ids": review_ids}),
                            cx,
                        );
                    })),
            );
        } else if active_filter == LearningFilter::History && clearable_count > 0 {
            filter_bar = filter_bar.child(
                Button::new("dict-learning-clear-history")
                    .xsmall()
                    .icon(IconName::Trash)
                    .label(self.text("清理历史记录", "Clear history"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.action("clearDictionaryLearningHistory", json!({}), cx);
                    })),
            );
        }

        let selected_rows = match active_filter {
            LearningFilter::Review => review_records,
            LearningFilter::Applied => applied_records,
            LearningFilter::History => history_records,
        };

        let mut list_card = card(cx).gap_2();
        if selected_rows.is_empty() {
            let (title, hint) = match active_filter {
                LearningFilter::Review => {
                    if !learning_on {
                        (
                            self.text("自动学习未开启", "Automatic learning is off"),
                            self.text(
                                "开启上方“自动学习词典”后，系统会在你手动修正粘贴结果时自动识别专有名词建议。",
                                "Turn on Automatic dictionary learning above to capture reusable terms from your post-paste edits.",
                            ),
                        )
                    } else {
                        (
                            self.text("暂无待审核建议", "No suggestions waiting for review"),
                            self.text(
                                "系统会在本机观察你的手动修正，高置信同音词会自动生效，需要确认的候选项会出现在这里。",
                                "Local post-paste corrections are observed quietly; clear matches apply automatically and ambiguous ones appear here.",
                            ),
                        )
                    }
                }
                LearningFilter::Applied => (
                    self.text("还没有已加入的学习记录", "No learned entries added yet"),
                    self.text(
                        "自动生效或你手动确认的词条都会显示在这里，并支持随时一键撤销。",
                        "Terms added automatically or approved manually will appear here with one-click undo.",
                    ),
                ),
                LearningFilter::History => (
                    self.text("暂无历史记录", "No activity or history records"),
                    self.text(
                        "被本地规则忽略、已撤销或处理失败的记录会归档在这里，不会干扰词条库。",
                        "Ignored, undone, or failed learning attempts are kept here out of your main term list.",
                    ),
                ),
            };
            list_card = list_card
                .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(title))
                .child(
                    div()
                        .text_xs()
                        .whitespace_normal()
                        .text_color(cx.theme().muted_foreground)
                        .child(hint),
                );
        } else {
            let now = std::time::SystemTime::now();
            let range = self.dict.suggestions_page.range(selected_rows.len());
            for (row_idx, &orig_index) in (range.start..).zip(&selected_rows[range.clone()]) {
                let record = &records[orig_index];
                let id = record["id"].as_str().unwrap_or_default().to_owned();
                let term = record["term"]
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .to_owned();
                let aliases = schema::display_value(&record["aliases"]);
                let status = record["status"].as_str().unwrap_or("pending");
                let reason_code = record["reason_code"].as_str().unwrap_or_default();
                let term_type = record["term_type"].as_str().unwrap_or_default();
                let app_name = record["app_name"].as_str().unwrap_or_default().trim();
                let confirmation_count = record["confirmation_count"].as_u64().unwrap_or(0);
                let conflict_target = record["conflict_target"]
                    .as_str()
                    .unwrap_or_default()
                    .trim();
                let error_text = record["error"]
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .to_owned();
                let apply_origin = record["apply_origin"].as_str().unwrap_or("automatic");
                let time_label = readable_unix_timestamp(
                    record["created_at"].as_f64().unwrap_or_default(),
                    now,
                    self.english(),
                );
                let (status_label, status_tone) = localized_learning_status(status, self.english());

                let mut header = h_flex().items_center().gap_1p5().flex_wrap();
                if !term.is_empty() {
                    if !aliases.is_empty() {
                        header = header
                            .child(badge(aliases.clone(), Tone::Neutral, cx))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child("→"),
                            );
                    }
                    header = header.child(badge(
                        term.clone(),
                        if status == "review" {
                            Tone::Primary
                        } else if is_applied_record(record) {
                            Tone::Success
                        } else {
                            Tone::Neutral
                        },
                        cx,
                    ));
                }
                if let Some(type_label) = localized_learning_term_type(term_type, self.english()) {
                    header = header.child(badge(type_label, Tone::Neutral, cx));
                }
                header = header.child(badge(status_label, status_tone, cx));
                if is_applied_record(record) {
                    header = header.child(badge(
                        if apply_origin == "review" {
                            self.text("手动确认", "Manual")
                        } else {
                            self.text("自动加入", "Auto")
                        },
                        Tone::Neutral,
                        cx,
                    ));
                }

                let mut details = Vec::new();
                if status == "review"
                    && reason_code == "awaiting_independent_correction"
                    && confirmation_count > 0
                {
                    details.push(if self.english() {
                        format!(
                            "Observed {confirmation_count}/2 times; approve now or wait for another matching edit"
                        )
                    } else {
                        format!("已观察 {confirmation_count}/2 次；可手动立即加入，或在下次同类修正后自动加入")
                    });
                } else if status == "review"
                    && reason_code == "conflicting_corrections"
                    && !conflict_target.is_empty()
                {
                    details.push(if self.english() {
                        format!("Alias previously mapped to \"{conflict_target}\"; review needed")
                    } else {
                        format!("该别名曾对应「{conflict_target}」，需人工确认")
                    });
                } else if let Some(reason) = localized_learning_reason(reason_code, self.english())
                {
                    details.push(reason.to_owned());
                }
                if !app_name.is_empty() {
                    details.push(if self.english() {
                        format!("from {app_name}")
                    } else {
                        format!("来自 {app_name}")
                    });
                }
                if !error_text.is_empty() && status == "failed" {
                    details.push(error_text);
                }
                if time_label != "—" {
                    details.push(time_label);
                }

                let mut row_actions = h_flex().gap_1p5().flex_shrink_0();
                if is_actionable_review(record) {
                    let approve_id = id.clone();
                    let edit_id = id.clone();
                    let edit_term = term.clone();
                    let edit_aliases = aliases.clone();
                    let reject_id = id.clone();
                    row_actions = row_actions
                        .child(
                            Button::new(("approveDictionaryLearning", orig_index))
                                .xsmall()
                                .primary()
                                .label(self.text("加入词典", "Approve"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.action(
                                        "approveDictionaryLearning",
                                        json!({"id": approve_id}),
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            Button::new(("editDictionaryLearning", orig_index))
                                .xsmall()
                                .label(self.text("编辑后加入", "Edit & Add"))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.begin_review_edit(
                                        edit_id.clone(),
                                        edit_term.clone(),
                                        edit_aliases.clone(),
                                        window,
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            Button::new(("rejectDictionaryLearning", orig_index))
                                .xsmall()
                                .ghost()
                                .label(self.text("忽略", "Ignore"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.action(
                                        "rejectDictionaryLearning",
                                        json!({"id": reject_id}),
                                        cx,
                                    );
                                })),
                        );
                } else if is_applied_record(record) {
                    let undo_id = id.clone();
                    row_actions = row_actions.child(
                        Button::new(("undoDictionaryLearning", orig_index))
                            .xsmall()
                            .label(self.text("撤销学习", "Undo"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.action("undoDictionaryLearning", json!({"id": undo_id}), cx);
                            })),
                    );
                }

                let mut row_block = v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .py_2()
                    .when(row_idx > 0, |row| {
                        row.border_t_1()
                            .border_color(cx.theme().border.opacity(0.6))
                    })
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .justify_between()
                            .items_center()
                            .gap_3()
                            .flex_wrap()
                            .child(v_flex().flex_1().min_w_0().gap_1().child(header).when(
                                !details.is_empty(),
                                |col| {
                                    col.child(
                                        div()
                                            .text_xs()
                                            .whitespace_normal()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(details.join(" · ")),
                                    )
                                },
                            ))
                            .child(row_actions),
                    );

                if let Some(editor) = &self.dict.review_editor
                    && editor.id == id
                {
                    let busy = editor.pending_request_id.is_some();
                    let can_save = !editor.term.read(cx).value().trim().is_empty();
                    row_block = row_block.child(
                        v_flex()
                            .w_full()
                            .min_w_0()
                            .gap_2()
                            .p_3()
                            .rounded(cx.theme().radius)
                            .bg(cx.theme().secondary.opacity(0.5))
                            .border_1()
                            .border_color(cx.theme().primary.opacity(0.35))
                            .child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .gap_2()
                                    .when(self.narrow, |row| row.flex_col())
                                    .child(
                                        div().flex_1().min_w_0().child(
                                            Input::new(&editor.term)
                                                .aria_label(
                                                    self.text("修订词条", "Edit suggested term"),
                                                )
                                                .disabled(busy),
                                        ),
                                    )
                                    .child(
                                        div().flex_1().min_w_0().child(
                                            Input::new(&editor.aliases)
                                                .aria_label(
                                                    self.text("修订别名", "Edit suggested aliases"),
                                                )
                                                .disabled(busy),
                                        ),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        Button::new("dict-review-edit-save")
                                            .xsmall()
                                            .primary()
                                            .disabled(busy || !can_save)
                                            .label(self.text("确认加入", "Confirm & Add"))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.submit_review_edit(cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("dict-review-edit-cancel")
                                            .xsmall()
                                            .ghost()
                                            .disabled(busy)
                                            .label(self.text("取消", "Cancel"))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.dict.review_editor = None;
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    );
                }

                list_card = list_card.child(row_block);
            }
            list_card = list_card.child(self.list_navigation(
                range,
                selected_rows.len(),
                "dictionary-suggestions-load-more",
                "dictionary-suggestions-previous-page",
                |this, start, forward| this.dict.suggestions_page.step(start, forward),
                cx,
            ));
        }

        v_flex()
            .w_full()
            .min_w_0()
            .gap_3()
            .child(filter_bar)
            .child(titled(
                self.text("最近学习活动", "Recent Learning Activity"),
                list_card,
                cx,
            ))
    }

    fn dictionary_privacy_view(&self, cx: &mut Context<Self>) -> Div {
        let excluded = self.current_excluded_ids(cx);
        let english = self.english();

        let mut known_excluded = Vec::new();
        let mut custom_excluded = Vec::new();
        for bundle_id in &excluded {
            if let Some(name) = preset_label(bundle_id, english) {
                known_excluded.push((bundle_id.clone(), name));
            } else {
                custom_excluded.push(bundle_id.clone());
            }
        }

        let mut excluded_chips = h_flex().w_full().min_w_0().gap_1p5().flex_wrap();
        if excluded.is_empty() {
            excluded_chips = excluded_chips.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(self.text(
                        "尚未添加排除应用（系统密码框始终自动跳过）。",
                        "No excluded applications yet (system password fields are always skipped).",
                    )),
            );
        } else {
            for (index, (bundle_id, name)) in known_excluded.iter().enumerate() {
                let target = bundle_id.clone();
                excluded_chips = excluded_chips.child(
                    h_flex()
                        .items_center()
                        .gap_1()
                        .pl_2p5()
                        .pr_1()
                        .py_0p5()
                        .rounded_full()
                        .bg(cx.theme().secondary)
                        .border_1()
                        .border_color(cx.theme().border)
                        .child(div().text_xs().child(*name))
                        .child(
                            Button::new(("dict-excluded-remove", index))
                                .xsmall()
                                .ghost()
                                .icon(IconName::X)
                                .accessibility_label(
                                    self.text("移出排除列表", "Remove excluded app"),
                                )
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.toggle_excluded_bundle_id(&target, window, cx);
                                })),
                        ),
                );
            }
            if !custom_excluded.is_empty() {
                let count = custom_excluded.len();
                let label = if english {
                    if count == 1 {
                        "1 custom app (manage in Advanced)".to_owned()
                    } else {
                        format!("{count} custom apps (manage in Advanced)")
                    }
                } else {
                    format!("另含 {count} 个自定义应用（在下方高级中管理）")
                };
                excluded_chips = excluded_chips.child(badge(label, Tone::Neutral, cx));
            }
        }

        let presets_row =
            h_flex()
                .w_full()
                .min_w_0()
                .gap_1p5()
                .flex_wrap()
                .children(PRIVACY_PRESETS.iter().map(|(bundle_id, zh, en)| {
                    let selected = excluded.iter().any(|item| item == bundle_id);
                    let target = *bundle_id;
                    Button::new(SharedString::from(format!("dict-preset-{bundle_id}")))
                        .xsmall()
                        .selected(selected)
                        .when(selected, |button| button.icon(IconName::Check))
                        .label(self.text(zh, en))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.toggle_excluded_bundle_id(target, window, cx);
                        }))
                }));

        let privacy_card = card(cx)
            .gap_3()
            .child(
                v_flex()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(Icon::new(IconName::Shield).small())
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(self.text("隐私排除应用", "Privacy Excluded Apps")),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .whitespace_normal()
                            .text_color(cx.theme().muted_foreground)
                            .child(self.text(
                                "列表中的应用将统一跳过窗口截屏、光标上下文读取、个人语义记忆与自动词典学习；密码框始终自动跳过。",
                                "Apps listed here are excluded from window screenshots, cursor context, personal semantic memory, and automatic dictionary learning; password fields are always skipped.",
                            )),
                    ),
            )
            .child(excluded_chips)
            .child(
                v_flex()
                    .gap_1p5()
                    .pt_2()
                    .border_t_1()
                    .border_color(cx.theme().border.opacity(0.65))
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(cx.theme().muted_foreground)
                            .child(self.text("常见敏感应用快捷切换", "Common sensitive apps")),
                    )
                    .child(presets_row),
            );

        let dict_path = self.snapshot["dictionary_path"]
            .as_str()
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                let dir = self.snapshot["backend_data_dir"]
                    .as_str()
                    .unwrap_or("~/.vocal-more");
                format!("{dir}/dictionary.yaml")
            });
        let advanced_summary = if custom_excluded.is_empty() {
            self.text("dictionary.yaml", "dictionary.yaml").to_owned()
        } else if english {
            format!("{} custom ID(s) · dictionary.yaml", custom_excluded.len())
        } else {
            format!("{} 个自定义 ID · dictionary.yaml", custom_excluded.len())
        };
        let custom_chips_for_drawer = custom_excluded.clone();

        let advanced_drawer = self.disclosure(
            "dictionary-advanced",
            self.text(
                "手动 Bundle ID 与本地词典文件",
                "Manual Bundle IDs & Local Dictionary File",
            ),
            advanced_summary,
            |this, cx| {
                let mut custom_chips = h_flex().w_full().min_w_0().gap_1p5().flex_wrap();
                for (index, bundle_id) in custom_chips_for_drawer.iter().enumerate() {
                    let target = bundle_id.clone();
                    custom_chips = custom_chips.child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .pl_2p5()
                            .pr_1()
                            .py_0p5()
                            .rounded_full()
                            .bg(cx.theme().group_box)
                            .border_1()
                            .border_color(cx.theme().border)
                            .child(
                                div()
                                    .text_xs()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .child(bundle_id.clone()),
                            )
                            .child(
                                Button::new(("dict-custom-excluded-remove", index))
                                    .xsmall()
                                    .ghost()
                                    .icon(IconName::X)
                                    .accessibility_label(
                                        this.text("移出排除列表", "Remove excluded app"),
                                    )
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.toggle_excluded_bundle_id(&target, window, cx);
                                    })),
                            ),
                    );
                }

                let bundle_anchor = this.scroll_anchor(
                    "setting-row-dictionary_learning.excluded_bundle_ids",
                    cx,
                );
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2p5()
                    .child(
                        v_flex()
                            .w_full()
                            .min_w_0()
                            .gap_1p5()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(cx.theme().muted_foreground)
                                    .child(this.text("手动编辑 Bundle ID", "Manual Bundle IDs")),
                            )
                            .when(!custom_chips_for_drawer.is_empty(), |col| {
                                col.child(custom_chips)
                            })
                            .when_some(
                                this.controls.get("dictionary_learning.excluded_bundle_ids"),
                                |col, control| {
                                    if let Control::Input(input) = control {
                                        col.child(
                                            div()
                                                .relative()
                                                .w_full()
                                                .when_some(bundle_anchor, |wrap, anchor| {
                                                    wrap.child(anchor)
                                                })
                                                .child(
                                                    Input::new(input)
                                                        .id("dictionary_learning.excluded_bundle_ids")
                                                        .aria_label(this.text(
                                                            "隐私排除应用",
                                                            "Privacy excluded apps",
                                                        ))
                                                        .accessibility_id(
                                                            "dictionary_learning.excluded_bundle_ids",
                                                        )
                                                        .w_full(),
                                                ),
                                        )
                                    } else {
                                        col
                                    }
                                },
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .whitespace_normal()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(this.text(
                                        "用逗号分隔多个 Bundle ID，失焦或按回车保存；与上方快捷开关实时同步。",
                                        "Comma-separated Bundle IDs, saved on blur or Enter; stays in sync with the presets above.",
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(1.))
                            .bg(cx.theme().border.opacity(0.65)),
                    )
                    .child(
                        v_flex()
                            .gap_2()
                            .child(
                                v_flex()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(cx.theme().muted_foreground)
                                            .child(this.text("本地词典文件", "Local Dictionary File")),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .whitespace_normal()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(this.text(
                                                "支持直接编辑 YAML 词典文件，保存后点击“重新加载词典”立即校验并生效。",
                                                "Edit dictionary.yaml directly in your editor, then click Reload to validate and apply changes.",
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .px_2p5()
                                    .py_1p5()
                                    .rounded(cx.theme().radius)
                                    .bg(cx.theme().group_box.opacity(0.75))
                                    .border_1()
                                    .border_color(cx.theme().border.opacity(0.6))
                                    .text_xs()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .text_color(cx.theme().muted_foreground)
                                    .whitespace_normal()
                                    .child(dict_path),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .flex_wrap()
                                    .child(
                                        Button::new("open-dictionary")
                                            .small()
                                            .icon(IconName::FolderOpen)
                                            .label(
                                                this.text("打开词典文件", "Open dictionary file"),
                                            )
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.action("openDictFile", json!({}), cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("reload-dictionary")
                                            .small()
                                            .icon(IconName::RefreshCw)
                                            .label(this.text("重新加载词典", "Reload dictionary"))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.action("reloadDict", json!({}), cx);
                                            })),
                                    ),
                            ),
                    )
            },
            cx,
        );

        v_flex()
            .w_full()
            .min_w_0()
            .gap_3p5()
            .child(privacy_card)
            .child(self.advanced_divider(cx))
            .child(advanced_drawer)
    }
}

#[cfg(test)]
mod tests {
    use super::{merge_excluded_ids, parse_batch_lines, remove_alias_from_csv};

    #[test]
    fn dictionary_search_reuses_normalized_rows_until_the_revision_changes() {
        use serde_json::json;
        use std::sync::Arc;
        let mut state = super::State::default();
        let first = [json!({"term":"Café","aliases":["CAFETERIA"]})];
        let second = [json!({"term":"Mañana"})];
        let indexed = state.index_for_entries(&first).clone();
        for query in ["café", "cafe", "cafeteria"] {
            state.term_query = query.to_owned();
            assert!(Arc::ptr_eq(&indexed, state.index_for_entries(&first)));
        }
        state.entries_revision += 1;
        let refreshed = state.index_for_entries(&second);
        assert!(!Arc::ptr_eq(&indexed, refreshed));
        assert_eq!(refreshed.search[0].0, "mañana");
        assert_eq!(indexed.search[0].1, ["cafeteria"]);
    }

    #[test]
    fn ten_thousand_term_batch_merges_duplicate_terms_and_aliases_in_order() {
        use serde_json::json;
        let text = (0..10_000)
            .map(|i| format!(" Term {i} : A{i}, A{i}\nTerm {i}: B{i}\n"))
            .collect::<String>();
        let entries = parse_batch_lines(&text);
        assert_eq!(entries.len(), 10_000);
        assert_eq!(
            entries[9999],
            ("Term 9999".into(), vec!["A9999".into(), "B9999".into()])
        );
        let existing: Vec<_> = (0..5_000)
            .map(|i| {
                json!({
                    "term": format!("Term {i}"),
                    "aliases": [format!("A{i}")]
                })
            })
            .collect();
        let index = super::DictionaryIndex::new(&existing);
        assert_eq!(index.preview(&entries), (5_000, 5_000));
        assert_eq!(index.search[123], ("term 123".into(), vec!["a123".into()]));
    }

    #[test]
    fn six_hundred_entries_use_one_checked_request_and_survive_quit() -> anyhow::Result<()> {
        use crate::bridge::{BackendDriver, UiEvent, durable_request};
        use std::time::{Duration, Instant};
        use vocal_more_backend::{application::Options, dictionary::Dictionary};

        let data = tempfile::tempdir()?;
        let (driver, commands, ui) = BackendDriver::start(Options::new(data.path().into()))?;
        let entries: Vec<_> = (0..600)
            .map(|i| (format!("Term {i}"), vec![format!("Alias {i}")]))
            .collect();
        let id = super::request_batch_import(&commands, &entries)?.expect("batch is admitted");
        let requests: Vec<_> = std::iter::from_fn(|| ui.events.try_recv().ok())
            .filter_map(|event| match event {
                UiEvent::Request(request) => Some(request),
                _ => None,
            })
            .collect();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.id, id);
        assert_eq!(request.method, "batch_add_dict_entries");
        assert!(durable_request(request));
        let payload = request.params["entries"].as_array().unwrap();
        assert_eq!(payload.len(), entries.len());
        for (entry, (term, aliases)) in payload.iter().zip(&entries) {
            assert_eq!(entry, &serde_json::json!({"term":term,"aliases":aliases}));
        }

        driver.close_with_requests(requests)?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while !driver.finished() {
            assert!(Instant::now() < deadline, "batch import shutdown timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(!driver.shutdown_failures().any());
        let dictionary = Dictionary::open(&data.path().join("dictionary.yaml"))?;
        assert_eq!(dictionary.entries.len(), 600);
        assert_eq!(dictionary.entries[599].term, "Term 599");
        assert_eq!(dictionary.entries[599].aliases, ["Alias 599"]);

        Ok(())
    }

    #[test]
    fn oversized_batch_is_rejected_before_queue_admission() -> anyhow::Result<()> {
        use crate::bridge::{BackendDriver, UiEvent};
        use vocal_more_backend::application::Options;

        let data = tempfile::tempdir()?;
        let (driver, commands, ui) = BackendDriver::start(Options::new(data.path().into()))?;
        let text: String = (0..=super::BATCH_RPC_LIMIT)
            .map(|i| format!("Term {i}\n"))
            .collect();
        let entries = parse_batch_lines(&text);
        assert_eq!(entries.len(), 10_001);
        assert!(super::request_batch_import(&commands, &entries)?.is_none());
        assert!(
            std::iter::from_fn(|| ui.events.try_recv().ok())
                .all(|event| !matches!(event, UiEvent::Request(_)))
        );
        driver.close();
        Ok(())
    }

    #[test]
    fn batch_parser_supports_colons_tabs_comments_and_dedup() {
        let input = "\n# comment\nKubernetes\n阿里云百炼: 阿里云白练, 阿里百炼\nVocal More：vocalmore、vocal more\nGPUI\tgp ui; GPUI\nKubernetes: k8s, K8S\n";
        let parsed = parse_batch_lines(input);
        assert_eq!(
            parsed,
            vec![
                ("Kubernetes".into(), vec!["k8s".into(), "K8S".into()]),
                (
                    "阿里云百炼".into(),
                    vec!["阿里云白练".into(), "阿里百炼".into()]
                ),
                (
                    "Vocal More".into(),
                    vec!["vocalmore".into(), "vocal more".into()]
                ),
                ("GPUI".into(), vec!["gp ui".into()]),
            ]
        );
    }

    #[test]
    fn alias_csv_removal_and_excluded_merge_preserve_order() {
        assert_eq!(
            remove_alias_from_csv("alpha, beta， gamma", "beta"),
            "alpha, gamma"
        );
        assert_eq!(
            merge_excluded_ids("com.example.custom", "com.1password.1password"),
            vec!["com.example.custom", "com.1password.1password"]
        );
        assert_eq!(
            merge_excluded_ids(
                "com.example.custom, com.1password.1password",
                "com.1password.1password"
            ),
            vec!["com.example.custom"]
        );
    }
}
