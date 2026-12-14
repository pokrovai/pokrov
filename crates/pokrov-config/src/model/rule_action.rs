use pokrov_core::{rehydrate::REVERSIBLE_TEMPLATE, types::PolicyAction};
use serde::{Deserialize, Serialize};

/// Kind of replacement a custom rule or a deterministic recognizer performs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleAction {
    Allow,
    Mask,
    Redact,
    Block,
    Token,
    Hash,
    Constant,
    Dictionary,
}

impl RuleAction {
    /// Engine policy action; `token`, `hash` and `constant` are the engine's `replace`.
    pub fn policy_action(self) -> PolicyAction {
        match self {
            Self::Allow => PolicyAction::Allow,
            Self::Mask => PolicyAction::Mask,
            Self::Redact => PolicyAction::Redact,
            Self::Block => PolicyAction::Block,
            Self::Token | Self::Hash | Self::Constant | Self::Dictionary => PolicyAction::Replace,
        }
    }

    /// Engine replacement template of a regex-matched rule.
    ///
    /// `token` emits reversible tokens, `hash` a stable digest marker and
    /// `constant` the configured text; every other action has no template.
    pub fn replacement_template(self, constant: Option<&str>) -> Option<String> {
        match self {
            Self::Token => Some(REVERSIBLE_TEMPLATE.to_string()),
            Self::Hash => Some("[ID_HASH]".to_string()),
            Self::Constant => constant.map(str::to_string),
            Self::Allow | Self::Mask | Self::Redact | Self::Block | Self::Dictionary => None,
        }
    }
}

/// Kind of replacement a whole detection category performs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CategoryAction {
    Allow,
    Mask,
    Token,
    Redact,
    Block,
}

impl CategoryAction {
    /// Engine policy action; `token` is the engine's `replace`.
    pub fn policy_action(self) -> PolicyAction {
        match self {
            Self::Allow => PolicyAction::Allow,
            Self::Mask => PolicyAction::Mask,
            Self::Token => PolicyAction::Replace,
            Self::Redact => PolicyAction::Redact,
            Self::Block => PolicyAction::Block,
        }
    }
}

#[cfg(test)]
mod tests {
    use pokrov_core::{rehydrate::REVERSIBLE_TEMPLATE, types::PolicyAction};

    use super::{CategoryAction, RuleAction};

    #[test]
    fn actions_map_to_engine_templates() {
        let table = [
            (RuleAction::Allow, PolicyAction::Allow, None),
            (RuleAction::Mask, PolicyAction::Mask, None),
            (RuleAction::Redact, PolicyAction::Redact, None),
            (RuleAction::Block, PolicyAction::Block, None),
            (RuleAction::Token, PolicyAction::Replace, Some(REVERSIBLE_TEMPLATE.to_string())),
            (RuleAction::Hash, PolicyAction::Replace, Some("[ID_HASH]".to_string())),
            (RuleAction::Constant, PolicyAction::Replace, Some("CONST".to_string())),
            (RuleAction::Dictionary, PolicyAction::Replace, None),
        ];

        for (action, policy_action, template) in table {
            assert_eq!(action.policy_action(), policy_action, "{action:?}");
            assert_eq!(action.replacement_template(Some("CONST")), template, "{action:?}");
        }
    }

    #[test]
    fn category_actions_map_to_engine_actions() {
        let table = [
            (CategoryAction::Allow, PolicyAction::Allow),
            (CategoryAction::Mask, PolicyAction::Mask),
            (CategoryAction::Token, PolicyAction::Replace),
            (CategoryAction::Redact, PolicyAction::Redact),
            (CategoryAction::Block, PolicyAction::Block),
        ];

        for (action, policy_action) in table {
            assert_eq!(action.policy_action(), policy_action, "{action:?}");
        }
    }
}
