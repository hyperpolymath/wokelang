// SPDX-License-Identifier: MPL-2.0
// Copyright (c) Jonathan D.A. Jewell <j.d.a.jewell@open.ac.uk>
//! Developer-experience messages for `#care on`.
//!
//! `#care on` is not only a safety switch. It is WokeLang's promise that
//! the language will look after the person writing the program as well as
//! the people and systems the program touches: clear explanations, gentle
//! coaching, a safe next step, and exactness where consent or safety needs
//! it. These helpers keep that voice consistent across the interpreter,
//! VM and CLI without weakening deny-by-default consent.

/// A supportive notice produced while care mode is looking after a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CareNotice {
    pub kind: CareNoticeKind,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CareNoticeKind {
    ConsentSkipped,
    Guidance,
}

impl CareNotice {
    pub fn consent_skipped(permission: &str) -> Self {
        Self {
            kind: CareNoticeKind::ConsentSkipped,
            message: consent_skipped_message(permission),
        }
    }

    pub fn guidance(message: impl Into<String>) -> Self {
        Self {
            kind: CareNoticeKind::Guidance,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for CareNotice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

/// Explain a skipped consent block without blaming the developer.
///
/// The block remains skipped: care is permissive about learning and
/// presentation, but exact where permission and safety are concerned.
pub fn consent_skipped_message(permission: &str) -> String {
    format!(
        "Care note: I skipped the `only if okay \"{permission}\"` block because that permission has not been granted. \
         Nothing in the block ran, so you are safe to keep exploring. \
         If this was expected, you can leave it as it is. If you meant it to run, grant \"{permission}\" through the host/application consent flow, then try again. \
         You do not need to turn care off to make progress."
    )
}

/// Short welcome shown in documentation and available to front ends.
pub fn care_enabled_message() -> &'static str {
    "Care mode is on: WokeLang will explain what it is doing, suggest a safe next step, \
     be forgiving where exactness is not needed yet, and stay exact where consent or safety matters. \
     You are welcome here; a mistake is information, not a judgement."
}

/// Wrap a technical error in a calmer, more useful shape.
///
/// The original detail is preserved for people who want it, while the
/// first lines answer: what happened, am I in trouble, and what can I try?
pub fn supportive_error_message(context: &str, detail: &str) -> String {
    let hint = error_hint(detail);
    format!(
        "Let's look at this together: {context} needs a small adjustment.\n\
         What I found: {detail}\n\
         {hint}\n\
         Take your time. Changing one small thing and running again is a perfectly good way forward."
    )
}

pub(crate) fn error_hint(detail: &str) -> &'static str {
    let lower = detail.to_ascii_lowercase();
    if lower.contains("undefined variable") {
        "A gentle next step: check the spelling, or introduce the name first with `remember name = ...;`."
    } else if lower.contains("undefined function") {
        "A gentle next step: check the spelling, or define the helper with `to name(...) { ... }` before calling it."
    } else if lower.contains("division by zero") {
        "A gentle next step: guard the divisor first, for example with `when divisor == 0 { ... } otherwise { ... }`, or use `attempt safely { ... } or reassure \"...\";`."
    } else if lower.contains("type") || lower.contains("measured in") {
        "A gentle next step: compare the two sides of the expression; if units are involved, make sure both sides use the same unit."
    } else if lower.contains("expected")
        || lower.contains("parse")
        || lower.contains("out of place")
    {
        "A gentle next step: look just before the highlighted place for a missing `;`, `}` or closing quote; WokeLang examples are a good pattern to copy."
    } else {
        "A gentle next step: try the smallest example that shows the problem, then change one line at a time."
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consent_message_is_kind_and_preserves_deny_by_default() {
        let message = consent_skipped_message("file.read");
        assert!(message.contains("Care note"));
        assert!(message.contains("file.read"));
        assert!(message.contains("Nothing in the block ran"));
        assert!(message.contains("You do not need to turn care off"));
        assert!(!message.to_ascii_lowercase().contains("permission denied"));
    }

    #[test]
    fn supportive_error_keeps_detail_and_adds_next_step() {
        let message = supportive_error_message("this program", "Undefined variable: total");
        assert!(message.contains("Undefined variable: total"));
        assert!(message.contains("remember name = ..."));
        assert!(message.contains("Take your time"));
    }

    #[test]
    fn care_welcome_names_belonging_and_exactness() {
        let message = care_enabled_message();
        assert!(message.contains("You are welcome here"));
        assert!(message.contains("exact where consent or safety matters"));
    }
}
