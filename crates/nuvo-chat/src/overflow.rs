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
