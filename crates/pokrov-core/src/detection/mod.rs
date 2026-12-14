/// Shared deterministic helpers reused by native and configured recognizers.
pub mod deterministic;
mod runtime_rules;

pub use runtime_rules::{compile_custom_rules, detect_payload, CompiledCustomRule};
pub(crate) use runtime_rules::detect_payload_with_output_budget;

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::policy::resolve_overlaps;
    use crate::types::{
        CategoryActions, CustomRule, DetectionCategory, DeterministicContextPolicy,
        DeterministicNormalizationMode, DeterministicRuleKind, DeterministicRuleMetadata,
        DeterministicValidatorKind, EvaluationMode, PolicyAction, PolicyProfile,
    };

    use super::{compile_custom_rules, detect_payload};

    fn strict_profile() -> PolicyProfile {
        PolicyProfile {
            profile_id: "strict".to_string(),
            mode_default: EvaluationMode::Enforce,
            category_actions: CategoryActions {
                secrets: PolicyAction::Block,
                pii: PolicyAction::Redact,
                corporate_markers: PolicyAction::Mask,
                custom: PolicyAction::Redact,
            },
            mask_visible_suffix: 4,
            max_hits_per_request: 4096,
            custom_rules_enabled: true,
            disabled_builtin_rules: Vec::new(),
            custom_rules: vec![CustomRule {
                rule_id: "custom.project_andromeda".to_string(),
                category: DetectionCategory::CorporateMarkers,
                pattern: "(?i)project\\s+andromeda".to_string(),
                action: PolicyAction::Redact,
                priority: 900,
                replacement_template: None,
                enabled: true,
                deterministic: None,
            }],
            ner_enabled: true,
            dictionary_rules: Vec::new(),
        }
    }

    #[test]
    fn detects_built_in_and_custom_hits() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "content": "contact user@example.com for Project Andromeda, token sk-test-12345678"
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(hits.iter().any(|hit| hit.category == DetectionCategory::Pii));
        assert!(hits.iter().any(|hit| hit.category == DetectionCategory::Secrets));
        assert!(hits.iter().any(|hit| hit.rule_id == "custom.project_andromeda"));
    }

    #[test]
    fn domain_detector_ignores_file_names_but_keeps_domains() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");

        let files = json!({
            "content": "repo architecture.md preflight.go project.go src/main.go README.md logs/app.log"
        });
        let file_hits = detect_payload(&files, &profile, &custom, &[]).hits;
        assert!(
            !file_hits.iter().any(|hit| hit.rule_id == "builtin.pii.domain"),
            "file names must not be classified as domains: {file_hits:?}"
        );

        let domain = json!({"content": "host api.example.com"});
        let domain_hits = detect_payload(&domain, &profile, &custom, &[]).hits;
        assert!(
            domain_hits.iter().any(|hit| hit.rule_id == "builtin.pii.domain"),
            "real domain names must still be detected"
        );
    }

    #[test]
    fn disabled_project_rule_leaves_project_phrases_unmasked() {
        let mut profile = strict_profile();
        profile.disabled_builtin_rules = vec!["builtin.corporate.project_name".to_string()];
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({"content": "project task_status"});

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(
            hits.iter().all(|hit| hit.rule_id != "builtin.corporate.project_name"),
            "disabled project phrase rule must not emit hits: {hits:?}"
        );
    }

    #[test]
    fn disabled_builtin_rules_do_not_block_custom_domain_replacement() {
        let mut profile = strict_profile();
        profile.disabled_builtin_rules = vec![
            "builtin.pii.domain".to_string(),
            "builtin.pii.url".to_string(),
            "builtin.pii.ipv4".to_string(),
        ];
        profile.custom_rules.push(CustomRule {
            rule_id: "custom.internal_domain".to_string(),
            category: DetectionCategory::Pii,
            pattern: r"(?i)\b(?:[a-z0-9-]+\.)+internal\b".to_string(),
            action: PolicyAction::Replace,
            priority: 995,
            replacement_template: Some("[PKV_TOKEN]".to_string()),
            enabled: true,
            deterministic: None,
        });
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "content": "https://portal.example.internal/ssd/tools/sc/syndevt 203.0.113.10"
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(
            hits.iter().all(|hit| !hit.rule_id.starts_with("builtin.pii.")),
            "disabled PII built-ins must not emit hits: {hits:?}"
        );
        assert!(
            hits.iter().any(|hit| hit.rule_id == "custom.internal_domain"),
            "the targeted domain replacement must still run"
        );
    }

    #[test]
    fn detects_high_confidence_bearer_style_secret_tokens() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "content": "Authorization: Bearer ghp_1234567890abcdef1234567890abcdef1234"
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(
            hits.iter().any(|hit| hit.rule_id == "builtin.secrets.bearer_token"),
            "bearer token should be detected as a secret family hit"
        );
        assert!(
            hits.iter().any(|hit| hit.category == DetectionCategory::Secrets),
            "bearer token should produce a secret-category hit"
        );
    }

    #[test]
    fn detects_authorization_basic_tokens() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "content": "Authorization: Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ=="
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(
            hits.iter().any(|hit| hit.rule_id == "builtin.secrets.basic_token"),
            "authorization basic token should be detected as a secret family hit"
        );
        assert!(
            hits.iter().any(|hit| hit.category == DetectionCategory::Secrets),
            "authorization basic token should produce a secret-category hit"
        );
    }

    #[test]
    fn detects_generic_standalone_sk_api_key_tokens() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "content": "Use temporary key sk-live-prod-1234567890abcdef1234567890 for smoke test"
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(
            hits.iter().any(|hit| hit.rule_id == "builtin.secrets.sk_api_key"),
            "sk-prefixed key should be detected by dedicated sk-api-key rule"
        );
        assert!(
            hits.iter().any(|hit| hit.category == DetectionCategory::Secrets),
            "sk-prefixed key should produce a secret-category hit"
        );
    }

    #[test]
    fn detects_secret_assignment_tokens() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "content": "token=ghp_1234567890abcdef1234567890abcdef1234"
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(
            hits.iter().any(|hit| hit.rule_id == "builtin.secrets.secret_assignment"),
            "token assignment should be detected as a secret assignment"
        );
        assert!(
            hits.iter().any(|hit| hit.category == DetectionCategory::Secrets),
            "token assignment should produce a secret-category hit"
        );
    }

    #[test]
    fn detects_standalone_github_pat_like_tokens() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "content": "temporary credential ghp_1234567890abcdef1234567890abcdef1234 leaked in logs"
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(
            hits.iter().any(|hit| hit.rule_id == "builtin.secrets.github_pat"),
            "standalone GitHub PAT-like token should be detected as a secret"
        );
    }

    #[test]
    fn detects_bearer_jwt_like_tokens() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "content": "Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0In0.sgnature1234567890"
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(
            hits.iter().any(|hit| hit.rule_id == "builtin.secrets.bearer_token"),
            "bearer JWT token should be detected by bearer-token secret rule"
        );
    }

    #[test]
    fn detects_standalone_jwt_and_rejects_two_segment_tokens() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let token = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
        let content = format!("session credential {token}");
        let payload = json!({"content": content});

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;
        let jwt_hit = hits
            .iter()
            .find(|hit| hit.rule_id == "builtin.secrets.jwt")
            .expect("standalone JWT should be detected");
        assert_eq!(&content[jwt_hit.start..jwt_hit.end], token);

        let two_segment = json!({
            "content": "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0"
        });
        let two_segment_hits = detect_payload(&two_segment, &profile, &custom, &[]).hits;
        assert!(
            !two_segment_hits.iter().any(|hit| hit.rule_id == "builtin.secrets.jwt"),
            "two-segment JWT-like text must not match the three-segment JWT rule"
        );
    }

    #[test]
    fn bearer_jwt_overlap_prefers_bearer_token_rule() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "content": "Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0In0.sgnature1234567890"
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;
        let spans = resolve_overlaps(&hits);

        let winner = spans
            .iter()
            .find(|span| span.winning_rule_id == "builtin.secrets.bearer_token")
            .expect("bearer token rule should win the overlapping span");
        assert!(
            winner.suppressed_rule_ids.iter().any(|rule_id| rule_id == "builtin.secrets.jwt"),
            "JWT rule should be suppressed by the higher-priority bearer rule: {winner:?}"
        );
        assert!(
            !spans.iter().any(|span| span.winning_rule_id == "builtin.secrets.jwt"),
            "JWT rule must not win when it is part of a bearer credential"
        );
    }

    #[test]
    fn detects_known_aws_access_key_ids_and_rejects_malformed_shapes() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({"content": "credential AKIAIOSFODNN7EXAMPLE leaked"});

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;
        assert!(
            hits.iter().any(|hit| hit.rule_id == "builtin.secrets.aws_access_key_id"),
            "known AWS access key prefix with a 16-character body should be detected"
        );

        for candidate in ["BKIAIOSFODNN7EXAMPLE", "AKIAIOSFODNN7EXAMPL", "AKIAIOSFODNN7EXAMPLEX"] {
            let payload = json!({"content": format!("credential {candidate} leaked")});
            let hits = detect_payload(&payload, &profile, &custom, &[]).hits;
            assert!(
                !hits.iter().any(|hit| hit.rule_id == "builtin.secrets.aws_access_key_id"),
                "malformed AWS access key candidate must not match: {candidate}"
            );
        }
    }

    #[test]
    fn detects_complete_pem_private_key_blocks_only() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let pem = concat!(
            "-----BEGIN RSA PRIVATE KEY-----\n",
            "MIIEpAIBAAKCAQEA1234567890abcdefghijklmnopqrstuvwxyzABCD\n",
            "-----END RSA PRIVATE KEY-----"
        );
        let content = format!("credentials:\n{pem}\nDone");
        let payload = json!({"content": content});

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;
        let pem_hit = hits
            .iter()
            .find(|hit| hit.rule_id == "builtin.secrets.pem_private_key")
            .expect("complete PEM private key block should be detected");
        assert_eq!(&content[pem_hit.start..pem_hit.end], pem);
        assert_eq!(pem_hit.json_pointer, "/content");

        let truncated = "credentials:\n-----BEGIN PRIVATE KEY-----\nMIIEpAIBAAKCAQEA1234567890\n";
        let truncated_hits =
            detect_payload(&json!({"content": truncated}), &profile, &custom, &[]).hits;
        assert!(
            !truncated_hits.iter().any(|hit| hit.rule_id == "builtin.secrets.pem_private_key"),
            "truncated PEM without an END line must not match"
        );

        for block in [
            "-----BEGIN PUBLIC KEY-----\nMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8A\n-----END PUBLIC KEY-----",
            "-----BEGIN CERTIFICATE-----\nMIIBszCCAVmgAwIBAgIJAO0\n-----END CERTIFICATE-----",
        ] {
            let hits = detect_payload(&json!({"content": block}), &profile, &custom, &[]).hits;
            assert!(
                !hits.iter().any(|hit| hit.rule_id == "builtin.secrets.pem_private_key"),
                "non-private-key PEM block must not match: {block}"
            );
        }
    }

    #[test]
    fn detects_url_candidates() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "content": "Report is available at https://financialreports.com/revenue/q2"
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(
            hits.iter().any(|hit| hit.rule_id == "builtin.pii.url"),
            "url should be detected by builtin url rule"
        );
    }

    #[test]
    fn detects_domain_candidates_with_context_terms() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "content": "Service domain api.internal-example.com is used as an endpoint"
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(
            hits.iter().any(|hit| hit.rule_id == "builtin.pii.domain"),
            "domain should be detected by builtin domain rule when lexical context is explicit"
        );
    }

    #[test]
    fn rejects_domain_candidates_without_context_terms() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "content": "internal-example.com"
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(
            !hits.iter().any(|hit| hit.rule_id == "builtin.pii.domain"),
            "domain rule should require lexical context before matching"
        );
    }

    #[test]
    fn detects_ipv4_candidates() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "content": "ingress source IP 215.114.180.213 exceeded threshold"
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(
            hits.iter().any(|hit| hit.rule_id == "builtin.pii.ipv4"),
            "valid ipv4 should be detected by builtin ipv4 rule"
        );
    }

    #[test]
    fn rejects_invalid_ipv4_candidates() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "content": "invalid diagnostic IP 999.114.180.213 should not be treated as real ipv4"
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(
            !hits.iter().any(|hit| hit.rule_id == "builtin.pii.ipv4"),
            "out-of-range ipv4 octets should not match builtin ipv4 rule"
        );
    }

    #[test]
    fn detects_phone_numbers_with_identity_context() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "content": "Her phone number is 707-859-9753."
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(
            hits.iter().any(|hit| hit.rule_id == "builtin.pii.phone"),
            "phone number with lexical phone context should be detected"
        );
    }

    #[test]
    fn detects_russian_phone_number_formats() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let samples = [
            "+79001234567",
            "89001234567",
            "8 900 123 45 59",
            "8-900-123-45-59",
            "8 (900) 123 45 69",
        ];

        for sample in samples {
            let payload = json!({
                "content": format!("contact {}", sample)
            });
            let hits = detect_payload(&payload, &profile, &custom, &[]).hits;
            assert!(
                hits.iter().any(|hit| hit.rule_id == "builtin.pii.phone"),
                "expected russian phone format to be detected: {sample}"
            );
        }
    }

    #[test]
    fn rejects_invalid_phone_candidates() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "content": "Build id 707-859-975 is used in staging"
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(
            !hits.iter().any(|hit| hit.rule_id == "builtin.pii.phone"),
            "invalid short phone candidate should not match builtin phone rule"
        );
    }

    #[test]
    fn rejects_phone_candidates_without_phone_context() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "content": "raw sequence 8-900-123-45-59 should stay as numeric text without lexical signal"
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(
            !hits.iter().any(|hit| hit.rule_id == "builtin.pii.phone"),
            "phone rule should require lexical context before matching"
        );
    }

    #[test]
    fn detects_phone_numbers_in_phone_named_fields_without_lexical_context() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "tool_args": {
                "phone_number": "+79001234567"
            }
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(
            hits.iter().any(|hit| hit.rule_id == "builtin.pii.phone_field"),
            "phone-like structured keys should detect phone values without free-text context"
        );
    }

    #[test]
    fn detects_person_name_fields_in_structured_json() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "tool_args": {
                "first_name": "Ivan",
                "last_name": "Petrov",
                "middle_name": "Sergeevich"
            }
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(
            hits.iter().filter(|hit| hit.rule_id == "builtin.pii.name_field").count() >= 3,
            "first, last, and middle name fields should each be detected by field-gated name rule"
        );
    }

    #[test]
    fn detects_extended_person_name_fields_in_structured_json() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "tool_args": {
                "full_name": "Ivan Petrov",
                "author": "Maksim Fedorov",
                "committer": "Daria Ivanova",
                "contact_name": "Elena Smirnova",
                "user": {
                    "name": "Pavel Sokolov"
                },
                "user.name": "Nikolay Voronov"
            }
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;
        let pointers = hits
            .iter()
            .filter(|hit| hit.rule_id == "builtin.pii.name_field")
            .map(|hit| hit.json_pointer.as_str())
            .collect::<std::collections::BTreeSet<_>>();

        assert!(pointers.contains("/tool_args/full_name"));
        assert!(pointers.contains("/tool_args/author"));
        assert!(pointers.contains("/tool_args/committer"));
        assert!(pointers.contains("/tool_args/contact_name"));
        assert!(pointers.contains("/tool_args/user/name"));
        assert!(pointers.contains("/tool_args/user.name"));
    }

    #[test]
    fn does_not_detect_name_rule_outside_name_fields() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "tool_args": {
                "display_name": "Ivan",
                "module": "first_name_handler"
            }
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(
            !hits.iter().any(|hit| hit.rule_id == "builtin.pii.name_field"),
            "field-gated name rule must not trigger outside explicit first/last/middle name keys"
        );
    }

    #[test]
    fn detects_nested_identity_fields_in_structured_payload() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "payload": {
                "owner": {
                    "profile": {
                        "name": "Фамилия Имя Отчество",
                        "email": "owner.alias@corp.test",
                        "directory": {
                            "id": "1234567890123456",
                            "name": "Фамилия Имя Отчество (1234567)"
                        },
                        "account": {
                            "id": "11111111-2222-3333-4444-555555555555",
                            "username": "owner.user.a"
                        }
                    },
                    "team": {
                        "name": "Internal Platform",
                        "unit_id": "TEAM-PRIMARY-01"
                    },
                    "supervisor": {
                        "name": "Тестовый Пользователь Третий",
                        "email": "manager.alias@corp.test",
                        "identity": {
                            "id": "22222222-3333-4444-5555-666666666666",
                            "username": "manager.user.b"
                        }
                    },
                    "backupEmail": "ops.alias@corp.test"
                }
            }
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;
        let identity_hits = hits
            .iter()
            .filter(|hit| hit.rule_id == "builtin.pii.person_identity_field")
            .map(|hit| hit.json_pointer.as_str())
            .collect::<std::collections::BTreeSet<_>>();
        let id_hits = hits
            .iter()
            .filter(|hit| hit.rule_id == "builtin.pii.person_id_field")
            .map(|hit| hit.json_pointer.as_str())
            .collect::<std::collections::BTreeSet<_>>();
        let email_hits = hits.iter().filter(|hit| hit.rule_id == "builtin.pii.email").count();

        assert!(identity_hits.contains("/payload/owner/profile/name"));
        assert!(identity_hits.contains("/payload/owner/profile/directory/name"));
        assert!(identity_hits.contains("/payload/owner/profile/account/username"));
        assert!(identity_hits.contains("/payload/owner/supervisor/name"));
        assert!(identity_hits.contains("/payload/owner/supervisor/identity/username"));
        assert!(id_hits.contains("/payload/owner/profile/directory/id"));
        assert!(id_hits.contains("/payload/owner/profile/account/id"));
        assert!(id_hits.contains("/payload/owner/supervisor/identity/id"));
        assert!(!identity_hits.contains("/payload/owner/team/name"));
        assert!(!id_hits.contains("/payload/owner/team/unit_id"));
        assert_eq!(email_hits, 3, "all nested emails should be detected");
    }

    #[test]
    fn detects_customer_account_and_swift_fields_in_structured_json() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "tool_args": {
                "customer_id": "cust_prod_90210",
                "account_number": "C37529641",
                "swift_bic": "GHTBUS45KLX"
            }
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(hits.iter().any(|hit| hit.rule_id == "builtin.pii.customer_id_field"));
        assert!(hits.iter().any(|hit| hit.rule_id == "builtin.pii.account_number_field"));
        assert!(hits.iter().any(|hit| hit.rule_id == "builtin.pii.swift_bic_field"));
    }

    #[test]
    fn does_not_detect_contextual_identifier_rules_outside_target_fields() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "tool_args": {
                "status": "cust_prod_90210",
                "note": "account C37529641",
                "code": "GHTBUS45KLX"
            }
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(!hits.iter().any(|hit| hit.rule_id == "builtin.pii.customer_id_field"));
        assert!(!hits.iter().any(|hit| hit.rule_id == "builtin.pii.account_number_field"));
        assert!(!hits.iter().any(|hit| hit.rule_id == "builtin.pii.swift_bic_field"));
    }

    #[test]
    fn detects_medical_record_number_patterns() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "content": "medical record number MRN-602675 was referenced in ticket"
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(hits.iter().any(|hit| hit.rule_id == "builtin.pii.medical_record_number"));
    }

    #[test]
    fn detects_license_plate_patterns() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "content": "Vehicle checkpoint confirms plate FTR 832 for cargo route"
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(hits.iter().any(|hit| hit.rule_id == "builtin.pii.license_plate"));
    }

    #[test]
    fn rejects_license_plate_like_noise() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "content": "build tag XY123 should not be treated as plate"
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(!hits.iter().any(|hit| hit.rule_id == "builtin.pii.license_plate"));
    }

    #[test]
    fn detects_en_address_like_high_risk_patterns() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "content": "I live at 87 Avenida De La Estrella and work remotely"
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(hits.iter().any(|hit| hit.rule_id == "builtin.pii.en_address_like_high_risk"));
    }

    #[test]
    fn detects_compact_directional_street_patterns() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "content": "Commute to clinic at S Broadway 61915 for the on-call shift"
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(
            hits.iter().any(|hit| hit.rule_id == "builtin.pii.en_address_like_high_risk"),
            "directional street with trailing building number should be detected"
        );
    }

    #[test]
    fn rejects_non_address_numeric_noise() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "content": "Build matrix has 87 modules and 123 tasks"
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(!hits.iter().any(|hit| hit.rule_id == "builtin.pii.en_address_like_high_risk"));
    }

    #[test]
    fn detects_identity_context_name_phrases() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "content": "signed by Ivan Petrov and approved for release"
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(hits.iter().any(|hit| hit.rule_id == "builtin.pii.identity_context_name"));
    }

    #[test]
    fn detects_identity_context_i_am_and_contact_phrases() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "content": "I am Ivan Petrov, contact: Daria Ivanova for approvals"
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(
            hits.iter().any(|hit| hit.rule_id == "builtin.pii.identity_context_name"),
            "identity context rule should detect i am/contact phrases"
        );
    }

    #[test]
    fn rejects_identity_name_rule_for_code_like_text() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "content": "author: main.rs and module signed_by_parser should stay untouched"
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(!hits.iter().any(|hit| hit.rule_id == "builtin.pii.identity_context_name"));
    }

    #[test]
    fn table_driven_builtin_context_gated_rules() {
        struct Case {
            name: &'static str,
            payload: serde_json::Value,
            expected_rule: Option<&'static str>,
        }

        let cases = [
            Case {
                name: "phone_with_lexical_context",
                payload: json!({
                    "content": "call me at +79001234567"
                }),
                expected_rule: Some("builtin.pii.phone"),
            },
            Case {
                name: "phone_without_context_in_free_text",
                payload: json!({
                    "content": "+79001234567"
                }),
                expected_rule: None,
            },
            Case {
                name: "phone_in_structured_phone_field",
                payload: json!({
                    "tool_args": {
                        "phone_number": "+79001234567"
                    }
                }),
                expected_rule: Some("builtin.pii.phone_field"),
            },
            Case {
                name: "identity_name_with_context_phrase",
                payload: json!({
                    "content": "signed by Ivan Petrov"
                }),
                expected_rule: Some("builtin.pii.identity_context_name"),
            },
            Case {
                name: "identity_name_with_i_am_phrase",
                payload: json!({
                    "content": "I am Ivan Petrov"
                }),
                expected_rule: Some("builtin.pii.identity_context_name"),
            },
            Case {
                name: "identity_name_with_contact_phrase",
                payload: json!({
                    "content": "contact: Daria Ivanova"
                }),
                expected_rule: Some("builtin.pii.identity_context_name"),
            },
            Case {
                name: "identity_name_in_code_like_text",
                payload: json!({
                    "content": "author: main.rs"
                }),
                expected_rule: None,
            },
            Case {
                name: "identity_name_without_context_phrase",
                payload: json!({
                    "content": "Ivan Petrov approved release"
                }),
                expected_rule: None,
            },
        ];

        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");

        for case in cases {
            let hits = detect_payload(&case.payload, &profile, &custom, &[]).hits;
            let matched = case
                .expected_rule
                .is_some_and(|rule_id| hits.iter().any(|hit| hit.rule_id == rule_id));
            assert_eq!(
                matched,
                case.expected_rule.is_some(),
                "unexpected match result for case {}",
                case.name
            );
        }
    }

    #[test]
    fn respects_deterministic_hit_sort_order_contract() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({"content": "project andromeda sk-test-00000000"});

        let mut hits = detect_payload(&payload, &profile, &custom, &[]).hits;
        hits.sort_by(|left, right| {
            left.start
                .cmp(&right.start)
                .then_with(|| right.end.cmp(&left.end))
                .then_with(|| right.priority.cmp(&left.priority))
                .then_with(|| left.rule_id.cmp(&right.rule_id))
        });

        let expected = hits.clone();
        hits.sort_by(|left, right| {
            left.start
                .cmp(&right.start)
                .then_with(|| right.end.cmp(&left.end))
                .then_with(|| right.priority.cmp(&left.priority))
                .then_with(|| left.rule_id.cmp(&right.rule_id))
        });

        assert_eq!(hits, expected);
    }

    #[test]
    fn suppresses_exact_allowlist_matches_from_request() {
        let profile = strict_profile();
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({"content": "token sk-test-00000000"});

        let hits = detect_payload(&payload, &profile, &custom, &["sk-test-00000000".to_string()]).hits;

        assert!(hits.is_empty());
    }

    #[test]
    fn deterministic_context_penalty_reduces_priority_for_negative_terms() {
        let mut profile = strict_profile();
        profile.custom_rules = vec![CustomRule {
            rule_id: "deterministic.payment_card.pattern.pan".to_string(),
            category: DetectionCategory::Secrets,
            pattern: "\\b\\d(?:[ -]?\\d){12,15}\\b".to_string(),
            action: PolicyAction::Block,
            priority: 200,
            replacement_template: None,
            enabled: true,
            deterministic: Some(DeterministicRuleMetadata {
                recognizer_id: "payment_card".to_string(),
                allowlist_exact: Vec::new(),
                rule: DeterministicRuleKind::Pattern {
                    validator: DeterministicValidatorKind::None,
                    normalization: DeterministicNormalizationMode::Preserve,
                    context: Some(DeterministicContextPolicy {
                        positive_terms: Vec::new(),
                        negative_terms: vec!["demo".to_string()],
                        score_boost: 10,
                        score_penalty: 10,
                        window: 32,
                        suppress_on_negative: false,
                    }),
                },
            }),
        }];
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({"content": "demo card 4111 1111 1111 1111"});

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;
        let deterministic_hit = hits
            .iter()
            .find(|hit| hit.rule_id == "deterministic.payment_card.pattern.pan")
            .expect("deterministic hit must exist");
        assert!(deterministic_hit.priority < 200);
    }

    #[test]
    fn deterministic_luhn_validator_rejects_invalid_candidate() {
        let mut profile = strict_profile();
        profile.custom_rules = vec![CustomRule {
            rule_id: "deterministic.payment_card.pattern.pan".to_string(),
            category: DetectionCategory::Secrets,
            pattern: "\\b\\d(?:[ -]?\\d){12,15}\\b".to_string(),
            action: PolicyAction::Block,
            priority: 200,
            replacement_template: None,
            enabled: true,
            deterministic: Some(DeterministicRuleMetadata {
                recognizer_id: "payment_card".to_string(),
                allowlist_exact: Vec::new(),
                rule: DeterministicRuleKind::Pattern {
                    validator: DeterministicValidatorKind::Luhn,
                    normalization: DeterministicNormalizationMode::Preserve,
                    context: None,
                },
            }),
        }];
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({"content": "card 4111 1111 1111 1112"});

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;
        assert!(
            !hits.iter().any(|hit| hit.rule_id == "deterministic.payment_card.pattern.pan"),
            "deterministic luhn rule must reject invalid candidate"
        );
    }

    #[test]
    fn deterministic_profile_allowlist_suppresses_pattern_hit() {
        let mut profile = strict_profile();
        profile.custom_rules = vec![CustomRule {
            rule_id: "deterministic.payment_card.pattern.pan".to_string(),
            category: DetectionCategory::Secrets,
            pattern: "\\b\\d(?:[ -]?\\d){12,15}\\b".to_string(),
            action: PolicyAction::Block,
            priority: 200,
            replacement_template: None,
            enabled: true,
            deterministic: Some(DeterministicRuleMetadata {
                recognizer_id: "payment_card".to_string(),
                allowlist_exact: vec!["4111 1111 1111 1111".to_string()],
                rule: DeterministicRuleKind::Pattern {
                    validator: DeterministicValidatorKind::None,
                    normalization: DeterministicNormalizationMode::Preserve,
                    context: None,
                },
            }),
        }];

        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({"content": "card 4111 1111 1111 1111"});

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;
        assert!(
            !hits.iter().any(|hit| hit.rule_id == "deterministic.payment_card.pattern.pan"),
            "profile-level deterministic allowlist must suppress matching candidate"
        );
    }

    #[test]
    fn deterministic_allowlist_uses_rule_normalization_mode() {
        let mut profile = strict_profile();
        profile.custom_rules = vec![CustomRule {
            rule_id: "deterministic.payment_card.pattern.pan".to_string(),
            category: DetectionCategory::Secrets,
            pattern: "\\b\\d(?:[ -]?\\d){12,15}\\b".to_string(),
            action: PolicyAction::Block,
            priority: 200,
            replacement_template: None,
            enabled: true,
            deterministic: Some(DeterministicRuleMetadata {
                recognizer_id: "payment_card".to_string(),
                allowlist_exact: vec!["4111-1111-1111-1111".to_string()],
                rule: DeterministicRuleKind::Pattern {
                    validator: DeterministicValidatorKind::None,
                    normalization: DeterministicNormalizationMode::AlnumLowercase,
                    context: None,
                },
            }),
        }];

        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({"content": "card 4111 1111 1111 1111"});

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;
        assert!(
            !hits.iter().any(|hit| hit.rule_id == "deterministic.payment_card.pattern.pan"),
            "allowlist suppression must follow rule normalization mode"
        );
    }

    #[test]
    fn caps_fine_grained_hits_per_request_and_coalesces_the_remainder() {
        let mut profile = strict_profile();
        profile.max_hits_per_request = 2;
        profile.custom_rules = vec![CustomRule {
            rule_id: "custom.repeat_x".to_string(),
            category: DetectionCategory::Custom,
            pattern: "x".to_string(),
            action: PolicyAction::Redact,
            priority: 500,
            replacement_template: None,
            enabled: true,
            deterministic: None,
        }];

        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({"content": "xxxx"});
        let scan = detect_payload(&payload, &profile, &custom, &[]);

        // Two fine-grained hits plus one tail hit for the rest of the leaf.
        assert_eq!(scan.hits.len(), 3);
        assert!(scan.hit_limit_reached);
        assert_eq!((scan.hits[2].start, scan.hits[2].end), (2, 4));
    }

    #[test]
    fn skips_base64_data_uri_leaves_for_detection() {
        let mut profile = strict_profile();
        profile.custom_rules.push(CustomRule {
            rule_id: "custom.sber_marker".to_string(),
            category: DetectionCategory::CorporateMarkers,
            pattern: "(?i)(?:сбер|sber)".to_string(),
            action: PolicyAction::Replace,
            priority: 900,
            replacement_template: None,
            enabled: true,
            deterministic: None,
        });
        let custom = compile_custom_rules(&profile).expect("rules should compile");
        let payload = json!({
            "messages": [{
                "content": [
                    {"type": "text", "text": "sber office"},
                    {"type": "image_url", "image_url": {
                        "url": "data:image/png;base64,AAAAsbereUeoAAA="
                    }}
                ]
            }]
        });

        let hits = detect_payload(&payload, &profile, &custom, &[]).hits;

        assert!(hits.iter().all(|hit| !hit.json_pointer.contains("image_url")));
        assert!(hits.iter().any(|hit| {
            hit.rule_id == "custom.sber_marker" && hit.json_pointer == "/messages/0/content/0/text"
        }));
    }
}
