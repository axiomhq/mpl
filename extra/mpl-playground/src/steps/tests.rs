use super::*;
use miette::{SourceOffset, SourceSpan};
use mpl_lang::{
    enc_regex::EncodableRegex,
    linker::{AlignFunction, ComputeFunction, GroupFunction, MapFunction},
    query::{
        Aggregate, Align, As, BucketBy, Cmp, Filter, GroupBy, Mapping, MetricId, ParamDeclaration,
        ParamType, Source, TagExtend, TagType, TerminalParamType,
    },
    tags::TagValue,
    types::{BucketSpec, BucketType, ComputeType, Dataset, MapType, Metric},
};
use test_case::test_case;

fn span() -> SourceSpan {
    SourceSpan::new(SourceOffset::from(0), 0)
}

fn step(node: StepNode) -> PipeStep {
    PipeStep {
        span: span(),
        canonical: String::new(),
        node,
    }
}

fn source_node(ds: &str, metric: &str) -> StepNode {
    StepNode::Source(Source {
        metric_id: MetricId {
            dataset: Parameterized::Concrete(Dataset::from(ds)),
            metric: Metric::new(metric).unwrap(),
        },
        time: None,
        offset: None,
    })
}

fn ds(dataset: &str, metric: &str, series: Vec<Series>) -> Datasets {
    vec![DatasetEntry {
        name: dataset.into(),
        metrics: vec![MetricEntry {
            name: metric.into(),
            series,
        }],
    }]
}

fn s(tags: &[(&str, &str)], timestamps: Vec<f64>, values: Vec<f64>) -> Series {
    let tag_map: HashMap<String, String> = tags
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    Series {
        name: series_name(&tag_map),
        tags: tag_map,
        timestamps,
        values,
    }
}

fn map_agg(t: MapType, arg: Option<f64>) -> StepNode {
    StepNode::Aggregate(Aggregate::Map(Mapping {
        function: MapFunction::Builtin(t),
        arg,
    }))
}

fn group_agg(func: TagsType, tags: Vec<String>) -> StepNode {
    StepNode::Aggregate(Aggregate::GroupBy(GroupBy {
        span: span(),
        function: GroupFunction::Builtin(func),
        tags,
    }))
}

fn align_agg(func: TimeType, secs: u64) -> StepNode {
    StepNode::Aggregate(Aggregate::Align(Align {
        function: AlignFunction::Builtin(func),
        time: Some(Parameterized::Concrete(RelativeTime {
            value: secs,
            unit: TimeUnit::Second,
        })),
    }))
}

#[test]
fn source_loads_series() {
    let datasets = ds(
        "ds",
        "m",
        vec![s(&[("h", "a")], vec![0.0, 60.0], vec![10.0, 20.0])],
    );
    let result = interpret(&[step(source_node("ds", "m"))], &datasets);
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].as_ref().unwrap().len(), 1);
    assert_eq!(result[0].as_ref().unwrap()[0].values, vec![10.0, 20.0]);
    assert!(result[0].is_ok());
}

#[test_case(0; "no offset")]
#[test_case(-1; "second earlier")]
#[test_case(-3600; "hour earlier")]
#[test_case(1; "second later")]
#[test_case(3600; "hour later")]
fn offset_reads_samples_on_the_query_timeline(offset: i32) {
    for width in [0, 1, 60] {
        let window = QueryWindow {
            start: 10_000,
            end: 10_000 + width,
        };
        let first = window.start as f64 + f64::from(offset);
        let series = s(
            &[("host", "a")],
            vec![first - 0.25, first, first + 0.25, first + width as f64],
            vec![1.0, 2.0, 3.0, 4.0],
        );
        for windowed in [false, true] {
            let expected: Vec<_> = series
                .timestamps
                .iter()
                .zip(&series.values)
                .map(|(t, v)| (*t - f64::from(offset), *v))
                .filter(|(t, _)| !windowed || window.covers(*t))
                .collect();
            let datasets = ds("ds", "m", vec![series.clone()]);
            let (query, _) = compile(
                &format!("ds:m | offset {offset}s | map * 2"),
                HashMap::new(),
            )
            .unwrap();
            let results =
                interpret_in_window(&query_steps(query), &datasets, windowed.then_some(window));
            for (i, result) in results.iter().enumerate() {
                let output = result.as_ref().unwrap();
                assert_eq!(output.len(), usize::from(!expected.is_empty()));
                if let Some(output) = output.first() {
                    assert_eq!(&output.name, &series.name);
                    assert_eq!(&output.tags, &series.tags);
                    let points: Vec<_> = output
                        .timestamps
                        .iter()
                        .copied()
                        .zip(output.values.iter().copied())
                        .collect();
                    let expected: Vec<_> = expected
                        .iter()
                        .map(|(t, v)| (*t, *v * if i == 0 { 1.0 } else { 2.0 }))
                        .collect();
                    assert_eq!(
                        points, expected,
                        "{window:?}, offset {offset}, windowed {windowed}"
                    );
                }
            }
        }
    }
}

#[test]
fn source_parameterized_error() {
    let datasets: Datasets = vec![];
    let node = StepNode::Source(Source {
        metric_id: MetricId {
            dataset: Parameterized::Param {
                span: span(),
                param: ParamDeclaration {
                    span: span(),
                    name: "ds".into(),
                    typ: ParamType::Terminal(TerminalParamType::Dataset),
                    system: false,
                },
            },
            metric: Metric::new("m").unwrap(),
        },
        time: None,
        offset: None,
    });
    let result = interpret(&[step(node)], &datasets);
    assert!(
        result[0]
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("Parameterized")
    );
}

#[test]
fn filter_eq() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("host", "a")], vec![0.0], vec![1.0]),
            s(&[("host", "b")], vec![0.0], vec![2.0]),
        ],
    );
    let filter = Filter::Cmp {
        field: "host".into(),
        rhs: Cmp::Eq(Expr::Const(TagValue::String(
            strumbra::SharedString::try_from("a").unwrap(),
        ))),
    };
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap().len(), 1);
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![1.0]);
}

/// End-to-end through the real `run()` path: an interpolated string in a query
/// *string* is parsed, planned, and evaluated — it must NOT report
/// "String values are not supported".
#[test]
fn run_path_interpolated_string_filter() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("host", "v1")], vec![0.0], vec![1.0]),
            s(&[("host", "v2")], vec![0.0], vec![2.0]),
        ],
    );
    let (query, _) = compile("ds:m | where host == \"v${ 1 }\"", HashMap::new())
        .expect("query with interpolation must compile");
    let steps = query_steps(query);
    let results = interpret(&steps, &datasets);
    let filtered = results
        .last()
        .expect("a filter step")
        .as_ref()
        .unwrap_or_else(|e| panic!("interpolated filter must evaluate, got error: {e:#}"));
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].values, vec![1.0]);
}

/// A constant string interpolation (`host == "v${ 1 }"`) is folded and matched.
#[test]
fn filter_eq_constant_interpolation() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("host", "v1")], vec![0.0], vec![1.0]),
            s(&[("host", "v2")], vec![0.0], vec![2.0]),
        ],
    );
    let filter = Filter::Cmp {
        field: "host".into(),
        rhs: Cmp::Eq(Expr::String(vec![
            StringFragment::Text("v".into()),
            StringFragment::Expr(Expr::Const(TagValue::Int(1))),
        ])),
    };
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
    let result = interpret(&steps, &datasets);
    let kept = result[1]
        .as_ref()
        .expect("interpolated filter must evaluate");
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].values, vec![1.0]);
}

/// Nested constant interpolation folds recursively (`"a${ "b${ 2 }" }"`).
#[test]
fn filter_eq_nested_interpolation() {
    let datasets = ds("ds", "m", vec![s(&[("host", "ab2")], vec![0.0], vec![1.0])]);
    let filter = Filter::Cmp {
        field: "host".into(),
        rhs: Cmp::Eq(Expr::String(vec![
            StringFragment::Text("a".into()),
            StringFragment::Expr(Expr::String(vec![
                StringFragment::Text("b".into()),
                StringFragment::Expr(Expr::Const(TagValue::Int(2))),
            ])),
        ])),
    };
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().expect("nested interp").len(), 1);
}

/// A param embedded in an interpolation cannot be resolved in the playground,
/// so it is rejected — and the message reflects the param, not "strings".
#[test]
fn filter_eq_param_interpolation_rejected() {
    let datasets = ds("ds", "m", vec![s(&[("host", "x")], vec![0.0], vec![1.0])]);
    let filter = Filter::Cmp {
        field: "host".into(),
        rhs: Cmp::Eq(Expr::String(vec![
            StringFragment::Text("p".into()),
            StringFragment::Expr(Expr::Param {
                span: span(),
                param: ParamDeclaration {
                    span: span(),
                    name: "p".into(),
                    typ: ParamType::Terminal(TerminalParamType::Tag(TagType::String)),
                    system: false,
                },
            }),
        ])),
    };
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
    let result = interpret(&steps, &datasets);
    let err = result[1]
        .as_ref()
        .expect_err("param interpolation must fail");
    assert!(
        err.to_string().contains("Parameterized"),
        "expected a param error, got: {err}"
    );
}

#[test]
fn filter_regex() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("path", "/api/v1")], vec![0.0], vec![1.0]),
            s(&[("path", "/health")], vec![0.0], vec![2.0]),
        ],
    );
    let filter = Filter::Cmp {
        field: "path".into(),
        rhs: Cmp::RegEx(Parameterized::Concrete(
            EncodableRegex::new("^/api").unwrap(),
        )),
    };
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap().len(), 1);
}

#[test]
fn filter_unknown_tag() {
    let datasets = ds("ds", "m", vec![s(&[], vec![0.0], vec![1.0])]);
    let filter = Filter::Cmp {
        field: "missing".into(),
        rhs: Cmp::Eq(Expr::Const(TagValue::String(
            strumbra::SharedString::try_from("x").unwrap(),
        ))),
    };
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
    let result = interpret(&steps, &datasets);
    assert!(
        result[1]
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("Unknown tag")
    );
}

#[test]
fn map_mul() {
    let datasets = ds("ds", "m", vec![s(&[], vec![0.0], vec![10.0])]);
    let steps = vec![
        step(source_node("ds", "m")),
        step(map_agg(MapType::Mul, Some(2.0))),
    ];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![20.0]);
}

#[test]
fn map_div_zero() {
    let datasets = ds("ds", "m", vec![s(&[], vec![0.0], vec![10.0])]);
    let steps = vec![
        step(source_node("ds", "m")),
        step(map_agg(MapType::Div, Some(0.0))),
    ];
    let result = interpret(&steps, &datasets);
    assert!(
        result[1]
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("Division by zero")
    );
}

#[test]
fn map_rate() {
    let datasets = ds(
        "ds",
        "m",
        vec![s(&[], vec![0.0, 60.0, 120.0], vec![0.0, 60.0, 180.0])],
    );
    let steps = vec![
        step(source_node("ds", "m")),
        step(map_agg(MapType::Rate, None)),
    ];
    let result = interpret(&steps, &datasets);
    let v = &result[1].as_ref().unwrap()[0].values;
    assert!(v[0].is_nan());
    assert!((v[1] - 1.0).abs() < 1e-10);
    assert!((v[2] - 2.0).abs() < 1e-10);
}

#[test]
fn map_fill_prev_no_prev() {
    let datasets = ds("ds", "m", vec![s(&[], vec![0.0], vec![f64::NAN])]);
    let steps = vec![
        step(source_node("ds", "m")),
        step(map_agg(MapType::FillPrev, None)),
    ];
    let result = interpret(&steps, &datasets);
    assert!(
        result[1]
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("no previous value")
    );
}

#[test]
fn map_requires_arg() {
    let datasets = ds("ds", "m", vec![s(&[], vec![0.0], vec![1.0])]);
    let steps = vec![
        step(source_node("ds", "m")),
        step(map_agg(MapType::Add, None)),
    ];
    let result = interpret(&steps, &datasets);
    assert!(
        result[1]
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("requires an argument")
    );
}

#[test]
fn group_using_sum() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("r", "us")], vec![0.0, 60.0], vec![1.0, 2.0]),
            s(&[("r", "us")], vec![0.0, 60.0], vec![3.0, 4.0]),
        ],
    );
    let steps = vec![
        step(source_node("ds", "m")),
        step(group_agg(TagsType::Sum, vec!["r".into()])),
    ];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap().len(), 1);
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![4.0, 6.0]);
}

#[test]
fn group_all() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("h", "a")], vec![0.0], vec![1.0]),
            s(&[("h", "b")], vec![0.0], vec![3.0]),
        ],
    );
    let steps = vec![
        step(source_node("ds", "m")),
        step(group_agg(TagsType::Sum, vec![])),
    ];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap().len(), 1);
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![4.0]);
}

#[test]
fn group_empty_error() {
    let datasets = ds("ds", "m", vec![]);
    let steps = vec![
        step(source_node("ds", "m")),
        step(group_agg(TagsType::Sum, vec![])),
    ];
    let result = interpret(&steps, &datasets);
    assert!(
        result[1]
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("Cannot group empty")
    );
}

#[test]
fn align_sum() {
    let datasets = ds(
        "ds",
        "m",
        vec![s(
            &[],
            vec![0.0, 30.0, 60.0, 90.0],
            vec![1.0, 2.0, 3.0, 4.0],
        )],
    );
    let steps = vec![
        step(source_node("ds", "m")),
        step(align_agg(TimeType::Sum, 60)),
    ];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap()[0].timestamps, vec![0.0, 60.0]);
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![3.0, 7.0]);
}

#[test]
fn align_month_error() {
    let datasets = ds("ds", "m", vec![s(&[], vec![0.0], vec![1.0])]);
    let node = StepNode::Aggregate(Aggregate::Align(Align {
        function: AlignFunction::Builtin(TimeType::Sum),
        time: Some(Parameterized::Concrete(RelativeTime {
            value: 1,
            unit: TimeUnit::Month,
        })),
    }));
    let result = interpret(&[step(source_node("ds", "m")), step(node)], &datasets);
    assert!(
        result[1]
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("Month")
    );
}

#[test]
fn as_rename() {
    let datasets = ds("ds", "m", vec![s(&[], vec![0.0], vec![1.0])]);
    let node = StepNode::Aggregate(Aggregate::As(As {
        name: Metric::new("new_name").unwrap(),
    }));
    let steps = vec![step(source_node("ds", "m")), step(node)];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap()[0].name, "new_name");
}

#[test]
fn compute_not_supported() {
    let datasets: Datasets = vec![];
    let node = StepNode::Compute {
        left: vec![],
        right: vec![],
        name: "x".into(),
        op: ComputeFunction::Builtin(ComputeType::Div),
    };
    let result = interpret(&[step(node)], &datasets);
    assert!(
        result[0]
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("Compute")
    );
}

#[test]
fn error_step_carries_forward() {
    let datasets = ds("ds", "m", vec![s(&[], vec![0.0], vec![1.0])]);
    let steps = vec![
        step(source_node("ds", "m")),
        step(StepNode::Error("test error".into())),
        step(map_agg(MapType::Mul, Some(2.0))),
    ];
    let result = interpret(&steps, &datasets);
    assert!(result[1].is_err());
    assert!(
        result[1]
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("test error")
    );
    assert_eq!(result[2].as_ref().unwrap()[0].values, vec![2.0]);
}

#[test]
fn interpolate_linear() {
    let datasets = ds(
        "ds",
        "m",
        vec![s(
            &[],
            vec![0.0, 60.0, 120.0, 180.0, 240.0],
            vec![10.0, f64::NAN, f64::NAN, 40.0, 50.0],
        )],
    );
    let steps = vec![
        step(source_node("ds", "m")),
        step(map_agg(MapType::InterpolateLinear, None)),
    ];
    let result = interpret(&steps, &datasets);
    let v = &result[1].as_ref().unwrap()[0].values;
    assert_eq!(v[0], 10.0);
    assert!((v[1] - 20.0).abs() < 1e-10);
    assert!((v[2] - 30.0).abs() < 1e-10);
    assert_eq!(v[3], 40.0);
    assert_eq!(v[4], 50.0);
}

#[test]
fn map_timestamp() {
    let datasets = ds(
        "ds",
        "m",
        vec![s(
            &[("host", "a")],
            vec![0.0, 60.0, 120.0],
            vec![10.0, f64::NAN, 30.0],
        )],
    );
    let steps = vec![
        step(source_node("ds", "m")),
        step(map_agg(MapType::Timestamp, None)),
    ];
    let result = interpret(&steps, &datasets);
    let out = &result[1].as_ref().unwrap()[0];
    assert_eq!(out.values[0], 0.0);
    assert!(out.values[1].is_nan(), "unset points stay unset");
    assert_eq!(out.values[2], 120.0);
    assert_eq!(out.timestamps, vec![0.0, 60.0, 120.0]);
    assert_eq!(out.tags.get("host").map(String::as_str), Some("a"));
}

#[test]
fn filter_is_types() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("x", "")], vec![0.0], vec![1.0]),
            s(&[("x", "true")], vec![0.0], vec![2.0]),
            s(&[("x", "42")], vec![0.0], vec![3.0]),
            s(&[("x", "3.14")], vec![0.0], vec![4.0]),
            s(&[("x", "hello")], vec![0.0], vec![5.0]),
        ],
    );

    let check = |tag_type: TagType, expected_count: usize| {
        let filter = Filter::Cmp {
            field: "x".into(),
            rhs: Cmp::Is(tag_type),
        };
        let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
        let result = interpret(&steps, &datasets);
        assert_eq!(result[1].as_ref().unwrap().len(), expected_count);
    };

    check(TagType::Null, 1);
    check(TagType::Bool, 1);
    check(TagType::Int, 1);
    check(TagType::Float, 2); // "42" and "3.14" both parse as f64
    check(TagType::String, 5);
}

#[test]
fn filter_in_matches() {
    // `where host in ["a", "c"]` keeps only the series whose tag equals one of
    // the listed elements.
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("host", "a")], vec![0.0], vec![1.0]),
            s(&[("host", "b")], vec![0.0], vec![2.0]),
            s(&[("host", "c")], vec![0.0], vec![3.0]),
        ],
    );
    let filter = Filter::Cmp {
        field: "host".into(),
        rhs: Cmp::In(Expr::Array(vec![
            Expr::Const(TagValue::String(
                strumbra::SharedString::try_from("a").unwrap(),
            )),
            Expr::Const(TagValue::String(
                strumbra::SharedString::try_from("c").unwrap(),
            )),
        ])),
    };
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
    let result = interpret(&steps, &datasets);
    let kept = result[1].as_ref().unwrap();
    assert_eq!(kept.len(), 2);
    assert_eq!(kept[0].values, vec![1.0]);
    assert_eq!(kept[1].values, vec![3.0]);
}

// The playground keeps every tag as a single string, so a tag never holds an array value
// but this might change if playground supports array or `contains` gets another functionality
#[test]
fn filter_contains_never_matches() {
    let datasets = ds("ds", "m", vec![s(&[("tags", "a")], vec![0.0], vec![1.0])]);
    let filter = Filter::Cmp {
        field: "tags".into(),
        rhs: Cmp::Contains(Expr::Const(TagValue::String(
            strumbra::SharedString::try_from("a").unwrap(),
        ))),
    };
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
    let result = interpret(&steps, &datasets);
    assert!(result[1].as_ref().unwrap().is_empty());
}

#[test]
fn filter_in_mixed_type_elements() {
    // Each element is rendered to its `raw_tag` string form before comparison,
    // so `in [200, 3.5, false]` matches tags spelled "200", "3.5" and "false".
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("v", "200")], vec![0.0], vec![1.0]),
            s(&[("v", "3.5")], vec![0.0], vec![2.0]),
            s(&[("v", "false")], vec![0.0], vec![3.0]),
            s(&[("v", "404")], vec![0.0], vec![4.0]),
        ],
    );
    let filter = Filter::Cmp {
        field: "v".into(),
        rhs: Cmp::In(Expr::Array(vec![
            Expr::Const(TagValue::Int(200)),
            Expr::Const(TagValue::Float(3.5)),
            Expr::Const(TagValue::Bool(false)),
        ])),
    };
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap().len(), 3);
}

#[test]
fn filter_in_const_array() {
    // Covers the pre-resolved `Expr::Const(TagValue::Array(..))` form: the tag
    // matches when it equals any element rendered via `raw_tag`.
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("host", "a")], vec![0.0], vec![1.0]),
            s(&[("host", "1")], vec![0.0], vec![2.0]),
            s(&[("host", "b")], vec![0.0], vec![3.0]),
        ],
    );
    let filter = Filter::Cmp {
        field: "host".into(),
        rhs: Cmp::In(Expr::Const(TagValue::Array(vec![
            TagValue::String(strumbra::SharedString::try_from("a").unwrap()),
            TagValue::Int(1),
        ]))),
    };
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap().len(), 2);
}

#[test]
fn eval_array_expr_joins_like_raw_tag() {
    // A bare array on the RHS of `==` renders to the comma-joined `raw_tag`
    // form, so it only matches a tag literally spelled that way.
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("host", "a, b")], vec![0.0], vec![1.0]),
            s(&[("host", "a")], vec![0.0], vec![2.0]),
        ],
    );
    let filter = Filter::Cmp {
        field: "host".into(),
        rhs: Cmp::Eq(Expr::Array(vec![
            Expr::Const(TagValue::String(
                strumbra::SharedString::try_from("a").unwrap(),
            )),
            Expr::Const(TagValue::String(
                strumbra::SharedString::try_from("b").unwrap(),
            )),
        ])),
    };
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
    let result = interpret(&steps, &datasets);
    let kept = result[1].as_ref().unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].values, vec![1.0]);
}

#[test]
fn eval_array_expr_unevaluable_element_is_non_match() {
    // When an array element interpolates a tag that is missing on a given
    // series, that element — and thus the whole array — is unevaluable, so the
    // comparison does not match that series (the `None` branch). `env` exists
    // on the first series, so the filter still passes tag-existence validation.
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("host", "a, x"), ("env", "x")], vec![0.0], vec![1.0]),
            s(&[("host", "a, x")], vec![0.0], vec![2.0]),
        ],
    );
    let filter = Filter::Cmp {
        field: "host".into(),
        rhs: Cmp::Eq(Expr::Array(vec![
            Expr::Const(TagValue::String(
                strumbra::SharedString::try_from("a").unwrap(),
            )),
            // Interpolates `env`, which the second series lacks.
            Expr::String(vec![StringFragment::Expr(Expr::Tag("env".into()))]),
        ])),
    };
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
    let result = interpret(&steps, &datasets);
    let kept = result[1].as_ref().unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].values, vec![1.0]);
}

#[test]
fn filter_in_scalar_degrades_to_equality() {
    // The parser rejects a scalar right-hand side for `in`, but the AST permits
    // it; when constructed directly it degrades to a plain equality check
    // rather than panicking (covers the defensive `Cmp::In(other)` arm).
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("host", "a")], vec![0.0], vec![1.0]),
            s(&[("host", "b")], vec![0.0], vec![2.0]),
        ],
    );
    let filter = Filter::Cmp {
        field: "host".into(),
        rhs: Cmp::In(Expr::Const(TagValue::String(
            strumbra::SharedString::try_from("a").unwrap(),
        ))),
    };
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
    let result = interpret(&steps, &datasets);
    let kept = result[1].as_ref().unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].values, vec![1.0]);
}

#[test]
fn filter_in_unknown_tag_ref_errors() {
    // `in` participates in the same unknown-tag validation as `==`: a tag
    // referenced from inside an array element (via string interpolation) that
    // no series carries must fail the step, not silently drop everything.
    let datasets = ds("ds", "m", vec![s(&[("host", "a")], vec![0.0], vec![1.0])]);
    let filter = Filter::Cmp {
        field: "host".into(),
        rhs: Cmp::In(Expr::Array(vec![Expr::String(vec![StringFragment::Expr(
            Expr::Tag("env".into()),
        )])])),
    };
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
    let result = interpret(&steps, &datasets);
    let err = result[1].as_ref().unwrap_err();
    assert!(
        err.to_string().contains("Unknown tag: env"),
        "expected unknown-tag error, got: {err:#}"
    );
}

/// End-to-end through `compile()`: a real `in` query string is parsed, planned,
/// and evaluated without panicking, keeping only matching series.
#[test]
fn run_path_in_filter() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("host", "a")], vec![0.0], vec![1.0]),
            s(&[("host", "b")], vec![0.0], vec![2.0]),
            s(&[("host", "c")], vec![0.0], vec![3.0]),
        ],
    );
    let (query, _) = compile("ds:m | where host in [\"a\", \"c\"]", HashMap::new())
        .expect("`in` query must compile");
    let steps = query_steps(query);
    let results = interpret(&steps, &datasets);
    let kept = results.last().unwrap().as_ref().unwrap();
    assert_eq!(kept.len(), 2);
    assert_eq!(kept[0].values, vec![1.0]);
    assert_eq!(kept[1].values, vec![3.0]);
}

#[test]
fn filter_in_empty_array_matches_nothing() {
    // `in []` is legal and matches nothing — the step succeeds with an empty
    // result rather than erroring. The empty-string tag guards against the
    // empty array accidentally matching an "empty" value.
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("host", "a")], vec![0.0], vec![1.0]),
            s(&[("host", "")], vec![0.0], vec![2.0]),
        ],
    );
    let filter = Filter::Cmp {
        field: "host".into(),
        rhs: Cmp::In(Expr::Array(vec![])),
    };
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
    let result = interpret(&steps, &datasets);
    let kept = result[1].as_ref().unwrap();
    assert!(kept.is_empty(), "in [] must match nothing, kept {kept:?}");
}

// Property: a single-element array is equivalent to `==` — for every element
// type (matching or not), `t in [v]` keeps exactly the series `t == v` keeps.
#[test]
fn filter_in_single_element_equals_eq() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("t", "a")], vec![0.0], vec![1.0]),
            s(&[("t", "200")], vec![0.0], vec![2.0]),
            s(&[("t", "true")], vec![0.0], vec![3.0]),
            s(&[("t", "b")], vec![0.0], vec![4.0]),
        ],
    );
    let elements = [
        Expr::Const(TagValue::String(
            strumbra::SharedString::try_from("a").unwrap(),
        )),
        Expr::Const(TagValue::Int(200)),
        Expr::Const(TagValue::Bool(true)),
        // Matches no series: the equivalence must hold for empty results too.
        Expr::Const(TagValue::Float(2.5)),
    ];
    for element in elements {
        let kept_values = |rhs: Cmp| -> Vec<Vec<f64>> {
            let filter = Filter::Cmp {
                field: "t".into(),
                rhs,
            };
            let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
            interpret(&steps, &datasets)[1]
                .as_ref()
                .unwrap()
                .iter()
                .map(|s| s.values.clone())
                .collect()
        };
        let eq_kept = kept_values(Cmp::Eq(element.clone()));
        let in_kept = kept_values(Cmp::In(Expr::Array(vec![element.clone()])));
        assert_eq!(
            eq_kept, in_kept,
            "single-element `in` must match `==` for {element:?}"
        );
    }
}

#[test]
fn map_abs() {
    let datasets = ds("ds", "m", vec![s(&[], vec![0.0], vec![-5.0])]);
    let steps = vec![
        step(source_node("ds", "m")),
        step(map_agg(MapType::Abs, None)),
    ];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![5.0]);
}

#[test]
fn map_increase() {
    let datasets = ds(
        "ds",
        "m",
        vec![s(&[], vec![0.0, 60.0, 120.0], vec![10.0, 20.0, 15.0])],
    );
    let steps = vec![
        step(source_node("ds", "m")),
        step(map_agg(MapType::Increase, None)),
    ];
    let result = interpret(&steps, &datasets);
    let v = &result[1].as_ref().unwrap()[0].values;
    assert!(v[0].is_nan());
    assert_eq!(v[1], 10.0);
    assert_eq!(v[2], 0.0);
}

#[test]
fn map_diff() {
    let datasets = ds(
        "ds",
        "m",
        vec![s(
            &[],
            vec![0.0, 60.0, 120.0, 180.0],
            vec![10.0, 4.0, f64::NAN, 7.0],
        )],
    );
    let steps = vec![
        step(source_node("ds", "m")),
        step(map_agg(MapType::Diff, None)),
    ];
    let result = interpret(&steps, &datasets);
    let v = &result[1].as_ref().unwrap()[0].values;
    assert!(v[0].is_nan(), "the first point has no predecessor");
    assert_eq!(v[1], -6.0, "a decrease stays negative");
    assert!(v[2].is_nan(), "unset points stay unset");
    assert_eq!(v[3], 3.0, "diffs against the last set point");
}

#[test]
fn sample_filters_series() {
    let datasets = ds(
        "ds",
        "m",
        (0..20)
            .map(|i| s(&[("i", &i.to_string())], vec![0.0], vec![1.0]))
            .collect(),
    );
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Sample(0.5))];
    let result = interpret(&steps, &datasets);
    assert!(result[1].as_ref().unwrap().len() < 20);
    assert!(result[1].is_ok());
}

#[test]
fn raw_tag_variants() {
    assert_eq!(raw_tag(&TagValue::Null), "");
    assert_eq!(raw_tag(&TagValue::Bool(true)), "true");
    assert_eq!(raw_tag(&TagValue::Int(42)), "42");
    assert_eq!(raw_tag(&TagValue::Float(3.125)), "3.125");
    assert_eq!(
        raw_tag(&TagValue::String(
            strumbra::SharedString::try_from("hello").unwrap()
        )),
        "hello"
    );
    // Arrays render as their comma-joined elements, recursing into nested
    // arrays.
    assert_eq!(
        raw_tag(&TagValue::Array(vec![
            TagValue::Int(1),
            TagValue::Array(vec![TagValue::Int(2), TagValue::Bool(true)]),
        ])),
        "1, 2, true"
    );
}

#[test]
fn time_to_seconds_all_units() {
    let rt = |unit: TimeUnit| RelativeTime { value: 1, unit };
    assert!((time_to_seconds(&rt(TimeUnit::Millisecond)).unwrap() - 0.001).abs() < 1e-10);
    assert_eq!(time_to_seconds(&rt(TimeUnit::Second)).unwrap(), 1.0);
    assert_eq!(time_to_seconds(&rt(TimeUnit::Minute)).unwrap(), 60.0);
    assert_eq!(time_to_seconds(&rt(TimeUnit::Hour)).unwrap(), 3600.0);
    assert_eq!(time_to_seconds(&rt(TimeUnit::Day)).unwrap(), 86400.0);
    assert_eq!(time_to_seconds(&rt(TimeUnit::Week)).unwrap(), 604_800.0);
    assert!(time_to_seconds(&rt(TimeUnit::Month)).is_err());
    assert!(time_to_seconds(&rt(TimeUnit::Year)).is_err());
}

#[test]
fn filter_ne() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("h", "a")], vec![0.0], vec![1.0]),
            s(&[("h", "b")], vec![0.0], vec![2.0]),
        ],
    );
    let filter = Filter::Cmp {
        field: "h".into(),
        rhs: Cmp::Ne(Expr::Const(TagValue::String(
            strumbra::SharedString::try_from("a").unwrap(),
        ))),
    };
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap().len(), 1);
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![2.0]);
}

#[test]
fn filter_gt() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("code", "200")], vec![0.0], vec![1.0]),
            s(&[("code", "500")], vec![0.0], vec![2.0]),
        ],
    );
    let filter = Filter::Cmp {
        field: "code".into(),
        rhs: Cmp::Gt(Expr::Const(TagValue::Int(300))),
    };
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap().len(), 1);
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![2.0]);
}

#[test]
fn filter_ge() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("code", "300")], vec![0.0], vec![1.0]),
            s(&[("code", "500")], vec![0.0], vec![2.0]),
        ],
    );
    let filter = Filter::Cmp {
        field: "code".into(),
        rhs: Cmp::Ge(Expr::Const(TagValue::Int(300))),
    };
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap().len(), 2);
}

#[test]
fn filter_lt() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("code", "200")], vec![0.0], vec![1.0]),
            s(&[("code", "500")], vec![0.0], vec![2.0]),
        ],
    );
    let filter = Filter::Cmp {
        field: "code".into(),
        rhs: Cmp::Lt(Expr::Const(TagValue::Int(300))),
    };
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap().len(), 1);
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![1.0]);
}

#[test]
fn filter_le() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("code", "300")], vec![0.0], vec![1.0]),
            s(&[("code", "500")], vec![0.0], vec![2.0]),
        ],
    );
    let filter = Filter::Cmp {
        field: "code".into(),
        rhs: Cmp::Le(Expr::Const(TagValue::Int(300))),
    };
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap().len(), 1);
}

#[test]
fn filter_regex_not() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("p", "/api")], vec![0.0], vec![1.0]),
            s(&[("p", "/health")], vec![0.0], vec![2.0]),
        ],
    );
    let filter = Filter::Cmp {
        field: "p".into(),
        rhs: Cmp::RegExNot(Parameterized::Concrete(
            EncodableRegex::new("^/api").unwrap(),
        )),
    };
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap().len(), 1);
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![2.0]);
}

#[test]
fn filter_and_or_not() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("a", "1"), ("b", "2")], vec![0.0], vec![10.0]),
            s(&[("a", "1"), ("b", "3")], vec![0.0], vec![20.0]),
            s(&[("a", "2"), ("b", "2")], vec![0.0], vec![30.0]),
        ],
    );
    // (a == "1" AND b == "2") => first series only
    let f_and = Filter::And(vec![
        Filter::Cmp {
            field: "a".into(),
            rhs: Cmp::Eq(Expr::Const(TagValue::String(
                strumbra::SharedString::try_from("1").unwrap(),
            ))),
        },
        Filter::Cmp {
            field: "b".into(),
            rhs: Cmp::Eq(Expr::Const(TagValue::String(
                strumbra::SharedString::try_from("2").unwrap(),
            ))),
        },
    ]);
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(f_and))];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap().len(), 1);
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![10.0]);

    // a == "1" OR a == "2" => all 3
    let f_or = Filter::Or(vec![
        Filter::Cmp {
            field: "a".into(),
            rhs: Cmp::Eq(Expr::Const(TagValue::String(
                strumbra::SharedString::try_from("1").unwrap(),
            ))),
        },
        Filter::Cmp {
            field: "a".into(),
            rhs: Cmp::Eq(Expr::Const(TagValue::String(
                strumbra::SharedString::try_from("2").unwrap(),
            ))),
        },
    ]);
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(f_or))];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap().len(), 3);

    // NOT a == "1" => third series
    let f_not = Filter::Not(Box::new(Filter::Cmp {
        field: "a".into(),
        rhs: Cmp::Eq(Expr::Const(TagValue::String(
            strumbra::SharedString::try_from("1").unwrap(),
        ))),
    }));
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(f_not))];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap().len(), 1);
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![30.0]);
}

#[test]
fn filter_missing_tag_returns_false() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("a", "1")], vec![0.0], vec![1.0]),
            s(&[], vec![0.0], vec![2.0]),
        ],
    );
    let filter = Filter::Cmp {
        field: "a".into(),
        rhs: Cmp::Eq(Expr::Const(TagValue::String(
            strumbra::SharedString::try_from("1").unwrap(),
        ))),
    };
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap().len(), 1);
}

#[test]
fn map_is_lt() {
    let datasets = ds("ds", "m", vec![s(&[], vec![0.0, 60.0], vec![10.0, 30.0])]);
    let steps = vec![
        step(source_node("ds", "m")),
        step(map_agg(MapType::IsLt, Some(20.0))),
    ];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![1.0, 0.0]);
}

#[test]
fn map_is_gt() {
    let datasets = ds("ds", "m", vec![s(&[], vec![0.0, 60.0], vec![10.0, 30.0])]);
    let steps = vec![
        step(source_node("ds", "m")),
        step(map_agg(MapType::IsGt, Some(20.0))),
    ];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![0.0, 1.0]);
}

#[test]
fn map_is_eq() {
    let datasets = ds("ds", "m", vec![s(&[], vec![0.0, 60.0], vec![20.0, 30.0])]);
    let steps = vec![
        step(source_node("ds", "m")),
        step(map_agg(MapType::IsEq, Some(20.0))),
    ];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![1.0, 0.0]);
}

#[test]
fn map_is_ne() {
    let datasets = ds("ds", "m", vec![s(&[], vec![0.0, 60.0], vec![20.0, 30.0])]);
    let steps = vec![
        step(source_node("ds", "m")),
        step(map_agg(MapType::IsNe, Some(20.0))),
    ];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![0.0, 1.0]);
}

#[test]
fn map_is_ge() {
    let datasets = ds("ds", "m", vec![s(&[], vec![0.0, 60.0], vec![20.0, 30.0])]);
    let steps = vec![
        step(source_node("ds", "m")),
        step(map_agg(MapType::IsGe, Some(20.0))),
    ];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![1.0, 1.0]);
}

#[test]
fn map_is_le() {
    let datasets = ds("ds", "m", vec![s(&[], vec![0.0, 60.0], vec![20.0, 30.0])]);
    let steps = vec![
        step(source_node("ds", "m")),
        step(map_agg(MapType::IsLe, Some(20.0))),
    ];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![1.0, 0.0]);
}

#[test]
fn map_filter_gt() {
    let datasets = ds("ds", "m", vec![s(&[], vec![0.0, 60.0], vec![10.0, 30.0])]);
    let steps = vec![
        step(source_node("ds", "m")),
        step(map_agg(MapType::FilterGt, Some(15.0))),
    ];
    let result = interpret(&steps, &datasets);
    assert!(result[1].as_ref().unwrap()[0].values[0].is_nan());
    assert_eq!(result[1].as_ref().unwrap()[0].values[1], 30.0);
}

#[test]
fn map_filter_lt() {
    let datasets = ds("ds", "m", vec![s(&[], vec![0.0, 60.0], vec![10.0, 30.0])]);
    let steps = vec![
        step(source_node("ds", "m")),
        step(map_agg(MapType::FilterLt, Some(25.0))),
    ];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap()[0].values[0], 10.0);
    assert!(result[1].as_ref().unwrap()[0].values[1].is_nan());
}

#[test]
fn map_filter_eq_ne_ge_le() {
    let datasets = ds("ds", "m", vec![s(&[], vec![0.0, 60.0], vec![20.0, 30.0])]);

    let result = interpret(
        &[
            step(source_node("ds", "m")),
            step(map_agg(MapType::FilterEq, Some(20.0))),
        ],
        &datasets,
    );
    assert_eq!(result[1].as_ref().unwrap()[0].values[0], 20.0);
    assert!(result[1].as_ref().unwrap()[0].values[1].is_nan());

    let result = interpret(
        &[
            step(source_node("ds", "m")),
            step(map_agg(MapType::FilterNe, Some(20.0))),
        ],
        &datasets,
    );
    assert!(result[1].as_ref().unwrap()[0].values[0].is_nan());
    assert_eq!(result[1].as_ref().unwrap()[0].values[1], 30.0);

    let result = interpret(
        &[
            step(source_node("ds", "m")),
            step(map_agg(MapType::FilterGe, Some(20.0))),
        ],
        &datasets,
    );
    assert_eq!(result[1].as_ref().unwrap()[0].values[0], 20.0);
    assert_eq!(result[1].as_ref().unwrap()[0].values[1], 30.0);

    let result = interpret(
        &[
            step(source_node("ds", "m")),
            step(map_agg(MapType::FilterLe, Some(20.0))),
        ],
        &datasets,
    );
    assert_eq!(result[1].as_ref().unwrap()[0].values[0], 20.0);
    assert!(result[1].as_ref().unwrap()[0].values[1].is_nan());
}

#[test]
fn map_add_sub_div_min_max() {
    let datasets = ds("ds", "m", vec![s(&[], vec![0.0], vec![10.0])]);

    let result = interpret(
        &[
            step(source_node("ds", "m")),
            step(map_agg(MapType::Add, Some(5.0))),
        ],
        &datasets,
    );
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![15.0]);

    let result = interpret(
        &[
            step(source_node("ds", "m")),
            step(map_agg(MapType::Sub, Some(3.0))),
        ],
        &datasets,
    );
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![7.0]);

    let result = interpret(
        &[
            step(source_node("ds", "m")),
            step(map_agg(MapType::Div, Some(2.0))),
        ],
        &datasets,
    );
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![5.0]);

    let result = interpret(
        &[
            step(source_node("ds", "m")),
            step(map_agg(MapType::Min, Some(5.0))),
        ],
        &datasets,
    );
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![5.0]);

    let result = interpret(
        &[
            step(source_node("ds", "m")),
            step(map_agg(MapType::Max, Some(25.0))),
        ],
        &datasets,
    );
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![25.0]);
}

#[test]
fn map_fill_const() {
    let datasets = ds(
        "ds",
        "m",
        vec![s(&[], vec![0.0, 60.0], vec![f64::NAN, 5.0])],
    );
    let steps = vec![
        step(source_node("ds", "m")),
        step(map_agg(MapType::FillConst, Some(99.0))),
    ];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![99.0, 5.0]);
}

#[test]
fn map_fill_prev() {
    let datasets = ds(
        "ds",
        "m",
        vec![s(
            &[],
            vec![0.0, 60.0, 120.0],
            vec![5.0, f64::NAN, f64::NAN],
        )],
    );
    let steps = vec![
        step(source_node("ds", "m")),
        step(map_agg(MapType::FillPrev, None)),
    ];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![5.0, 5.0, 5.0]);
}

#[test]
fn align_avg() {
    let datasets = ds(
        "ds",
        "m",
        vec![s(
            &[],
            vec![0.0, 30.0, 60.0, 90.0],
            vec![10.0, 20.0, 30.0, 40.0],
        )],
    );
    let steps = vec![
        step(source_node("ds", "m")),
        step(align_agg(TimeType::Avg, 60)),
    ];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap()[0].timestamps, vec![0.0, 60.0]);
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![15.0, 35.0]);
}

#[test]
fn align_rate() {
    // Counter samples with two clusters (0..20s and 60..80s). With the
    // trailing-window rate semantics, col 0 has no prior data so it's
    // NaN; col 1 (t=60s) covers a 60s span across the clusters and
    // must produce a finite per-second rate.
    let datasets = ds(
        "ds",
        "m",
        vec![s(
            &[],
            vec![0.0, 10.0, 20.0, 60.0, 70.0, 80.0],
            vec![0.0, 10.0, 20.0, 30.0, 40.0, 50.0],
        )],
    );
    let steps = vec![
        step(source_node("ds", "m")),
        step(align_agg(TimeType::Rate, 60)),
    ];
    let result = interpret(&steps, &datasets);
    let values = &result[1].as_ref().unwrap()[0].values;
    assert!(values[0].is_nan(), "col 0 must be NaN, got {}", values[0]);
    assert!(
        values.iter().skip(1).any(|v| !v.is_nan()),
        "at least one later column must produce a rate"
    );
}

#[test]
fn align_min_max_count_last() {
    let datasets = ds(
        "ds",
        "m",
        vec![s(
            &[],
            vec![0.0, 30.0, 60.0, 90.0],
            vec![5.0, 15.0, 25.0, 35.0],
        )],
    );

    let result = interpret(
        &[
            step(source_node("ds", "m")),
            step(align_agg(TimeType::Min, 60)),
        ],
        &datasets,
    );
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![5.0, 25.0]);

    let result = interpret(
        &[
            step(source_node("ds", "m")),
            step(align_agg(TimeType::Max, 60)),
        ],
        &datasets,
    );
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![15.0, 35.0]);

    let result = interpret(
        &[
            step(source_node("ds", "m")),
            step(align_agg(TimeType::Count, 60)),
        ],
        &datasets,
    );
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![2.0, 2.0]);

    let result = interpret(
        &[
            step(source_node("ds", "m")),
            step(align_agg(TimeType::Last, 60)),
        ],
        &datasets,
    );
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![15.0, 35.0]);
}

#[test]
fn group_by_tag_avg() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("r", "us")], vec![0.0], vec![10.0]),
            s(&[("r", "eu")], vec![0.0], vec![20.0]),
            s(&[("r", "us")], vec![0.0], vec![30.0]),
        ],
    );
    let steps = vec![
        step(source_node("ds", "m")),
        step(group_agg(TagsType::Avg, vec!["r".into()])),
    ];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap().len(), 2);
}

#[test]
fn group_count_min_max() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("h", "a")], vec![0.0], vec![10.0]),
            s(&[("h", "b")], vec![0.0], vec![20.0]),
        ],
    );

    let result = interpret(
        &[
            step(source_node("ds", "m")),
            step(group_agg(TagsType::Count, vec![])),
        ],
        &datasets,
    );
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![2.0]);

    let result = interpret(
        &[
            step(source_node("ds", "m")),
            step(group_agg(TagsType::Min, vec![])),
        ],
        &datasets,
    );
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![10.0]);

    let result = interpret(
        &[
            step(source_node("ds", "m")),
            step(group_agg(TagsType::Max, vec![])),
        ],
        &datasets,
    );
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![20.0]);

    let result = interpret(
        &[
            step(source_node("ds", "m")),
            step(group_agg(TagsType::Avg, vec![])),
        ],
        &datasets,
    );
    assert_eq!(result[1].as_ref().unwrap()[0].values, vec![15.0]);
}

#[test]
fn as_rename_series() {
    let datasets = ds("ds", "m", vec![s(&[], vec![0.0], vec![1.0])]);
    let node = StepNode::Aggregate(Aggregate::As(As {
        name: Metric::new("renamed").unwrap(),
    }));
    let steps = vec![step(source_node("ds", "m")), step(node)];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap()[0].name, "renamed");
}

fn bucket_agg(tags: Vec<String>, secs: u64, spec: Vec<BucketSpec>) -> StepNode {
    StepNode::Aggregate(Aggregate::Bucket(BucketBy {
        span: span(),
        function: BucketType::Histogram,
        time: Some(Parameterized::Concrete(RelativeTime {
            value: secs,
            unit: TimeUnit::Second,
        })),
        tags,
        spec,
    }))
}

fn bucket_agg_whole(tags: Vec<String>, spec: Vec<BucketSpec>) -> StepNode {
    StepNode::Aggregate(Aggregate::Bucket(BucketBy {
        span: span(),
        function: BucketType::Histogram,
        time: None,
        tags,
        spec,
    }))
}

#[test]
fn bucket_count() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(
                &[("handler", "ingest"), ("le", "0.5")],
                vec![0.0, 60.0],
                vec![1.0, 2.0],
            ),
            s(
                &[("handler", "ingest"), ("le", "1.0")],
                vec![0.0, 60.0],
                vec![3.0, 4.0],
            ),
        ],
    );
    let steps = vec![
        step(source_node("ds", "m")),
        step(bucket_agg(
            vec!["handler".into()],
            120,
            vec![BucketSpec::Count],
        )),
    ];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap().len(), 1);
    assert!(result[1].is_ok());
}

#[test]
fn bucket_percentile() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(
                &[("handler", "ingest"), ("le", "0.5")],
                vec![0.0, 60.0],
                vec![10.0, 20.0],
            ),
            s(
                &[("handler", "ingest"), ("le", "1.0")],
                vec![0.0, 60.0],
                vec![50.0, 100.0],
            ),
        ],
    );
    let steps = vec![
        step(source_node("ds", "m")),
        step(bucket_agg(
            vec!["handler".into()],
            120,
            vec![BucketSpec::Percentile(0.9)],
        )),
    ];
    let result = interpret(&steps, &datasets);
    assert_eq!(result[1].as_ref().unwrap().len(), 1);
    assert!(result[1].is_ok());
}

#[test]
fn bucket_sum_avg_min_max() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("h", "a"), ("le", "1.0")], vec![0.0], vec![10.0]),
            s(&[("h", "a"), ("le", "2.0")], vec![0.0], vec![20.0]),
        ],
    );
    for spec in [
        BucketSpec::Sum,
        BucketSpec::Avg,
        BucketSpec::Min,
        BucketSpec::Max,
    ] {
        let steps = vec![
            step(source_node("ds", "m")),
            step(bucket_agg(vec!["h".into()], 120, vec![spec])),
        ];
        let result = interpret(&steps, &datasets);
        assert!(result[1].is_ok(), "failed for {spec:?}");
    }
}

#[test]
fn align_whole_window_reduces_to_single_point_series() {
    let datasets = ds(
        "ds",
        "m",
        vec![s(
            &[("h", "a")],
            vec![0.0, 60.0, 120.0],
            vec![1.0, 2.0, 3.0],
        )],
    );
    let node = StepNode::Aggregate(Aggregate::Align(Align {
        function: AlignFunction::Builtin(TimeType::Sum),
        time: None,
    }));
    let result = interpret(&[step(source_node("ds", "m")), step(node)], &datasets);
    let aligned = result[1].as_ref().unwrap();
    assert_eq!(aligned.len(), 1);
    assert_eq!(aligned[0].timestamps, vec![120.0]);
    assert_eq!(aligned[0].values, vec![6.0]);
}

#[test]
fn bucket_whole_window_reduces_to_single_point_per_spec() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(
                &[("handler", "ingest"), ("le", "0.5")],
                vec![0.0, 60.0],
                vec![1.0, 2.0],
            ),
            s(
                &[("handler", "ingest"), ("le", "1.0")],
                vec![0.0, 60.0],
                vec![3.0, 4.0],
            ),
        ],
    );
    let steps = vec![
        step(source_node("ds", "m")),
        step(bucket_agg_whole(
            vec!["handler".into()],
            vec![BucketSpec::Count, BucketSpec::Avg],
        )),
    ];
    let result = interpret(&steps, &datasets);
    let bucketed = result[1].as_ref().unwrap();
    assert_eq!(bucketed.len(), 2);
    assert!(bucketed.iter().all(|s| s.timestamps == vec![60.0]));
    assert_eq!(bucketed[0].values.len(), 1);
    assert_eq!(bucketed[1].values.len(), 1);
}

#[test]
fn source_unknown_metric_returns_empty() {
    let datasets: Datasets = vec![];
    let result = interpret(&[step(source_node("ds", "m"))], &datasets);
    assert_eq!(result[0].as_ref().unwrap().len(), 0);
}

#[test]
fn source_error_carries_forward() {
    let datasets = ds("ds", "m", vec![]);
    let steps = vec![
        step(source_node("ds", "missing")),
        step(map_agg(MapType::Mul, Some(2.0))),
    ];
    let result = interpret(&steps, &datasets);
    assert!(result[0].is_ok());
    assert_eq!(result[1].as_ref().unwrap().len(), 0);
}

#[test]
fn spec_name_variants() {
    assert_eq!(spec_name(&BucketSpec::Count), "Count");
    assert_eq!(spec_name(&BucketSpec::Avg), "Avg");
    assert_eq!(spec_name(&BucketSpec::Sum), "Sum");
    assert_eq!(spec_name(&BucketSpec::Min), "Min");
    assert_eq!(spec_name(&BucketSpec::Max), "Max");
    assert_eq!(spec_name(&BucketSpec::Percentile(0.99)), "p99");
}

// The playground cannot supply runtime values for optional params, so any
// `ifdef` step must be a no-op: the gated filter never fires, and the upstream
// series passes through unchanged. Without this, a query that references the
// gated param (e.g. `where container == $container`) would hit
// `get_param`'s "Parameterized values are not supported" error.
#[test]
fn ifdef_step_is_a_no_op() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("host", "a")], vec![0.0], vec![1.0]),
            s(&[("host", "b")], vec![0.0], vec![2.0]),
        ],
    );
    let param = ParamDeclaration {
        span: span(),
        name: "container".into(),
        typ: ParamType::Optional(TerminalParamType::Tag(TagType::String)),
        system: false,
    };
    let filter = Filter::Cmp {
        field: "host".into(),
        rhs: Cmp::Eq(Expr::Const(TagValue::String(
            strumbra::SharedString::try_from("a").unwrap(),
        ))),
    };
    let steps = vec![
        step(source_node("ds", "m")),
        step(StepNode::Ifdef {
            param,
            filter,
            else_filter: None,
        }),
    ];
    let result = interpret(&steps, &datasets);

    // Both series survive the ifdef step because the gate never opens.
    assert_eq!(result[1].as_ref().unwrap().len(), 2);
}

// When an `ifdef` carries an `else` branch, the param is by definition
// unbound in the playground, so the else filter *must* fire — otherwise
// the playground silently disagrees with the production interpreter,
// which is exactly the kind of drift the playground exists to catch.
#[test]
fn ifdef_else_step_applies_else_filter_when_param_unbound() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("host", "a")], vec![0.0], vec![1.0]),
            s(&[("host", "b")], vec![0.0], vec![2.0]),
        ],
    );
    let param = ParamDeclaration {
        span: span(),
        name: "container".into(),
        typ: ParamType::Optional(TerminalParamType::Tag(TagType::String)),
        system: false,
    };
    // If-branch would keep host==a; else-branch keeps host==b. The param
    // is unbound in the playground, so we expect the else-branch result.
    let if_filter = Filter::Cmp {
        field: "host".into(),
        rhs: Cmp::Eq(Expr::Const(TagValue::String(
            strumbra::SharedString::try_from("a").unwrap(),
        ))),
    };
    let else_filter = Filter::Cmp {
        field: "host".into(),
        rhs: Cmp::Eq(Expr::Const(TagValue::String(
            strumbra::SharedString::try_from("b").unwrap(),
        ))),
    };
    let steps = vec![
        step(source_node("ds", "m")),
        step(StepNode::Ifdef {
            param,
            filter: if_filter,
            else_filter: Some(else_filter),
        }),
    ];
    let result = interpret(&steps, &datasets);

    let after_ifdef = result[1].as_ref().expect("else branch should apply");
    assert_eq!(after_ifdef.len(), 1, "else filter should drop host==a");
    assert_eq!(after_ifdef[0].values, vec![2.0]);
}

#[test]
fn ifdef_else_step_canonical_text_includes_else_branch() {
    let param = ParamDeclaration {
        span: span(),
        name: "container".into(),
        typ: ParamType::Optional(TerminalParamType::Tag(TagType::String)),
        system: false,
    };
    let filter = Filter::Cmp {
        field: "host".into(),
        rhs: Cmp::Eq(Expr::Const(TagValue::String(
            strumbra::SharedString::try_from("a").unwrap(),
        ))),
    };
    let else_filter = Filter::Cmp {
        field: "host".into(),
        rhs: Cmp::Eq(Expr::Const(TagValue::String(
            strumbra::SharedString::try_from("b").unwrap(),
        ))),
    };
    let node = StepNode::Ifdef {
        param,
        filter,
        else_filter: Some(else_filter),
    };
    assert_eq!(
        node.to_string(),
        r#"| ifdef($container) { where host == "a" } else { where host == "b" }"#
    );
}

#[test]
fn ifdef_step_canonical_text() {
    let param = ParamDeclaration {
        span: span(),
        name: "container".into(),
        typ: ParamType::Optional(TerminalParamType::Tag(TagType::String)),
        system: false,
    };
    let filter = Filter::Cmp {
        field: "host".into(),
        rhs: Cmp::Eq(Expr::Const(TagValue::String(
            strumbra::SharedString::try_from("a").unwrap(),
        ))),
    };
    let node = StepNode::Ifdef {
        param,
        filter,
        else_filter: None,
    };
    assert_eq!(
        node.to_string(),
        r#"| ifdef($container) { where host == "a" }"#
    );
}

/// Step text shows the user's own regex and string literals, escapes included.
#[test]
fn step_text_shows_literals_as_written() {
    let src = r#"ds:m
| where code == #/2../
| where code != #/a\/b/
| where path != "say \"hi\" \\ \$x"
| extend env = "prod""#;
    let (query, _) = compile(src, HashMap::new()).expect("query compiles");
    let text: Vec<String> = query_steps(query)
        .into_iter()
        .map(|s| s.canonical)
        .collect();
    assert_eq!(text, src.lines().collect::<Vec<_>>());
}

// ── regression: prom::rate + group fails on real-cadence data ─────

/// Reproduces the user-reported failure: counter sampled at the same
/// cadence as the align window, then grouped. The fix to `align using
/// rate` switches to a trailing window so adjacent samples produce a
/// rate at every step after the first, instead of a leading window
/// that catches at most one sample per 60s bucket.
#[test]
fn align_rate_at_window_cadence_produces_rates_after_first_column() {
    // Samples every 60s, window 60s. The leading-window implementation
    // produced NaN at every column because `[t, t+60)` only ever held
    // one of the boundary samples.
    let datasets = ds(
        "ds",
        "m",
        vec![s(
            &[],
            vec![0.0, 60.0, 120.0, 180.0],
            vec![0.0, 60.0, 120.0, 180.0],
        )],
    );
    let steps = vec![
        step(source_node("ds", "m")),
        step(align_agg(TimeType::Rate, 60)),
    ];
    let result = interpret(&steps, &datasets);
    let aligned = result[1].as_ref().expect("align should succeed");
    let values = &aligned[0].values;
    // Column 0 is NaN — no prior sample to compute a rate against.
    assert!(values[0].is_nan(), "col 0 must be NaN, got {}", values[0]);
    // Columns 1+ must produce the actual rate: 60 / 60 = 1.0 per second.
    for (i, &v) in values.iter().enumerate().skip(1) {
        assert!((v - 1.0).abs() < 1e-9, "col {i} expected rate 1.0, got {v}");
    }
}

/// Pins the second half of the fix: group aggregates with an all-NaN
/// column must emit NaN there, not bail. Real query engines render
/// missing data as gaps; the playground used to crash the whole step.
#[test]
fn group_sum_tolerates_all_nan_column() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(
                &[("r", "us")],
                vec![0.0, 60.0, 120.0],
                vec![f64::NAN, 1.0, 2.0],
            ),
            s(
                &[("r", "us")],
                vec![0.0, 60.0, 120.0],
                vec![f64::NAN, 3.0, 4.0],
            ),
        ],
    );
    let steps = vec![
        step(source_node("ds", "m")),
        step(group_agg(TagsType::Sum, vec!["r".into()])),
    ];
    let result = interpret(&steps, &datasets);
    let grouped = result[1]
        .as_ref()
        .expect("group must succeed despite NaN col");
    assert_eq!(grouped.len(), 1);
    let values = &grouped[0].values;
    assert!(values[0].is_nan(), "all-NaN column must emit NaN");
    assert_eq!(values[1], 4.0);
    assert_eq!(values[2], 6.0);
}

// ── extend ────────────────────────────────────────────────────────────────────────

fn extend_step(pairs: &[(&str, TagValue)]) -> StepNode {
    StepNode::Extend(
        pairs
            .iter()
            .map(|(k, v)| TagExtend {
                tag: (*k).to_string(),
                value: Expr::Const(v.clone()),
            })
            .collect(),
    )
}

/// Happy path: extend adds a constant tag to every series in the pipeline.
#[test]
fn extend_adds_tag_to_all_series() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("host", "a")], vec![0.0], vec![1.0]),
            s(&[("host", "b")], vec![0.0], vec![2.0]),
        ],
    );
    let steps = vec![
        step(source_node("ds", "m")),
        step(extend_step(&[(
            "env",
            TagValue::String("prod".try_into().unwrap()),
        )])),
    ];
    let result = interpret(&steps, &datasets);
    let extended = result[1].as_ref().expect("extend must succeed");
    assert_eq!(extended.len(), 2);
    for series in extended {
        assert_eq!(series.tags.get("env").map(String::as_str), Some("prod"));
    }
}

/// Multiple tags in a single extend are all materialised.
#[test]
fn extend_supports_multiple_tags() {
    let datasets = ds("ds", "m", vec![s(&[("host", "a")], vec![0.0], vec![1.0])]);
    let steps = vec![
        step(source_node("ds", "m")),
        step(extend_step(&[
            ("env", TagValue::String("prod".try_into().unwrap())),
            ("version", TagValue::Int(42)),
            ("healthy", TagValue::Bool(true)),
        ])),
    ];
    let result = interpret(&steps, &datasets);
    let extended = result[1].as_ref().expect("extend must succeed");
    assert_eq!(
        extended[0].tags.get("env").map(String::as_str),
        Some("prod")
    );
    assert_eq!(
        extended[0].tags.get("version").map(String::as_str),
        Some("42")
    );
    assert_eq!(
        extended[0].tags.get("healthy").map(String::as_str),
        Some("true")
    );
}

/// A constant interpolation on the RHS of `extend` is folded into the value.
#[test]
fn extend_constant_interpolation() {
    let datasets = ds("ds", "m", vec![s(&[("host", "a")], vec![0.0], vec![1.0])]);
    let steps = vec![
        step(source_node("ds", "m")),
        step(StepNode::Extend(vec![TagExtend {
            tag: "url".into(),
            value: Expr::String(vec![
                StringFragment::Text("port-".into()),
                StringFragment::Expr(Expr::Const(TagValue::Int(8080))),
            ]),
        }])),
    ];
    let result = interpret(&steps, &datasets);
    let extended = result[1].as_ref().expect("extend must succeed");
    assert_eq!(
        extended[0].tags.get("url").map(String::as_str),
        Some("port-8080")
    );
}

/// ADR-0006 invariant: extending a tag that already exists on any series
/// is an error. The playground enforces this at interpret time so users
/// see the failure mode in the editor.
#[test]
fn extend_rejects_conflicting_tag() {
    let datasets = ds("ds", "m", vec![s(&[("host", "a")], vec![0.0], vec![1.0])]);
    let steps = vec![
        step(source_node("ds", "m")),
        step(extend_step(&[(
            "host",
            TagValue::String("override".try_into().unwrap()),
        )])),
    ];
    let result = interpret(&steps, &datasets);
    let err = result[1].as_ref().expect_err("conflict must fail");
    assert!(
        err.to_string().contains("host"),
        "error must name the conflicting tag, got: {err}"
    );
}

// ── tag references in expressions ───────────────────────────────────────────

/// `where lhs == rhs_tag` keeps only series where both tags exist and are equal.
#[test]
fn filter_eq_tag_ref_matches_equal_series() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("a", "x"), ("b", "x")], vec![0.0], vec![1.0]),
            s(&[("a", "x"), ("b", "y")], vec![0.0], vec![2.0]),
        ],
    );
    let filter = Filter::Cmp {
        field: "a".into(),
        rhs: Cmp::Eq(Expr::Tag("b".into())),
    };
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
    let result = interpret(&steps, &datasets);
    let filtered = result[1].as_ref().expect("filter must succeed");
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].tags.get("b").map(String::as_str), Some("x"));
}

/// A series missing the referenced RHS tag is a non-match (not an error),
/// as long as some other series carries it.
#[test]
fn filter_tag_ref_missing_on_series_is_non_match() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("a", "x"), ("b", "x")], vec![0.0], vec![1.0]),
            // No `b` tag here: the comparison cannot be evaluated → non-match.
            s(&[("a", "x")], vec![0.0], vec![2.0]),
        ],
    );
    let filter = Filter::Cmp {
        field: "a".into(),
        rhs: Cmp::Eq(Expr::Tag("b".into())),
    };
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
    let result = interpret(&steps, &datasets);
    let filtered = result[1].as_ref().expect("filter must succeed");
    assert_eq!(filtered.len(), 1);
}

/// `!=` against a missing RHS tag must NOT match (the comparison is undefined).
#[test]
fn filter_ne_tag_ref_missing_is_non_match() {
    let datasets = ds("ds", "m", vec![s(&[("a", "x")], vec![0.0], vec![1.0])]);
    let filter = Filter::Cmp {
        field: "a".into(),
        rhs: Cmp::Ne(Expr::Tag("b".into())),
    };
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
    let result = interpret(&steps, &datasets);
    // `b` is absent from ALL series → "Unknown tag" guard fires.
    let err = result[1].as_ref().expect_err("absent-everywhere must fail");
    assert!(err.to_string().contains('b'), "got: {err}");
}

/// A RHS tag reference absent from every series triggers the unknown-tag guard.
#[test]
fn filter_tag_ref_unknown_everywhere_errors() {
    let datasets = ds("ds", "m", vec![s(&[("a", "x")], vec![0.0], vec![1.0])]);
    let filter = Filter::Cmp {
        field: "a".into(),
        rhs: Cmp::Eq(Expr::Tag("nope".into())),
    };
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
    let result = interpret(&steps, &datasets);
    let err = result[1].as_ref().expect_err("unknown tag must fail");
    assert!(err.to_string().contains("nope"), "got: {err}");
}

/// Numeric comparison resolves the RHS tag's value before comparing as floats.
#[test]
fn filter_gt_tag_ref_numeric() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("val", "10"), ("limit", "5")], vec![0.0], vec![1.0]),
            s(&[("val", "3"), ("limit", "5")], vec![0.0], vec![2.0]),
        ],
    );
    let filter = Filter::Cmp {
        field: "val".into(),
        rhs: Cmp::Gt(Expr::Tag("limit".into())),
    };
    let steps = vec![step(source_node("ds", "m")), step(StepNode::Filter(filter))];
    let result = interpret(&steps, &datasets);
    let filtered = result[1].as_ref().expect("filter must succeed");
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].tags.get("val").map(String::as_str), Some("10"));
}

/// `extend new = existing_tag` copies each series' own tag value (per-series).
#[test]
fn extend_tag_ref_per_series() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("host", "a")], vec![0.0], vec![1.0]),
            s(&[("host", "b")], vec![0.0], vec![2.0]),
        ],
    );
    let steps = vec![
        step(source_node("ds", "m")),
        step(StepNode::Extend(vec![TagExtend {
            tag: "alias".into(),
            value: Expr::Tag("host".into()),
        }])),
    ];
    let result = interpret(&steps, &datasets);
    let extended = result[1].as_ref().expect("extend must succeed");
    let mut aliases: Vec<&str> = extended
        .iter()
        .map(|s| s.tags.get("alias").map_or("", String::as_str))
        .collect();
    aliases.sort_unstable();
    assert_eq!(aliases, vec!["a", "b"]);
}

/// Extend referencing a tag missing on a series errors (must yield a value).
#[test]
fn extend_tag_ref_missing_errors() {
    let datasets = ds("ds", "m", vec![s(&[("host", "a")], vec![0.0], vec![1.0])]);
    let steps = vec![
        step(source_node("ds", "m")),
        step(StepNode::Extend(vec![TagExtend {
            tag: "alias".into(),
            value: Expr::Tag("missing".into()),
        }])),
    ];
    let result = interpret(&steps, &datasets);
    let err = result[1].as_ref().expect_err("missing tag must fail");
    assert!(err.to_string().contains("missing"), "got: {err}");
}

/// An interpolation referencing a missing tag errors (the value is undefined).
#[test]
fn extend_interpolation_missing_tag_errors() {
    let datasets = ds("ds", "m", vec![s(&[("host", "a")], vec![0.0], vec![1.0])]);
    let steps = vec![
        step(source_node("ds", "m")),
        step(StepNode::Extend(vec![TagExtend {
            tag: "url".into(),
            value: Expr::String(vec![
                StringFragment::Text("host-".into()),
                StringFragment::Expr(Expr::Tag("missing".into())),
            ]),
        }])),
    ];
    let result = interpret(&steps, &datasets);
    let err = result[1]
        .as_ref()
        .expect_err("missing interpolated tag must fail");
    assert!(err.to_string().contains("missing"), "got: {err}");
}

/// A tag reference embedded in a string interpolation is resolved per-series.
#[test]
fn extend_tag_ref_interpolation() {
    let datasets = ds("ds", "m", vec![s(&[("host", "a")], vec![0.0], vec![1.0])]);
    let steps = vec![
        step(source_node("ds", "m")),
        step(StepNode::Extend(vec![TagExtend {
            tag: "url".into(),
            value: Expr::String(vec![
                StringFragment::Text("host-".into()),
                StringFragment::Expr(Expr::Tag("host".into())),
            ]),
        }])),
    ];
    let result = interpret(&steps, &datasets);
    let extended = result[1].as_ref().expect("extend must succeed");
    assert_eq!(
        extended[0].tags.get("url").map(String::as_str),
        Some("host-a")
    );
}

/// `count` differs from sum/avg/min/max on an all-NaN column: counting
/// the non-NaN samples is exactly 0, not NaN. Keeps the semantics
/// useful for "how many series reported a value here" plots.
#[test]
fn group_count_all_nan_column_yields_zero() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("r", "us")], vec![0.0, 60.0], vec![f64::NAN, 1.0]),
            s(&[("r", "us")], vec![0.0, 60.0], vec![f64::NAN, 2.0]),
        ],
    );
    let steps = vec![
        step(source_node("ds", "m")),
        step(group_agg(TagsType::Count, vec!["r".into()])),
    ];
    let result = interpret(&steps, &datasets);
    let grouped = result[1].as_ref().expect("group must succeed");
    assert_eq!(grouped[0].values, vec![0.0, 2.0]);
}

// ── query window ──────────────────────────────────────────────────

fn window(start: u64, end: u64) -> QueryWindow {
    QueryWindow { start, end }
}

/// The window follows the language's own range semantics: the start second is
/// part of the query, the end second is where it stops.
#[test]
fn the_window_takes_its_start_and_stops_before_its_end() {
    let datasets = ds(
        "ds",
        "m",
        vec![s(
            &[("host", "a")],
            vec![10.0, 20.0, 30.0, 40.0],
            vec![1.0, 2.0, 3.0, 4.0],
        )],
    );

    let clipped = window(20, 40).clip(&datasets);
    let series = &clipped[0].metrics[0].series[0];
    assert_eq!(series.timestamps, vec![20.0, 30.0]);
    assert_eq!(series.values, vec![2.0, 3.0]);
}

/// Values are read by position, so a clipped series has to keep each value
/// with the timestamp it was recorded at.
#[test_case(0, 100  => (vec![10.0, 20.0, 30.0], vec![1.0, 2.0, 3.0]) ; "the whole series")]
#[test_case(20, 100 => (vec![20.0, 30.0],       vec![2.0, 3.0])      ; "from the second sample")]
#[test_case(0, 30   => (vec![10.0, 20.0],       vec![1.0, 2.0])      ; "up to the last sample")]
#[test_case(21, 29  => (vec![],                 vec![])              ; "between two samples")]
fn a_clipped_series_keeps_values_paired_with_their_timestamps(
    start: u64,
    end: u64,
) -> (Vec<f64>, Vec<f64>) {
    let datasets = ds(
        "ds",
        "m",
        vec![s(
            &[("host", "a")],
            vec![10.0, 20.0, 30.0],
            vec![1.0, 2.0, 3.0],
        )],
    );

    let clipped = window(start, end).clip(&datasets);
    clipped[0].metrics[0].series.first().map_or_else(
        || (Vec::new(), Vec::new()),
        |series| (series.timestamps.clone(), series.values.clone()),
    )
}

/// A series the window covers nothing of reported no data for the query, so it
/// is not one of the series the query returns.
#[test]
fn a_series_the_window_misses_is_left_out() {
    let datasets = ds(
        "ds",
        "m",
        vec![
            s(&[("host", "a")], vec![10.0, 20.0], vec![1.0, 2.0]),
            s(&[("host", "b")], vec![90.0, 95.0], vec![9.0, 9.5]),
        ],
    );

    let clipped = window(0, 50).clip(&datasets);
    let series = &clipped[0].metrics[0].series;
    assert_eq!(series.len(), 1);
    assert_eq!(series[0].tags.get("host").map(String::as_str), Some("a"));
}

/// Clipping selects samples; what identifies a series travels with it, or the
/// steps that group and filter by tag would see a different series.
#[test]
fn clipping_carries_the_series_identity() {
    let datasets = ds(
        "ds",
        "m",
        vec![s(&[("host", "a"), ("region", "eu")], vec![10.0], vec![1.0])],
    );

    let clipped = window(0, 50).clip(&datasets);
    let series = &clipped[0].metrics[0].series[0];
    assert_eq!(series.name, datasets[0].metrics[0].series[0].name);
    assert_eq!(series.tags, datasets[0].metrics[0].series[0].tags);
    assert_eq!(clipped[0].name, "ds");
    assert_eq!(clipped[0].metrics[0].name, "m");
}

// ── the window's runtime params ──────────────────────────────────

/// A query service hands the engine its window as `$__start` and `$__end`, so
/// a playground run given a window puts those two names in scope. Without it
/// the query compiles against nothing the runtime binds, and naming them is
/// the error it is against a service that supplies no window.
#[test]
fn a_window_puts_the_runtime_timestamps_in_scope() {
    let query = r#"ds:m | where t == "${$__start}""#;

    assert!(
        mpl_lang::compile(query, window_system_params(Some(window(0, 100)))).is_ok(),
        "a windowed run must accept a query naming $__start"
    );
}

#[test]
fn without_a_window_the_runtime_timestamps_are_not_in_scope() {
    let query = r#"ds:m | where t == "${$__start}""#;

    assert!(
        mpl_lang::compile(query, window_system_params(None)).is_err(),
        "an unwindowed run has no $__start to bind"
    );
}

/// Both ends of the window travel together: a query may name either, so
/// registering one and not the other would compile half the queries a service
/// accepts.
#[test]
fn a_window_puts_both_ends_in_scope() {
    let params = window_system_params(Some(window(0, 100)));

    assert_eq!(params.len(), 2);
    for name in ["__start", "__end"] {
        assert!(params.contains_key(name), "{name} must be in scope");
    }
}

/// The names are what the parser reserves for host registrations. Spelling one
/// without the prefix is a `SystemParamMissingPrefix` error rather than a
/// param the query can reach, so the prefix is part of the contract.
#[test]
fn the_window_params_carry_the_reserved_system_prefix() {
    for name in window_system_params(Some(window(0, 100))).keys() {
        assert!(
            name.starts_with("__"),
            "{name} must carry the reserved prefix"
        );
    }
}

/// The window is a pair of instants, and the type is what the compiler checks a
/// use against — registering them as anything else would accept queries a
/// service rejects.
#[test]
fn the_window_params_are_timestamps() {
    for (name, typ) in window_system_params(Some(window(0, 100))) {
        assert!(
            matches!(typ, ParamType::Terminal(TerminalParamType::Timestamp)),
            "{name} must be a Timestamp, got {typ:?}"
        );
    }
}

/// Putting the names in scope is the whole of it: the engine refuses to inline
/// a timestamp into an expression, so a playground that substituted a value
/// here would run queries a query service turns down. The step reports the
/// param it cannot resolve, exactly as it does for one a user declares.
#[test]
fn a_windowed_run_does_not_resolve_the_runtime_timestamps() {
    let query = r#"ds:m | where host == "${$__start}""#;
    let (compiled, _) = mpl_lang::compile(query, window_system_params(Some(window(0, 100))))
        .expect("a windowed run compiles the query");

    let datasets = ds("ds", "m", vec![s(&[("host", "a")], vec![0.0], vec![1.0])]);
    let results = interpret(&query_steps(compiled), &datasets);

    let err = results[1]
        .as_ref()
        .expect_err("an unresolvable param must not silently match");
    assert!(
        err.to_string().contains("Parameterized"),
        "expected the param error, got: {err}"
    );
}
