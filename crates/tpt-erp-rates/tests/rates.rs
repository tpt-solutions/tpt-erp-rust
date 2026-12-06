//! Rate-card behaviour: exact totals, rounding scope, version selection, governance, validation.

use chrono::NaiveDate;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use tpt_erp_primitives::{Id, Money, Usd};
use tpt_erp_rates::{
    Condition, FactField, FactType, Facts, Off, PriceBand, RateCard, RatesError, RoundScope,
    Rounding, RoundingMode, Rule, RuleKind, TierBand, evaluate,
};

fn d(s: &str) -> Decimal {
    s.parse().unwrap()
}

fn day(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

fn rounding(scope: RoundScope) -> Rounding {
    Rounding {
        mode: RoundingMode::HalfUp,
        scale: 2,
        scope,
    }
}

fn card(scope: RoundScope, schema: Vec<FactField>) -> RateCard {
    RateCard::new(
        Id::new(),
        "Test card",
        "USD",
        schema,
        rounding(scope),
        false,
    )
    .unwrap()
}

fn rule(label: &str, kind: RuleKind) -> Rule {
    Rule {
        label: label.to_string(),
        priority: 0,
        when: vec![],
        account: None,
        kind,
    }
}

fn facts(date: &str, qty: &str, base: &str) -> Facts {
    Facts {
        date: day(date),
        qty: d(qty),
        base: d(base),
        attrs: BTreeMap::new(),
    }
}

fn usd(s: &str) -> Money<Usd> {
    Money::new(d(s))
}

fn publish_v1(card: &mut RateCard, from: &str, rules: Vec<Rule>) -> u32 {
    let n = card.draft("alice", day(from), rules).unwrap();
    card.publish(n, "bob").unwrap();
    n
}

#[test]
fn flat_percent_and_tiered_total_exactly() {
    let mut c = card(RoundScope::PerLine, vec![]);
    publish_v1(
        &mut c,
        "2026-01-01",
        vec![
            rule("late fee", RuleKind::Flat { amount: d("25.00") }),
            rule("interest", RuleKind::Percent { rate: d("0.015") }),
            rule(
                "volume",
                RuleKind::Tiered {
                    bands: vec![
                        TierBand {
                            up_to: Some(d("100")),
                            rate: d("2.00"),
                        },
                        TierBand {
                            up_to: None,
                            rate: d("1.50"),
                        },
                    ],
                },
            ),
        ],
    );
    // 100 units at 2.00 = 200.00, then 50 units at 1.50 = 75.00; interest 1.5% of 100.00 = 1.50.
    let ev = evaluate(&c, &facts("2026-06-01", "150", "100.00")).unwrap();
    assert_eq!(ev.lines.len(), 3);
    assert_eq!(ev.lines[1].amount, usd("1.50"));
    assert_eq!(ev.lines[2].amount, usd("275.00"));
    assert_eq!(ev.total, usd("301.50"));
    assert_eq!(ev.version, 1);
}

#[test]
fn rounding_scope_changes_the_total() {
    let thirds = || {
        vec![
            rule("a", RuleKind::Percent { rate: d("0.0333") }),
            rule("b", RuleKind::Percent { rate: d("0.0333") }),
            rule("c", RuleKind::Percent { rate: d("0.0333") }),
        ]
    };
    // Each line is 0.333 exactly. Per line: 0.33 each, total 0.99. Per total: 0.999, rounded to 1.00.
    let mut per_line = card(RoundScope::PerLine, vec![]);
    publish_v1(&mut per_line, "2026-01-01", thirds());
    assert_eq!(
        evaluate(&per_line, &facts("2026-06-01", "1", "10.00"))
            .unwrap()
            .total,
        usd("0.99")
    );

    let mut per_total = card(RoundScope::Total, vec![]);
    publish_v1(&mut per_total, "2026-01-01", thirds());
    let ev = evaluate(&per_total, &facts("2026-06-01", "1", "10.00")).unwrap();
    assert_eq!(ev.total, usd("1.00"));
    assert_eq!(ev.lines[0].amount, Money::new(d("0.333")));
}

#[test]
fn version_in_force_is_chosen_by_fact_date() {
    let mut c = card(RoundScope::PerLine, vec![]);
    publish_v1(
        &mut c,
        "2026-01-01",
        vec![rule("fee", RuleKind::Flat { amount: d("10.00") })],
    );
    let n = c
        .draft(
            "alice",
            day("2026-07-01"),
            vec![rule("fee", RuleKind::Flat { amount: d("20.00") })],
        )
        .unwrap();
    c.publish(n, "bob").unwrap();
    // A draft from the future is not used until published.
    c.draft(
        "alice",
        day("2026-01-01"),
        vec![rule("fee", RuleKind::Flat { amount: d("99.00") })],
    )
    .unwrap();

    assert_eq!(
        evaluate(&c, &facts("2026-06-30", "1", "0")).unwrap().total,
        usd("10.00")
    );
    let july = evaluate(&c, &facts("2026-07-01", "1", "0")).unwrap();
    assert_eq!((july.total, july.version), (usd("20.00"), 2));
    assert_eq!(
        evaluate(&c, &facts("2025-12-31", "1", "0")).unwrap_err(),
        RatesError::NoVersion(day("2025-12-31"))
    );
}

#[test]
fn the_author_cannot_publish_their_own_draft() {
    let mut c = card(RoundScope::PerLine, vec![]);
    let n = c.draft("alice", day("2026-01-01"), vec![]).unwrap();
    assert_eq!(
        c.publish(n, "alice"),
        Err(RatesError::SameAuthor("alice".to_string()))
    );
    c.publish(n, "bob").unwrap();
    assert_eq!(c.versions[0].approver.as_deref(), Some("bob"));
}

#[test]
fn a_published_version_is_immutable() {
    let mut c = card(RoundScope::PerLine, vec![]);
    let n = publish_v1(
        &mut c,
        "2026-01-01",
        vec![rule("fee", RuleKind::Flat { amount: d("5.00") })],
    );
    assert_eq!(c.publish(n, "carol"), Err(RatesError::Immutable(n)));
    assert_eq!(c.publish(9, "carol"), Err(RatesError::VersionNotFound(9)));
}

#[test]
fn an_overlapping_tier_is_refused_naming_the_rule() {
    let mut c = card(RoundScope::PerLine, vec![]);
    let bad = rule(
        "volume",
        RuleKind::Tiered {
            bands: vec![
                TierBand {
                    up_to: Some(d("100")),
                    rate: d("2.00"),
                },
                TierBand {
                    up_to: Some(d("50")),
                    rate: d("1.00"),
                },
                TierBand {
                    up_to: None,
                    rate: d("0.50"),
                },
            ],
        },
    );
    match c.draft("alice", day("2026-01-01"), vec![bad]) {
        Err(RatesError::InvalidRule { rule, message }) => {
            assert_eq!(rule, "volume");
            assert!(message.contains("must end above"), "{message}");
        }
        other => panic!("expected InvalidRule, got {other:?}"),
    }
    assert!(c.versions.is_empty());
}

#[test]
fn price_bands_must_be_contiguous_and_open_at_the_end() {
    let mut c = card(RoundScope::PerLine, vec![]);
    let gap = rule(
        "unit",
        RuleKind::Banded {
            bands: vec![
                PriceBand {
                    from: d("0"),
                    to: Some(d("10")),
                    unit: d("5.00"),
                },
                PriceBand {
                    from: d("11"),
                    to: None,
                    unit: d("4.00"),
                },
            ],
        },
    );
    assert!(matches!(
        c.draft("alice", day("2026-01-01"), vec![gap]),
        Err(RatesError::InvalidRule { .. })
    ));
    let ok = rule(
        "unit",
        RuleKind::Banded {
            bands: vec![
                PriceBand {
                    from: d("0"),
                    to: Some(d("10")),
                    unit: d("5.00"),
                },
                PriceBand {
                    from: d("10"),
                    to: None,
                    unit: d("4.00"),
                },
            ],
        },
    );
    publish_v1(&mut c, "2026-01-01", vec![ok]);
    assert_eq!(
        evaluate(&c, &facts("2026-06-01", "9", "0")).unwrap().total,
        usd("45.00")
    );
    assert_eq!(
        evaluate(&c, &facts("2026-06-01", "10", "0")).unwrap().total,
        usd("40.00")
    );
}

#[test]
fn discount_and_cap_apply_in_priority_order() {
    let mut c = card(RoundScope::PerLine, vec![]).allow_negative_total(false);
    let mut flat = rule("fee", RuleKind::Flat { amount: d("50.00") });
    flat.priority = 1;
    let mut discount = rule(
        "gold",
        RuleKind::Discount {
            off: Off::Percent(d("0.10")),
        },
    );
    discount.priority = 2;
    let mut cap = rule(
        "cap",
        RuleKind::Cap {
            min: None,
            max: Some(d("35.00")),
        },
    );
    cap.priority = 3;
    publish_v1(&mut c, "2026-01-01", vec![cap, discount, flat]);
    // Fee 50.00, then 10 percent of base 100.00 off (-10.00) gives 40.00, then the cap takes it to 35.00.
    let ev = evaluate(&c, &facts("2026-06-01", "1", "100.00")).unwrap();
    assert_eq!(
        ev.lines.iter().map(|l| l.rule.as_str()).collect::<Vec<_>>(),
        ["fee", "gold", "cap"]
    );
    assert_eq!(ev.lines[2].amount, usd("-5.00"));
    assert_eq!(ev.total, usd("35.00"));
}

#[test]
fn a_negative_total_is_refused_unless_allowed() {
    let rules = vec![
        rule("fee", RuleKind::Flat { amount: d("10.00") }),
        rule(
            "off",
            RuleKind::Discount {
                off: Off::Flat(d("50.00")),
            },
        ),
    ];
    let mut strict = card(RoundScope::PerLine, vec![]);
    publish_v1(&mut strict, "2026-01-01", rules.clone());
    assert_eq!(
        evaluate(&strict, &facts("2026-06-01", "1", "0")).unwrap_err(),
        RatesError::NegativeTotal(d("-40.00"))
    );
    let mut loose = card(RoundScope::PerLine, vec![]).allow_negative_total(true);
    publish_v1(&mut loose, "2026-01-01", rules);
    assert_eq!(
        evaluate(&loose, &facts("2026-06-01", "1", "0"))
            .unwrap()
            .total,
        usd("-40.00")
    );
}

#[test]
fn banded_and_step_rules_scale_correctly() {
    let mut c = card(RoundScope::PerLine, vec![]);
    publish_v1(
        &mut c,
        "2026-01-01",
        vec![
            rule(
                "unit",
                RuleKind::Banded {
                    bands: vec![
                        PriceBand {
                            from: d("0"),
                            to: Some(d("10")),
                            unit: d("5.00"),
                        },
                        PriceBand {
                            from: d("10"),
                            to: None,
                            unit: d("4.00"),
                        },
                    ],
                },
            ),
            rule(
                "slot",
                RuleKind::Step {
                    per: d("5"),
                    amount: d("10.00"),
                },
            ),
        ],
    );
    // 9 units at 5.00 = 45.00; 9 units make two started blocks of 5 at 10.00 each = 20.00. Total 65.00.
    assert_eq!(
        evaluate(&c, &facts("2026-06-01", "9", "0")).unwrap().total,
        usd("65.00")
    );
    // 10 units at 4.00 = 40.00; 10 units make two blocks = 20.00. Total 60.00.
    assert_eq!(
        evaluate(&c, &facts("2026-06-01", "10", "0")).unwrap().total,
        usd("60.00")
    );
    assert_eq!(
        evaluate(&c, &facts("2026-06-01", "0", "0")).unwrap().total,
        usd("0.00")
    );
}

#[test]
fn conditions_gate_rules_on_attributes_range_and_date() {
    let schema = vec![
        FactField {
            name: "class".to_string(),
            kind: FactType::Text,
        },
        FactField {
            name: "lot".to_string(),
            kind: FactType::Number,
        },
    ];
    let mut c = card(RoundScope::PerLine, schema);
    let mut gold = rule(
        "gold",
        RuleKind::Discount {
            off: Off::Flat(d("5.00")),
        },
    );
    gold.when = vec![Condition::Equals {
        fact: "class".into(),
        value: "gold".into(),
    }];
    let mut bulk = rule("bulk", RuleKind::PerUnit { rate: d("1.00") });
    bulk.when = vec![Condition::Range {
        fact: "qty".into(),
        min: Some(d("10")),
        max: None,
    }];
    let mut summer = rule("summer", RuleKind::Flat { amount: d("2.00") });
    summer.when = vec![Condition::DateWindow {
        from: Some(day("2026-06-01")),
        to: Some(day("2026-08-31")),
    }];
    let mut big_lot = rule("big lot", RuleKind::Flat { amount: d("3.00") });
    big_lot.when = vec![Condition::In {
        fact: "class".into(),
        values: vec!["gold".into(), "silver".into()],
    }];
    big_lot.when.push(Condition::Range {
        fact: "lot".into(),
        min: Some(d("100")),
        max: None,
    });
    publish_v1(&mut c, "2026-01-01", vec![gold, bulk, summer, big_lot]);

    let mut f = facts("2026-07-01", "12", "0");
    f.attrs.insert("class".into(), "gold".into());
    f.attrs.insert("lot".into(), "150".into());
    let ev = evaluate(&c, &f).unwrap();
    let names: Vec<&str> = ev.lines.iter().map(|l| l.rule.as_str()).collect();
    assert_eq!(names, ["gold", "bulk", "summer", "big lot"]);
    assert_eq!(ev.total, usd("12.00")); // -5 discount + 12 per-unit + 2 summer + 3 big lot

    let mut plain = facts("2026-01-15", "2", "0");
    plain.attrs.insert("class".into(), "bronze".into());
    plain.attrs.insert("lot".into(), "150".into());
    let ev = evaluate(&c, &plain).unwrap();
    assert!(
        ev.lines
            .iter()
            .all(|l| l.rule != "gold" && l.rule != "summer")
    );
    assert!(ev.lines.iter().all(|l| l.rule != "big lot"));
}

#[test]
fn facts_must_match_the_schema() {
    let schema = vec![FactField {
        name: "class".to_string(),
        kind: FactType::Text,
    }];
    let mut c = card(RoundScope::PerLine, schema);
    publish_v1(
        &mut c,
        "2026-01-01",
        vec![rule("fee", RuleKind::Flat { amount: d("1.00") })],
    );

    let missing = facts("2026-06-01", "1", "0");
    assert!(matches!(
        evaluate(&c, &missing),
        Err(RatesError::InvalidFacts(_))
    ));

    let mut unknown = facts("2026-06-01", "1", "0");
    unknown.attrs.insert("class".into(), "x".into());
    unknown.attrs.insert("colour".into(), "red".into());
    assert!(matches!(
        evaluate(&c, &unknown),
        Err(RatesError::InvalidFacts(_))
    ));
}

#[test]
fn a_condition_must_name_a_fact_of_the_right_type() {
    let mut c = card(RoundScope::PerLine, vec![]);
    let mut bad = rule("fee", RuleKind::Flat { amount: d("1.00") });
    bad.when = vec![Condition::Equals {
        fact: "colour".into(),
        value: "red".into(),
    }];
    match c.draft("alice", day("2026-01-01"), vec![bad]) {
        Err(RatesError::InvalidRule { rule, message }) => {
            assert_eq!(rule, "fee");
            assert!(message.contains("colour"), "{message}");
        }
        other => panic!("expected InvalidRule, got {other:?}"),
    }
}

#[test]
fn out_of_bounds_rates_are_refused() {
    let mut c = card(RoundScope::PerLine, vec![]);
    for kind in [
        RuleKind::Percent { rate: d("1.5") },
        RuleKind::Flat { amount: d("-1.00") },
        RuleKind::Discount {
            off: Off::Percent(d("-0.1")),
        },
        RuleKind::Step {
            per: d("0"),
            amount: d("1.00"),
        },
        RuleKind::Cap {
            min: None,
            max: None,
        },
    ] {
        assert!(matches!(
            c.draft("alice", day("2026-01-01"), vec![rule("r", kind)]),
            Err(RatesError::InvalidRule { .. })
        ));
    }
}

#[test]
fn cards_refuse_bad_headers_and_non_usd() {
    let r = rounding(RoundScope::PerLine);
    assert!(RateCard::new(Id::new(), "x", "EUR", vec![], r, false).is_err());
    assert!(RateCard::new(Id::new(), "  ", "USD", vec![], r, false).is_err());
    let reserved = vec![FactField {
        name: "qty".into(),
        kind: FactType::Number,
    }];
    assert!(RateCard::new(Id::new(), "x", "USD", reserved, r, false).is_err());
}

#[test]
fn a_rule_parses_from_json_with_its_kind_tag() {
    let json = r#"{"label":"late fee","kind":"flat","amount":"25.00","when":[{"op":"equals","fact":"class","value":"gold"}]}"#;
    let parsed: Rule = serde_json::from_str(json).unwrap();
    assert_eq!(parsed.label, "late fee");
    assert_eq!(parsed.kind, RuleKind::Flat { amount: d("25.00") });
    assert_eq!(parsed.when.len(), 1);
}

#[test]
fn a_pinned_version_evaluates_regardless_of_date_and_drafts_are_refused() {
    let mut c = card(RoundScope::PerLine, vec![]);
    publish_v1(
        &mut c,
        "2026-01-01",
        vec![rule("fee", RuleKind::Flat { amount: d("10.00") })],
    );
    let draft = c
        .draft(
            "alice",
            day("2026-07-01"),
            vec![rule("fee", RuleKind::Flat { amount: d("20.00") })],
        )
        .unwrap();
    let f = facts("2026-08-01", "1", "0");
    // Version 1 is in force by date for a 2026-08 fact only if no later version exists; pinning it works.
    assert_eq!(
        tpt_erp_rates::evaluate_version(&c, 1, &f).unwrap().total,
        usd("10.00")
    );
    assert!(matches!(
        tpt_erp_rates::evaluate_version(&c, draft, &f),
        Err(RatesError::Immutable(_))
    ));
    assert_eq!(
        tpt_erp_rates::evaluate_version(&c, 9, &f),
        Err(RatesError::VersionNotFound(9))
    );
}

#[test]
fn diff_reports_added_removed_and_changed_rules_by_label() {
    let old = vec![
        rule("fee", RuleKind::Flat { amount: d("10.00") }),
        rule("gone", RuleKind::Flat { amount: d("1.00") }),
    ];
    let new = vec![
        rule("fee", RuleKind::Flat { amount: d("12.00") }),
        rule("new", RuleKind::Flat { amount: d("3.00") }),
    ];
    let diff = tpt_erp_rates::diff_rules(&old, &new);
    assert_eq!(diff.added, ["new"]);
    assert_eq!(diff.removed, ["gone"]);
    assert_eq!(diff.changed, ["fee"]);
    assert_eq!(tpt_erp_rates::diff_rules(&[], &new).added.len(), 2);
}
