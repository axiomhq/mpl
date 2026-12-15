use std::fmt::Display;

use crate::{
    Query,
    linker::MapFunction,
    query::{
        Aggregate, Align, As, BucketBy, Cmp, Expr, Filter, GroupBy, Mapping, MetricId,
        RelativeTime, Source, StringFragment, TagExtend, Time, TimeRange, TimeUnit,
    },
    tags::TagValue,
    types::{BucketType, MapType, Parameterized},
};

fn escape_ident(f: &mut std::fmt::Formatter<'_>, ident: &str) -> std::fmt::Result {
    let mut chars = ident.chars();

    if let Some(c) = chars.next()
        && (c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        write!(f, "{ident}")
    } else {
        write!(f, "`{}`", ident.replace('\\', "\\\\").replace('`', "\\`"))
    }
}

/// Prints a query, or part of one, with its string literals as written.
///
/// `Display` on query types prints a hash in place of each string literal,
/// because literals can hold PII and query text ends up in logs and telemetry.
/// It does not hash regex bodies or the text around `${ … }` in interpolated
/// strings. Use this only for text shown back to the user who wrote the query.
pub struct Verbatim<'a, T>(pub &'a T);

/// A query node with the choice of how to print its string literals.
struct Spelled<'a, T> {
    node: &'a T,
    verbatim: bool,
}

impl<T> Spelled<'_, T> {
    fn child<'b, U>(&self, node: &'b U) -> Spelled<'b, U> {
        Spelled {
            node,
            verbatim: self.verbatim,
        }
    }
}

macro_rules! display_hashed_and_verbatim {
    ($($t:ty),*) => {$(
        impl Display for $t {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                Spelled { node: self, verbatim: false }.fmt(f)
            }
        }
        impl Display for Verbatim<'_, $t> {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                Spelled { node: self.0, verbatim: true }.fmt(f)
            }
        }
    )*};
}

display_hashed_and_verbatim!(Query, Filter, Cmp, Expr, TagExtend);

impl Display for Spelled<'_, Query> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for param in self.node.params() {
            writeln!(f, "param ${}: {};", param.name, param.typ)?;
        }

        match self.node {
            Query::Simple {
                sample,
                source,
                filters,
                aggregates,
                extends,
                directives: _,
                params: _,
            } => {
                writeln!(f, "{source}")?;
                if let Some(sample) = sample {
                    writeln!(f, "| sample {sample}")?;
                }
                for filter in filters {
                    match filter {
                        crate::query::FilterOrIfDef::Filter(filter) => {
                            writeln!(f, "| where {}", self.child(filter))?;
                        }
                        crate::query::FilterOrIfDef::Ifdef {
                            param,
                            filter,
                            else_filter: None,
                        } => {
                            writeln!(
                                f,
                                "| ifdef(${}) {{ where {} }}",
                                param.name,
                                self.child(filter)
                            )?;
                        }
                        crate::query::FilterOrIfDef::Ifdef {
                            param,
                            filter,
                            else_filter: Some(else_filter),
                        } => {
                            writeln!(
                                f,
                                "| ifdef(${}) {{ where {} }} else {{ where {} }}",
                                param.name,
                                self.child(filter),
                                self.child(else_filter)
                            )?;
                        }
                    }
                }
                for aggregate in aggregates {
                    writeln!(f, " {aggregate}")?;
                }
                if let Some((first, rest)) = extends.split_first() {
                    writeln!(f, "| extend {}", self.child(first))?;
                    for extend in rest {
                        writeln!(f, ", {}", self.child(extend))?;
                    }
                }
            }
            Query::Compute {
                left,
                right,
                name,
                op,
                aggregates,
                extends,
                directives: _,
                params: _,
            } => {
                writeln!(
                    f,
                    "( {}, {} )",
                    self.child(left.as_ref()),
                    self.child(right.as_ref())
                )?;
                writeln!(f, "| compute {name} using {op}")?;
                for aggregate in aggregates {
                    writeln!(f, " {aggregate}")?;
                }
                if let Some((first, rest)) = extends.split_first() {
                    writeln!(f, "| extend {}", self.child(first))?;
                    for extend in rest {
                        writeln!(f, ", {}", self.child(extend))?;
                    }
                }
            }
        }

        Ok(())
    }
}
impl Display for Spelled<'_, TagExtend> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let TagExtend { tag, value } = self.node;
        write!(f, "{tag} = {}", self.child(value))
    }
}
fn write_string(f: &mut std::fmt::Formatter<'_>, text: &str) -> std::fmt::Result {
    for c in text.chars() {
        match c {
            '\r' => write!(f, "\\r")?,
            '\n' => write!(f, "\\n")?,
            '\t' => write!(f, "\\t")?,
            '\x08' => write!(f, "\\b")?,
            '\x0C' => write!(f, "\\f")?,
            '\\' => write!(f, "\\\\")?,
            '$' => write!(f, "\\$")?,
            '"' => write!(f, "\\\"")?,
            _ => write!(f, "{c}")?,
        }
    }
    Ok(())
}
/// Writes a regex literal, escaping any `/` that would end it early.
fn write_regex(f: &mut std::fmt::Formatter<'_>, regex: &str) -> std::fmt::Result {
    write!(f, "#/")?;
    let mut chars = regex.chars();
    while let Some(c) = chars.next() {
        match c {
            // An escape pair is already part of the literal, `\/` included.
            '\\' => {
                write!(f, "\\")?;
                if let Some(escaped) = chars.next() {
                    write!(f, "{escaped}")?;
                }
            }
            '/' => write!(f, "\\/")?,
            _ => write!(f, "{c}")?,
        }
    }
    write!(f, "/")
}
impl Display for Spelled<'_, TagValue> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.node {
            TagValue::String(s) if self.verbatim => {
                write!(f, "\"")?;
                write_string(f, s)?;
                write!(f, "\"")
            }
            TagValue::Array(items) if self.verbatim => {
                write!(f, "[")?;
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{}", self.child(item))?;
                }
                write!(f, "]")
            }
            // `TagValue`'s own `Display` hashes strings.
            value => write!(f, "{value}"),
        }
    }
}
impl Display for Spelled<'_, Expr> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.node {
            Expr::Const(c) => write!(f, "{}", self.child(c)),
            Expr::Tag(tag) => escape_ident(f, tag),
            Expr::Param { span: _, param } => {
                write!(f, "$")?;
                escape_ident(f, param.name.as_str())
            }
            Expr::String(string_fragments) => {
                write!(f, "\"")?;
                for fragment in string_fragments {
                    match fragment {
                        StringFragment::Text(text) => write_string(f, text)?,
                        StringFragment::Expr(expr) => write!(f, "${{ {} }}", self.child(expr))?,
                    }
                }
                write!(f, "\"")
            }
            Expr::Array(parts) => {
                let Some((first, rest)) = parts.split_first() else {
                    return write!(f, "[]");
                };
                write!(f, "[{}", self.child(first))?;

                for e in rest {
                    write!(f, ", {}", self.child(e))?;
                }
                write!(f, "]")
            }
        }
    }
}
impl Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Source {
            metric_id: MetricId { dataset, metric },
            time,
            offset,
        } = self;
        match dataset {
            Parameterized::Concrete(dataset) => escape_ident(f, dataset)?,
            Parameterized::Param { span: _, param } => {
                write!(f, "$")?;
                escape_ident(f, param.name.as_str())?;
            }
        }
        write!(f, ":")?;
        escape_ident(f, metric)?;
        if let Some(time) = time {
            write!(f, "{time}")?;
        }
        if let Some(offset) = offset {
            write!(f, " | offset {offset}")?;
        }
        Ok(())
    }
}

impl Display for TimeRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}..", self.start)?;
        if let Some(end) = &self.end {
            write!(f, "{end}]")?;
        } else {
            write!(f, "]")?;
        }
        Ok(())
    }
}

impl Display for Time {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Time::Relative(relative_time) => write!(f, "{relative_time}"),
            Time::Timestamp(t) => write!(f, "{t}"),
            Time::RFC3339(date_time) => write!(f, "{date_time}"),
            Time::Modifier(m) => write!(f, "{m}"),
        }
    }
}

impl Display for RelativeTime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}{}", self.value, self.unit)
    }
}

impl Display for TimeUnit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TimeUnit::Millisecond => write!(f, "ms"),
            TimeUnit::Second => write!(f, "s"),
            TimeUnit::Minute => write!(f, "m"),
            TimeUnit::Hour => write!(f, "h"),
            TimeUnit::Day => write!(f, "d"),
            TimeUnit::Week => write!(f, "w"),
            TimeUnit::Month => write!(f, "M"),
            TimeUnit::Year => write!(f, "y"),
        }
    }
}

impl Display for As {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let As { name } = self;
        write!(f, "as {name}")
    }
}

impl Display for Spelled<'_, Filter> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.node {
            Filter::And(filters) => {
                if let Some((first, rest)) = filters.split_first() {
                    write!(f, "({}", self.child(first))?;
                    for filter in rest {
                        write!(f, " and {}", self.child(filter))?;
                    }
                    write!(f, ")")?;
                }
                Ok(())
            }
            Filter::Or(filters) => {
                if let Some((first, rest)) = filters.split_first() {
                    write!(f, "({}", self.child(first))?;
                    for filter in rest {
                        write!(f, " or {}", self.child(filter))?;
                    }
                    write!(f, ")")?;
                }
                Ok(())
            }
            Filter::Not(filter) => {
                write!(f, "not {}", self.child(filter.as_ref()))
            }
            Filter::Cmp { field, rhs } => {
                escape_ident(f, field)?;
                write!(f, " {}", self.child(rhs))
            }
        }
    }
}

impl Display for Spelled<'_, Cmp> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.node {
            Cmp::Eq(v) => write!(f, "== {}", self.child(v)),
            Cmp::Ne(v) => write!(f, "!= {}", self.child(v)),
            Cmp::Gt(v) => write!(f, "> {}", self.child(v)),
            Cmp::Ge(v) => write!(f, ">= {}", self.child(v)),
            Cmp::Lt(v) => write!(f, "< {}", self.child(v)),
            Cmp::Le(v) => write!(f, "<= {}", self.child(v)),
            Cmp::Is(v) => write!(f, "is {v}"),
            Cmp::In(v) => write!(f, "in {}", self.child(v)),
            Cmp::Contains(v) => write!(f, "contains {}", self.child(v)),
            Cmp::RegEx(r) => match r {
                Parameterized::Concrete(r) => {
                    write!(f, "== ")?;
                    write_regex(f, r.as_ref().as_str())
                }
                Parameterized::Param { span: _, param } => write!(f, "== ${}", param.name),
            },
            Cmp::RegExNot(r) => match r {
                Parameterized::Concrete(r) => {
                    write!(f, "!= ")?;
                    write_regex(f, r.as_ref().as_str())
                }
                Parameterized::Param { span: _, param } => write!(f, "!= ${}", param.name),
            },
        }
    }
}

impl Display for Aggregate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "| ")?;
        match self {
            Aggregate::As(As { name }) => write!(f, "as {name}"),
            Aggregate::Map(Mapping {
                function: MapFunction::Builtin(MapType::Rate),
                arg: None,
            }) => write!(f, "map rate"),
            Aggregate::Map(map) => write!(f, "map {map}"),
            Aggregate::Align(Align { function, time }) => {
                if let Some(time) = time {
                    write!(f, "align to {time} using {function}")
                } else {
                    write!(f, "align using {function}")
                }
            }
            Aggregate::GroupBy(GroupBy {
                span: _,
                function,
                tags: fields,
            }) => {
                if let Some((field, rest)) = fields.split_first() {
                    write!(f, "group by ")?;
                    escape_ident(f, field)?;
                    for field in rest {
                        write!(f, ", ")?;
                        escape_ident(f, field)?;
                    }
                } else {
                    write!(f, "group ")?;
                }
                write!(f, " using {function}")
            }
            Aggregate::Bucket(BucketBy {
                span: _,
                function,
                time,
                tags: fields,
                spec,
            }) => {
                if let Some((field, rest)) = fields.split_first() {
                    write!(f, "bucket by ")?;
                    escape_ident(f, field)?;
                    for field in rest {
                        write!(f, ", ")?;
                        escape_ident(f, field)?;
                    }
                } else {
                    write!(f, "bucket ")?;
                }
                if let Some(time) = time {
                    write!(f, " to {time} using {function}")?;
                } else {
                    write!(f, " using {function}")?;
                }
                // For cumulative histogram, include the mode before bucket specs
                let mode_prefix = if let BucketType::InterpolateCumulativeHistogram(mode) = function
                {
                    Some(mode)
                } else {
                    None
                };
                if let Some((first, rest)) = spec.split_first() {
                    write!(f, "(")?;
                    if let Some(mode) = mode_prefix {
                        write!(f, "{mode}, ")?;
                    }
                    write!(f, "{first}")?;
                    for s in rest {
                        write!(f, ", {s}")?;
                    }
                    write!(f, ")")?;
                }
                Ok(())
            }
        }
    }
}
impl Display for Mapping {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Mapping {
                function:
                    MapFunction::Builtin(
                        MapType::Mul
                        | MapType::Div
                        | MapType::Add
                        | MapType::Sub
                        | MapType::InterpolateLinear,
                    ),
                arg,
            } => {
                write!(f, " {}", self.function)?;
                if let Some(arg) = arg {
                    write!(f, " {arg}")?;
                }
            }
            Mapping {
                function:
                    MapFunction::Builtin(
                        MapType::Abs
                        | MapType::Max
                        | MapType::Min
                        | MapType::Rate
                        | MapType::FillConst
                        | MapType::FillPrev
                        | MapType::Increase
                        | MapType::FilterLt
                        | MapType::FilterGt
                        | MapType::FilterEq
                        | MapType::FilterNe
                        | MapType::FilterGe
                        | MapType::FilterLe
                        | MapType::IsLt
                        | MapType::IsGt
                        | MapType::IsEq
                        | MapType::IsNe
                        | MapType::IsGe
                        | MapType::IsLe
                        | MapType::Timestamp
                        | MapType::Diff,
                    ),
                arg,
            } => {
                write!(f, "{}", self.function)?;
                if let Some(arg) = arg {
                    write!(f, "({arg})")?;
                }
            }
            Mapping {
                function: MapFunction::UserDefined(func),
                arg,
            } => {
                write!(f, " {func}")?;
                if let Some(arg) = arg {
                    write!(f, " {arg}")?;
                }
            }
        }

        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::{compile, enc_regex::EncodableRegex, query::FilterOrIfDef};

    fn query(src: &str) -> Query {
        compile(src, HashMap::new()).expect("query compiles").0
    }

    fn filters(src: &str) -> Vec<FilterOrIfDef> {
        let Query::Simple { filters, .. } = query(src) else {
            panic!("expected a simple query: {src}");
        };
        filters
    }

    #[test]
    fn regex_filters_print_as_regex_literals() {
        for (src, expected) in [
            ("ds:m | where code == #/2../", "| where code == #/2../"),
            ("ds:m | where code != #/2../", "| where code != #/2../"),
            (r"ds:m | where path != #/a\/b/", r"| where path != #/a\/b/"),
        ] {
            let printed = query(src).to_string();
            assert!(printed.contains(expected), "{printed}");
            assert_eq!(filters(&printed), filters(src));
        }

        // A regex built outside the parser can hold a bare `/`.
        let regex = EncodableRegex::from(regex::Regex::new("a/b").expect("valid regex"));
        let cmp = Cmp::RegExNot(Parameterized::Concrete(regex));
        assert_eq!(cmp.to_string(), r"!= #/a\/b/");
    }

    #[test]
    fn string_literals_print_hashed_unless_verbatim() {
        let src = r#"ds:m
| where host != "c" and path == "say \"hi\" \\ \$x\n" and code in ["leak_code", "4\"4"]
| extend env = "prod""#;
        let query = query(src);

        let hashed = query.to_string();
        for literal in [r#""c""#, "say", "leak_code", "prod"] {
            assert!(!hashed.contains(literal), "{literal} leaked: {hashed}");
        }
        assert!(hashed.contains("<PII Safe String: "), "{hashed}");

        let verbatim = Verbatim(&query).to_string();
        assert_eq!(
            verbatim,
            r#"ds:m
| where (host != "c" and path == "say \"hi\" \\ \$x\n" and code in ["leak_code", "4\"4"])
| extend env = "prod"
"#
        );
        assert_eq!(filters(&verbatim), filters(src));

        // Literals nested inside other nodes stay hashed too.
        for (src, markers) in [
            (
                r#"ds:m | where a == "x${ "leak_interp" }y""#,
                &["leak_interp"][..],
            ),
            (
                "param $p: Option<string>;\nds:m | ifdef($p) { where b == $p and c == \"leak_if\" }",
                &["leak_if"],
            ),
            (
                "param $p: Option<string>;\nds:m | ifdef($p) { where b == $p and c == \"leak_then\" } else { where b == \"leak_else\" }",
                &["leak_then", "leak_else"],
            ),
            (
                r#"( ds:m | where c == "leak_left", ds:n | where c == "leak_right" ) | compute z using + | extend e = "leak_ext1", g = "leak_ext2""#,
                &["leak_left", "leak_right", "leak_ext1", "leak_ext2"],
            ),
            (
                r#"ds:m | where (a == "leak_or1" or a == "leak_or2") and not b contains "leak_not" and c in ["x", "leak_arr2"] and d > "leak_gt" and d >= "leak_ge" and d < "leak_lt" and d <= "leak_le" | extend e = "x", g = "leak_ext3""#,
                &[
                    "leak_or1",
                    "leak_or2",
                    "leak_not",
                    "leak_arr2",
                    "leak_gt",
                    "leak_ge",
                    "leak_lt",
                    "leak_le",
                    "leak_ext3",
                ],
            ),
        ] {
            let nested = compile(src, HashMap::new()).expect("query compiles").0;
            let hashed = nested.to_string();
            let verbatim = Verbatim(&nested).to_string();
            for marker in markers {
                assert!(!hashed.contains(marker), "{marker} leaked: {hashed}");
                assert!(verbatim.contains(marker), "{marker} missing: {verbatim}");
            }
        }

        // Array params inline as one constant array.
        let array = Expr::Const(TagValue::Array(vec![
            TagValue::try_from("leak_param").expect("short string"),
        ]));
        assert!(!array.to_string().contains("leak_param"), "{array}");
        assert_eq!(Verbatim(&array).to_string(), r#"["leak_param"]"#);
    }

    #[test]
    fn test_ident_escaping() {
        assert_eq!("a", format!("{}", Expr::Tag("a".into())));
        assert_eq!("a1_2", format!("{}", Expr::Tag("a1_2".into())));
        assert_eq!("`a1.2`", format!("{}", Expr::Tag("a1.2".into())));
        assert_eq!("`1`", format!("{}", Expr::Tag("1".into())));
        assert_eq!("`1abc`", format!("{}", Expr::Tag("1abc".into())));
    }
}
