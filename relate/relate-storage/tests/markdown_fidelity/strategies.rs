use proptest::prelude::*;
use relate_core::temporal::parse_iso;
use relate_core::{PointValue, Value, VectorCoordKind};
use relate_model::VectorCoords;

use crate::model::{BodySlot, LabelKind, MarkdownScenario, NodeInit, StepSpec, VaultModel};

fn finite_float() -> impl Strategy<Value = Value> {
    prop_oneof![
        (-1.0e6f64..1.0e6f64).prop_filter("finite", |f| f.is_finite()),
        Just(0.0),
        Just(-0.0),
        Just(1.5e-12),
        Just(1.25e18),
    ]
    .prop_map(Value::Float)
}

fn scalar_string() -> impl Strategy<Value = Value> {
    prop_oneof![
        Just(String::new()),
        "[a-zA-Z0-9 _:-]{1,16}",
        prop::sample::select(vec![
            "true".to_string(),
            "false".to_string(),
            "null".to_string(),
            "42".to_string(),
            "3.14".to_string(),
            "key: value".to_string(),
            "caf\u{00e9}".to_string(),
            "line one\nline two\nline three".to_string(),
            "a".repeat(96),
        ]),
    ]
    .prop_map(|s| Value::String(s.into()))
}

fn temporal_value() -> impl Strategy<Value = Value> {
    const SAMPLES: &[(&str, &str)] = &[
        ("date", "2024-02-29"),
        ("datetime", "2024-02-29T12:34:56Z"),
        ("localdatetime", "2024-02-29T12:34:56"),
        ("time", "12:34:56Z"),
        ("localtime", "12:34:56"),
        ("duration", "P2Y3M4DT5H6M7S"),
    ];
    let values: Vec<Value> = SAMPLES
        .iter()
        .map(|(k, v)| Value::temporal(parse_iso(k, v).expect("temporal")))
        .collect();
    prop::sample::select(values)
}

fn point_value() -> impl Strategy<Value = Value> {
    prop_oneof![
        (-100.0f64..100.0f64, -100.0f64..100.0f64)
            .prop_map(|(x, y)| Value::point(PointValue::cartesian_2d(x, y))),
        (
            -100.0f64..100.0f64,
            -100.0f64..100.0f64,
            -100.0f64..100.0f64
        )
            .prop_map(|(x, y, z)| Value::point(PointValue::cartesian_3d(x, y, z))),
        (-180.0f64..180.0f64, -90.0f64..90.0f64)
            .prop_map(|(x, y)| Value::point(PointValue::wgs84_2d(x, y))),
        (-180.0f64..180.0f64, -90.0f64..90.0f64, -500.0f64..500.0f64)
            .prop_map(|(x, y, z)| Value::point(PointValue::wgs84_3d(x, y, z))),
    ]
}

fn vector_value() -> impl Strategy<Value = Value> {
    prop_oneof![
        prop::collection::vec(-1000i64..1000i64, 2..=4)
            .prop_map(|v| Value::vector(VectorCoordKind::Int64, VectorCoords::from_int(v))),
        prop::collection::vec(-10.0f64..10.0f64, 2..=4)
            .prop_map(|v| Value::vector(VectorCoordKind::Float64, VectorCoords::from_f64(v))),
    ]
}

fn markdown_value() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(Value::Int),
        finite_float(),
        scalar_string(),
        any::<u128>().prop_map(Value::Uuid),
        prop::collection::vec(any::<u8>(), 0..=8).prop_map(|b| Value::Bytes(b.into())),
        temporal_value(),
        point_value(),
        vector_value(),
    ];
    let nested = leaf.prop_recursive(2, 6, 3, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..=3).prop_map(|xs| Value::List(xs.into())),
            prop::collection::btree_map("[a-z][a-z0-9_]{1,4}", inner.clone(), 0..=3)
                .prop_map(Value::map),
        ]
    });
    prop_oneof![
        8 => nested,
        1 => Just(Value::String("[[Alpha/NotALink]]".into())),
    ]
}

fn prop_key() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("type".to_string()),
        Just("labels".to_string()),
        Just("records".to_string()),
        Just("score".to_string()),
        Just("meta".to_string()),
        Just("blob".to_string()),
        Just("tag_val".to_string()),
        "[a-z][a-z0-9_]{2,5}",
    ]
}

fn body_text() -> impl Strategy<Value = String> {
    prop::sample::select(vec![
        "Plain single line body.".to_string(),
        "First paragraph.\n\n## Detail\n\nSecond paragraph with heading.".to_string(),
        "  leading and trailing whitespace  ".to_string(),
        String::new(),
    ])
}

fn markdown_key() -> impl Strategy<Value = String> {
    let seg = prop_oneof![
        "[a-z][a-z0-9_-]{1,5}",
        (
            1u8..20,
            prop::sample::select(vec![':', '*', '?', '<', '>', '|', '"', '\x07'])
        )
            .prop_map(|(n, ch)| format!("k{n}{ch}v")),
        (1u8..10).prop_map(|n| format!(".dot{n}")),
        (1u8..10).prop_map(|n| format!("trail{n}.")),
        (1u8..10).prop_map(|n| format!("space{n} ")),
        Just("CON".to_string()),
    ];
    prop_oneof![
        seg.clone(),
        ("[a-z]{2,4}", seg.clone()).prop_map(|(dir, leaf)| format!("{dir}/{leaf}")),
        ("[a-z]{2,3}", "[a-z]{2,3}", seg).prop_map(|(d1, d2, leaf)| format!("{d1}/{d2}/{leaf}")),
    ]
}

fn node_init() -> impl Strategy<Value = NodeInit> {
    (
        prop::sample::select(vec![LabelKind::Alpha, LabelKind::Beta, LabelKind::Gamma]),
        any::<bool>(),
        any::<bool>(),
        markdown_key(),
        prop::collection::btree_map(prop_key(), markdown_value(), 0..=3),
        prop::option::of(body_text()),
        prop::option::of(body_text()),
        prop::option::of(vector_value()),
    )
        .prop_map(
            |(
                label,
                extra_beta,
                extra_tag,
                key,
                props,
                body_primary,
                body_secondary,
                embedding,
            )| {
                NodeInit {
                    label,
                    extra_beta,
                    extra_tag,
                    key,
                    props,
                    body_primary,
                    body_secondary,
                    embedding,
                }
            },
        )
}

fn step_spec() -> impl Strategy<Value = StepSpec> {
    prop_oneof![
        node_init().prop_map(StepSpec::AddNode),
        (0usize..8, prop_key(), markdown_value()).prop_map(|(node_slot, key, value)| {
            StepSpec::SetProp {
                node_slot,
                key,
                value,
            }
        }),
        (0usize..8, prop_key())
            .prop_map(|(node_slot, key)| StepSpec::RemoveProp { node_slot, key }),
        (
            0usize..8,
            prop::sample::select(vec![BodySlot::Primary, BodySlot::Secondary]),
            body_text(),
        )
            .prop_map(|(node_slot, slot, text)| StepSpec::SetBody {
                node_slot,
                slot,
                text,
            }),
        (0usize..8, markdown_key())
            .prop_map(|(node_slot, new_key)| StepSpec::RekeyNode { node_slot, new_key }),
        (0usize..8, vector_value())
            .prop_map(|(node_slot, value)| StepSpec::UpdateEmbedding { node_slot, value }),
        (
            0usize..8,
            0usize..8,
            0usize..3,
            prop::collection::btree_map("[a-z][a-z0-9_]{1,4}", markdown_value(), 0..=2),
        )
            .prop_map(
                |(start_slot, end_slot, rel_type_idx, props)| StepSpec::AddRel {
                    start_slot,
                    end_slot,
                    rel_type_idx,
                    props,
                }
            ),
        (0usize..8, "[a-z][a-z0-9_]{1,4}", markdown_value()).prop_map(|(rel_slot, key, value)| {
            StepSpec::SetRelProp {
                rel_slot,
                key,
                value,
            }
        }),
        (0usize..8).prop_map(|rel_slot| StepSpec::DeleteRel { rel_slot }),
        (0usize..8).prop_map(|node_slot| StepSpec::DeleteNode { node_slot }),
    ]
}

pub fn scenario_strategy() -> impl Strategy<Value = MarkdownScenario> {
    (
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        prop::collection::vec(node_init(), 2..=4),
        prop::collection::vec(step_spec(), 2..=5),
    )
        .prop_map(
            |(with_ontology, custom_bodies, with_vector_index, initial_nodes, steps)| {
                MarkdownScenario {
                    with_ontology,
                    custom_bodies,
                    with_vector_index,
                    initial_nodes,
                    steps,
                }
            },
        )
}

pub fn scenario_with_cut() -> impl Strategy<Value = (MarkdownScenario, usize)> {
    scenario_strategy().prop_flat_map(|scenario| {
        let len = VaultModel::compile_scenario(&scenario).len();
        (Just(scenario), 0..=len)
    })
}
