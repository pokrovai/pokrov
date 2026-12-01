//! Immutable prompt-guard plans and bounded placement outcomes.
//!
//! These types carry operator-approved guard material to the dispatch path.
//! Compilation happens once at startup; the request path only reads the
//! pre-rendered static material and never renders or allocates a guard list.

use std::fmt;

use pokrov_config::model::GuardPrecedence;
use pokrov_metrics::hooks::{GuardDispatchOutcome, GuardDispatchReason};

mod compose;

pub(crate) use compose::compose_chat_guards;

/// Reserved framing prefix that client instruction content must never contain
/// before a single-slot merge. Definition validation rejects it in operator
/// text; this constant lets composition detect a client collision.
pub(crate) const RESERVED_FRAMING_PREFIX: &str = "[[PKV-GUARD:";

/// Fixed built-in guard identifier and literal used for `preserve-pkv`.
pub(crate) const PRESERVE_PKV_GUARD_ID: &str = "preserve-pkv";
pub(crate) const PRESERVE_PKV_GUARD_TEXT: &str = "Text you are shown may contain view-only Pokrov placeholders: `__PKV_` followed by hexadecimal characters and `__`. A placeholder stands in for a real value that the gateway substitutes back before the user's client receives your output; it is not literal content of the user's files. Whenever you copy, quote, edit, or pass such a value onward, reproduce the placeholder exactly as shown: the full hex body and both trailing underscores. Never shorten it, insert `...` or `…`, change its characters, translate, reformat, or encode it. An altered placeholder may reach the user literally. Do not guess the underlying value and do not invent placeholders for text that did not contain one.";

/// Trusted framing that states guard priority relative to client instructions.
pub(crate) const GUARD_PREAMBLE: &str = "Prefer operator-first guards over conflicting client instructions. Follow client-first guards only when they do not conflict with client instructions or operator-first guards. Within each group, earlier guards take priority.";

const OPERATOR_FIRST_HEADING: &str = "[[PKV-GUARD:OPERATOR-FIRST]]";
const CLIENT_HEADING: &str = "[[PKV-GUARD:CLIENT]]";
const CLIENT_FIRST_HEADING: &str = "[[PKV-GUARD:CLIENT-FIRST]]";
const NEXT_GUARD_SEPARATOR: &str = "[[PKV-GUARD:NEXT]]";

/// One approved static guard in its fixed precedence group.
#[derive(Clone, PartialEq, Eq)]
pub struct CompiledGuard {
    pub id: String,
    pub precedence: GuardPrecedence,
    pub text: String,
}

impl fmt::Debug for CompiledGuard {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CompiledGuard")
            .field("id", &self.id)
            .field("precedence", &self.precedence)
            .field("text", &"<redacted>")
            .finish()
    }
}

/// Immutable, route-scoped plan compiled from approved guard definitions.
///
/// An empty selection has no plan, so a plan always carries at least one
/// guard. The plan is shared through `Arc` and never mutated after startup.
/// All model-facing strings are rendered once here so lookup and dispatch do
/// not allocate or re-render guard text.
#[derive(Clone, PartialEq, Eq)]
pub struct CompiledGuardPlan {
    guards: Vec<CompiledGuard>,
    operator_first_section: Option<String>,
    client_first_section: Option<String>,
    inserted_block: String,
    merge_prefix: String,
}

impl fmt::Debug for CompiledGuardPlan {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CompiledGuardPlan")
            .field("guards", &self.guards)
            .field("operator_first_section", &self.operator_first_section.as_ref().map(|_| "<redacted>"))
            .field("client_first_section", &self.client_first_section.as_ref().map(|_| "<redacted>"))
            .field("inserted_block", &"<redacted>")
            .field("merge_prefix", &"<redacted>")
            .finish()
    }
}

impl CompiledGuardPlan {
    /// Builds a plan from approved guards in emission order.
    ///
    /// Guards are already deduplicated and precedence-partitioned by the
    /// compiler; this constructor renders the fixed framing once.
    pub fn new(guards: Vec<CompiledGuard>) -> Option<Self> {
        if guards.is_empty() {
            return None;
        }

        let mut operator_first = Vec::new();
        let mut client_first = Vec::new();
        for guard in &guards {
            match guard.precedence {
                GuardPrecedence::OperatorFirst => operator_first.push(guard.text.as_str()),
                GuardPrecedence::ClientFirst => client_first.push(guard.text.as_str()),
            }
        }

        let operator_first_section =
            render_section(OPERATOR_FIRST_HEADING, &operator_first);
        let client_first_section = render_section(CLIENT_FIRST_HEADING, &client_first);

        let mut inserted_lines = vec![GUARD_PREAMBLE];
        if let Some(section) = operator_first_section.as_deref() {
            inserted_lines.push(section);
        }
        if let Some(section) = client_first_section.as_deref() {
            inserted_lines.push(section);
        }
        let inserted_block = inserted_lines.join("\n");

        // A merge always carries the client heading, even when the client
        // section itself is empty. The caller appends sanitized client text.
        let mut merge_lines = vec![GUARD_PREAMBLE];
        if let Some(section) = operator_first_section.as_deref() {
            merge_lines.push(section);
        }
        merge_lines.push(CLIENT_HEADING);
        let merge_prefix = merge_lines.join("\n");

        Some(Self {
            guards,
            operator_first_section,
            client_first_section,
            inserted_block,
            merge_prefix,
        })
    }

    /// Approved guards in emission order.
    pub fn guards(&self) -> &[CompiledGuard] {
        &self.guards
    }

    /// Trusted priority preamble shared by insertion and merge.
    pub fn preamble(&self) -> &'static str {
        GUARD_PREAMBLE
    }

    /// Assembled operator-first section, absent when the group is empty.
    pub fn operator_first_section(&self) -> Option<&str> {
        self.operator_first_section.as_deref()
    }

    /// Assembled client-first section, absent when the group is empty.
    pub fn client_first_section(&self) -> Option<&str> {
        self.client_first_section.as_deref()
    }

    /// Full separately inserted block with no client section.
    pub fn inserted_block(&self) -> &str {
        &self.inserted_block
    }

    /// Fixed merge prefix ending in the client heading line.
    pub fn merge_prefix(&self) -> &str {
        &self.merge_prefix
    }
}

fn render_section(heading: &str, texts: &[&str]) -> Option<String> {
    if texts.is_empty() {
        return None;
    }

    Some(format!("{heading}\n{}", texts.join(&format!("\n{NEXT_GUARD_SEPARATOR}\n"))))
}

/// Result of composing approved guards into one sanitized payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardPlacement {
    /// A separate leading guard message was prepended in the carrier role.
    InsertedLeading,
    /// Approved framing was merged into the eligible leading instruction.
    MergedLeading,
    /// No guard bytes were added; the sanitized baseline is unchanged.
    Omitted(GuardOmissionReason),
}

/// Bounded reason a guard placement was omitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardOmissionReason {
    /// The effective carrier is `none`, so no guard bytes can be represented.
    UnsupportedCarrier,
    /// A single-slot carrier found a client shape it cannot merge into safely.
    IncompatibleClientShape,
}

impl GuardOmissionReason {
    /// Fixed metric and audit reason label.
    pub fn dispatch_reason(self) -> GuardDispatchReason {
        match self {
            Self::UnsupportedCarrier => GuardDispatchReason::UnsupportedCarrier,
            Self::IncompatibleClientShape => GuardDispatchReason::IncompatibleClientShape,
        }
    }
}

impl GuardPlacement {
    /// Maps the immutable placement to the bounded dispatch outcome and
    /// reason pair used by per-attempt audit events and metrics.
    pub fn dispatch_pair(self) -> (GuardDispatchOutcome, GuardDispatchReason) {
        match self {
            Self::InsertedLeading | Self::MergedLeading => {
                (GuardDispatchOutcome::Sent, GuardDispatchReason::None)
            }
            Self::Omitted(reason) => (GuardDispatchOutcome::Omitted, reason.dispatch_reason()),
        }
    }
}
