//! Native text event family classification and field naming.

/// Native text and reasoning field family.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum TextKind {
    OutputText,
    Refusal,
    ReasoningText,
    ReasoningSummaryText,
    CustomToolInput,
}

impl TextKind {
    pub(super) fn classify(event_type: &str) -> Option<(Self, bool)> {
        match event_type {
            "response.output_text.delta" => Some((Self::OutputText, false)),
            "response.output_text.done" => Some((Self::OutputText, true)),
            "response.refusal.delta" => Some((Self::Refusal, false)),
            "response.refusal.done" => Some((Self::Refusal, true)),
            "response.reasoning_text.delta" => Some((Self::ReasoningText, false)),
            "response.reasoning_text.done" => Some((Self::ReasoningText, true)),
            "response.reasoning_summary_text.delta" => {
                Some((Self::ReasoningSummaryText, false))
            }
            "response.reasoning_summary_text.done" => {
                Some((Self::ReasoningSummaryText, true))
            }
            "response.custom_tool_call_input.delta" => Some((Self::CustomToolInput, false)),
            "response.custom_tool_call_input.done" => Some((Self::CustomToolInput, true)),
            _ => None,
        }
    }

    pub(crate) fn part_event_kind(event_type: &str, part_type: &str) -> Option<Self> {
        match (event_type, part_type) {
            ("response.content_part.done", "output_text") => Some(Self::OutputText),
            ("response.content_part.done", "refusal") => Some(Self::Refusal),
            ("response.content_part.done", "reasoning_text") => Some(Self::ReasoningText),
            ("response.reasoning_summary_part.done", "summary_text") => {
                Some(Self::ReasoningSummaryText)
            }
            _ => None,
        }
    }

    pub(super) fn index_field(self) -> Option<&'static str> {
        match self {
            Self::ReasoningSummaryText => Some("summary_index"),
            Self::CustomToolInput => None,
            _ => Some("content_index"),
        }
    }

    pub(super) fn done_field(self) -> &'static str {
        match self {
            Self::Refusal => "refusal",
            Self::CustomToolInput => "input",
            _ => "text",
        }
    }
}
