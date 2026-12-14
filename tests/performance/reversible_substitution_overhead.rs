//! Release-mode latency budget for reversible substitutions: the request-side
//! cost of 50 keys on a 200 KiB leaf, the response-side restoration cost, the
//! stream-holdback cost of a token-only map, and a token-echo leaf carrying one
//! stand-in variant. Every fixture is generated before timing; each
//! measurement reports its median and nearest-rank p95. `tests/performance.rs`
//! compiles this module only for release builds.

use std::{
    collections::BTreeMap,
    hint::black_box,
    time::{Duration, Instant},
};

use pokrov_core::{
    rehydrate::{rehydrate_text, rehydrate_value, EventRehydrator, RehydrationMap, TokenDeriver},
    types::{
        CategoryActions, DetectionCategory, DictionaryRule, EvaluateRequest, EvaluationMode,
        EvaluatorConfig, PathClass, PolicyAction, PolicyProfile,
    },
    SanitizationEngine,
};
use serde_json::{json, Value};

const PROFILE_ID: &str = "custom";
const REHYDRATION_KEY: &str = "reversible-substitution-performance-key";
const WARMUPS: usize = 5;
const SAMPLES: usize = 30;

const KEY_COUNT: usize = 50;
const PAYLOAD_TARGET_BYTES: usize = 200 * 1024;
const PAYLOAD_OCCURRENCES: usize = 1_000;

const DELTA_COUNT: usize = 200;
const DELTA_TARGET_BYTES: usize = 4 * 1024;
const STREAM_TOKEN_COUNT: usize = 8;

const TOKEN_ECHO_COUNT: usize = 500;
const TOKEN_ECHO_LEAF_TARGET_BYTES: usize = 100 * 1024;
const TOKEN_ECHO_VARIANT_KEY: &str = "secret00";
const TOKEN_ECHO_VARIANT_VALUE: &str = "с3кр3т00";

const REQUEST_P95_BUDGET: Duration = Duration::from_millis(50);
const REQUEST_OVER_BASELINE_BUDGET: Duration = Duration::from_millis(25);
const RESPONSE_P95_BUDGET: Duration = Duration::from_millis(10);
const DELTA_BATCH_P95_BUDGET: Duration = Duration::from_millis(40);
const TOKEN_ECHO_P95_BUDGET: Duration = Duration::from_millis(5);

/// Sentences that each embed one key occurrence in mixed Russian and English
/// prose; the `{key}` placeholder is replaced by the current case form.
const KEY_SENTENCES: [&str; 6] = [
    "В отчёте указан {key} для проверки. ",
    "The report mentions {key} in the summary. ",
    "Оператор заметил {key} в журнале запросов. ",
    "A reviewer found {key} in the configuration. ",
    "Скрипт заменил {key} на безопасный псевдоним. ",
    "The scheduler references {key} while building the batch. ",
];

/// Sentences without keys, used to pad every fixture to its byte target.
const FILLER_SENTENCES: [&str; 4] = [
    "Мониторинг показывает ровную задержку, резервные копии сделаны, инцидентов нет. ",
    "The deployment window remains unchanged and the on-call engineer acknowledged the alert. ",
    "В журнале аудита остались только метаданные, исходные значения не сохранялись. ",
    "Dashboards show stable throughput while the team prepares the next release candidate. ",
];

/// Returns one key occurrence in lower, UPPER, or Capitalized form.
fn key_occurrence(index: usize, form: usize) -> String {
    let key = format!("secret{index:02}");
    match form % 3 {
        0 => key,
        1 => key.to_ascii_uppercase(),
        _ => {
            let mut chars = key.chars();
            let first = chars.next().expect("keys are non-empty");
            let upper = first.to_ascii_uppercase();
            let rest = chars.as_str();
            format!("{upper}{rest}")
        }
    }
}

/// Appends whole filler sentences until the text reaches `boundary` bytes.
fn append_filler_until(text: &mut String, boundary: usize, filler_index: &mut usize) {
    while text.len() < boundary {
        text.push_str(FILLER_SENTENCES[*filler_index % FILLER_SENTENCES.len()]);
        *filler_index += 1;
    }
}

/// Builds about 200 KiB of prose with exactly 1,000 key occurrences spread
/// evenly over the 50 keys and their three canonical case forms.
fn build_payload() -> String {
    let mut payload = String::with_capacity(PAYLOAD_TARGET_BYTES + 4096);
    let mut filler_index = 0usize;
    for occurrence in 0..PAYLOAD_OCCURRENCES {
        let key = key_occurrence(occurrence % KEY_COUNT, occurrence / KEY_COUNT);
        payload.push_str(&KEY_SENTENCES[occurrence % KEY_SENTENCES.len()].replace("{key}", &key));
        let boundary = PAYLOAD_TARGET_BYTES * (occurrence + 1) / PAYLOAD_OCCURRENCES;
        append_filler_until(&mut payload, boundary, &mut filler_index);
    }
    payload
}

fn dictionary_rule_with(words: BTreeMap<String, String>) -> DictionaryRule {
    DictionaryRule {
        rule_id: "custom.words".to_string(),
        category: DetectionCategory::Custom,
        priority: 100,
        enabled: true,
        words,
    }
}

fn dictionary_rule() -> DictionaryRule {
    let words = (0..KEY_COUNT)
        .map(|index| (format!("secret{index:02}"), format!("с3кр3т{index:02}")))
        .collect();
    dictionary_rule_with(words)
}

fn profile(dictionary_rules: Vec<DictionaryRule>) -> PolicyProfile {
    PolicyProfile {
        profile_id: PROFILE_ID.to_string(),
        mode_default: EvaluationMode::Enforce,
        category_actions: CategoryActions {
            secrets: PolicyAction::Allow,
            pii: PolicyAction::Allow,
            corporate_markers: PolicyAction::Allow,
            custom: PolicyAction::Allow,
        },
        mask_visible_suffix: 4,
        max_hits_per_request: 4096,
        custom_rules_enabled: true,
        disabled_builtin_rules: Vec::new(),
        custom_rules: Vec::new(),
        ner_enabled: false,
        dictionary_rules,
    }
}

fn engine_with(dictionary_rules: Vec<DictionaryRule>) -> SanitizationEngine {
    SanitizationEngine::new(EvaluatorConfig {
        default_profile: PROFILE_ID.to_string(),
        rehydration_key: Some(REHYDRATION_KEY.to_string()),
        profiles: BTreeMap::from([(PROFILE_ID.to_string(), profile(dictionary_rules))]),
    })
    .expect("sanitization engine should build")
}

fn request(payload: Value) -> EvaluateRequest {
    EvaluateRequest {
        request_id: "reversible-substitution-performance".to_string(),
        profile_id: PROFILE_ID.to_string(),
        mode: EvaluationMode::Enforce,
        payload,
        path_class: PathClass::Llm,
        effective_language: "en".to_string(),
        entity_scope_filters: Vec::new(),
        recognizer_family_filters: Vec::new(),
        allowlist_additions: Vec::new(),
    }
}

/// Mints one substitution variant into a request-scoped map through the public
/// engine path, so the restore measurement can run on a map that holds a
/// variant alongside minted tokens.
fn variant_map() -> RehydrationMap {
    let engine = engine_with(vec![dictionary_rule_with(BTreeMap::from([(
        TOKEN_ECHO_VARIANT_KEY.to_string(),
        TOKEN_ECHO_VARIANT_VALUE.to_string(),
    )]))]);
    let outcome = engine
        .evaluate_with_rehydration(request(json!({"content": TOKEN_ECHO_VARIANT_KEY})))
        .expect("variant minting evaluation should succeed");
    assert_eq!(
        outcome.rehydration.spans_total(),
        1,
        "the variant fixture must mint exactly one substituted span"
    );
    outcome.rehydration
}

/// Builds the map of measurement (f): one substitution variant plus 500
/// distinct minted tokens, returned with the token strings to echo.
fn token_echo_map() -> (RehydrationMap, Vec<String>) {
    let deriver = TokenDeriver::new(b"reversible-substitution-performance-deriver");
    let mut map = variant_map();
    let tokens = (0..TOKEN_ECHO_COUNT)
        .map(|index| map.token_for(&deriver, &format!("fragment-{index:03}")))
        .collect();
    (map, tokens)
}

/// Builds the about 100 KiB leaf of measurement (f): every minted token echoed
/// once and the single stand-in variant echoed once, surrounded by prose.
fn token_echo_leaf(tokens: &[String], variant: &str) -> String {
    let mut leaf = String::with_capacity(TOKEN_ECHO_LEAF_TARGET_BYTES + 4096);
    let mut filler_index = 0usize;
    for (position, token) in tokens.iter().enumerate() {
        let boundary = TOKEN_ECHO_LEAF_TARGET_BYTES * position / tokens.len();
        append_filler_until(&mut leaf, boundary, &mut filler_index);
        leaf.push_str(token);
        leaf.push(' ');
    }
    leaf.push_str(variant);
    leaf.push(' ');
    append_filler_until(&mut leaf, TOKEN_ECHO_LEAF_TARGET_BYTES, &mut filler_index);
    leaf
}

/// Builds 200 Chat Completions deltas of about 4 KiB of Cyrillic-heavy
/// content, each ending in a proper `__PKV_` prefix so the rehydrator must
/// hold back a tail. The map for this measurement has no substitution
/// variants, so the variant branch stays inert.
fn delta_events() -> Vec<String> {
    let mut content = String::with_capacity(DELTA_TARGET_BYTES + 256);
    let mut filler_index = 0usize;
    while content.len() + 4 < DELTA_TARGET_BYTES {
        content.push_str(FILLER_SENTENCES[filler_index % FILLER_SENTENCES.len()]);
        filler_index += 1;
    }
    content.push_str("__PK");
    let payload = json!({
        "object": "chat.completion.chunk",
        "choices": [{"index": 0, "delta": {"content": content}}],
    });
    let event = format!("data: {payload}");
    vec![event; DELTA_COUNT]
}

/// Builds a non-empty token map without any substitution variant, so stream
/// restoration scans for tokens but never enters the variant branch.
fn stream_token_map() -> RehydrationMap {
    let deriver = TokenDeriver::new(b"reversible-substitution-performance-stream");
    let mut map = RehydrationMap::new();
    for index in 0..STREAM_TOKEN_COUNT {
        map.token_for(&deriver, &format!("stream-fragment-{index:02}"));
    }
    map
}

/// Nearest-rank percentile over ascending samples: the value at zero-based
/// index `ceil(len × percent / 100) - 1`.
fn percentile(sorted: &[Duration], percent: usize) -> Duration {
    if sorted.is_empty() {
        return Duration::ZERO;
    }
    let index = (sorted.len() * percent).div_ceil(100).saturating_sub(1);
    sorted[index]
}

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1_000.0
}

/// Runs `warmups` untimed iterations, then records `samples` timed iterations
/// and returns them in ascending order.
fn timed_samples(warmups: usize, samples: usize, mut operation: impl FnMut()) -> Vec<Duration> {
    for _ in 0..warmups {
        operation();
    }
    let mut durations = Vec::with_capacity(samples);
    for _ in 0..samples {
        let started = Instant::now();
        operation();
        durations.push(started.elapsed());
    }
    durations.sort_unstable();
    durations
}

#[test]
fn substitution_overhead_stays_within_budget() {
    let prose = build_payload();
    let prose_bytes = prose.len();
    assert!(
        (195 * 1024..=215 * 1024).contains(&prose_bytes),
        "payload fixture is {prose_bytes} bytes, expected about 200 KiB"
    );
    let payload = json!({"content": prose});

    let engine = engine_with(vec![dictionary_rule()]);
    let baseline = engine_with(Vec::new());

    let reference = engine
        .evaluate_with_rehydration(request(payload.clone()))
        .expect("reference evaluation should succeed");
    let sanitized = reference
        .result
        .transform
        .sanitized_payload
        .clone()
        .expect("substitution evaluation must return a sanitized payload");
    let sanitized_text =
        sanitized["content"].as_str().expect("sanitized payload keeps the content leaf");
    assert!(
        !sanitized_text.to_lowercase().contains("secret"),
        "every key occurrence must be substituted before timing"
    );
    assert!(sanitized_text.contains("с3кр3т"), "the sanitized leaf must carry stand-in values");
    assert!(
        reference.rehydration.spans_total() >= PAYLOAD_OCCURRENCES as u32,
        "expected at least {PAYLOAD_OCCURRENCES} substituted spans, got {}",
        reference.rehydration.spans_total()
    );
    let restored = rehydrate_value(sanitized.clone(), &reference.rehydration).0;
    assert_eq!(
        restored, payload,
        "response restoration must reproduce the original payload byte-exactly"
    );
    let baseline_reference = baseline
        .evaluate_with_rehydration(request(payload.clone()))
        .expect("baseline evaluation should succeed");
    if let Some(value) = baseline_reference.result.transform.sanitized_payload.as_ref() {
        assert_eq!(value, &payload, "the baseline profile must not transform the payload");
    }

    let mut prepared_requests = (0..WARMUPS + SAMPLES).map(|_| request(payload.clone()));
    for _ in 0..WARMUPS {
        let outcome = engine
            .evaluate_with_rehydration(prepared_requests.next().expect("warmup request"))
            .expect("warmup evaluation should succeed");
        black_box(outcome);
    }
    let mut request_durations = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let request = prepared_requests.next().expect("measured request");
        let started = Instant::now();
        let outcome =
            engine.evaluate_with_rehydration(request).expect("measured evaluation should succeed");
        request_durations.push(started.elapsed());
        black_box(outcome);
    }
    request_durations.sort_unstable();

    let mut prepared_baseline_requests = (0..WARMUPS + SAMPLES).map(|_| request(payload.clone()));
    for _ in 0..WARMUPS {
        let outcome = baseline
            .evaluate_with_rehydration(prepared_baseline_requests.next().expect("warmup request"))
            .expect("baseline warmup should succeed");
        black_box(outcome);
    }
    let mut baseline_durations = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let request = prepared_baseline_requests.next().expect("measured request");
        let started = Instant::now();
        let outcome =
            baseline.evaluate_with_rehydration(request).expect("measured baseline should succeed");
        baseline_durations.push(started.elapsed());
        black_box(outcome);
    }
    baseline_durations.sort_unstable();

    let mut prepared_values = (0..WARMUPS + SAMPLES).map(|_| sanitized.clone());
    for _ in 0..WARMUPS {
        let restored = rehydrate_value(
            prepared_values.next().expect("warmup payload"),
            &reference.rehydration,
        );
        black_box(restored);
    }
    let mut response_durations = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let value = prepared_values.next().expect("measured payload");
        let started = Instant::now();
        let restored = rehydrate_value(value, &reference.rehydration);
        response_durations.push(started.elapsed());
        black_box(restored);
    }
    response_durations.sort_unstable();

    let events = delta_events();
    let delta_map = stream_token_map();
    assert!(!delta_map.is_empty(), "the stream fixture map must hold tokens");
    let mut probe = EventRehydrator::new_chat_completions(delta_map.clone());
    for event in &events {
        black_box(probe.rehydrate_event(event));
    }
    assert_eq!(
        probe.report().restored,
        0,
        "the stream fixture must carry no restorable token or variant"
    );
    let delta_durations = timed_samples(WARMUPS, SAMPLES, || {
        let mut rehydrator = EventRehydrator::new_chat_completions(delta_map.clone());
        let mut emitted_bytes = 0usize;
        for event in &events {
            emitted_bytes += rehydrator.rehydrate_event(event).len();
        }
        black_box(emitted_bytes);
    });

    let (variant_map, tokens) = token_echo_map();
    let leaf = token_echo_leaf(&tokens, TOKEN_ECHO_VARIANT_VALUE);
    let leaf_bytes = leaf.len();
    assert!(
        (99 * 1024..=105 * 1024).contains(&leaf_bytes),
        "token-echo fixture is {leaf_bytes} bytes, expected about 100 KiB"
    );
    let (probe_text, probe_report) = rehydrate_text(&leaf, &variant_map);
    assert_eq!(
        probe_report.restored as usize,
        TOKEN_ECHO_COUNT + 1,
        "the token-echo fixture must restore 500 tokens and one variant"
    );
    assert_eq!(probe_report.unrestored, 0, "the token-echo fixture must not carry anomaly markers");
    assert!(probe_text.contains("fragment-000"), "token originals must be restored");
    assert!(
        probe_text.contains(TOKEN_ECHO_VARIANT_KEY),
        "the stand-in variant must restore to its key"
    );
    let token_echo_durations = timed_samples(WARMUPS, SAMPLES, || {
        black_box(rehydrate_text(&leaf, &variant_map));
    });

    let request_median = percentile(&request_durations, 50);
    let request_p95 = percentile(&request_durations, 95);
    let baseline_median = percentile(&baseline_durations, 50);
    let baseline_p95 = percentile(&baseline_durations, 95);
    let response_median = percentile(&response_durations, 50);
    let response_p95 = percentile(&response_durations, 95);
    let delta_median = percentile(&delta_durations, 50);
    let delta_p95 = percentile(&delta_durations, 95);
    let token_echo_median = percentile(&token_echo_durations, 50);
    let token_echo_p95 = percentile(&token_echo_durations, 95);

    println!(
        "reversible_substitution_overhead case=request_with_map payload_bytes={prose_bytes} occurrences={PAYLOAD_OCCURRENCES} samples={SAMPLES} warmups={WARMUPS} median_ms={:.3} p95_ms={:.3} budget_p95_ms={}",
        millis(request_median),
        millis(request_p95),
        REQUEST_P95_BUDGET.as_millis()
    );
    println!(
        "reversible_substitution_overhead case=request_baseline payload_bytes={prose_bytes} occurrences={PAYLOAD_OCCURRENCES} samples={SAMPLES} warmups={WARMUPS} median_ms={:.3} p95_ms={:.3}",
        millis(baseline_median),
        millis(baseline_p95)
    );
    println!(
        "reversible_substitution_overhead case=response_rehydrate_value payload_bytes={prose_bytes} occurrences={PAYLOAD_OCCURRENCES} samples={SAMPLES} warmups={WARMUPS} median_ms={:.3} p95_ms={:.3} budget_p95_ms={}",
        millis(response_median),
        millis(response_p95),
        RESPONSE_P95_BUDGET.as_millis()
    );
    println!(
        "reversible_substitution_overhead case=stream_holdback_deltas events={DELTA_COUNT} delta_bytes={DELTA_TARGET_BYTES} samples={SAMPLES} warmups={WARMUPS} median_ms={:.3} p95_ms={:.3} budget_p95_ms={}",
        millis(delta_median),
        millis(delta_p95),
        DELTA_BATCH_P95_BUDGET.as_millis()
    );
    println!(
        "reversible_substitution_overhead case=token_echo_leaf leaf_bytes={leaf_bytes} tokens={TOKEN_ECHO_COUNT} variants=1 samples={SAMPLES} warmups={WARMUPS} median_ms={:.3} p95_ms={:.3} budget_p95_ms={} build=release",
        millis(token_echo_median),
        millis(token_echo_p95),
        TOKEN_ECHO_P95_BUDGET.as_millis()
    );

    assert!(
        request_p95 <= REQUEST_P95_BUDGET,
        "request p95 must be <= {}ms, got {:.3}ms",
        REQUEST_P95_BUDGET.as_millis(),
        millis(request_p95)
    );
    assert!(
        request_p95 <= baseline_p95 + REQUEST_OVER_BASELINE_BUDGET,
        "request p95 must stay within {}ms of the {:.3}ms baseline p95, got {:.3}ms",
        REQUEST_OVER_BASELINE_BUDGET.as_millis(),
        millis(baseline_p95),
        millis(request_p95)
    );
    assert!(
        response_p95 <= RESPONSE_P95_BUDGET,
        "response p95 must be <= {}ms, got {:.3}ms",
        RESPONSE_P95_BUDGET.as_millis(),
        millis(response_p95)
    );
    assert!(
        delta_p95 <= DELTA_BATCH_P95_BUDGET,
        "the 200 holdback deltas together must stay at or below {}ms p95, got {:.3}ms",
        DELTA_BATCH_P95_BUDGET.as_millis(),
        millis(delta_p95)
    );
    assert!(
        token_echo_p95 <= TOKEN_ECHO_P95_BUDGET,
        "the token-echo leaf p95 must be <= {}ms, got {:.3}ms",
        TOKEN_ECHO_P95_BUDGET.as_millis(),
        millis(token_echo_p95)
    );
}
