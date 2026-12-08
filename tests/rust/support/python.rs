use ruff_python_ast::comparable::ComparableExpr;
use ruff_python_ast::{Expr, Operator, Stmt, StmtClassDef};
use sqlc_gen_python::config::{Config, Override};
use sqlc_gen_python::engine::Engine;
use sqlc_gen_python::plugin;
pub(super) use sqlc_gen_python::python::{unparse, unparse_stmt};

/// The record `annotation` names and its fields, if it names one: a class of the query module, or `models.X`.
pub(super) fn record<'a>(
    annotation: &Expr,
    body: &'a [Stmt],
    models: &'a [Stmt],
) -> Option<(&'a StmtClassDef, Vec<(&'a str, &'a Expr)>)> {
    let (name, scope) = match annotation {
        Expr::Name(name) => (name.id.as_str(), body),
        Expr::Attribute(attribute) if is_name(&attribute.value, "models") => (attribute.attr.as_str(), models),
        _ => return None,
    };
    let class = (scope.iter().filter_map(Stmt::as_class_def_stmt))
        .find(|class| class.name.as_str() == name && is_record(class))?;
    Some((class, fields(class)))
}

pub(super) fn fields(class: &StmtClassDef) -> Vec<(&str, &Expr)> {
    (class.body.iter().filter_map(Stmt::as_ann_assign_stmt))
        .filter_map(|field| Some((field.target.as_name_expr()?.id.as_str(), &*field.annotation)))
        .collect()
}

/// A record, a dataclass or a pydantic model.
fn is_record(class: &StmtClassDef) -> bool {
    class.bases().iter().map(unparse).eq(["pydantic.BaseModel"])
        || (class.decorator_list.iter()).any(|decorator| {
            let callee = match &decorator.expression {
                Expr::Call(call) => &call.func,
                other => other,
            };
            callee.as_attribute_expr().map(|a| a.attr.as_str()) == Some("dataclass")
        })
}

pub(super) fn is_name(expr: &Expr, id: &str) -> bool {
    expr.as_name_expr().is_some_and(|name| name.id.as_str() == id)
}

/// The docstring `stmt` is, or empty when it is no string statement.
pub(super) fn docstring(stmt: Option<&Stmt>) -> String {
    (stmt.and_then(Stmt::as_expr_stmt))
        .and_then(|stmt| stmt.value.as_string_literal_expr())
        .map_or(String::new(), |string| string.value.to_str().into())
}

pub(super) fn words(text: &str) -> Vec<&str> {
    text.split_whitespace().collect()
}

/// `X` of `pydantic.SkipValidation[X]`, which is `X` to a type checker, or the annotation.
pub(super) fn unwrapped(annotation: &Expr) -> &Expr {
    match annotation {
        Expr::Subscript(subscript) if unparse(&subscript.value) == "pydantic.SkipValidation" => &subscript.slice,
        annotation => annotation,
    }
}

/// `X` of an annotation `X | None`, or the annotation.
pub(super) fn strip_optional(annotation: &Expr) -> &Expr {
    match annotation {
        Expr::BinOp(union) if union.right.is_none_literal_expr() => &union.left,
        annotation => annotation,
    }
}

/// An error a `:one` raises, which lives with the models, as the one module every query module reads.
pub(super) fn is_error(class: &StmtClassDef) -> bool {
    class.bases().iter().map(unparse).eq(["LookupError"])
}

pub(super) fn is_enum(class: &StmtClassDef) -> bool {
    class.bases().iter().map(unparse).eq(["enum.StrEnum"])
}

/// What a column's annotation says about NULL and arrays.
#[derive(Debug, Eq)]
pub(super) struct Shape {
    pub(super) optional: bool,
    pub(super) depth: usize,
    /// `Any` or `object` alone, which `unknown_type` writes for the whole column, as a driver may return an array of an
    /// unknown type as its text: any depth is its. JSON, the other `object`, is never an array.
    pub(super) unknown: bool,
    /// An override's type that admits `None` itself, as one of a JSON document may, which the user chose for a column
    /// of either nullability.
    pub(super) override_admits_none: bool,
}

impl PartialEq for Shape {
    fn eq(&self, other: &Self) -> bool {
        let nullable = self.override_admits_none || other.override_admits_none || self.optional == other.optional;
        nullable && (self.unknown || other.unknown || self.depth == other.depth)
    }
}

impl From<&plugin::Column> for Shape {
    fn from(column: &plugin::Column) -> Self {
        Self {
            optional: !column.not_null,
            depth: column.array_dims as usize,
            unknown: false,
            override_admits_none: false,
        }
    }
}

impl Shape {
    /// Reads `list[list[T]] | None` as optional, two deep. The type of one of the `overrides` that may name the column
    /// ([`overrides_of`]) is the user's, so we read nothing inside it.
    pub(super) fn of(annotation: &Expr, overrides: &[&Override]) -> Self {
        let is_override = |expr: &Expr| {
            (overrides.iter()).any(|rule| {
                (rule.python_type.as_ref())
                    .is_some_and(|ty| ComparableExpr::from(&ty.expr) == ComparableExpr::from(expr))
            })
        };
        fn union<'a>(expr: &'a Expr, is_leaf: &dyn Fn(&Expr) -> bool) -> Vec<&'a Expr> {
            match expr {
                Expr::BinOp(binary) if binary.op == Operator::BitOr && !is_leaf(expr) => {
                    [union(&binary.left, is_leaf), union(&binary.right, is_leaf)].concat()
                }
                other => vec![other],
            }
        }
        let members = union(unwrapped(annotation), &is_override);
        let (nones, others): (Vec<_>, Vec<_>) = members.into_iter().partition(|member| member.is_none_literal_expr());
        let mut depths = others.iter().map(|member| match member {
            Expr::Subscript(list) if is_name(&list.value, "list") && !is_override(member) => {
                1 + Self::of(&list.slice, overrides).depth
            }
            _ => 0,
        });
        let depth = depths.next().filter(|d| depths.all(|n| n == *d)).unwrap_or(0);
        let admits_none = |member: &Expr| union(member, &|_| false).iter().any(|expr| expr.is_none_literal_expr());
        Self {
            optional: !nones.is_empty(),
            depth,
            unknown: matches!(others[..], [Expr::Name(name)] if ["Any", "object"].contains(&name.id.as_str())),
            override_admits_none: others.iter().any(|member| is_override(member) && admits_none(member)),
        }
    }

    /// What sqlc says of a result `column`, and optional too where the first override that names it makes it
    /// `nullable`, as that is how a user corrects a column sqlc wrongly reports NOT NULL. A parameter is never widened,
    /// as one that may be None would compare with NULL and match nothing.
    pub(super) fn result((request, config): (&plugin::GenerateRequest, &Config), column: &plugin::Column) -> Self {
        let rule = (config.overrides.iter()).find(|rule| names_column(request, rule, column));
        let shape = Self::from(column);
        Self {
            optional: shape.optional || rule.is_some_and(|rule| rule.nullable),
            ..shape
        }
    }
}

/// The overrides that may name `column`: by its type, whichever alias sqlc reports it by (`bigserial` for `int8`), or
/// by the column itself ([`names_column`]). The generator decides which one does (`src/api/resolver.rs`); we only keep
/// an override's type from reading as the user's own on a column it cannot name, where `list[int]` is still an
/// `integer[]`.
pub(super) fn overrides_of<'a>(
    (request, config): (&plugin::GenerateRequest, &'a Config),
    column: &plugin::Column,
) -> Vec<&'a Override> {
    let engine = Engine::of(request).expect("an engine generate accepted");
    let kind = |name: &str| engine.type_name(&name.rsplit('.').next().unwrap_or_default().to_ascii_lowercase());
    (config.overrides.iter())
        .filter(|rule| match &rule.db_type {
            Some(ty) => column.r#type.as_ref().is_some_and(|own| kind(ty) == kind(&own.name)),
            None => names_column(request, rule, column),
        })
        .collect()
}

/// Whether `rule` names `column` as `schema.table.column`, or as a bare `table.column` of the default schema, so that
/// one of `legacy.invoices` leaves `public.invoices` alone.
fn names_column(request: &plugin::GenerateRequest, rule: &Override, column: &plugin::Column) -> bool {
    let (Some(named), Some(table), Some(catalog)) = (&rule.column, &column.table, &request.catalog) else {
        return false;
    };
    let name = match column.original_name.as_str() {
        "" => column.name.as_str(),
        original => original,
    };
    let schema = match table.schema.as_str() {
        "" => catalog.default_schema.as_str(),
        schema => schema,
    };
    *named == format!("{schema}.{}.{name}", table.name)
        || (schema == catalog.default_schema && *named == format!("{}.{name}", table.name))
}
