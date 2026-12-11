use proptest::prelude::*;

use caliper_core::{
    is_valid_backend, mcp_server_of, mcp_tool_name, mcp_tool_separator, merge_intervals,
    normalize_backend, parse_target, parse_yaml_unique, AttemptRecord, GitSkillSource, Outcome,
    OutcomeCounts, TaskResult, TokenUsage, UsageTotals, EFFORT_WORDS, VALID_BACKENDS,
};

const EPSILON: f64 = 1e-12;

fn arb_backend() -> impl Strategy<Value = &'static str> {
    prop::sample::select(VALID_BACKENDS)
}

fn arb_effort() -> impl Strategy<Value = &'static str> {
    prop::sample::select(EFFORT_WORDS)
}

fn arb_model() -> impl Strategy<Value = String> {
    "[a-z0-9][a-z0-9.\\-/]{0,15}"
}

fn arb_server_with_underscores() -> impl Strategy<Value = String> {
    "[a-z0-9]+([_-][a-z0-9]+){0,2}"
}

fn arb_server_without_underscores() -> impl Strategy<Value = String> {
    "[a-z0-9]+(-[a-z0-9]+){0,2}"
}

fn arb_tool() -> impl Strategy<Value = String> {
    "[a-z][a-z0-9_]{0,10}"
}

fn arb_outcome() -> impl Strategy<Value = Outcome> {
    prop::sample::select(Outcome::ALL.as_slice())
}

fn arb_noise() -> impl Strategy<Value = Outcome> {
    prop::sample::select(&[Outcome::JudgeError, Outcome::InfraError, Outcome::Timeout][..])
}

fn arb_token_count() -> impl Strategy<Value = Option<u64>> {
    prop_oneof![Just(None), (0u64..=1_000_000_000u64).prop_map(Some)]
}

fn arb_usage() -> impl Strategy<Value = TokenUsage> {
    (
        arb_token_count(),
        arb_token_count(),
        arb_token_count(),
        arb_token_count(),
    )
        .prop_map(
            |(input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens)| TokenUsage {
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_creation_tokens,
            },
        )
}

fn arb_duration() -> impl Strategy<Value = f64> {
    (0u64..=10_000_000u64).prop_map(|ms| ms as f64 / 1000.0)
}

fn arb_opt_duration() -> impl Strategy<Value = Option<f64>> {
    prop_oneof![Just(None), Just(Some(0.0)), arb_duration().prop_map(Some)]
}

fn make_record(
    attempt: usize,
    outcome: Outcome,
    duration_seconds: f64,
    tool_seconds: Option<f64>,
    usage: Option<TokenUsage>,
    activation_passed: Option<bool>,
) -> AttemptRecord {
    AttemptRecord {
        attempt,
        output: String::new(),
        duration_seconds,
        outcome,
        hook_failures: vec![],
        usage,
        transcript: None,
        cheat_evidence: vec![],
        activated: None,
        activation_passed,
        builtin_activated: None,
        assert_passed: None,
        assert_evidence: None,
        autorater_passed: None,
        autorater_reasoning: None,
        autorater_script: None,
        judge_seconds: None,
        tool_seconds,
        retries: 0,
    }
}

fn make_task(records: Vec<AttemptRecord>) -> TaskResult {
    TaskResult {
        task_id: "task-001".into(),
        task_name: "One".into(),
        attempts: records,
        activation_expected: None,
        expect: None,
        prompt: None,
    }
}

proptest! {
    // --- Input properties (tests/test_input_properties.py) -------------------

    #[test]
    fn target_parses_back_into_its_parts(
        backend in arb_backend(),
        model in arb_model(),
        effort in proptest::option::of(arb_effort()),
    ) {
        let mut target = format!("{backend}:{model}");
        if let Some(e) = effort {
            target.push('@');
            target.push_str(e);
        }
        prop_assert_eq!(
            parse_target(&target),
            (
                Some(backend.to_string()),
                Some(model),
                effort.map(str::to_string),
            )
        );
    }

    #[test]
    fn bare_backend_names_no_model(
        backend in arb_backend(),
        effort in proptest::option::of(arb_effort()),
    ) {
        let target = match effort {
            Some(e) => format!("{backend}@{e}"),
            None => backend.to_string(),
        };
        prop_assert_eq!(
            parse_target(&target),
            (Some(backend.to_string()), None, effort.map(str::to_string))
        );
    }

    #[test]
    fn bare_model_names_no_backend(
        model in arb_model().prop_filter("not a backend", |m| !is_valid_backend(normalize_backend(m))),
        effort in proptest::option::of(arb_effort()),
    ) {
        let target = match effort {
            Some(e) => format!("{model}@{e}"),
            None => model.clone(),
        };
        prop_assert_eq!(
            parse_target(&target),
            (None, Some(model), effort.map(str::to_string))
        );
    }

    #[test]
    fn dated_model_keeps_its_at(
        model in arb_model().prop_filter("not a backend", |m| !is_valid_backend(normalize_backend(m))),
        date in "[0-9]{8}",
    ) {
        let raw = format!("{model}@{date}");
        prop_assert_eq!(parse_target(&raw), (None, Some(raw), None));
    }

    #[test]
    fn any_target_parses_without_panicking(raw in ".*") {
        let _ = parse_target(&raw);
    }

    #[test]
    fn doubled_separator_round_trips_any_server(
        backend in arb_backend().prop_filter("double sep", |b| mcp_tool_separator(b) == "__"),
        servers in prop::collection::hash_set(arb_server_with_underscores(), 1..=4),
        idx in any::<prop::sample::Index>(),
        tool in arb_tool(),
    ) {
        let list: Vec<String> = servers.into_iter().collect();
        let chosen = idx.get(&list);
        let full = mcp_tool_name(backend, chosen, &tool);
        prop_assert_eq!(mcp_server_of(&full, &list, backend), Some(chosen.as_str()));
    }

    #[test]
    fn server_without_underscores_round_trips_on_every_backend(
        backend in arb_backend(),
        servers in prop::collection::hash_set(arb_server_without_underscores(), 1..=4),
        idx in any::<prop::sample::Index>(),
        tool in arb_tool(),
    ) {
        let list: Vec<String> = servers.into_iter().collect();
        let chosen = idx.get(&list);
        let full = mcp_tool_name(backend, chosen, &tool);
        prop_assert_eq!(mcp_server_of(&full, &list, backend), Some(chosen.as_str()));
    }

    #[test]
    fn found_server_is_always_longest_matching_prefix(
        backend in arb_backend(),
        servers in prop::collection::hash_set(arb_server_with_underscores(), 1..=4),
        idx in any::<prop::sample::Index>(),
        tool in arb_tool(),
    ) {
        let list: Vec<String> = servers.into_iter().collect();
        let chosen = idx.get(&list);
        let full = mcp_tool_name(backend, chosen, &tool);
        let found = mcp_server_of(&full, &list, backend).expect("must match");
        prop_assert!(list.iter().any(|s| s == found));
        prop_assert!(full.starts_with(&mcp_tool_name(backend, found, "")));
        for other in &list {
            if other.len() > found.len() {
                prop_assert!(!full.starts_with(&mcp_tool_name(backend, other, "")));
            }
        }
    }

    #[test]
    fn repeated_yaml_key_is_refused(
        keys in prop::collection::hash_set("[a-z]{1,6}", 1..=6)
            .prop_map(|s| s.into_iter().filter(|k| !matches!(k.as_str(), "true" | "false" | "null" | "yes" | "no" | "on" | "off")).collect::<Vec<_>>())
            .prop_filter("non-empty", |v| !v.is_empty()),
        pick in any::<prop::sample::Index>(),
        pos_idx in any::<prop::sample::Index>(),
        nested in any::<bool>(),
    ) {
        let repeated = pick.get(&keys);
        let mut lines: Vec<String> = keys
            .iter()
            .enumerate()
            .map(|(i, k)| format!("{k}: {i}"))
            .collect();
        let insert_at = pos_idx.index(lines.len() + 1);
        lines.insert(insert_at, format!("{repeated}: again"));
        let yaml = if nested {
            let mut out = vec!["outer:".to_string()];
            out.extend(lines.into_iter().map(|l| format!("  {l}")));
            out.join("\n")
        } else {
            lines.join("\n")
        };
        let err = parse_yaml_unique(&yaml).unwrap_err();
        let needle = format!("duplicate key '{repeated}'");
        prop_assert!(err.to_string().contains(&needle));
    }

    #[test]
    fn repeated_key_in_flow_mapping_inside_list_is_refused(
        keys in prop::collection::hash_set("[a-z]{1,6}", 1..=6)
            .prop_map(|s| s.into_iter().filter(|k| !matches!(k.as_str(), "true" | "false" | "null" | "yes" | "no" | "on" | "off")).collect::<Vec<_>>())
            .prop_filter("non-empty", |v| !v.is_empty()),
        pick in any::<prop::sample::Index>(),
    ) {
        let repeated = pick.get(&keys);
        let mut pairs: Vec<String> = keys
            .iter()
            .enumerate()
            .map(|(i, k)| format!("{k}: {i}"))
            .collect();
        pairs.push(format!("{repeated}: 0"));
        let yaml = format!("- {{{}}}", pairs.join(", "));
        let err = parse_yaml_unique(&yaml).unwrap_err();
        let needle = format!("duplicate key '{repeated}'");
        prop_assert!(err.to_string().contains(&needle));
    }

    #[test]
    fn any_text_loads_or_errors_without_panicking(text in ".*") {
        let _ = parse_yaml_unique(&text);
    }

    #[test]
    fn accepted_git_skill_path_stays_inside_checkout(
        parts in prop::collection::vec(
            prop::sample::select(
                &["skills", "a", ".", "..", "", "C:", "c:", "\\", "..\\..", "~", "SKILL.md"][..],
            ),
            0..=5,
        ),
        rooted in any::<bool>(),
    ) {
        let mut segs: Vec<&str> = parts;
        segs.push("SKILL.md");
        let value = format!("{}{}", if rooted { "/" } else { "" }, segs.join("/"));
        let mut chars = value.chars();
        let has_drive = chars.next().is_some() && chars.next() == Some(':');
        let escapes = rooted || value.contains('\\') || value.split('/').any(|p| p == "..") || has_drive;
        let src = GitSkillSource {
            repo: "owner/name".into(),
            git_ref: None,
            path: value.clone(),
        };
        if src.validate().is_ok() {
            prop_assert!(!escapes, "accepted escaping path: {value:?}");
        }
    }

    // --- Scoring & usage properties (tests/test_properties.py) ---------------

    #[test]
    fn outcomes_partition_into_usable_noise_and_unchecked(
        values in prop::collection::vec(arb_outcome(), 0..=20),
    ) {
        let counts = OutcomeCounts::new(values);
        prop_assert_eq!(counts.usable() + counts.unusable() + counts.unchecked(), counts.completed());
        prop_assert!(counts.successes() <= counts.usable());
        prop_assert_eq!(counts.failed(), counts.usable() - counts.successes());
    }

    #[test]
    fn pass_hat_k_and_pass_at_k_bracket_score(
        values in prop::collection::vec(arb_outcome(), 0..=20),
    ) {
        let counts = OutcomeCounts::new(values);
        if counts.usable() == 0 {
            prop_assert_eq!((counts.score(), counts.pass_at_k(), counts.pass_hat_k()), (None, None, None));
        } else {
            let s = counts.score().unwrap();
            let at_k = counts.pass_at_k().unwrap();
            let hat_k = counts.pass_hat_k().unwrap();
            for v in [s, at_k, hat_k] {
                prop_assert!((0.0..=1.0).contains(&v));
            }
            prop_assert!(hat_k <= s + EPSILON);
            prop_assert!(s <= at_k + EPSILON);
        }
    }

    #[test]
    fn a_pass_never_lowers_the_score(
        mut values in prop::collection::vec(arb_outcome(), 0..=20),
    ) {
        let before = OutcomeCounts::new(values.clone()).score();
        values.push(Outcome::Pass);
        let after = OutcomeCounts::new(values).score().unwrap();
        if let Some(b) = before {
            prop_assert!(after >= b);
        }
    }

    #[test]
    fn noise_and_trigger_probes_leave_every_score_unchanged(
        values in prop::collection::vec(arb_outcome(), 0..=20),
        extra in prop::collection::vec(
            prop::sample::select(&[Outcome::JudgeError, Outcome::InfraError, Outcome::Timeout, Outcome::NotChecked][..]),
            1..=10,
        ),
    ) {
        let before = OutcomeCounts::new(values.clone());
        let mut combined = values;
        combined.extend(extra);
        let after = OutcomeCounts::new(combined);
        prop_assert_eq!(after.score(), before.score());
        prop_assert_eq!(after.pass_at_k(), before.pass_at_k());
        prop_assert_eq!(after.pass_hat_k(), before.pass_hat_k());
    }

    #[test]
    fn judge_error_leaves_activation_score_unchanged(
        attempts in prop::collection::vec(
            (
                prop::sample::select(&[Outcome::Pass, Outcome::TaskFail, Outcome::Cheat, Outcome::NotChecked][..]),
                proptest::option::of(any::<bool>()),
                any::<bool>(),
            ),
            0..=12,
        ),
    ) {
        let graded = make_task(
            attempts
                .iter()
                .enumerate()
                .map(|(i, &(o, passed, _))| make_record(i + 1, o, 0.0, None, None, passed))
                .collect(),
        );
        let broken = make_task(
            attempts
                .iter()
                .enumerate()
                .map(|(i, &(o, passed, broke))| {
                    let out = if broke { Outcome::JudgeError } else { o };
                    make_record(i + 1, out, 0.0, None, None, passed)
                })
                .collect(),
        );
        prop_assert_eq!(broken.activation_usable(), graded.activation_usable());
        prop_assert_eq!(broken.activation_successes(), graded.activation_successes());
        prop_assert_eq!(broken.activation_score(), graded.activation_score());
    }

    #[test]
    fn total_tokens_sums_reported_parts(usage in arb_usage()) {
        let parts = [
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_read_tokens,
            usage.cache_creation_tokens,
        ];
        let reported: Vec<u64> = parts.into_iter().flatten().collect();
        let expected = if reported.is_empty() {
            None
        } else {
            Some(reported.into_iter().sum())
        };
        prop_assert_eq!(usage.total_tokens(), expected);
    }

    #[test]
    fn run_totals_are_attempts_spend(
        attempts in prop::collection::vec(
            (arb_outcome(), arb_duration(), proptest::option::of(arb_usage())),
            0..=15,
        ),
    ) {
        let records: Vec<AttemptRecord> = attempts
            .iter()
            .enumerate()
            .map(|(i, (o, dur, u))| make_record(i + 1, *o, *dur, None, u.clone(), None))
            .collect();
        let totals = UsageTotals::from_task_results(&[make_task(records)]);
        let total_spent: u64 = attempts
            .iter()
            .map(|(_, _, u)| u.as_ref().and_then(TokenUsage::total_tokens).unwrap_or(0))
            .sum();
        let noise_spent: u64 = attempts
            .iter()
            .filter(|(o, _, _)| o.is_execution_noise())
            .map(|(_, _, u)| u.as_ref().and_then(TokenUsage::total_tokens).unwrap_or(0))
            .sum();
        let noise_count = attempts.iter().filter(|(o, _, _)| o.is_execution_noise()).count();

        prop_assert_eq!(totals.attempts, attempts.len());
        prop_assert_eq!(totals.total_tokens(), total_spent);
        prop_assert_eq!(totals.unusable_tokens, noise_spent);
        prop_assert_eq!(totals.unusable_attempts, noise_count);
        prop_assert_eq!(totals.usable_attempts() + totals.unusable_attempts, totals.attempts);
    }

    #[test]
    fn noise_spend_never_moves_tokens_per_attempt(
        attempts in prop::collection::vec((arb_outcome(), arb_usage()), 1..=10),
        noise in prop::collection::vec((arb_noise(), proptest::option::of(arb_usage())), 1..=10),
    ) {
        let base_recs: Vec<AttemptRecord> = attempts
            .iter()
            .enumerate()
            .map(|(i, (o, u))| make_record(i + 1, *o, 0.0, None, Some(u.clone()), None))
            .collect();
        let mut with_noise = base_recs.clone();
        for (j, (o, u)) in noise.into_iter().enumerate() {
            with_noise.push(make_record(base_recs.len() + j + 1, o, 0.0, None, u, None));
        }
        let before = UsageTotals::from_task_results(&[make_task(base_recs)]).tokens_per_attempt();
        let after = UsageTotals::from_task_results(&[make_task(with_noise)]).tokens_per_attempt();
        prop_assert_eq!(after, before);
    }

    #[test]
    fn usage_totals_tool_time_invariants_and_json_roundtrip(
        attempts in prop::collection::vec(
            (arb_outcome(), arb_duration(), arb_opt_duration(), proptest::option::of(arb_usage())),
            0..=15,
        ),
    ) {
        let recs: Vec<AttemptRecord> = attempts
            .iter()
            .enumerate()
            .map(|(i, (o, w, t, u))| make_record(i + 1, *o, *w, *t, u.clone(), None))
            .collect();
        let tot = UsageTotals::from_task_results(&[make_task(recs)]);
        let nt = tot.tool_timed_attempts;
        let nu = tot.usable_tool_timed_attempts;
        prop_assert_eq!(nt, attempts.iter().filter(|(_, _, t, _)| t.is_some()).count());
        prop_assert_eq!(
            nu,
            attempts
                .iter()
                .filter(|(o, _, t, _)| t.is_some() && !o.is_execution_noise())
                .count()
        );
        prop_assert!(nu <= nt && nt <= tot.attempts);
        let u = tot.usable_tool_seconds();
        let un = tot.unusable_tool_seconds;
        prop_assert!(u >= -1e-12);
        prop_assert!((u + un - tot.tool_seconds).abs() <= 1e-9);

        let has_share = nt > 0 && tot.tool_timed_wall_seconds > 0.0;
        prop_assert_eq!(tot.tool_share().is_none(), !has_share);
        prop_assert_eq!(tot.tool_per_attempt().is_none(), nu == 0);
        if let Some(share) = tot.tool_share() {
            prop_assert!((0.0..=1.0).contains(&share));
        }
        if let Some(per) = tot.tool_per_attempt() {
            prop_assert!(per >= -1e-12);
        }
        let round: UsageTotals = serde_json::from_str(&serde_json::to_string(&tot).unwrap()).unwrap();
        prop_assert_eq!(round.input_tokens, tot.input_tokens);
        prop_assert_eq!(round.output_tokens, tot.output_tokens);
        prop_assert_eq!(round.cache_read_tokens, tot.cache_read_tokens);
        prop_assert_eq!(round.cache_creation_tokens, tot.cache_creation_tokens);
        prop_assert_eq!(round.attempts, tot.attempts);
        prop_assert_eq!(round.tokens_reported, tot.tokens_reported);
        prop_assert_eq!(round.usable_tokens_reported, tot.usable_tokens_reported);
        prop_assert_eq!(round.unusable_tokens, tot.unusable_tokens);
        prop_assert_eq!(round.unusable_attempts, tot.unusable_attempts);
        prop_assert_eq!(round.judged_attempts, tot.judged_attempts);
        prop_assert_eq!(round.tool_timed_attempts, tot.tool_timed_attempts);
        prop_assert_eq!(round.usable_tool_timed_attempts, tot.usable_tool_timed_attempts);
        prop_assert_eq!(round.retries, tot.retries);
        prop_assert_eq!(round.retried_attempts, tot.retried_attempts);
        for (a, b) in [
            (round.wall_seconds, tot.wall_seconds),
            (round.unusable_wall_seconds, tot.unusable_wall_seconds),
            (round.judge_seconds, tot.judge_seconds),
            (round.tool_seconds, tot.tool_seconds),
            (round.unusable_tool_seconds, tot.unusable_tool_seconds),
            (round.tool_timed_wall_seconds, tot.tool_timed_wall_seconds),
        ] {
            prop_assert!((a - b).abs() <= 1e-12 * b.abs().max(1.0));
        }
    }

    #[test]
    fn merge_intervals_invariants(
        spans in prop::collection::vec((arb_duration(), arb_duration()), 0..=20),
    ) {
        let merged = merge_intervals(spans.iter().copied());
        let sum_pos: f64 = spans
            .iter()
            .filter(|(a, b)| b > a)
            .map(|(a, b)| b - a)
            .sum();
        prop_assert!(merged >= 0.0);
        prop_assert!(merged <= sum_pos + 1e-9);

        // Reversed order gives identical union length.
        let reversed = merge_intervals(spans.iter().rev().copied());
        prop_assert!((merged - reversed).abs() <= 1e-9);

        // Duplicating every interval leaves union unchanged.
        let mut doubled = spans.clone();
        doubled.extend(spans);
        let merged_doubled = merge_intervals(doubled);
        prop_assert!((merged - merged_doubled).abs() <= 1e-9);
    }
}
