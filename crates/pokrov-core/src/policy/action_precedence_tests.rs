//! Precedence over overlapping actions: every off-diagonal cell of the C7
//! table in both hit directions, the priority fallback of the replace family,
//! and the longer-word rule of one dictionary rule.

use crate::{
    rehydrate::{CompiledSubstitution, REVERSIBLE_TEMPLATE},
    types::{DetectionCategory, DetectionHit, PolicyAction, ResolvedSpan},
};

use super::resolve_overlaps;

/// Priority shared by the equal-priority pairs of the table test.
const EQUAL_PRIORITY: u16 = 100;

/// One action of the precedence table, represented by the hit the engine
/// produces for it today.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TableAction {
    Allow,
    Dictionary,
    Mask,
    Token,
    Constant,
    Hash,
    Redact,
    Block,
}

/// Engine strictness group of a table action. `token`, `constant` and `hash`
/// share the engine's `replace` action and therefore one table row and column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RankGroup {
    Allow,
    Dictionary,
    Mask,
    Replace,
    Redact,
    Block,
}

/// C7 cell of one table direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cell {
    /// The new hit wins.
    New,
    /// The current span keeps the position.
    Current,
    /// The higher priority wins; at equal priority the smaller rule id wins.
    Priority,
}

impl TableAction {
    const ALL: [Self; 8] = [
        Self::Allow,
        Self::Dictionary,
        Self::Mask,
        Self::Token,
        Self::Constant,
        Self::Hash,
        Self::Redact,
        Self::Block,
    ];

    /// Engine action and replacement template of the hit this action produces.
    fn engine_shape(self) -> (PolicyAction, Option<String>) {
        match self {
            Self::Allow => (PolicyAction::Allow, None),
            Self::Dictionary => (PolicyAction::Replace, Some(CompiledSubstitution::template(0))),
            Self::Mask => (PolicyAction::Mask, None),
            Self::Token => (PolicyAction::Replace, Some(REVERSIBLE_TEMPLATE.to_string())),
            Self::Constant => (PolicyAction::Replace, Some("CONST".to_string())),
            Self::Hash => (PolicyAction::Replace, Some("[ID_HASH]".to_string())),
            Self::Redact => (PolicyAction::Redact, None),
            Self::Block => (PolicyAction::Block, None),
        }
    }

    /// Rank group that selects the table row or column of this action.
    fn rank_group(self) -> RankGroup {
        match self {
            Self::Allow => RankGroup::Allow,
            Self::Dictionary => RankGroup::Dictionary,
            Self::Mask => RankGroup::Mask,
            Self::Token | Self::Constant | Self::Hash => RankGroup::Replace,
            Self::Redact => RankGroup::Redact,
            Self::Block => RankGroup::Block,
        }
    }

    /// Action name used in rule ids and assertion messages.
    fn label(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Dictionary => "dictionary",
            Self::Mask => "mask",
            Self::Token => "token",
            Self::Constant => "constant",
            Self::Hash => "hash",
            Self::Redact => "redact",
            Self::Block => "block",
        }
    }

    /// Distinctive rule id of this action's hit at equal priority.
    fn rule_id(self) -> String {
        format!("custom.{}", self.label())
    }
}

/// Hit this action produces for the given position and priority.
fn hit(
    action: TableAction,
    rule_id: &str,
    start: usize,
    end: usize,
    priority: u16,
) -> DetectionHit {
    let (engine_action, replacement_template) = action.engine_shape();
    DetectionHit {
        rule_id: rule_id.to_string(),
        category: DetectionCategory::Custom,
        json_pointer: "/payload".to_string(),
        start,
        end,
        action: engine_action,
        priority,
        replacement_template,
    }
}

/// C7 cell lookup for the direction new hit versus current span.
fn cell(new: RankGroup, current: RankGroup) -> Cell {
    match (new, current) {
        (RankGroup::Allow, RankGroup::Allow) => Cell::Priority,
        (RankGroup::Allow, _) => Cell::Current,
        (RankGroup::Dictionary, RankGroup::Allow) => Cell::New,
        (RankGroup::Dictionary, RankGroup::Dictionary) => Cell::Priority,
        (RankGroup::Dictionary, RankGroup::Mask) => Cell::Current,
        (RankGroup::Dictionary, RankGroup::Replace) => Cell::Priority,
        (RankGroup::Dictionary, RankGroup::Redact | RankGroup::Block) => Cell::Current,
        (RankGroup::Mask, RankGroup::Allow | RankGroup::Dictionary) => Cell::New,
        (RankGroup::Mask, RankGroup::Mask) => Cell::Priority,
        (RankGroup::Mask, _) => Cell::Current,
        (RankGroup::Replace, RankGroup::Allow) => Cell::New,
        (RankGroup::Replace, RankGroup::Dictionary) => Cell::Priority,
        (RankGroup::Replace, RankGroup::Mask) => Cell::New,
        (RankGroup::Replace, RankGroup::Replace) => Cell::Priority,
        (RankGroup::Replace, RankGroup::Redact | RankGroup::Block) => Cell::Current,
        (RankGroup::Redact, RankGroup::Allow | RankGroup::Dictionary) => Cell::New,
        (RankGroup::Redact, RankGroup::Mask | RankGroup::Replace) => Cell::New,
        (RankGroup::Redact, RankGroup::Redact) => Cell::Priority,
        (RankGroup::Redact, RankGroup::Block) => Cell::Current,
        (RankGroup::Block, RankGroup::Block) => Cell::Priority,
        (RankGroup::Block, _) => Cell::New,
    }
}

/// Resolves two overlapping hits in both input orders and returns the single
/// resolved span. `current` starts earlier, so it is the span the new hit is
/// compared against, and the input order must not change the outcome.
fn resolved_pair(current: DetectionHit, new: DetectionHit) -> ResolvedSpan {
    let forward = resolve_overlaps(&[current.clone(), new.clone()]);
    let reverse = resolve_overlaps(&[new, current]);
    assert_eq!(forward.len(), 1, "overlapping hits must resolve to one span");
    assert_eq!(forward, reverse, "input order must not change the resolved span");
    forward[0].clone()
}

/// Pins the `priority` fallback of the table for one direction: the higher
/// priority wins even with the larger rule id, and at equal priority the
/// smaller rule id wins. Both outcomes are exercised in both hit directions.
fn assert_priority_fallback(new_action: TableAction, current_action: TableAction) {
    let scenarios = [
        (900u16, "custom.z", 1u16, "custom.a", "custom.z"),
        (1u16, "custom.a", 900u16, "custom.z", "custom.z"),
        (EQUAL_PRIORITY, "custom.a", EQUAL_PRIORITY, "custom.z", "custom.a"),
        (EQUAL_PRIORITY, "custom.z", EQUAL_PRIORITY, "custom.a", "custom.a"),
    ];

    for (new_priority, new_rule_id, current_priority, current_rule_id, expected_rule_id) in
        scenarios
    {
        let span = resolved_pair(
            hit(current_action, current_rule_id, 0, 8, current_priority),
            hit(new_action, new_rule_id, 4, 12, new_priority),
        );

        assert_eq!(
            span.winning_rule_id,
            expected_rule_id,
            "priority fallback for new {} against current {}",
            new_action.label(),
            current_action.label()
        );
    }
}

#[test]
fn every_pair_of_the_precedence_table_both_orders() {
    let mut checked_pairs = 0usize;

    for new_action in TableAction::ALL {
        for current_action in TableAction::ALL {
            if new_action == current_action {
                continue;
            }

            let new_rule_id = new_action.rule_id();
            let current_rule_id = current_action.rule_id();
            let expected = match cell(new_action.rank_group(), current_action.rank_group()) {
                Cell::New => new_action,
                Cell::Current => current_action,
                Cell::Priority => {
                    if new_rule_id < current_rule_id {
                        new_action
                    } else {
                        current_action
                    }
                }
            };

            let span = resolved_pair(
                hit(current_action, &current_rule_id, 0, 8, EQUAL_PRIORITY),
                hit(new_action, &new_rule_id, 4, 12, EQUAL_PRIORITY),
            );

            assert_eq!(
                span.winning_rule_id,
                expected.rule_id(),
                "C7 cell for new {} against current {}",
                new_action.label(),
                current_action.label()
            );
            assert_eq!(span.start, 0);
            assert_eq!(span.end, 12);
            checked_pairs += 1;
        }
    }

    assert_eq!(checked_pairs, 56);
}

#[test]
fn mask_beats_dictionary_regardless_of_priority() {
    let span = resolved_pair(
        hit(TableAction::Dictionary, "custom.dictionary", 0, 8, 900),
        hit(TableAction::Mask, "custom.mask", 4, 12, 1),
    );
    assert_eq!(span.winning_rule_id, "custom.mask");

    let span = resolved_pair(
        hit(TableAction::Mask, "custom.mask", 0, 8, 1),
        hit(TableAction::Dictionary, "custom.dictionary", 4, 12, 900),
    );
    assert_eq!(span.winning_rule_id, "custom.mask");
}

#[test]
fn token_beats_mask_regardless_of_priority() {
    let span = resolved_pair(
        hit(TableAction::Mask, "custom.mask", 0, 8, 900),
        hit(TableAction::Token, "custom.token", 4, 12, 1),
    );
    assert_eq!(span.winning_rule_id, "custom.token");

    let span = resolved_pair(
        hit(TableAction::Token, "custom.token", 0, 8, 1),
        hit(TableAction::Mask, "custom.mask", 4, 12, 900),
    );
    assert_eq!(span.winning_rule_id, "custom.token");
}

#[test]
fn same_rank_actions_fall_back_to_priority_then_rule_id() {
    let replace_actions =
        [TableAction::Token, TableAction::Constant, TableAction::Hash, TableAction::Dictionary];

    for (index, left) in replace_actions.iter().enumerate() {
        for right in &replace_actions[index + 1..] {
            assert_priority_fallback(*left, *right);
            assert_priority_fallback(*right, *left);
        }
    }
}

#[test]
fn same_action_pairs_fall_back_to_priority_then_rule_id() {
    for action in TableAction::ALL {
        assert_priority_fallback(action, action);
    }
}

#[test]
fn longer_word_of_one_dictionary_rule_wins_at_the_same_start() {
    let mut shorter = hit(TableAction::Dictionary, "custom.words", 0, 6, EQUAL_PRIORITY);
    shorter.replacement_template = Some(CompiledSubstitution::template(0));
    let mut longer = hit(TableAction::Dictionary, "custom.words", 0, 9, EQUAL_PRIORITY);
    longer.replacement_template = Some(CompiledSubstitution::template(1));

    // Both entries share the rule id and priority: the longer entry sorts
    // first and keeps the span, and the shorter entry cannot displace it.
    let span = resolved_pair(shorter, longer);
    assert_eq!(span.winning_rule_id, "custom.words");
    assert_eq!(span.start, 0);
    assert_eq!(span.end, 9);
    assert_eq!(span.replacement_template, Some(CompiledSubstitution::template(1)));
}
