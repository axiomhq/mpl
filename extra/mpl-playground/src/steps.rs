//! Playground interpreter.
//!
//! Evaluates parsed MPL queries against in-memory datasets.

use std::{
    collections::HashMap,
    fmt::{self, Display},
};

use derive_more::Deref;
use eyre::{Result, bail, ensure, eyre};
use miette::{SourceOffset, SourceSpan};
use rand::RngExt as _;
use serde::{Deserialize, Serialize};
use tsify::{Ts, Tsify};
use wasm_bindgen::prelude::*;

use mpl_lang::{
    Query, compile,
    linker::{AlignFunction, ComputeFunction, GroupFunction, MapFunction},
    query::{
        Aggregate, Align, As, BucketBy, Cmp, Expr, Filter, FilterOrIfDef, GroupBy, Mapping,
        ParamDeclaration, ParamType, RelativeTime, Source, StringFragment, TagExtend, TagType,
        TerminalParamType, TimeUnit, Verbatim,
    },
    tags::TagValue,
    time::{Timerange, Timestamp},
    types::{BucketSpec, MapType, Parameterized, TagsType, TimeType},
};

/// Top-level list of datasets.
pub type Datasets = Vec<DatasetEntry>;

/// A single interpreted pipeline step.
#[derive(Debug, Clone)]
pub struct PipeStep {
    /// Byte range in the source text.
    pub span: SourceSpan,
    /// Canonical display text for this step, with string literals as written.
    pub canonical: String,
    /// What is evaluated at this step.
    pub node: StepNode,
}

/// The AST node for an interpreted pipeline step.
#[derive(Debug, Clone)]
pub enum StepNode {
    /// The data source.
    Source(Source),
    /// A filter clause.
    Filter(Filter),
    /// An ifdef clause: a filter gated on an optional param being provided.
    Ifdef {
        /// The optional param the filter is gated on.
        param: ParamDeclaration,
        /// The filter applied when the param is set.
        filter: Filter,
        /// The filter applied when the param is not set.
        else_filter: Option<Filter>,
    },
    /// An aggregate pipe.
    Aggregate(Aggregate),
    /// A sample clause.
    Sample(f64),
    /// An extend clause that adds constant-valued tags to every series.
    Extend(Vec<TagExtend>),
    /// A parse or interpretation error.
    Error(String),
    /// A compute query.
    Compute {
        /// Steps for the left sub-query.
        left: Vec<PipeStep>,
        /// Steps for the right sub-query.
        right: Vec<PipeStep>,
        /// Output metric name.
        name: String,
        /// The compute function.
        op: ComputeFunction,
    },
}

/// Step text shows users their own query, so string literals print as written
/// rather than hashed.
impl Display for StepNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StepNode::Source(s) => write!(f, "{s}"),
            StepNode::Filter(fl) => write!(f, "| where {}", Verbatim(fl)),
            StepNode::Ifdef {
                param,
                filter,
                else_filter,
            } => {
                if let Some(else_filter) = else_filter {
                    write!(
                        f,
                        "| ifdef(${}) {{ where {} }} else {{ where {} }}",
                        param.name,
                        Verbatim(filter),
                        Verbatim(else_filter)
                    )
                } else {
                    write!(
                        f,
                        "| ifdef(${}) {{ where {} }}",
                        param.name,
                        Verbatim(filter)
                    )
                }
            }
            StepNode::Aggregate(a) => write!(f, "{a}"),
            StepNode::Sample(v) => write!(f, "| sample {v}"),
            StepNode::Extend(extends) => {
                // Mirrors the canonical `Display` impl in `mpl_lang::query::fmt`.
                let mut first = true;
                for e in extends {
                    if first {
                        write!(f, "| extend {}", Verbatim(e))?;
                        first = false;
                    } else {
                        write!(f, ", {}", Verbatim(e))?;
                    }
                }
                Ok(())
            }
            StepNode::Error(msg) => write!(f, "/* error: {msg} */"),
            StepNode::Compute {
                left,
                right,
                name,
                op,
            } => {
                writeln!(f, "(")?;
                for step in left {
                    writeln!(f, "  {}", step.canonical)?;
                }
                writeln!(f, ",")?;
                for step in right {
                    writeln!(f, "  {}", step.canonical)?;
                }
                write!(f, ")\n| compute {name} using {op}")
            }
        }
    }
}

/// A named dataset containing metrics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatasetEntry {
    /// Dataset name.
    pub name: String,
    /// Metrics in this dataset.
    pub metrics: Vec<MetricEntry>,
}

/// A named metric containing series.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricEntry {
    /// Metric name.
    pub name: String,
    /// Series for this metric.
    pub series: Vec<Series>,
}

/// A time series with named tags, timestamps, and values.
#[derive(Debug, Clone, Serialize, Deserialize, Tsify)]
pub struct Series {
    /// Display name.
    #[serde(default)]
    pub name: String,
    /// Tag key-value pairs.
    pub tags: HashMap<String, String>,
    /// Unix timestamps (seconds).
    pub timestamps: Vec<f64>,
    /// Data values (one per timestamp).
    pub values: Vec<f64>,
}

/// The window a runtime runs a query in, in whole seconds: `$__start` is
/// included, `$__end` is not.
#[derive(Debug, Clone, Copy, Deserialize)]
pub struct QueryWindow {
    /// First second the query covers.
    pub start: u64,
    /// Second the query stops before.
    pub end: u64,
}

impl QueryWindow {
    /// Whether the window covers `timestamp`.
    fn covers(self, timestamp: f64) -> bool {
        timestamp >= self.start as f64 && timestamp < self.end as f64
    }

    /// The datasets as the query sees them: every series keeps the samples the
    /// window covers, and a series the window covers nothing of is no part of
    /// the result.
    #[must_use]
    pub fn clip(self, datasets: &Datasets) -> Datasets {
        datasets
            .iter()
            .map(|dataset| DatasetEntry {
                name: dataset.name.clone(),
                metrics: dataset
                    .metrics
                    .iter()
                    .map(|metric| MetricEntry {
                        name: metric.name.clone(),
                        series: metric
                            .series
                            .iter()
                            .filter_map(|series| self.clip_series(series))
                            .collect(),
                    })
                    .collect(),
            })
            .collect()
    }

    /// One series reduced to the samples inside the window, dropped once the
    /// window holds none of them.
    fn clip_series(self, series: &Series) -> Option<Series> {
        let (timestamps, values): (Vec<f64>, Vec<f64>) = series
            .timestamps
            .iter()
            .zip(&series.values)
            .filter(|(ts, _)| self.covers(**ts))
            .map(|(ts, value)| (*ts, *value))
            .unzip();

        (!timestamps.is_empty()).then(|| Series {
            name: series.name.clone(),
            tags: series.tags.clone(),
            timestamps,
            values,
        })
    }
}

/// An interpreter error.
#[derive(Debug, Clone, Deref, Serialize, Tsify)]
#[serde(transparent)]
pub struct StepError(pub String);

/// Result for a single pipeline step.
#[derive(Debug, Clone, Serialize, Tsify)]
pub enum StepResult {
    /// Successful step with series data.
    Ok(Vec<Series>),
    /// Failed step with error message.
    Err(StepError),
}

/// Combined parse + interpret result for a single step.
#[derive(Debug, Clone, Serialize, Tsify)]
pub struct StepOutput {
    /// Display text for this step.
    pub text: String,
    /// Interpretation result.
    pub result: StepResult,
}

/// Result of running a full pipeline.
#[derive(Debug, Clone, Deref, Serialize, Tsify)]
#[serde(transparent)]
pub struct RunOutput(pub Vec<StepOutput>);

/// Playground interpreter with pre-loaded datasets.
#[wasm_bindgen]
pub struct Interpreter {
    datasets: Datasets,
    window: Option<QueryWindow>,
}

#[wasm_bindgen]
impl Interpreter {
    /// Create an interpreter with the given datasets, running queries in
    /// `window` when the host supplies one — the same `$__start` and `$__end`
    /// a query service binds. Datasets are read whole without it.
    #[wasm_bindgen(constructor)]
    pub fn new(datasets: JsValue, window: JsValue) -> Result<Self, String> {
        Ok(Self {
            datasets: serde_wasm_bindgen::from_value(datasets).map_err(|e| e.to_string())?,
            window: serde_wasm_bindgen::from_value(window).map_err(|e| e.to_string())?,
        })
    }

    /// Parse and interpret an MPL query.
    pub fn run(&self, code: &str) -> Result<Ts<RunOutput>, String> {
        let (query, _) = compile(code, window_system_params(self.window))
            .map_err(|e| crate::diagnostics::message(code, &e))?;
        let steps = query_steps(query);
        let results = interpret_in_window(&steps, &self.datasets, self.window);

        RunOutput(
            steps
                .iter()
                .zip(results)
                .map(|(step, result)| StepOutput {
                    text: step.canonical.clone(),
                    result: match result {
                        Ok(s) => StepResult::Ok(s),
                        Err(e) => StepResult::Err(StepError(format!("{e:#}"))),
                    },
                })
                .collect(),
        )
        .into_ts()
        .map_err(|e| e.to_string())
    }
}

fn empty_span() -> SourceSpan {
    SourceSpan::new(SourceOffset::from(0), 0)
}

fn step(node: StepNode) -> PipeStep {
    PipeStep {
        span: empty_span(),
        canonical: node.to_string(),
        node,
    }
}

/// The params a runtime binds for the window it runs a query in.
///
/// A query service hands the engine its window as `$__start` and `$__end`, so a
/// run that has one puts both names in scope and a query naming them compiles
/// here as it does there. Their values stay unbound: the engine declines to
/// inline a timestamp into an expression, and a playground that supplied one
/// would run queries a service turns down.
fn window_system_params(window: Option<QueryWindow>) -> HashMap<String, ParamType> {
    window
        .into_iter()
        .flat_map(|_| ["__start", "__end"])
        .map(|name| {
            (
                name.to_string(),
                ParamType::Terminal(TerminalParamType::Timestamp),
            )
        })
        .collect()
}

fn query_steps(query: Query) -> Vec<PipeStep> {
    match query {
        Query::Simple {
            source,
            filters,
            aggregates,
            sample,
            extends,
            directives: _,
            params: _,
        } => {
            let mut steps = Vec::with_capacity(
                1 + usize::from(sample.is_some())
                    + filters.len()
                    + aggregates.len()
                    + usize::from(!extends.is_empty()),
            );
            steps.push(step(StepNode::Source(source)));
            if let Some(rate) = sample {
                steps.push(step(StepNode::Sample(rate)));
            }
            steps.extend(filters.into_iter().map(|fi| match fi {
                FilterOrIfDef::Filter(filter) => step(StepNode::Filter(filter)),
                FilterOrIfDef::Ifdef {
                    param,
                    filter,
                    else_filter,
                } => step(StepNode::Ifdef {
                    param,
                    filter,
                    else_filter,
                }),
            }));
            steps.extend(
                aggregates
                    .into_iter()
                    .map(|aggregate| step(StepNode::Aggregate(aggregate))),
            );
            // Extends are a single step at the tail — the grammar groups all
            // `extend_rule*` together after the aggregation phase (see ADR-0006),
            // so collapsing them into one step matches the user's mental model.
            if !extends.is_empty() {
                steps.push(step(StepNode::Extend(extends)));
            }
            steps
        }
        Query::Compute {
            left,
            right,
            name,
            op,
            aggregates,
            directives: _,
            extends,
            params: _,
        } => {
            let mut steps = vec![step(StepNode::Compute {
                left: query_steps(*left),
                right: query_steps(*right),
                name: name.to_string(),
                op,
            })];
            steps.extend(
                aggregates
                    .into_iter()
                    .map(|aggregate| step(StepNode::Aggregate(aggregate))),
            );
            if !extends.is_empty() {
                steps.push(step(StepNode::Extend(extends)));
            }
            steps
        }
    }
}

/// Interpret a sequence of pipeline steps against in-memory datasets.
pub fn interpret(pipe_steps: &[PipeStep], datasets: &Datasets) -> Vec<Result<Vec<Series>>> {
    interpret_in_window(pipe_steps, datasets, None)
}

fn interpret_in_window(
    pipe_steps: &[PipeStep],
    datasets: &Datasets,
    window: Option<QueryWindow>,
) -> Vec<Result<Vec<Series>>> {
    let mut results = Vec::with_capacity(pipe_steps.len());
    let mut series: Vec<Series> = Vec::new();

    for step in pipe_steps {
        let outcome = match &step.node {
            StepNode::Source(src) => eval_source(src, datasets, window),
            StepNode::Filter(f) => apply_filter(&series, f),
            // The playground has no way to provide values for optional params,
            // so the gate never opens: the if-branch never fires. When the
            // query supplies an `else { ... }`, that branch *does* fire (it's
            // exactly the "param unbound" case), so apply its filter. With no
            // else branch the series passes through unchanged.
            StepNode::Ifdef {
                else_filter: Some(f),
                ..
            } => apply_filter(&series, f),
            StepNode::Ifdef {
                else_filter: None, ..
            } => Ok(series.clone()),
            StepNode::Sample(rate) => apply_sample(&series, *rate),
            StepNode::Extend(extends) => apply_extend(&series, extends),
            StepNode::Error(msg) => Err(eyre!("{msg}")),
            StepNode::Aggregate(agg) => apply_aggregate(&series, agg),
            StepNode::Compute { .. } => {
                Err(eyre!("Compute queries are not supported in the playground"))
            }
        };

        if let Ok(ref s) = outcome {
            series = s.clone();
        }
        results.push(outcome);
    }

    results
}

fn get_param<T>(p: &Parameterized<T>) -> Result<&T> {
    match p {
        Parameterized::Concrete(v) => Ok(v),
        Parameterized::Param { .. } => {
            bail!("Parameterized values are not supported in the playground")
        }
    }
}

/// Resolves an expression to the string value used for filtering and `extend`,
/// against the tags of the series currently being evaluated.
///
/// Constant string interpolations (`"a ${ 1 }"`, including nested ones) are
/// folded by concatenating their fragments. Params cannot be resolved in the
/// playground, so any param — including one embedded inside an interpolation —
/// is rejected.
///
/// A tag reference (`Expr::Tag`) resolves to that tag's value on the current
/// series. Returns `Ok(None)` when a referenced tag is absent from the series
/// so callers can decide the policy: filters treat a missing operand as a
/// non-match, while `extend` treats it as an error (it must materialise a
/// concrete value). A missing tag inside an interpolation poisons the whole
/// string, since the result is no longer well-defined.
fn eval_expr(e: &Expr, tags: &HashMap<String, String>) -> Result<Option<String>> {
    match e {
        Expr::Const(v) => Ok(Some(raw_tag(v))),
        Expr::Param { .. } => {
            bail!("Parameterized values are not supported in the playground")
        }
        Expr::Tag(name) => Ok(tags.get(name).cloned()),
        Expr::String(fragments) => {
            let mut out = String::new();
            for fragment in fragments {
                match fragment {
                    StringFragment::Text(text) => out.push_str(text),
                    StringFragment::Expr(inner) => match eval_expr(inner, tags)? {
                        Some(v) => out.push_str(&v),
                        None => return Ok(None),
                    },
                }
            }
            Ok(Some(out))
        }
        Expr::Array(parts) => {
            // Render an array literal to the same comma-joined form `raw_tag`
            // produces for `TagValue::Array`, so a literal array and a tag
            // holding that array compare identically. A missing tag reference
            // in any element makes the whole array unevaluable (a non-match).
            let mut items = Vec::with_capacity(parts.len());
            for part in parts {
                match eval_expr(part, tags)? {
                    Some(v) => items.push(v),
                    None => return Ok(None),
                }
            }
            Ok(Some(items.join(", ")))
        }
    }
}

/// Resolves an expression that must yield a concrete value (used by `extend`).
///
/// Errors when the expression references a tag absent from the current series,
/// because `extend` has to stamp a concrete value onto every output series.
fn require_expr(e: &Expr, tags: &HashMap<String, String>) -> Result<String> {
    eval_expr(e, tags)?.ok_or_else(|| match e {
        Expr::Tag(name) => eyre!("extend value references missing tag: {name}"),
        _ => eyre!("extend value references a tag that is missing on this series"),
    })
}

fn raw_tag(v: &TagValue) -> String {
    match v {
        TagValue::Null => String::new(),
        TagValue::Bool(b) => b.to_string(),
        TagValue::Int(i) => i.to_string(),
        TagValue::Float(f) => f.to_string(),
        TagValue::String(s) => s.to_string(),
        TagValue::Array(a) => a.iter().map(raw_tag).collect::<Vec<_>>().join(", "),
    }
}

fn series_name(tags: &HashMap<String, String>) -> String {
    if tags.is_empty() {
        return "(all)".into();
    }
    let mut pairs: Vec<_> = tags.iter().collect();
    pairs.sort_by_key(|(k, _)| *k);
    pairs
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn require_tag(tags: &HashMap<String, String>, key: &str) -> Result<String> {
    tags.get(key)
        .cloned()
        .ok_or_else(|| eyre!("Missing required tag: {key}"))
}

fn eval_source(
    src: &Source,
    datasets: &Datasets,
    window: Option<QueryWindow>,
) -> Result<Vec<Series>> {
    let dataset = get_param(&src.metric_id.dataset)?.to_string();
    let metric = src.metric_id.metric.to_string();
    let mut series = datasets
        .iter()
        .find(|ds| ds.name == dataset)
        .and_then(|ds| ds.metrics.iter().find(|m| m.name == metric))
        .map(|m| m.series.clone())
        .unwrap_or_default();
    if let Some(window) = window {
        let mut range = Timerange::new(Timestamp(window.start), Timestamp(window.end))?;
        if let Some(offset) = src.offset {
            range = range.offset(offset)?;
        }
        let window = QueryWindow {
            start: range.start().as_secs(),
            end: range.end().as_secs(),
        };
        series = series
            .iter()
            .filter_map(|s| window.clip_series(s))
            .collect();
    }
    if let Some(offset) = src.offset {
        for s in &mut series {
            for timestamp in &mut s.timestamps {
                *timestamp -= offset.as_secs() as f64;
            }
        }
    }
    Ok(series)
}

fn evaluate_cmp(tag_val: &str, rhs: &Cmp, tags: &HashMap<String, String>) -> Result<bool> {
    // A comparison against a missing tag reference cannot be evaluated, so it
    // is treated as a non-match for every operator (including `!=`).
    let numeric_cmp = |p: &Expr, op: fn(f64, f64) -> bool| -> Result<bool> {
        Ok(match eval_expr(p, tags)? {
            Some(rhs) => {
                let lhs: f64 = tag_val.parse().unwrap_or(f64::NAN);
                let rhs_f: f64 = rhs.parse().unwrap_or(f64::NAN);
                op(lhs, rhs_f)
            }
            None => false,
        })
    };
    match rhs {
        Cmp::Eq(p) => Ok(eval_expr(p, tags)?.as_deref() == Some(tag_val)),
        Cmp::Ne(p) => Ok(eval_expr(p, tags)?
            .as_deref()
            .is_some_and(|rhs| tag_val != rhs)),
        Cmp::Gt(p) => numeric_cmp(p, |a, b| a > b),
        Cmp::Ge(p) => numeric_cmp(p, |a, b| a >= b),
        Cmp::Lt(p) => numeric_cmp(p, |a, b| a < b),
        Cmp::Le(p) => numeric_cmp(p, |a, b| a <= b),
        // Membership: the tag matches when it equals any element's value.
        // Elements are compared individually, never against the array's
        // joined string form.
        Cmp::In(Expr::Array(parts)) => {
            for part in parts {
                if eval_expr(part, tags)?.as_deref() == Some(tag_val) {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        // A pre-resolved constant array (e.g. produced by param inlining)
        // carries `TagValue`s directly rather than `Expr`s.
        Cmp::In(Expr::Const(TagValue::Array(values))) => {
            Ok(values.iter().any(|v| raw_tag(v) == tag_val))
        }
        // `in` requires an array; the parser rejects scalar right-hand sides
        // before evaluation, so a stray scalar degrades to a direct equality.
        Cmp::In(other) => Ok(eval_expr(other, tags)?.as_deref() == Some(tag_val)),
        // `contains` searches the array the tag itself holds, and the playground
        // keeps every tag as a single string so this is always false.
        Cmp::Contains(_) => Ok(false),
        Cmp::RegEx(p) => {
            let re = get_param(p)?;
            Ok(re.is_match(tag_val))
        }
        Cmp::RegExNot(p) => {
            let re = get_param(p)?;
            Ok(!re.is_match(tag_val))
        }
        Cmp::Is(tag_type) => Ok(match tag_type {
            TagType::Null => tag_val.is_empty(),
            TagType::Bool => tag_val == "true" || tag_val == "false",
            TagType::Int => tag_val.parse::<i64>().is_ok(),
            TagType::Float => tag_val.parse::<f64>().is_ok(),
            TagType::String => true,
            TagType::Array => false,
        }),
    }
}

fn evaluate_filter(s: &Series, filter: &Filter) -> Result<bool> {
    match filter {
        Filter::Cmp { field, rhs } => match s.tags.get(field.as_str()) {
            Some(tag_val) => evaluate_cmp(tag_val, rhs, &s.tags),
            None => Ok(false),
        },
        Filter::And(filters) => {
            for f in filters {
                if !evaluate_filter(s, f)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        Filter::Or(filters) => {
            for f in filters {
                if evaluate_filter(s, f)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        Filter::Not(f) => Ok(!evaluate_filter(s, f)?),
    }
}

/// Collects the tag names a comparison RHS expression references, recursing
/// into string interpolations. Constants and params reference no tags.
fn expr_tag_refs(e: &Expr) -> Vec<&str> {
    match e {
        Expr::Tag(name) => vec![name.as_str()],
        Expr::String(frags) => frags
            .iter()
            .flat_map(|frag| match frag {
                StringFragment::Expr(inner) => expr_tag_refs(inner),
                StringFragment::Text(_) => vec![],
            })
            .collect(),
        Expr::Array(parts) => parts.iter().flat_map(expr_tag_refs).collect(),

        Expr::Const(_) | Expr::Param { .. } => vec![],
    }
}

/// Returns the RHS expression of a comparison, if it carries one. Regex and
/// `is` comparisons do not hold an `Expr`.
fn cmp_expr(rhs: &Cmp) -> Option<&Expr> {
    match rhs {
        Cmp::Eq(e)
        | Cmp::Ne(e)
        | Cmp::Gt(e)
        | Cmp::Ge(e)
        | Cmp::Lt(e)
        | Cmp::Le(e)
        | Cmp::In(e)
        | Cmp::Contains(e) => Some(e),
        Cmp::RegEx(_) | Cmp::RegExNot(_) | Cmp::Is(_) => None,
    }
}

fn filter_fields(filter: &Filter) -> Vec<&str> {
    match filter {
        Filter::Cmp { field, rhs } => {
            let mut fields = vec![field.as_str()];
            if let Some(e) = cmp_expr(rhs) {
                fields.extend(expr_tag_refs(e));
            }
            fields
        }
        Filter::And(fs) | Filter::Or(fs) => fs.iter().flat_map(filter_fields).collect(),
        Filter::Not(f) => filter_fields(f),
    }
}

fn apply_filter(series: &[Series], filter: &Filter) -> Result<Vec<Series>> {
    for field in filter_fields(filter) {
        ensure!(
            series.iter().any(|s| s.tags.contains_key(field)),
            "Unknown tag: {field}"
        );
    }
    let mut result = Vec::new();
    for s in series {
        if evaluate_filter(s, filter)? {
            result.push(s.clone());
        }
    }
    Ok(result)
}

/// Materialises a list of `| extend tag = value` clauses onto every series.
///
/// Enforces ADR-0006's "net-new tag" invariant at interpret time: the
/// playground rejects an extend whose key already appears on any input
/// series, mirroring the runtime semantics documented in the ADR.
fn apply_extend(series: &[Series], extends: &[TagExtend]) -> Result<Vec<Series>> {
    for ext in extends {
        if series.iter().any(|s| s.tags.contains_key(&ext.tag)) {
            bail!(
                "extend tag `{}` is not net-new: at least one series already carries it",
                ext.tag
            );
        }
    }
    series
        .iter()
        .map(|s| {
            // Evaluate every extend value against the ORIGINAL series tags so
            // that extends in one clause cannot observe each other (e.g.
            // `extend a = host, b = a` never sees the freshly added `a`).
            let new_pairs: Vec<(String, String)> = extends
                .iter()
                .map(|ext| Ok((ext.tag.clone(), require_expr(&ext.value, &s.tags)?)))
                .collect::<Result<Vec<_>>>()?;
            let mut tags = s.tags.clone();
            for (k, v) in new_pairs {
                tags.insert(k, v);
            }
            Ok(Series {
                name: series_name(&tags),
                tags,
                timestamps: s.timestamps.clone(),
                values: s.values.clone(),
            })
        })
        .collect()
}

fn apply_sample(series: &[Series], rate: f64) -> Result<Vec<Series>> {
    let mut rng = rand::rng();
    Ok(series
        .iter()
        .filter(|_| rng.random::<f64>() < rate)
        .cloned()
        .collect())
}

fn reduce_tags_pts(pts: &[f64], func: TagsType) -> f64 {
    match func {
        TagsType::Sum => pts.iter().sum(),
        TagsType::Avg => pts.iter().sum::<f64>() / pts.len() as f64,
        TagsType::Min => pts.iter().copied().fold(f64::INFINITY, f64::min),
        TagsType::Max => pts.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        TagsType::Count => pts.len() as f64,
    }
}

fn aggregate_columns(values: &[&[f64]], func: TagsType) -> Result<Vec<f64>> {
    ensure!(!values.is_empty(), "Cannot aggregate empty series");
    let len = values[0].len();
    let mut result = Vec::with_capacity(len);
    for i in 0..len {
        let pts: Vec<f64> = values
            .iter()
            .filter_map(|v| {
                let x = v[i];
                if x.is_nan() { None } else { Some(x) }
            })
            .collect();
        // Empty columns are common after `align using rate` produces NaN at
        // the leading edge of every series — emit NaN (or 0 for count) so
        // the chart renders a gap instead of the whole step erroring out.
        if pts.is_empty() {
            result.push(if matches!(func, TagsType::Count) {
                0.0
            } else {
                f64::NAN
            });
            continue;
        }
        result.push(reduce_tags_pts(&pts, func));
    }
    Ok(result)
}

fn apply_aggregate(series: &[Series], agg: &Aggregate) -> Result<Vec<Series>> {
    match agg {
        Aggregate::Map(m) => apply_map(series, m),
        Aggregate::Align(a) => apply_align(series, a),
        Aggregate::GroupBy(g) => apply_group(series, g),
        Aggregate::Bucket(b) => apply_bucket(series, b),
        Aggregate::As(a) => apply_as(series, a),
    }
}

fn require_arg(arg: Option<f64>, name: &str) -> Result<f64> {
    arg.ok_or_else(|| eyre!("Map function {name} requires an argument"))
}

fn apply_map(series: &[Series], mapping: &Mapping) -> Result<Vec<Series>> {
    let map_type = match &mapping.function {
        MapFunction::Builtin(t) => *t,
        MapFunction::UserDefined(_) => {
            bail!("User-defined map functions are not supported");
        }
    };
    let arg = mapping.arg;

    series
        .iter()
        .map(|s| {
            let v: Vec<f64> = match map_type {
                MapType::IsLt => {
                    let a = require_arg(arg, "IsLt")?;
                    s.values.iter().map(|&x| if x < a { 1.0 } else { 0.0 }).collect()
                }
                MapType::IsGt => {
                    let a = require_arg(arg, "IsGt")?;
                    s.values.iter().map(|&x| if x > a { 1.0 } else { 0.0 }).collect()
                }
                MapType::IsEq => {
                    let a = require_arg(arg, "IsEq")?;
                    s.values.iter().map(|&x| if x == a { 1.0 } else { 0.0 }).collect()
                }
                MapType::IsNe => {
                    let a = require_arg(arg, "IsNe")?;
                    s.values.iter().map(|&x| if x != a { 1.0 } else { 0.0 }).collect()
                }
                MapType::IsGe => {
                    let a = require_arg(arg, "IsGe")?;
                    s.values.iter().map(|&x| if x >= a { 1.0 } else { 0.0 }).collect()
                }
                MapType::IsLe => {
                    let a = require_arg(arg, "IsLe")?;
                    s.values.iter().map(|&x| if x <= a { 1.0 } else { 0.0 }).collect()
                }
                MapType::FilterLt => {
                    let a = require_arg(arg, "FilterLt")?;
                    s.values.iter().map(|&x| if x < a { x } else { f64::NAN }).collect()
                }
                MapType::FilterGt => {
                    let a = require_arg(arg, "FilterGt")?;
                    s.values.iter().map(|&x| if x > a { x } else { f64::NAN }).collect()
                }
                MapType::FilterEq => {
                    let a = require_arg(arg, "FilterEq")?;
                    s.values.iter().map(|&x| if x == a { x } else { f64::NAN }).collect()
                }
                MapType::FilterNe => {
                    let a = require_arg(arg, "FilterNe")?;
                    s.values.iter().map(|&x| if x != a { x } else { f64::NAN }).collect()
                }
                MapType::FilterGe => {
                    let a = require_arg(arg, "FilterGe")?;
                    s.values.iter().map(|&x| if x >= a { x } else { f64::NAN }).collect()
                }
                MapType::FilterLe => {
                    let a = require_arg(arg, "FilterLe")?;
                    s.values.iter().map(|&x| if x <= a { x } else { f64::NAN }).collect()
                }
                MapType::Rate => {
                    let mut v = Vec::with_capacity(s.values.len());
                    for i in 0..s.values.len() {
                        if i == 0 {
                            v.push(f64::NAN);
                        } else {
                            let dt = s.timestamps[i] - s.timestamps[i - 1];
                            if dt <= 0.0 {
                                bail!("Non-positive time delta at index {i}");
                            }
                            v.push((s.values[i] - s.values[i - 1]) / dt);
                        }
                    }
                    v
                }
                MapType::Increase => {
                    let mut v = Vec::with_capacity(s.values.len());
                    for i in 0..s.values.len() {
                        if i == 0 {
                            v.push(f64::NAN);
                        } else {
                            v.push(f64::max(0.0, s.values[i] - s.values[i - 1]));
                        }
                    }
                    v
                }
                MapType::Diff => {
                    // A gap does not reset the previous reading.
                    let mut prev: Option<f64> = None;
                    s.values
                        .iter()
                        .map(|&x| {
                            if x.is_nan() {
                                return f64::NAN;
                            }
                            prev.replace(x).map_or(f64::NAN, |p| x - p)
                        })
                        .collect()
                }
                MapType::Abs => s.values.iter().map(|x| x.abs()).collect(),
                MapType::FillConst => {
                    let a = require_arg(arg, "FillConst")?;
                    s.values.iter().map(|&x| if x.is_nan() { a } else { x }).collect()
                }
                MapType::FillPrev => {
                    let mut prev: Option<f64> = None;
                    let mut v = Vec::with_capacity(s.values.len());
                    for &x in &s.values {
                        if !x.is_nan() {
                            prev = Some(x);
                            v.push(x);
                        } else {
                            match prev {
                                Some(p) => v.push(p),
                                None => bail!("FillPrev: no previous value available"),
                            }
                        }
                    }
                    v
                }
                MapType::Add => {
                    let a = require_arg(arg, "Add")?;
                    s.values.iter().map(|&x| x + a).collect()
                }
                MapType::Sub => {
                    let a = require_arg(arg, "Sub")?;
                    s.values.iter().map(|&x| x - a).collect()
                }
                MapType::Mul => {
                    let a = require_arg(arg, "Mul")?;
                    s.values.iter().map(|&x| x * a).collect()
                }
                MapType::Div => {
                    let a = require_arg(arg, "Div")?;
                    if a == 0.0 {
                        bail!("Division by zero");
                    }
                    s.values.iter().map(|&x| x / a).collect()
                }
                MapType::Min => {
                    let a = require_arg(arg, "Min")?;
                    s.values.iter().map(|&x| x.min(a)).collect()
                }
                MapType::Max => {
                    let a = require_arg(arg, "Max")?;
                    s.values.iter().map(|&x| x.max(a)).collect()
                }
                MapType::Timestamp => s
                    .values
                    .iter()
                    .zip(&s.timestamps)
                    .map(|(&x, &t)| if x.is_nan() { f64::NAN } else { t })
                    .collect(),
                MapType::InterpolateLinear => {
                    let mut v = s.values.clone();
                    for i in 0..v.len() {
                        if !v[i].is_nan() {
                            continue;
                        }
                        let mut left = i as isize - 1;
                        while left >= 0 && v[left as usize].is_nan() {
                            left -= 1;
                        }
                        let mut right = i + 1;
                        while right < v.len() && v[right].is_nan() {
                            right += 1;
                        }
                        if left >= 0 && right < v.len() {
                            let li = left as usize;
                            let denom = s.timestamps[right] - s.timestamps[li];
                            if denom == 0.0 {
                                bail!("InterpolateLinear: duplicate timestamps");
                            }
                            let frac = (s.timestamps[i] - s.timestamps[li]) / denom;
                            v[i] = v[li] + frac * (v[right] - v[li]);
                        } else {
                            bail!("InterpolateLinear: cannot interpolate at index {i}, no bounding values");
                        }
                    }
                    v
                }
            };
            Ok(Series {
                name: s.name.clone(),
                tags: s.tags.clone(),
                timestamps: s.timestamps.clone(),
                values: v,
            })
        })
        .collect()
}

fn window_pts(s: &Series, t: f64, window_sec: f64) -> Vec<f64> {
    let end = t + window_sec;
    s.timestamps
        .iter()
        .zip(&s.values)
        .filter_map(|(&ts, &val)| {
            if ts >= t && ts < end && !val.is_nan() {
                Some(val)
            } else {
                None
            }
        })
        .collect()
}

/// Computes a Prometheus-style rate at time `t` over a trailing window.
///
/// Uses a lookback of `2 * window_sec` so adjacent samples are reliably
/// caught even when the source cadence equals `window_sec` and samples
/// don't align to the iteration grid (the leading-window approach used
/// for sum/avg/min/max degenerates to all-NaN in that case). The
/// resulting increase is divided by the *actual* span between the
/// outermost samples, not by the lookback, so doubling the window
/// doesn't double the rate.
///
/// Counter resets (negative deltas) are treated Prometheus-style: the
/// new value is taken as the increase since the reset, not the literal
/// negative delta.
fn rate_at(s: &Series, t: f64, window_sec: f64) -> f64 {
    let lookback_start = t - 2.0 * window_sec;
    let pts: Vec<(f64, f64)> = s
        .timestamps
        .iter()
        .zip(&s.values)
        .filter_map(|(&ts, &val)| {
            if ts > lookback_start && ts <= t && !val.is_nan() {
                Some((ts, val))
            } else {
                None
            }
        })
        .collect();
    if pts.len() < 2 {
        return f64::NAN;
    }
    let mut increase = 0.0;
    for j in 1..pts.len() {
        let delta = pts[j].1 - pts[j - 1].1;
        increase += if delta < 0.0 { pts[j].1 } else { delta };
    }
    let span = pts.last().expect("len >= 2").0 - pts.first().expect("len >= 2").0;
    if span <= 0.0 {
        f64::NAN
    } else {
        increase / span
    }
}

fn reduce_time_pts(pts: &[f64], func: TimeType) -> f64 {
    match func {
        TimeType::Sum => pts.iter().sum(),
        TimeType::Avg => pts.iter().sum::<f64>() / pts.len() as f64,
        TimeType::Min => pts.iter().copied().fold(f64::INFINITY, f64::min),
        TimeType::Max => pts.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        TimeType::Count => pts.len() as f64,
        TimeType::Last => *pts.last().unwrap_or(&f64::NAN),
        TimeType::Rate => unreachable!("Rate handled separately"),
    }
}

fn whole_window_pts(s: &Series) -> Vec<f64> {
    s.values.iter().copied().filter(|v| !v.is_nan()).collect()
}

fn last_timestamp(series: &[Series]) -> Result<f64> {
    series
        .iter()
        .filter_map(|s| s.timestamps.last().copied())
        .reduce(f64::max)
        .ok_or_else(|| eyre!("Cannot aggregate series with no timestamps"))
}

fn reduce_whole_window(s: &Series, func: TimeType) -> Result<f64> {
    let pts = whole_window_pts(s);
    if func == TimeType::Rate {
        let samples: Vec<(f64, f64)> = s
            .timestamps
            .iter()
            .copied()
            .zip(s.values.iter().copied())
            .filter(|(_, v)| !v.is_nan())
            .collect();
        if samples.len() < 2 {
            return Ok(f64::NAN);
        }
        let duration = samples.last().expect("len checked above").0 - samples[0].0;
        if duration <= 0.0 {
            bail!("Non-positive duration for whole-window rate");
        }
        let mut increase = 0.0;
        for j in 1..samples.len() {
            let delta = samples[j].1 - samples[j - 1].1;
            increase += if delta < 0.0 { samples[j].1 } else { delta };
        }
        return Ok(increase / duration);
    }

    if pts.is_empty() {
        Ok(f64::NAN)
    } else {
        Ok(reduce_time_pts(&pts, func))
    }
}

fn apply_align(series: &[Series], align: &Align) -> Result<Vec<Series>> {
    let func = match &align.function {
        AlignFunction::Builtin(t) => *t,
        AlignFunction::UserDefined(_) => {
            bail!("User-defined align functions are not supported");
        }
    };
    let Some(time) = align.time.as_ref() else {
        // align over the whole window
        let t = last_timestamp(series)?;
        return series
            .iter()
            .map(|s| {
                if s.timestamps.is_empty() {
                    bail!("Cannot align series with no timestamps");
                }
                // use one shared timestamp for the whole step so the chart
                // renders a single aligned column
                let v = reduce_whole_window(s, func)?;
                Ok(Series {
                    name: s.name.clone(),
                    tags: s.tags.clone(),
                    timestamps: vec![t],
                    values: vec![v],
                })
            })
            .collect();
    };
    let window_sec = time_to_seconds(get_param(time)?)?;
    ensure!(window_sec > 0.0, "Align duration must be greater than zero");

    series
        .iter()
        .map(|s| {
            if s.timestamps.is_empty() {
                bail!("Cannot align series with no timestamps");
            }
            let start = s.timestamps[0];
            let end = *s.timestamps.last().expect("checked non-empty above");
            let mut new_ts = Vec::new();
            let mut new_vals = Vec::new();

            let mut t = start;
            while t <= end {
                new_ts.push(t);

                if func == TimeType::Rate {
                    new_vals.push(rate_at(s, t, window_sec));
                } else {
                    let pts = window_pts(s, t, window_sec);
                    if pts.is_empty() {
                        new_vals.push(f64::NAN);
                    } else {
                        new_vals.push(reduce_time_pts(&pts, func));
                    }
                }

                t += window_sec;
            }

            Ok(Series {
                name: s.name.clone(),
                tags: s.tags.clone(),
                timestamps: new_ts,
                values: new_vals,
            })
        })
        .collect()
}

fn apply_group(series: &[Series], group_by: &GroupBy) -> Result<Vec<Series>> {
    if series.is_empty() {
        bail!("Cannot group empty series");
    }
    let func = match &group_by.function {
        GroupFunction::Builtin(t) => *t,
        GroupFunction::UserDefined(_) => {
            bail!("User-defined group functions are not supported");
        }
    };
    let tags = &group_by.tags;

    if tags.is_empty() {
        let values_refs: Vec<&[f64]> = series.iter().map(|s| s.values.as_slice()).collect();
        let vals = aggregate_columns(&values_refs, func)?;
        return Ok(vec![Series {
            tags: HashMap::new(),
            name: format!("{func:?}(all)"),
            timestamps: series[0].timestamps.clone(),
            values: vals,
        }]);
    }

    let mut groups: HashMap<String, Vec<&Series>> = HashMap::new();
    for s in series {
        let key = tags
            .iter()
            .map(|t| require_tag(&s.tags, t))
            .collect::<Result<Vec<_>, _>>()?
            .join("|");
        groups.entry(key).or_default().push(s);
    }

    let mut result = Vec::new();
    for group in groups.values() {
        let values_refs: Vec<&[f64]> = group.iter().map(|s| s.values.as_slice()).collect();
        let vals = aggregate_columns(&values_refs, func)?;
        let ts = group[0].timestamps.clone();
        let mut new_tags = HashMap::new();
        for t in tags {
            new_tags.insert(t.clone(), require_tag(&group[0].tags, t)?);
        }
        result.push(Series {
            name: series_name(&new_tags),
            tags: new_tags,
            timestamps: ts,
            values: vals,
        });
    }
    Ok(result)
}

fn compute_percentile(bucket_vals: &[(f64, f64)], p: f64) -> Result<f64> {
    if bucket_vals.is_empty() {
        bail!("Cannot compute percentile with no buckets");
    }
    let total = bucket_vals.last().expect("checked non-empty above").1;
    if total == 0.0 {
        bail!("Cannot compute percentile: total count is zero");
    }
    let target = p * total;

    for (i, &(le, val)) in bucket_vals.iter().enumerate() {
        if val >= target {
            let prev_val = if i > 0 { bucket_vals[i - 1].1 } else { 0.0 };
            let prev_le = if i > 0 { bucket_vals[i - 1].0 } else { 0.0 };
            if val == prev_val {
                bail!("Unexpected equal adjacent bucket values");
            }
            let fraction = (target - prev_val) / (val - prev_val);
            return Ok(prev_le + fraction * (le - prev_le));
        }
    }
    bail!("Percentile computation failed: target exceeds all buckets")
}

fn compute_bucket_spec(
    spec: &BucketSpec,
    group_series: &[&Series],
    by_le: &[(f64, &Series)],
    t: f64,
    window_sec: f64,
) -> f64 {
    match spec {
        BucketSpec::Percentile(p) => {
            let bucket_vals: Vec<(f64, f64)> = by_le
                .iter()
                .map(|(le, s)| {
                    let pts = window_pts(s, t, window_sec);
                    let val = if pts.is_empty() {
                        0.0
                    } else {
                        pts.iter().sum::<f64>() / pts.len() as f64
                    };
                    (*le, val)
                })
                .collect();
            if bucket_vals.iter().all(|(_, v)| *v == 0.0) {
                return f64::NAN;
            }
            compute_percentile(&bucket_vals, *p).unwrap_or(f64::NAN)
        }
        _ => {
            let all_pts: Vec<f64> = group_series
                .iter()
                .flat_map(|s| window_pts(s, t, window_sec))
                .collect();
            if all_pts.is_empty() {
                return f64::NAN;
            }
            match spec {
                BucketSpec::Count => all_pts.len() as f64,
                BucketSpec::Avg => all_pts.iter().sum::<f64>() / all_pts.len() as f64,
                BucketSpec::Sum => all_pts.iter().sum(),
                BucketSpec::Min => all_pts.iter().copied().fold(f64::INFINITY, f64::min),
                BucketSpec::Max => all_pts.iter().copied().fold(f64::NEG_INFINITY, f64::max),
                BucketSpec::Percentile(_) => unreachable!(),
            }
        }
    }
}

fn compute_bucket_spec_whole(
    spec: &BucketSpec,
    group_series: &[&Series],
    by_le: &[(f64, &Series)],
) -> f64 {
    match spec {
        BucketSpec::Percentile(p) => {
            let bucket_vals: Vec<(f64, f64)> = by_le
                .iter()
                .map(|(le, s)| {
                    let pts = whole_window_pts(s);
                    let val = if pts.is_empty() {
                        0.0
                    } else {
                        pts.iter().sum::<f64>() / pts.len() as f64
                    };
                    (*le, val)
                })
                .collect();
            if bucket_vals.iter().all(|(_, v)| *v == 0.0) {
                return f64::NAN;
            }
            compute_percentile(&bucket_vals, *p).unwrap_or(f64::NAN)
        }
        _ => {
            let all_pts: Vec<f64> = group_series
                .iter()
                .flat_map(|s| whole_window_pts(s))
                .collect();
            if all_pts.is_empty() {
                return f64::NAN;
            }
            match spec {
                BucketSpec::Count => all_pts.len() as f64,
                BucketSpec::Avg => all_pts.iter().sum::<f64>() / all_pts.len() as f64,
                BucketSpec::Sum => all_pts.iter().sum(),
                BucketSpec::Min => all_pts.iter().copied().fold(f64::INFINITY, f64::min),
                BucketSpec::Max => all_pts.iter().copied().fold(f64::NEG_INFINITY, f64::max),
                BucketSpec::Percentile(_) => unreachable!(),
            }
        }
    }
}

fn spec_name(spec: &BucketSpec) -> String {
    match spec {
        BucketSpec::Percentile(p) => format!("p{}", p * 100.0),
        BucketSpec::Count => "Count".into(),
        BucketSpec::Avg => "Avg".into(),
        BucketSpec::Sum => "Sum".into(),
        BucketSpec::Min => "Min".into(),
        BucketSpec::Max => "Max".into(),
    }
}

fn time_to_seconds(rt: &RelativeTime) -> Result<f64> {
    let v = rt.value as f64;
    match rt.unit {
        TimeUnit::Millisecond => Ok(v / 1000.0),
        TimeUnit::Second => Ok(v),
        TimeUnit::Minute => Ok(v * 60.0),
        TimeUnit::Hour => Ok(v * 3600.0),
        TimeUnit::Day => Ok(v * 86400.0),
        TimeUnit::Week => Ok(v * 604_800.0),
        TimeUnit::Month => bail!("Month time unit is not supported"),
        TimeUnit::Year => bail!("Year time unit is not supported"),
    }
}

fn apply_bucket(series: &[Series], bucket: &BucketBy) -> Result<Vec<Series>> {
    if series.is_empty() {
        bail!("Cannot bucket empty series");
    }
    let group_tags = &bucket.tags;

    let mut groups: HashMap<String, Vec<&Series>> = HashMap::new();
    for s in series {
        let key = group_tags
            .iter()
            .map(|t| require_tag(&s.tags, t))
            .collect::<Result<Vec<_>, _>>()?
            .join("|");
        groups.entry(key).or_default().push(s);
    }

    let mut result = Vec::new();
    let window_sec = if let Some(time) = bucket.time.as_ref() {
        let window_sec = time_to_seconds(get_param(time)?)?;
        ensure!(
            window_sec > 0.0,
            "Bucket duration must be greater than zero"
        );
        Some(window_sec)
    } else {
        None
    };

    for group_series in groups.values() {
        let mut by_le: Vec<(f64, &Series)> = Vec::new();
        for s in group_series {
            if let Some(le_str) = s.tags.get("le") {
                let le: f64 = le_str
                    .parse()
                    .map_err(|_| eyre!("Invalid 'le' tag value: {le_str}"))?;
                by_le.push((le, s));
            }
        }
        by_le.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));

        if group_series[0].timestamps.is_empty() {
            bail!("Cannot bucket series with no timestamps");
        }
        let end = if window_sec.is_some() {
            *group_series[0]
                .timestamps
                .last()
                .expect("checked non-empty above")
        } else {
            // use one shared timestamp for the whole step so the chart
            // renders a single aligned column
            last_timestamp(series)?
        };
        let new_ts = if let Some(window_sec) = window_sec {
            let start = group_series[0].timestamps[0];
            let mut new_ts = Vec::new();
            let mut t = start;
            while t <= end {
                new_ts.push(t);
                t += window_sec;
            }
            new_ts
        } else {
            vec![end]
        };

        let mut group_tag_values = HashMap::new();
        for tag in group_tags {
            group_tag_values.insert(tag.clone(), require_tag(&group_series[0].tags, tag)?);
        }

        for spec in &bucket.spec {
            let values: Vec<f64> = if let Some(window_sec) = window_sec {
                new_ts
                    .iter()
                    .map(|&t| compute_bucket_spec(spec, group_series, &by_le, t, window_sec))
                    .collect()
            } else {
                vec![compute_bucket_spec_whole(spec, group_series, &by_le)]
            };

            let sn = spec_name(spec);
            let mut tags = group_tag_values.clone();
            tags.insert("spec".into(), sn.clone());

            result.push(Series {
                name: format!("{}, {sn}", series_name(&group_tag_values)),
                tags,
                timestamps: new_ts.clone(),
                values,
            });
        }
    }

    if result.is_empty() {
        bail!("Bucket produced no output series");
    }
    Ok(result)
}

fn apply_as(series: &[Series], as_: &As) -> Result<Vec<Series>> {
    let name = as_.name.to_string();
    Ok(series
        .iter()
        .map(|s| Series {
            name: name.clone(),
            tags: s.tags.clone(),
            timestamps: s.timestamps.clone(),
            values: s.values.clone(),
        })
        .collect())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
