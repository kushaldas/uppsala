//! XPath 2.0 evaluation for the subset accepted by compile_xsd_test.
//! Reuse XPath navigation and its visit budget, including in predicates.
//! Only operations requiring atomic values ask for the assessed keys.
use super::numeric::{Number, Op};
use super::{
    xpath_atomic_compare, Assessment, Atom, Document, NodeId, Operand, XmlError, XmlResult,
};
use crate::xpath::{
    evaluate_expr, string_value_of_node, Comparison, EvalContext, Expr, XPathValue,
};
use crate::xsd::builtins::parse_double;

enum Value {
    Nodes(Vec<NodeId>),
    Boolean(bool),
    Text(String),
    Numeric(Number),
    Empty,
}

impl Value {
    fn boolean(&self) -> bool {
        match self {
            Self::Nodes(nodes) => !nodes.is_empty(),
            Self::Boolean(b) => *b,
            Self::Text(s) => !s.is_empty(),
            Self::Numeric(n) => n.boolean(),
            Self::Empty => false,
        }
    }

    fn operands<'a>(
        &'a self,
        assessment: &'a Assessment,
        doc: &'a Document,
    ) -> impl Iterator<Item = XmlResult<Operand<'a>>> + 'a {
        let (nodes, scalar): (&[NodeId], _) = match self {
            Self::Nodes(ids) => (ids, None),
            Self::Boolean(b) => (&[], Some(Atom::Boolean(*b))),
            Self::Text(s) => (&[], Some(Atom::Text(s))),
            Self::Numeric(n) => (&[], Some(n.atom())),
            Self::Empty => (&[], None),
        };
        nodes
            .iter()
            .map(|&id| assessment.operand(doc, id))
            .chain(scalar.map(|a| Ok(Operand::Scalar(a))))
    }

    /// Function conversion and arithmetic require zero or one atom,
    /// even if a single selected node supplies multiple list items.
    fn optional<T>(
        &self,
        assessment: &Assessment,
        ctx: &EvalContext,
        convert: impl Fn(Atom<'_>) -> XmlResult<T>,
    ) -> XmlResult<Option<T>> {
        let mut result = None;
        for operand in self.operands(assessment, ctx.doc) {
            for atom in operand?.items() {
                if result.is_some() {
                    return Err(XmlError::xpath(
                        "XPTY0004: expected at most one atomic value",
                    ));
                }
                result = Some(convert(atom)?);
            }
        }
        Ok(result)
    }

    fn number(&self, assessment: &Assessment, ctx: &EvalContext) -> XmlResult<Option<Number>> {
        self.optional(assessment, ctx, Number::from_atom)
    }

    fn string(&self, doc: &Document) -> XmlResult<String> {
        Ok(match self {
            Self::Nodes(nodes) => match nodes.as_slice() {
                [] => String::new(),
                [id] => string_value_of_node(doc, *id),
                _ => return Err(XmlError::xpath("XPTY0004: expected at most one node")),
            },
            Self::Numeric(n) => n.string(),
            Self::Text(s) => s.clone(),
            Self::Boolean(b) => b.to_string(),
            Self::Empty => String::new(),
        })
    }

    fn text_arg(&self, assessment: &Assessment, ctx: &EvalContext) -> XmlResult<String> {
        Ok(self
            .optional(assessment, ctx, |a| match a {
                Atom::Text(s) | Atom::Untyped(s) => Ok(s.to_owned()),
                _ => Err(XmlError::xpath("XPTY0004: expected a string")),
            })?
            .unwrap_or_default())
    }
}

impl crate::xpath::TestEvaluator for Assessment {
    fn test(&self, expr: &Expr, ctx: &EvalContext, predicate: bool) -> XmlResult<bool> {
        let value = self.eval(expr, ctx)?;
        if let Value::Numeric(n) = &value {
            if predicate {
                return xpath_atomic_compare(
                    n.atom(),
                    Atom::Decimal(&ctx.position.to_string()),
                    Comparison::Eq,
                );
            }
        }
        Ok(value.boolean())
    }
}

impl Assessment {
    fn compare(
        &self,
        left: &Value,
        right: &Value,
        op: Comparison,
        ctx: &EvalContext,
    ) -> XmlResult<bool> {
        // General comparisons are existential. Charge a visit even for a
        // nilled pair, and charge each further pair of list items lazily.
        for l in left.operands(self, ctx.doc) {
            let l = l?;
            for r in right.operands(self, ctx.doc) {
                ctx.budget.charge(1)?;
                let r = r?;
                if matches!(r, Operand::Assessed([])) || matches!(l, Operand::Assessed([])) {
                    continue;
                }
                let mut first = true;
                for a in l.items() {
                    for b in r.items() {
                        if !first {
                            ctx.budget.charge(1)?;
                        }
                        first = false;
                        if xpath_atomic_compare(a, b, op)? {
                            return Ok(true);
                        }
                    }
                }
            }
        }
        Ok(false)
    }

    fn eval(&self, expression: &Expr, ctx: &EvalContext) -> XmlResult<Value> {
        use Value::*;
        let eval = |e: &Expr| self.eval(e, ctx);
        Ok(match expression {
            Expr::Path(_) | Expr::Union(..) => {
                let XPathValue::NodeSet(nodes) = evaluate_expr(expression, ctx)? else {
                    unreachable!()
                };
                Nodes(nodes)
            }
            Expr::StringLiteral(s) => Text(s.clone()),
            Expr::DecimalLiteral(s) => Numeric(Number::Decimal(s.clone())),
            Expr::And(a, b) => Boolean(eval(a)?.boolean() && eval(b)?.boolean()),
            Expr::Or(a, b) => Boolean(eval(a)?.boolean() || eval(b)?.boolean()),
            Expr::Compare(op, a, b) => Boolean(self.compare(&eval(a)?, &eval(b)?, *op, ctx)?),
            Expr::Add(a, b) | Expr::Sub(a, b) | Expr::Mul(a, b) => {
                let op = match expression {
                    Expr::Add(..) => Op::Add,
                    Expr::Sub(..) => Op::Sub,
                    _ => Op::Mul,
                };
                match (eval(a)?.number(self, ctx)?, eval(b)?.number(self, ctx)?) {
                    (Some(a), Some(b)) => Numeric(a.binary(op, b, ctx.budget)?),
                    _ => Empty,
                }
            }
            Expr::Negate(a) => eval(a)?
                .number(self, ctx)?
                .map_or(Empty, |n| Numeric(n.negate())),
            Expr::FunctionCall(name, args) => return self.function(name, args, ctx),
            _ => unreachable!("excluded by compile_xsd_test"),
        })
    }

    fn function(&self, name: &str, args: &[Expr], ctx: &EvalContext) -> XmlResult<Value> {
        use Value::*;
        let integer = |n: usize| Numeric(Number::Decimal(n.to_string()));
        let arg = || match args.first() {
            Some(e) => self.eval(e, ctx),
            None => Ok(Nodes(vec![ctx.node])),
        };
        Ok(match name {
            "true" | "false" => Boolean(name == "true"),
            "position" => integer(ctx.position),
            "last" => integer(ctx.size),
            "boolean" | "not" => Boolean(arg()?.boolean() == (name == "boolean")),
            "count" => {
                let Nodes(ids) = arg()? else { unreachable!() };
                integer(ids.len())
            }
            "name" | "local-name" | "namespace-uri" => {
                let Nodes(ids) = arg()? else { unreachable!() };
                let id = match ids.as_slice() {
                    [] => return Ok(Text(String::new())),
                    [id] => *id,
                    _ => return Err(XmlError::xpath("XPTY0004: expected at most one node")),
                };
                Text(crate::xpath::node_name(ctx.doc, id, name))
            }
            "string" => Text(arg()?.string(ctx.doc)?),
            "normalize-space" | "string-length" => {
                let text = if args.is_empty() {
                    string_value_of_node(ctx.doc, ctx.node)
                } else {
                    arg()?.text_arg(self, ctx)?
                };
                if name == "string-length" {
                    integer(text.chars().count())
                } else {
                    Text(
                        crate::parser::xml_tokens(&text)
                            .collect::<Vec<_>>()
                            .join(" "),
                    )
                }
            }
            "contains" | "starts-with" => {
                let text = arg()?.text_arg(self, ctx)?;
                let part = self.eval(&args[1], ctx)?.text_arg(self, ctx)?;
                Boolean(if name == "contains" {
                    text.contains(&part)
                } else {
                    text.starts_with(&part)
                })
            }
            "floor" | "ceiling" | "round" => arg()?
                .number(self, ctx)?
                .map_or(Empty, |n| Numeric(n.round(name))),
            "number" => {
                let n = arg()?.optional(self, ctx, |a| {
                    Ok(match a {
                        Atom::Boolean(b) => f64::from(b),
                        Atom::Text(s) | Atom::Untyped(s) => {
                            parse_double(s.trim_matches(crate::parser::is_xml_whitespace))
                                .unwrap_or(f64::NAN)
                        }
                        Atom::Other(_) => f64::NAN,
                        _ => Number::from_atom(a)?.double(),
                    })
                })?;
                Numeric(Number::Double(n.unwrap_or(f64::NAN)))
            }
            "sum" => {
                let mut sum: Option<Number> = None;
                for operand in arg()?.operands(self, ctx.doc) {
                    for atom in operand?.items() {
                        ctx.budget.charge(1)?;
                        let n = Number::from_atom(atom)?;
                        sum = Some(match sum {
                            Some(total) => total.binary(Op::Add, n, ctx.budget)?,
                            None => n,
                        });
                    }
                }
                sum.map_or_else(|| integer(0), Numeric)
            }
            _ => unreachable!("excluded by compile_xsd_test"),
        })
    }
}
