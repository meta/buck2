/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use buck2_node::nodes::unconfigured::TargetNode;
use buck2_node::nodes::unconfigured::TargetNodeRef;
use buck2_query::query::environment::QueryTarget;
use buck2_query::query::syntax::simple::eval::set::KindMatcher;
use buck2_query::query::syntax::simple::eval::set::kind_matcher;
use buck2_query_parser::Expr;
use buck2_query_parser::SpannedExpr;
use buck2_query_parser::parse_expr;

#[derive(Debug, buck2_error::Error)]
#[buck2(input)]
enum NodeFilterError {
    #[error("Expected a string argument in target filter, got `{0}`")]
    ExpectedString(String),
    #[error(
        "Unsupported target filter expression `{0}`; use nested kind(), attrfilter(), or nattrfilter() ending in target()"
    )]
    UnsupportedExpression(String),
}

enum Predicate {
    Kind(KindMatcher),
    Attribute {
        name: String,
        value: String,
        negate: bool,
    },
}

pub(super) struct NodeFilter(Vec<Predicate>);

impl NodeFilter {
    pub(super) fn parse(filter: &str) -> buck2_error::Result<Self> {
        let parsed = parse_expr(filter)?;
        let mut expr = &parsed;
        let mut predicates = Vec::new();
        loop {
            let Expr::Function {
                function_name,
                args,
            } = &expr.value
            else {
                return Err(NodeFilterError::UnsupportedExpression(expr.to_string()).into());
            };
            match (function_name.fragment(), args.as_slice()) {
                ("target", []) => break,
                ("kind", [regex, input]) => {
                    predicates.push(Predicate::Kind(kind_matcher(string_arg(regex)?)?));
                    expr = input;
                }
                (name @ ("attrfilter" | "nattrfilter"), [attr, value, input]) => {
                    predicates.push(Predicate::Attribute {
                        name: string_arg(attr)?.to_owned(),
                        value: string_arg(value)?.to_owned(),
                        negate: name == "nattrfilter",
                    });
                    expr = input;
                }
                _ => {
                    return Err(NodeFilterError::UnsupportedExpression(expr.to_string()).into());
                }
            }
        }
        predicates.reverse();
        Ok(Self(predicates))
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[inline]
    pub(super) fn matches(&self, node: TargetNodeRef<'_>) -> buck2_error::Result<bool> {
        if let [Predicate::Kind(kind)] = self.0.as_slice() {
            return kind.matches(node.rule_type().name());
        }
        for predicate in &self.0 {
            let keep = match predicate {
                Predicate::Kind(kind) => kind.matches(node.rule_type().name())?,
                Predicate::Attribute {
                    name,
                    value,
                    negate,
                } => match node.query_attr(name) {
                    None => false,
                    Some(attr) => {
                        TargetNode::attr_any_matches(&attr, &|candidate| {
                            Ok(candidate == value.as_str())
                        })? != *negate
                    }
                },
            };
            if !keep {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

fn string_arg<'a>(expr: &SpannedExpr<'a>) -> buck2_error::Result<&'a str> {
    match &expr.value {
        Expr::String(value) => Ok(*value),
        _ => Err(NodeFilterError::ExpectedString(expr.to_string()).into()),
    }
}
