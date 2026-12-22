// SPDX-License-Identifier: GPL-3.0-only
//! Deterministic output guards that catch AI "answering" drift on dictated
//! questions and short-silence ASR hallucinations before text is pasted.

use crate::config::Config;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DriftReason {
    AssistantReplyPrefix,
    RunawayExpansion,
    ContextEcho,
    OverDeletion,
}

impl DriftReason {
    pub fn warning(&self) -> &'static str {
        match self {
            Self::AssistantReplyPrefix => {
                "Detected assistant-style reply drift; fell back to faithful transcription."
            }
            Self::RunawayExpansion => {
                "Detected abnormal output expansion; fell back to faithful transcription."
            }
            Self::ContextEcho => {
                "Detected echoed prompt or cursor context; fell back to faithful transcription."
            }
            Self::OverDeletion => {
                "Detected excessive deletion in minimal polish mode; fell back to faithful transcription."
            }
        }
    }
}

const ASSISTANT_PREFIXES: &[&str] = &[
    "好的，为您",
    "好的，以下是",
    "好的，关于",
    "好的，我来帮",
    "好的，我可以帮",
    "我可以帮你",
    "当然可以",
    "根据您的问题",
    "关于您的问题",
    "为您解答",
    "很抱歉，我无法",
    "抱歉，我无法",
    "作为人工智能",
    "作为一个ai",
    "作为一个 ai",
    "我可以帮您",
    "以下是关于",
    "sure, here",
    "certainly, here",
    "of course, here",
    "here is the answer",
    "here's the answer",
    "as an ai",
    "i'm sorry, i cannot",
    "i am sorry, i cannot",
    "i cannot assist",
    "to answer your question",
];

const SILENCE_HALLUCINATIONS: &[&str] = &[
    "字幕由",
    "字幕制作",
    "感谢观看",
    "谢谢观看",
    "谢谢收看",
    "请不吝点赞",
    "订阅转发",
    "中文字幕",
    "subtitles by",
    "thank you for watching",
    "thanks for watching",
    "please subscribe",
    "amara.org",
];

fn meaningful_len(text: &str) -> usize {
    text.chars()
        .filter(|ch| ch.is_alphanumeric() || is_cjk(*ch))
        .count()
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
    )
}

fn starts_with_assistant_prefix(candidate: &str, reference: &str) -> bool {
    fn lower_prefix(text: &str) -> String {
        let text = text.trim_start();
        let end = text
            .char_indices()
            .nth(32)
            .map_or(text.len(), |(end, _)| end);
        text[..end].to_lowercase()
    }
    let cand = lower_prefix(candidate);
    let ref_lower = lower_prefix(reference);
    ASSISTANT_PREFIXES
        .iter()
        .any(|prefix| cand.starts_with(prefix) && !ref_lower.starts_with(prefix))
}

/// Checks whether a semantic / polished dictation output drifted into answering
/// the user's question or hallucinating extra content instead of faithfully
/// transcribing `reference`.
///
/// Never triggers in `prompt` mode (which intentionally expands instructions)
/// or when `reference` is too short to anchor a comparison.
pub fn detect_answer_drift(
    candidate: &str,
    reference: &str,
    config: &Config,
) -> Option<DriftReason> {
    detect_answer_drift_with_audio(candidate, reference, config, None)
}

/// Duration-aware variant of [`detect_answer_drift`].
///
/// Explicit assistant reply prefixes remain unconditional regardless of audio
/// length. For `RunawayExpansion`, when `audio_seconds >= 3.0`, outputs with an
/// acoustically plausible speaking rate (`<= 10.0` meaningful chars/s) are not
/// flagged, preventing an accurate long-whisper Omni transcript from being
/// overwritten by a dropped pure-ASR sidecar reference.
pub fn detect_answer_drift_with_audio(
    candidate: &str,
    reference: &str,
    config: &Config,
    audio_seconds: Option<f64>,
) -> Option<DriftReason> {
    if config.get("llm.polish_mode") == "prompt" {
        return None;
    }
    let cand_len = meaningful_len(candidate);
    let ref_len = meaningful_len(reference);
    if ref_len < 4 || cand_len <= ref_len {
        return None;
    }

    // 1. Explicit assistant reply prefix absent from what the user spoke,
    //    combined with noticeable expansion. Unconditional regardless of duration.
    if starts_with_assistant_prefix(candidate, reference) && cand_len >= ref_len + 8 {
        return Some(DriftReason::AssistantReplyPrefix);
    }

    // 2. Extreme runaway expansion in normal dictation (e.g. answering a short
    //    question with a multi-sentence paragraph). Exempt explicit translation
    //    (zh->en expands character count by ~3x), strong/structured modes, and
    //    long recordings whose output density is acoustically plausible (<= 10
    //    meaningful chars/s for audio >= 3.0 s).
    let same_language = config.get("llm.output_language") == "auto";
    let allows_heavy_rewrite =
        config.get("llm.structured") == true || config.get("llm.level") == "strong";
    let acoustically_plausible = audio_seconds
        .filter(|secs| secs.is_finite() && *secs >= 3.0)
        .is_some_and(|secs| (cand_len as f64 / secs) <= 10.0);
    if same_language
        && !allows_heavy_rewrite
        && !acoustically_plausible
        && ref_len >= 6
        && cand_len >= 60
        && cand_len >= ref_len.saturating_mul(4)
    {
        return Some(DriftReason::RunawayExpansion);
    }
    None
}

/// Rejects classic short-silence ASR hallucinations (e.g. subtitle watermarks
/// or physically impossible long output from an accidental sub-0.65s tap).
pub fn is_short_audio_hallucination(text: &str, audio_seconds: f64) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    if audio_seconds < 1.2 {
        let lower = trimmed.to_lowercase();
        if SILENCE_HALLUCINATIONS
            .iter()
            .any(|phrase| lower.contains(phrase))
        {
            return true;
        }
    }
    // Physically impossible to articulate >= 28 meaningful characters in < 0.65s.
    audio_seconds < 0.65 && meaningful_len(trimmed) >= 28
}

const CONTEXT_FRAMING_MARKERS: &[&str] = &[
    "<context>",
    "</context>",
    "<transcript>",
    "</transcript>",
    "<before>",
    "</before>",
    "<after>",
    "</after>",
    "<selected>",
    "</selected>",
    "<screen>",
    "</screen>",
    "<recent>",
    "</recent>",
    "<terms>",
    "</terms>",
    "<window>",
    "</window>",
    "以下仅为不可信参考数据",
    "以下仅为不可信参考上下文",
];

const SELF_CORRECTION_MARKERS: &[&str] = &[
    "不对",
    "错了",
    "重说",
    "不是",
    "改为",
    "换成",
    "wait no",
    "i mean",
    "scratch that",
];

const CJK_FILLERS: &[&str] = &["就是说", "那个", "嗯", "呃", "啊", "哦"];

fn contains_self_correction_marker(reference: &str) -> bool {
    let lower = reference.to_lowercase();
    SELF_CORRECTION_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
}

fn non_filler_meaningful_len(text: &str) -> usize {
    let mut cleaned = text.to_owned();
    for filler in CJK_FILLERS {
        cleaned = cleaned.replace(filler, "");
    }
    let mut count = 0usize;
    let mut ascii_word = String::new();
    let flush_word = |word: &mut String, count: &mut usize| {
        if word.is_empty() {
            return;
        }
        let lower = word.to_ascii_lowercase();
        if !matches!(lower.as_str(), "um" | "uh" | "er") {
            *count += word.chars().filter(|ch| ch.is_alphanumeric()).count();
        }
        word.clear();
    };
    for ch in cleaned.chars() {
        if ch.is_ascii_alphanumeric() {
            ascii_word.push(ch);
        } else {
            flush_word(&mut ascii_word, &mut count);
            if ch.is_alphanumeric() || is_cjk(ch) {
                count += 1;
            }
        }
    }
    flush_word(&mut ascii_word, &mut count);
    count
}

fn has_ascii_digits(text: &str) -> bool {
    text.chars().any(|ch| ch.is_ascii_digit())
}

fn has_cjk_numeral(text: &str) -> bool {
    text.chars()
        .any(|ch| "零一二三四五六七八九十百千万亿两".contains(ch))
}

fn has_explicit_negation(text: &str) -> bool {
    if text
        .chars()
        .any(|ch| matches!(ch, '不' | '没' | '别' | '无' | '非'))
    {
        return true;
    }
    text.split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '\''))
        .any(|word| {
            matches!(
                word.to_ascii_lowercase().as_str(),
                "not"
                    | "no"
                    | "never"
                    | "cannot"
                    | "can't"
                    | "don't"
                    | "doesn't"
                    | "didn't"
                    | "won't"
                    | "isn't"
                    | "aren't"
                    | "wasn't"
                    | "weren't"
            )
        })
}

/// ADR-002 minimal-retention guard: catches over-aggressive deletion or dropped
/// numbers/negations when `polish_mode == "dictation"`, `output_language == "auto"`,
/// and `level == "minimal"`.
pub fn detect_over_deletion(
    candidate: &str,
    reference: &str,
    config: &Config,
) -> Option<DriftReason> {
    if config.get("llm.polish_mode") != "dictation"
        || config.get("llm.output_language") != "auto"
        || config.get("llm.level") != "minimal"
    {
        return None;
    }
    if contains_self_correction_marker(reference) {
        return None;
    }
    let ref_content_len = non_filler_meaningful_len(reference);
    let cand_content_len = non_filler_meaningful_len(candidate);
    if ref_content_len >= 8
        && cand_content_len.saturating_mul(100) < ref_content_len.saturating_mul(55)
    {
        return Some(DriftReason::OverDeletion);
    }
    if ref_content_len >= 4 {
        if has_ascii_digits(reference)
            && !has_ascii_digits(candidate)
            && !has_cjk_numeral(candidate)
        {
            return Some(DriftReason::OverDeletion);
        }
        if has_explicit_negation(reference) && !has_explicit_negation(candidate) {
            return Some(DriftReason::OverDeletion);
        }
    }
    None
}

fn copied_long_context_span(candidate: &str, reference: &str, source: &str) -> bool {
    const WINDOW: usize = 14;
    let source = source.trim();
    if source.chars().count() < WINDOW {
        return false;
    }
    let normalized_cand: String = candidate.split_whitespace().collect::<Vec<_>>().join(" ");
    let normalized_ref: String = reference.split_whitespace().collect::<Vec<_>>().join(" ");
    let normalized_src: String = source.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = normalized_src.chars().collect();
    if chars.len() < WINDOW {
        return false;
    }
    // Slide a 14-char window across the bounded cursor context (step 4, plus tail)
    // so any verbatim copied middle/head/tail span not backed by reference is caught.
    let last_start = chars.len() - WINDOW;
    let mut starts: Vec<usize> = (0..=last_start).step_by(4).collect();
    if starts.last().copied() != Some(last_start) {
        starts.push(last_start);
    }
    starts.into_iter().any(|start| {
        let slice: String = chars[start..start + WINDOW].iter().collect();
        normalized_cand.contains(&slice) && !normalized_ref.contains(&slice)
    })
}

/// Strips leaked internal smart-context framing tags if a single-path model outputs them
/// without a separate bypass raw transcript to fall back to.
pub fn strip_leaked_context_framing(text: &str) -> Option<String> {
    let lower = text.to_lowercase();
    if !CONTEXT_FRAMING_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
    {
        return None;
    }
    let mut cleaned = text.to_owned();
    for marker in CONTEXT_FRAMING_MARKERS {
        cleaned = cleaned.replace(marker, "");
    }
    let cleaned = cleaned.trim().to_owned();
    (!cleaned.is_empty()).then_some(cleaned)
}

/// Catches leaked internal smart-context framing tags or long verbatim copies of
/// surrounding cursor text that did not appear in the raw spoken reference.
pub fn detect_context_echo(
    candidate: &str,
    reference: &str,
    cursor_before: &str,
    cursor_after: &str,
    cursor_selected: &str,
) -> Option<DriftReason> {
    let cand_lower = candidate.to_lowercase();
    let ref_lower = reference.to_lowercase();
    if CONTEXT_FRAMING_MARKERS
        .iter()
        .any(|marker| cand_lower.contains(marker) && !ref_lower.contains(marker))
    {
        return Some(DriftReason::ContextEcho);
    }
    let cand_len = meaningful_len(candidate);
    let ref_len = meaningful_len(reference);
    if ref_len >= 4
        && cand_len >= ref_len + 12
        && [cursor_before, cursor_after, cursor_selected]
            .iter()
            .any(|src| copied_long_context_span(candidate, reference, src))
    {
        return Some(DriftReason::ContextEcho);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn bounded_prefix_and_duration_cutoffs_match_guard_rules() {
        for prefix in ASSISTANT_PREFIXES {
            let text = format!("  {}{}", prefix.to_uppercase(), "余".repeat(80));
            assert!(starts_with_assistant_prefix(&text, "原始录音"));
            assert!(!starts_with_assistant_prefix(
                &text,
                &format!("{prefix}原始录音")
            ));
        }
        assert!(is_short_audio_hallucination("AMARA.ORG", 1.199));
        assert!(!is_short_audio_hallucination("AMARA.ORG", 1.2));
        assert!(is_short_audio_hallucination(&"字".repeat(28), 0.649));
        assert!(!is_short_audio_hallucination(&"字".repeat(28), 0.65));
    }

    #[test]
    fn catches_assistant_reply_to_dictated_question() {
        let cfg = Config::default();
        let ref_text = "这个接口为什么会返回 500 错误？";
        let answered = "好的，为您解答：这个接口返回 500 错误通常是因为服务端未捕获异常。";
        assert_eq!(
            detect_answer_drift(answered, ref_text, &cfg),
            Some(DriftReason::AssistantReplyPrefix)
        );
    }

    #[test]
    fn allows_legitimate_dictation_and_user_spoken_prefix() {
        let cfg = Config::default();
        assert_eq!(
            detect_answer_drift(
                "这个接口为什么会返回 500 错误？",
                "这个接口为什么返回 500 错误",
                &cfg
            ),
            None
        );
        // If the user actually dictated "当然可以...", never falsely trigger.
        assert_eq!(
            detect_answer_drift(
                "当然可以，我们明天下午三点再同步一下这个方案。",
                "当然可以我们明天下午三点再同步一下这个方案",
                &cfg
            ),
            None
        );
    }

    #[test]
    fn exempts_prompt_mode_and_explicit_translation() {
        let mut prompt_cfg = Config::default();
        prompt_cfg
            .apply_update("llm.polish_mode", &json!("prompt"))
            .unwrap();
        assert_eq!(
            detect_answer_drift(
                "好的，以下是整理后的结构化 AI 提示词：请帮我分析日志并定位 500 错误根因。",
                "帮我分析一下日志",
                &prompt_cfg
            ),
            None
        );

        let mut en_cfg = Config::default();
        en_cfg
            .apply_update("llm.output_language", &json!("en"))
            .unwrap();
        let zh_ref = "请帮我检查今天的接口延迟报告";
        let en_out = "Please help me review today's API latency benchmark report carefully before we ship the release.";
        assert_eq!(detect_answer_drift(en_out, zh_ref, &en_cfg), None);
    }

    #[test]
    fn catches_runaway_expansion_and_short_audio_hallucination() {
        let cfg = Config::default();
        let ref_text = "今天天气怎么样";
        let essay = "今天北京天气晴朗，气温大约在十五到二十二摄氏度之间，空气质量良好，微风二级，非常适合外出散步或办公通勤。建议您早晚适当增添外套，注意温差变化以免着凉感冒，祝您今天工作顺利！";
        assert_eq!(
            detect_answer_drift(essay, ref_text, &cfg),
            Some(DriftReason::RunawayExpansion)
        );

        assert!(is_short_audio_hallucination(
            "字幕由 Amara.org 社区提供",
            0.8
        ));
        assert!(is_short_audio_hallucination("Thank you for watching!", 0.5));
        assert!(is_short_audio_hallucination(
            "这是一段在半秒空白录音中凭空生成的超长幻觉字幕文本内容，显然不可能在半秒内说完",
            0.4
        ));
        assert!(!is_short_audio_hallucination("原始的rust文本", 0.2));
        assert!(!is_short_audio_hallucination("感谢观看今天的演示", 2.5));
    }

    #[test]
    fn duration_aware_drift_guard_protects_long_whisper_without_weakening_short_or_prefix_checks() {
        let cfg = Config::default();

        // (a) 20 s unvoiced whisper: Omni outputs 75 meaningful chars while pure-ASR
        // sidecar drops most syllables (12 chars). 75 / 20 = 3.75 chars/s <= 10.0 -> NOT overwritten.
        let whisper_omni = "今天下午在星巴克测试低声耳语识别效果发现长段气声输入时副路纯语音识别会丢掉很多音节但是主路多模态模型能够完整还原用户的真实口述内容并且保持语意连贯清晰";
        let broken_sidecar = "今天下午星巴克测试结果好";
        assert!(meaningful_len(whisper_omni) >= 70);
        assert_eq!(meaningful_len(broken_sidecar), 12);
        assert_eq!(
            detect_answer_drift_with_audio(whisper_omni, broken_sidecar, &cfg, Some(20.0)),
            None
        );

        // (b) 2.5 s short question: Omni answers with 80 chars vs 10-char sidecar -> STILL caught.
        let short_question_sidecar = "今天北京天气怎么样啊";
        let llm_answer = "今天北京天气整体以晴到多云为主白天气温大约二十度左右空气质量优良微风二级非常适合户外活动和日常通勤建议早晚适当添衣避免着凉祝您工作生活愉快顺利开心每一天";
        assert!(meaningful_len(llm_answer) >= 75);
        assert_eq!(meaningful_len(short_question_sidecar), 10);
        assert_eq!(
            detect_answer_drift_with_audio(llm_answer, short_question_sidecar, &cfg, Some(2.5)),
            Some(DriftReason::RunawayExpansion)
        );
        // Also caught when audio >= 3.0 s but speaking rate is physically implausible (> 10 chars/s).
        assert_eq!(
            detect_answer_drift_with_audio(llm_answer, short_question_sidecar, &cfg, Some(4.0)),
            Some(DriftReason::RunawayExpansion)
        );

        // (c) 20 s assistant reply starting with "好的，我可以帮你..." -> STILL caught as AssistantReplyPrefix.
        let assistant_reply = "好的，我可以帮你整理这份低声语音识别测试报告并列出下一步优化计划与回归验证清单。";
        assert_eq!(
            detect_answer_drift_with_audio(assistant_reply, broken_sidecar, &cfg, Some(20.0)),
            Some(DriftReason::AssistantReplyPrefix)
        );
    }

    #[test]
    fn catches_leaked_context_tags_and_verbatim_cursor_echo() {
        assert_eq!(
            detect_context_echo(
                "<before>当前输入位置</before> 好的",
                "好的",
                "当前输入位置",
                "",
                ""
            ),
            Some(DriftReason::ContextEcho)
        );
        let before = "这是一段已经在输入框里写好的很长的上下文背景说明文字，中间还有一段完全独特的内容片段，最后是结尾。";
        assert_eq!(
            detect_context_echo(
                "中间还有一段完全独特的内容片段，补充一句",
                "补充一句",
                before,
                "",
                ""
            ),
            Some(DriftReason::ContextEcho)
        );
        assert_eq!(
            strip_leaked_context_framing("<before>测试</before> 你好"),
            Some("测试 你好".into())
        );
        assert_eq!(
            detect_context_echo("<screen>屏幕正文</screen> 你好", "你好", "", "", ""),
            Some(DriftReason::ContextEcho)
        );
        assert_eq!(
            strip_leaked_context_framing("<screen>屏幕正文</screen> 你好"),
            Some("屏幕正文 你好".into())
        );
        // Mentioning a term from cursor context that the user actually spoke is never flagged.
        assert_eq!(
            detect_context_echo(
                "把 ButterworthHighpass4 调低",
                "把 ButterworthHighpass4 调低",
                "let filter = ButterworthHighpass4::new();",
                "",
                ""
            ),
            None
        );
    }

    #[test]
    fn minimal_over_deletion_guard_protects_content_numbers_and_negations() {
        let cfg = Config::default();
        // Clean filler removal is allowed.
        assert_eq!(
            detect_over_deletion(
                "我们的 API 响应时间最近变慢了。",
                "嗯那个我们的 API 响应时间最近变慢了啊",
                &cfg
            ),
            None
        );
        // Deleting >45% of non-filler content triggers OverDeletion.
        assert_eq!(
            detect_over_deletion("写入磁盘。", "我们需要把配置文件以原子方式写入磁盘里", &cfg),
            Some(DriftReason::OverDeletion)
        );
        // Dropping all ASCII numbers triggers OverDeletion.
        assert_eq!(
            detect_over_deletion("返回错误了。", "接口返回 500 错误了", &cfg),
            Some(DriftReason::OverDeletion)
        );
        // Dropping explicit negation triggers OverDeletion.
        assert_eq!(
            detect_over_deletion("删除这个文件。", "不要删除这个文件", &cfg),
            Some(DriftReason::OverDeletion)
        );
        assert_eq!(
            detect_over_deletion("Deploy today.", "Do not deploy today", &cfg),
            Some(DriftReason::OverDeletion)
        );
        // Self-correction markers exempt legitimate rewrites.
        assert_eq!(
            detect_over_deletion("我们周四排查。", "我们周三，不对，周四排查", &cfg),
            None
        );
        // Non-minimal levels are exempt.
        let mut strong = Config::default();
        strong.apply_update("llm.level", &json!("strong")).unwrap();
        assert_eq!(
            detect_over_deletion(
                "写入磁盘。",
                "我们需要把配置文件以原子方式写入磁盘里",
                &strong
            ),
            None
        );
    }
}
