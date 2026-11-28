//! Cross-artifact release gate for the prompt-guard specification.
//!
//! The check is a document contract: the specification's acceptance matrix
//! must assign a story and a named proof to every functional requirement and
//! success criterion, the plan must give each proof an observable assertion,
//! both constitution gates must govern operator-text admission, and no
//! published artifact may advertise removed behavior.

use std::{collections::BTreeMap, fs, path::Path};

const FR_IDS: [&str; 11] = [
    "FR-001", "FR-002", "FR-003", "FR-004", "FR-005", "FR-006", "FR-007", "FR-008",
    "FR-009", "FR-010", "FR-011",
];
const SC_IDS: [&str; 7] = ["SC-001", "SC-002", "SC-003", "SC-004", "SC-005", "SC-006", "SC-007"];

fn table_cells(line: &str) -> Vec<String> {
    line.trim()
        .trim_start_matches('|')
        .trim_end_matches('|')
        .split('|')
        .map(|cell| cell.trim().to_string())
        .collect()
}

/// Extracts backticked proof identifiers from a matrix cell. Only names with
/// an underscore are proofs; other code spans in an extended proof entry are
/// prose (for example `allow`, `block` or `system`).
fn proof_names(cell: &str) -> Vec<String> {
    cell.split('`')
        .enumerate()
        .filter(|(index, part)| index % 2 == 1 && part.contains('_'))
        .map(|(_, part)| part.to_string())
        .collect()
}

fn has_story(cell: &str) -> bool {
    cell.split(',').any(|part| part.trim().starts_with("US"))
}

fn negated(line: &str) -> bool {
    let lower = line.to_lowercase();
    ["reject", "must not", "never", "not ", "no ", "without", "forbidden", "removed"]
        .iter()
        .any(|token| lower.contains(token))
}

/// True when `needle` appears as a standalone word, so a proof identifier
/// such as `prompt_guard_builtin_precedence_is_fixed` is not mistaken for an
/// advertised configuration key.
fn mentions_word(line: &str, needle: &str) -> bool {
    let lower = line.to_lowercase();
    let is_boundary = |boundary: Option<char>| {
        boundary.map_or(true, |character| !(character.is_ascii_alphanumeric() || character == '_'))
    };
    let mut start = 0;
    while let Some(offset) = lower[start..].find(needle) {
        let position = start + offset;
        let before = lower[..position].chars().next_back();
        let after = lower[position + needle.len()..].chars().next();
        if is_boundary(before) && is_boundary(after) {
            return true;
        }
        start = position + needle.len();
    }
    false
}

fn read(root: &Path, relative: &str) -> String {
    let path = root.join(relative);
    fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{} must be readable: {error}", path.display()))
}

/// Panics with the missing ID or proof in the message when the specification,
/// plan or published artifacts disagree about the approved behavior.
pub fn assert_requirement_evidence_matrix(root: &Path) {
    let spec = read(root, "specs/016-prompt-guards/spec.md");
    let plan = read(root, "specs/016-prompt-guards/plan.md");

    // FR stories come from their requirement headings.
    let mut requirement_stories = BTreeMap::new();
    for line in spec.lines() {
        let Some(rest) = line.strip_prefix("**FR-") else { continue };
        let id = format!("FR-{}", &rest[..3]);
        let Some(heading_end) = line.find(").**") else { continue };
        let Some(story_start) = line[..heading_end].rfind('(') else { continue };
        let story = &line[story_start + 1..heading_end];
        requirement_stories.insert(id, story.to_string());
    }
    for id in FR_IDS {
        let story = requirement_stories
            .get(id)
            .unwrap_or_else(|| panic!("{id} has no requirement heading with a story"));
        assert!(has_story(story), "{id} story must name US1, US2 or US3: {story}");
    }
    for line in spec.lines() {
        let cells = table_cells(line);
        if cells.len() == 3 && SC_IDS.contains(&cells[0].as_str()) {
            assert!(has_story(&cells[1]), "{} needs a story: {line}", cells[0]);
            assert!(!cells[2].is_empty(), "{} needs a measure: {line}", cells[0]);
        }
    }

    // The plan's named-proof matrix supplies the observable assertion.
    let mut plan_assertions = BTreeMap::new();
    for line in plan.lines() {
        let cells = table_cells(line);
        if cells.len() != 3
            || cells[0].is_empty()
            || !cells[0].starts_with(|c: char| c.is_ascii_digit())
        {
            continue;
        }
        assert!(cells[1].contains('`'), "plan matrix proof cell must name a proof: {line}");
        assert!(cells[2].len() > 20, "plan matrix row needs an observable assertion: {line}");
        for proof in proof_names(&cells[1]) {
            plan_assertions.insert(proof, cells[2].clone());
        }
    }

    // The acceptance matrix must cover each FR and SC with a story and at
    // least one proof that the plan gives an observable assertion for.
    let acceptance = spec
        .split_once("## Acceptance Evidence")
        .map(|(_, section)| section)
        .unwrap_or_else(|| panic!("spec.md must publish an Acceptance Evidence matrix"));
    let mut covered: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for line in acceptance.lines() {
        let cells = table_cells(line);
        if cells.len() != 3 || !(cells[0].contains("FR-") || cells[0].contains("SC-")) {
            continue;
        }
        let proofs = proof_names(&cells[2]);
        for token in cells[0].split(',') {
            let token = token.trim();
            if !(FR_IDS.contains(&token) || SC_IDS.contains(&token)) {
                continue;
            }
            assert!(has_story(&cells[1]), "{token} acceptance row needs a story: {line}");
            assert!(!proofs.is_empty(), "{token} acceptance row needs a named proof: {line}");
            for proof in &proofs {
                assert!(
                    plan_assertions.contains_key(proof),
                    "{token} proof `{proof}` has no plan row with an observable assertion"
                );
            }
            covered.entry(token.to_string()).or_default().extend(proofs.iter().cloned());
        }
    }
    for id in FR_IDS.iter().chain(SC_IDS.iter()) {
        let proofs = covered
            .get(*id)
            .unwrap_or_else(|| panic!("{id} is missing from the acceptance evidence matrix"));
        assert!(!proofs.is_empty(), "{id} has no named proof in the acceptance matrix");
    }

    // Both constitution gates must constrain operator-content admission, not
    // just client content. The pre-design gate names operator text; the
    // post-design gate states the content-leaf verdict and role separation.
    let gates: Vec<&str> = plan
        .lines()
        .filter(|line| line.contains("| I. Sanitization before external access |"))
        .collect();
    assert_eq!(gates.len(), 2, "both constitution gates must state Principle I");
    let mut gates_naming_operator = 0;
    for gate in gates {
        let lower = gate.to_lowercase();
        if lower.contains("operator") {
            gates_naming_operator += 1;
        }
        assert!(
            lower.contains("static") || lower.contains("material") || lower.contains("content"),
            "gate must address static operator content: {gate}"
        );
        assert!(
            lower.contains("policy")
                || lower.contains("approved")
                || lower.contains("admit")
                || lower.contains("evaluat"),
            "gate must require policy admission of operator content: {gate}"
        );
    }
    assert!(
        gates_naming_operator >= 1,
        "at least one constitution gate must name operator text explicitly"
    );

    // No published artifact may advertise a removed control, unguarded replay
    // or role demotion; negative statements that reject them stay valid.
    let artifacts = [
        ("spec.md", spec),
        ("plan.md", plan),
        ("guard-dispatch.md", read(root, "specs/016-prompt-guards/contracts/guard-dispatch.md")),
        (
            "release-notes-guards.md",
            read(root, "specs/016-prompt-guards/release-notes-guards.md"),
        ),
        (
            "release-notes-responses.md",
            read(root, "specs/016-prompt-guards/release-notes-responses.md"),
        ),
        ("docs/configuration.md", read(root, "docs/configuration.md")),
        ("config/pokrov.example.yaml", read(root, "config/pokrov.example.yaml")),
        (
            "llm-routing.schema.yaml",
            read(root, "specs/003-llm-proxy/contracts/llm-routing.schema.yaml"),
        ),
        (
            "llm-proxy-api.yaml",
            read(root, "specs/003-llm-proxy/contracts/llm-proxy-api.yaml"),
        ),
        (
            "codex-responses-api.yaml",
            read(root, "specs/007-codex-agent-compat/contracts/codex-responses-api.yaml"),
        ),
    ];
    let removed = [
        ("guard_rejection", "the removed guard_rejection control"),
        ("builtin_precedence", "the removed builtin_precedence control"),
        ("unguarded replay", "unguarded replay"),
        ("role demotion", "role demotion"),
        ("demote a role", "role demotion"),
    ];
    for (name, text) in artifacts {
        for (index, line) in text.lines().enumerate() {
            for (needle, label) in removed {
                if mentions_word(line, needle) {
                    assert!(
                        negated(line),
                        "{name}:{} advertises {label} instead of rejecting it: {line}",
                        index + 1
                    );
                }
            }
            if mentions_word(line, "replay") {
                assert!(
                    negated(line),
                    "{name}:{} advertises replay instead of forbidding it: {line}",
                    index + 1
                );
            }
        }
    }
}
