// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Provider refusal patterns adapted from Pi v1.10.0 (MIT). See NOTICE.

use std::sync::LazyLock;

use regex::RegexSet;

static OVERFLOW: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
        r"(?i)prompt (?:is )?too long",
        r"(?i)prompt exceeds max length",
        r"(?i)\brequest_too_large\b",
        r"(?i)decoded body exceeds \d+ bytes",
        // Not "reasoning input is too long": that request goes out again without the reasoning.
        r#"(?i)(?:^|[:"'(.]\s*|\b(?:the|your|this)\s+)input is too long"#,
        r"(?i)input is too long for requested model",
        r"(?i)exceeds the context window",
        r"(?i)exceeds (?:the )?(?:model'?s )?maximum context length(?: of [\d,]+ tokens?|\s*\([\d,]+\))",
        r"(?i)context window exceeded",
        r"(?i)input token count.*exceeds the maximum",
        r"(?i)maximum prompt length is \d+",
        r"(?i)reduce the length of the messages",
        r"(?i)maximum context length is \d+ tokens",
        r"(?i)exceeds (?:the )?maximum allowed input length of [\d,]+ tokens?",
        r"(?i)input \(\d+ tokens\) is longer than the model'?s context length \(\d+ tokens\)",
        r"(?i)exceeds the limit of \d+",
        r"(?i)exceeds the available context size",
        r"(?i)greater than the context length",
        r"(?i)context window exceeds limit",
        r"(?i)exceeded model token limit",
        r"(?i)too large for model with \d+ maximum context length",
        r"(?i)prompt has [\d,]+ tokens?, but the configured context size is [\d,]+ tokens?",
        r"(?i)model_context_window_exceeded",
        r"(?i)prompt too long; exceeded (?:max )?context length",
        r"(?i)range of input length should be",
        r"(?i)context[_ ]length[_ ]exceeded",
        r"(?i)too many tokens",
        r"(?i)token limit exceeded",
        // LM Studio.
        r"(?i)trying to keep the first \d+ tokens",
        r"(?i)^(?:[\w -]+ API error \(413\):|413(?:\s|:|$))",
    ])
    .expect("context overflow patterns compile")
});

static OTHER: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
        r"(?i)^(throttling error|service unavailable):",
        "(?i)rate limit",
        "(?i)too many requests",
    ])
    .expect("rate-limit patterns compile")
});

pub(crate) fn refused(status: Option<u16>, text: &str, code: Option<&str>, cerebras: bool) -> bool {
    status == Some(413)
        || (cerebras && status == Some(400) && text.is_empty())
        || (!OTHER.is_match(text)
            && (OVERFLOW.is_match(text) || code.is_some_and(|code| OVERFLOW.is_match(code))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_cerebras_bad_request_requests_compaction_only_for_that_case() {
        assert!(refused(Some(400), "", None, true));
        assert!(!refused(Some(400), "", None, false));
        assert!(!refused(Some(401), "", None, true));
        assert!(!refused(Some(400), "Other error", None, true));
    }

    #[test]
    fn only_the_whole_input_that_is_too_long_requests_compaction() {
        for (text, expected) in [
            ("Input is too long.", true),
            ("Input is too long for requested model.", true),
            ("ValidationException: Input is too long", true),
            ("The input is too long for requested model", true),
            ("Your input is too long.", true),
            ("The reasoning input is too long", false),
        ] {
            assert_eq!(refused(Some(400), text, None, false), expected, "{text}");
        }
    }

    #[test]
    fn rate_limit_is_not_mistaken_for_a_context_overflow() {
        assert!(!refused(
            Some(429),
            "Rate limit: too many tokens",
            None,
            false
        ));
        assert!(!refused(
            Some(429),
            "Too many requests",
            Some("context_length_exceeded"),
            false
        ));
    }

    #[test]
    fn overflow_code_requests_compaction_without_a_matching_message() {
        assert!(refused(
            Some(400),
            "Bad request",
            Some("context_length_exceeded"),
            false
        ));
        assert!(!refused(
            Some(400),
            "Bad request",
            Some("other_error"),
            false
        ));
    }

    #[test]
    fn http_payload_too_large_requests_compaction() {
        assert!(refused(Some(413), "", None, false));
        assert!(!refused(Some(414), "", None, false));
    }

    #[test]
    fn lm_studio_says_too_long_in_words_of_its_own() {
        for text in [
            "Trying to keep the first 17500 tokens when context the overflows. However, the model is \
             loaded with context length of only 16384 tokens, which is not enough.",
            "The number of tokens to keep from the initial prompt is greater than the context length.",
        ] {
            assert!(refused(Some(400), text, None, false), "{text}");
        }
        assert!(!refused(Some(400), "The model is not loaded.", None, false));
    }
}
