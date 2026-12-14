/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use buck2_node::nodes::unconfigured::TargetNodeRef;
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
    #[error("Unsupported target filter expression `{0}`; use nested kind() ending in target()")]
    UnsupportedExpression(String),
}

pub(super) struct NodeFilter(Vec<KindMatcher>);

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
                    predicates.push(kind_matcher(string_arg(regex)?)?);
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
        for kind in &self.0 {
            if !kind.matches(node.rule_type().name())? {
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
