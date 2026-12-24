use std::cell::RefCell;
use std::collections::BTreeSet;
use std::sync::LazyLock;

use anyhow::{Result, bail};
use heck::ToUpperCamelCase;

use super::Problems;
use super::inflection::singular;
use super::models::{Field, FieldType};
use super::names::{Binding, Repeats, names};
use crate::config::{Config, Override, UnknownType};
use crate::engine::Engine;
use crate::plugin;
use crate::problem::Problem;
use crate::python::{Composite, Type};
use crate::sqlc_typing;

#[cfg(test)]
#[path = "resolver_spec.rs"]
mod spec;

/// Reads the Python type of each column of one catalog, by its engine's type map and the user's overrides, and the
/// Python spelling of each SQL name, by the user's renames.
pub struct Resolver<'a> {
    pub engine: Engine,
    pub catalog: &'a plugin::Catalog,
    pub config: &'a Config,
    /// The rename keys and overrides (by index) that matched something, as any other is a typo that would silently do
    /// nothing.
    used: RefCell<(BTreeSet<&'a str>, BTreeSet<usize>)>,
}

impl<'a> Resolver<'a> {
    pub fn new(request: &'a plugin::GenerateRequest, config: &'a Config) -> Result<Self> {
        static EMPTY: LazyLock<plugin::Catalog> = LazyLock::new(plugin::Catalog::default);
        Ok(Self {
            engine: Engine::of(request)?,
            catalog: request.catalog.as_ref().unwrap_or(&EMPTY),
            config,
            used: RefCell::default(),
        })
    }

    /// Fails for a rename key or an override that matched nothing.
    pub fn check_used(&self) -> Result<()> {
        let (keys, overrides) = &*self.used.borrow();
        if let Some(key) = self.config.rename.keys().find(|key| !keys.contains(key.as_str())) {
            bail!("rename: \"{key}\" names no table, type, column or parameter of the queries");
        }
        // Entries often share one list of overrides (a YAML anchor), so one of them may well not use an override,
        // which is then no typo as long as it names a type or a column of the schema
        let rules = &self.config.overrides;
        if let Some(i) = (0..rules.len()).find(|i| !overrides.contains(i) && !self.in_schema(&rules[*i])) {
            bail!(
                "overrides[{i}]: matches no column or parameter that an override before it does \
                 not, nor a type or column of the schema"
            );
        }
        Ok(())
    }

    /// Whether `rule` names a type a column of the schema has, a type it declares, or one of its columns.
    fn in_schema(&self, rule: &Override) -> bool {
        let schemas = || self.catalog.user_schemas();
        let tables = || schemas().flat_map(|schema| schema.tables.iter().map(move |table| (schema, table)));
        let names_type = |ty: &str| {
            let declared = schemas().any(|schema| {
                let named = |name: &str| self.plain(&format!("{}.{name}", schema.name)) == self.plain(ty);
                schema.enums.iter().any(|e| named(&e.name)) || schema.composite_types.iter().any(|c| named(&c.name))
            });
            declared
                || tables()
                    .flat_map(|(_, table)| &table.columns)
                    .any(|c| self.names_type(ty, &c.data_type()))
        };
        let names_column = |named: &str| {
            tables().any(|(schema, table)| {
                let name = table.rel.as_ref().map_or("", |rel| rel.name.as_str());
                (table.columns.iter()).any(|column| self.names_column(named, &schema.name, name, &column.name))
            })
        };
        rule.db_type.as_deref().is_some_and(names_type) || rule.column.as_deref().is_some_and(names_column)
    }

    /// Whether an override's `ty` names `data_type`: by any spelling of the engine's ([`Engine::type_name`]), or bare
    /// for PostgreSQL's own, the default schema's, or an extension's, which no schema declares and may be in any
    /// (`vector` is `extensions.vector`). A bare name of PostgreSQL's own is never another schema's type, which is a
    /// domain of the user's (`archive.money`).
    fn names_type(&self, ty: &str, data_type: &str) -> bool {
        // sqlc reports one type by several names (a `bigint` column as `pg_catalog.int8`, a `bigserial` one as
        // `bigserial`), and an override that reached only one of them would give one database type two Python types.
        let own = |name: &str| self.engine.type_name(&self.plain(name));
        let is_extensions = !ty.contains('.') && !self.declares(data_type) && !self.engine.is_own_type(&own(ty));
        let bare = |name: &str| {
            name.rsplit_once('.')
                .map_or(name, |(_, name)| name)
                .to_ascii_lowercase()
        };
        own(ty) == own(data_type) || (is_extensions && bare(data_type) == ty.to_ascii_lowercase())
    }

    /// A type's name as an override may write it: bare when it is PostgreSQL's own or the default schema's.
    fn plain(&self, name: &str) -> String {
        let name = name.to_ascii_lowercase();
        let default = format!("{}.", self.catalog.default_schema);
        (name.strip_prefix("pg_catalog.").or_else(|| name.strip_prefix(&default)))
            .map(String::from)
            .unwrap_or(name)
    }

    /// The rename of `key`, if any, which we then note as used.
    fn rename(&self, key: &str) -> Option<&'a str> {
        let (key, renamed) = self.config.rename.get_key_value(key)?;
        self.used.borrow_mut().0.insert(key);
        Some(renamed)
    }

    /// How we spell the SQL name `name` in Python: its rename, or itself.
    pub fn spelling<'s>(&'s self, name: &'s str) -> &'s str {
        self.rename(name).unwrap_or(name)
    }

    /// A class is renamed by `schema.name`, or by its bare name in the default schema.
    fn renamed_class(&self, schema: &plugin::Schema, name: &str) -> Option<&'a str> {
        (self.rename(&format!("{}.{name}", schema.name)))
            .or_else(|| (schema.name == self.catalog.default_schema).then(|| self.rename(name))?)
    }

    /// Objects in the default schema keep their bare name and everything else is qualified, so `analytics.event`
    /// becomes `AnalyticsEvent`, unless renamed.
    pub fn class_name(&self, schema: &plugin::Schema, name: &str) -> String {
        match self.renamed_class(schema, name) {
            Some(renamed) => renamed.into(),
            None => self.spelt(schema, name),
        }
    }

    fn spelt(&self, schema: &plugin::Schema, name: &str) -> String {
        match schema.name == self.catalog.default_schema {
            true => name.to_upper_camel_case(),
            false => format!("{}_{name}", schema.name).to_upper_camel_case(),
        }
    }

    /// The override that names `column` itself, which `what` describes.
    fn column_override(&self, column: &plugin::Column, what: &str) -> Result<Option<&'a Override>> {
        let Some(table) = column.table.as_ref() else {
            return Ok(None);
        };
        let name = match column.original_name.as_str() {
            "" => &column.name,
            original => original,
        };
        let schema = match table.schema.as_str() {
            "" => &self.catalog.default_schema,
            schema => schema,
        };
        self.only_override(what, |rule| {
            (rule.column.as_deref()).is_some_and(|named| self.names_column(named, schema, &table.name, name))
        })
    }

    /// Whether an override's `named` is `schema.table.column`, or a bare `table.column` of the default schema.
    fn names_column(&self, named: &str, schema: &str, table: &str, column: &str) -> bool {
        named == format!("{schema}.{table}.{column}")
            || (schema == self.catalog.default_schema && named == format!("{table}.{column}"))
    }

    /// The override that `matches` what `what` describes, which we then note as used. Two would leave one unused
    /// without a word, as they may name one column or type by two spellings (`t.price`, `public.t.price`).
    fn only_override(&self, what: &str, matches: impl Fn(&Override) -> bool) -> Result<Option<&'a Override>> {
        let mut matching = (self.config.overrides.iter().enumerate()).filter(|(_, rule)| matches(rule));
        let Some((i, rule)) = matching.next() else {
            return Ok(None);
        };
        if let Some((other, _)) = matching.next() {
            bail!(Problem::new(
                format!("{what} is named by both overrides[{i}] and overrides[{other}]"),
                "merge them into one rule"
            ));
        }
        self.used.borrow_mut().1.insert(i);
        Ok(Some(rule))
    }

    /// The class name of a table, singular unless the user opted out.
    pub fn model_name(&self, schema: &plugin::Schema, table: &str) -> String {
        // We rename by the table's name alone and never by its singular, as that may well be a column's name
        if let Some(renamed) = self.renamed_class(schema, table) {
            return renamed.into();
        }

        match self.config.models.exact_table_names {
            true => self.spelt(schema, table),
            false => self.spelt(schema, &singular(table)),
        }
    }

    /// A table's columns as fields, in order, leaving out each one with a problem after noting it under `what`.
    pub fn fields(&self, columns: &[plugin::Column], what: &str, problems: &mut Problems) -> Vec<Field> {
        let spellings: Vec<&str> = columns.iter().map(|c| self.spelling(&c.name)).collect();
        let names = problems.take(
            what,
            names(&spellings, Repeats::Forbidden, Binding::Field, self.config.records),
        );
        let field = |name, column| {
            let field = self.field(name, column, &sqlc_typing::Column::default())?;
            // TODO: We might want a model of rows of another, which needs the other defined first or named as a string.
            if let Type::Record { .. } = field.ty.element {
                bail!(Problem::new(
                    format!("column \"{}\" holds rows of a table", field.name),
                    "select them in a query, with a cast to the table's row type"
                ));
            }
            Ok(field)
        };
        (names.unwrap_or_default().into_iter().zip(columns))
            .filter_map(|(name, column)| problems.take(what, field(name, column)))
            .collect()
    }

    pub(super) fn field(&self, name: String, reported: &plugin::Column, facts: &sqlc_typing::Column) -> Result<Field> {
        let column = facts.apply(self.engine, reported);
        let described = if column.name.is_empty() { &name } else { &column.name };
        let what = format!("column \"{described}\"");
        let ty = match sqlc_typing::expression_problem(self.engine, &column, self.catalog, facts, &name) {
            Some(problem) => self.unknown(&column, problem)?,
            None => self.field_type(&column, None, &what, facts)?,
        };
        Ok(Field {
            ty,
            comment: reported.comment.clone(),
            name,
        })
    }

    /// The type of `column`, which `what` describes in errors. A type without a verified Python type is
    /// [`Self::unknown`], as annotating it `Any` unasked would hide exactly the mistakes the type checkers are there to
    /// catch.
    pub(super) fn field_type(
        &self,
        column: &plugin::Column,
        parameter: Option<&str>,
        what: &str,
        facts: &sqlc_typing::Column,
    ) -> Result<FieldType> {
        let data_type = column.data_type();
        let sql_enum = self.declared_enum(&data_type);

        // Six is PostgreSQL's own limit (MAXDIM) and no other engine has arrays, so a deeper array is no type to nest a
        // `list` for.
        let array_dims = match usize::try_from(column.array_dims) {
            Ok(dims) if dims <= 6 => dims,
            _ => bail!(
                "{what} is an array of {} dimensions, where an array has six at most",
                column.array_dims
            ),
        };

        // An override naming the column wins over all sqlc reports of it, as on SQLite it is how a column declared
        // without a type gets one. One naming a type only reaches a type sqlc read: its guess is spelled as a type too
        // (`bigint` for the `sum` of a numeric column), and is no column of that type.
        let column_rule = self.column_override(column, what)?;
        // sqlc reports a view's column of an outer join or a CASE without ELSE as NOT NULL, and sends no view's SQL
        // that would tell. Only a result widens, as a parameter that may be None would compare with NULL and match
        // nothing.
        let optional = !column.not_null || (parameter.is_none() && column_rule.is_some_and(|rule| rule.nullable));
        let rule = match column_rule.filter(|rule| rule.python_type.is_some()) {
            Some(rule) => Some(rule),
            None => {
                match sqlc_typing::allows_type_override(self.engine, self.catalog, column, facts, parameter, what) {
                    Ok(_) if parameter.is_none() && self.engine.casts_to_number(column) => {
                        let problem = format!(
                            "{what} is cast to \"{data_type}\", which on SQLite makes a number of text that starts as one"
                        );
                        return self.unknown(column, Problem::new(problem, "cast it to TEXT, INTEGER, REAL or BLOB"));
                    }
                    Ok(true) => self.only_override(what, |rule| {
                        rule.db_type
                            .as_deref()
                            .is_some_and(|ty| self.names_type(ty, &data_type))
                    })?,
                    Ok(false) => None,
                    Err(problem) => return self.unknown(column, problem),
                }
            }
        };

        // An override replaces the element's type, while the array around it is still the one the driver returns
        let declared = self.declares(&data_type);
        let mapped = || {
            if declared {
                return None;
            }
            self.engine.scalar_type(column).or_else(|| {
                let name = self.engine.type_name(&data_type);
                self.config.backend.scalar_type(self.engine, &name)
            })
        };
        let mut registered = Vec::new();
        let element = match (rule, sql_enum) {
            (Some(_), Some(_)) if array_dims > 0 => {
                bail!(Problem::new(
                    format!(
                        "{what} is an array of enum \"{data_type}\", whose elements a driver may return as the \
                         array's text"
                    ),
                    "an override cannot replace them"
                ))
            }
            (Some(rule), _) => {
                // A driver returns an enum label. For a type without a verified mapping only object is sound,
                // so the user's decoder has to narrow it before use.
                let wire = match (sql_enum.is_some(), mapped()) {
                    (true, _) => Type::STR,
                    (_, Some(wire)) => wire,
                    (_, None) if array_dims == 0 || rule.from_db.is_none() => Type::OBJECT,
                    _ => bail!(Problem::new(
                        format!("{what} is an array of \"{data_type}\", which has no verified list representation"),
                        "cast it to an array type the driver returns as a list"
                    )),
                };
                Type::Override {
                    annotation: (rule.python_type.as_ref())
                        .expect("a python_type, which only a nullable column may leave out")
                        .expr
                        .clone(),
                    wire: Box::new(wire),
                    converters: rule.to_db.as_ref().zip(rule.from_db.as_ref()).map(|(to, from)| {
                        Box::new(crate::python::Converters {
                            to_db: to.0.expr.clone(),
                            from_db: from.0.expr.clone(),
                        })
                    }),
                }
            }
            (None, Some((schema, sql_enum))) => {
                let class = self.class_name(schema, &sql_enum.name);
                match sqlc_typing::is_set_column(self.engine, self.catalog, column, &sql_enum.vals) {
                    Ok(true) => Type::STR,
                    Ok(false) => Type::Enum(class),
                    Err((reason, remedy)) => {
                        return self.unknown(column, Problem::new(format!("{what} {reason}"), remedy));
                    }
                }
            }
            (None, None) if let Some((schema, table)) = self.row_type(&data_type) => {
                if parameter.is_some() {
                    bail!(Problem::new(
                        format!("{what} is a row of \"{data_type}\", which a driver reads but does not bind"),
                        "take its columns as parameters of their own"
                    ));
                }
                if let Some(problem) = self.row_problem(table) {
                    let problem = format!("{what} is a row of \"{data_type}\", {problem}");
                    return self.unknown(column, Problem::new(problem, "select the columns themselves"));
                }
                let name = table.rel.as_ref().map_or("", |relation| relation.name.as_str());
                // psycopg loads the columns of a row by their own types, so an array in it needs its type registered too.
                for column in &table.columns {
                    let ty = column.data_type();
                    if column.array_dims > 0 && self.engine.is_registered(&ty) {
                        registered.push(ty);
                    }
                }
                Type::Record {
                    class: self.model_name(schema, name),
                    composite: Composite {
                        name: crate::engine::regtype(&data_type),
                        columns: table.columns.iter().map(|column| column.name.clone()).collect(),
                        check_keys: self.config.may_run_asyncpg(),
                    },
                }
            }
            (None, None) => {
                // Composites have no verified mapping, even when their name matches a builtin or extension type.
                let Some(element) = mapped() else {
                    let hint = sqlc_typing::unmapped_hint(self.engine, &data_type);
                    let default = format!("{}.", self.catalog.default_schema);
                    let named = data_type.strip_prefix(&default).unwrap_or(&data_type);
                    return self.unknown(
                        column,
                        Problem::new(
                            format!("{what} has type \"{data_type}\", which has no verified Python mapping"),
                            format!("name its Python type with an override (db_type \"{named}\"){hint}"),
                        ),
                    );
                };
                element
            }
        };

        if column.is_array && array_dims == 0 {
            bail!("{what} is an array, but sqlc reported no array depth for it")
        }
        if array_dims > 0
            && let Some(problem) =
                (self.engine).array_problem(&data_type, parameter.is_some(), self.config.may_run_asyncpg())
        {
            return self.unknown(
                column,
                Problem::new(format!("{what} is an array of \"{data_type}\", which {problem}"), ""),
            );
        }
        if matches!(element.wire(), Type::Library { .. }) && array_dims > 0 {
            let problem = format!("{what} is an array of \"{data_type}\", which has no verified Python mapping");
            return self.unknown(column, Problem::new(problem, ""));
        }
        if matches!(element, Type::Enum(_)) && array_dims > 1 {
            let problem = format!(
                "{what} is a multi-dimensional array of enum \"{data_type}\", which has no verified Python mapping"
            );
            return self.unknown(column, Problem::new(problem, ""));
        }

        if array_dims > 0 && !matches!(element, Type::Record { .. }) && self.engine.is_registered(&data_type) {
            registered.push(data_type);
        }
        Ok(FieldType {
            collects_nulls: facts.nullable_elements(self.engine, array_dims),
            registered,
            element,
            array_dims,
            optional,
        })
    }

    /// What we make of a column or parameter of a type we cannot verify: the error that says why, or the annotation the
    /// user accepts for every such type (`unknown_type`). That stands for the whole column, as a driver may not even
    /// return a list for an array of it.
    fn unknown(&self, column: &plugin::Column, mut problem: Problem) -> Result<FieldType> {
        let Some(unknown) = self.config.unknown_type else {
            if !problem.remedy.is_empty() {
                problem.remedy.push_str("; ");
            }
            problem
                .remedy
                .push_str("or set unknown_type: Any to leave it unchecked");
            return Err(problem.into());
        };
        Ok(FieldType {
            element: unknown.ty(),
            array_dims: 0,
            optional: !column.not_null,
            collects_nulls: false,
            registered: Vec::new(),
        })
    }

    /// The enum, and its schema, that `data_type` names when the schema itself declares it. A column names its type
    /// `schema.name`, or bare for the default schema.
    ///
    /// TODO: Composite types get no class yet, so a column of one is as unknown as a type nothing declares.
    fn declared_enum(&self, data_type: &str) -> Option<(&'a plugin::Schema, &'a plugin::Enum)> {
        let (schema, name) = data_type.rsplit_once('.').unwrap_or(("", data_type));
        let schema = self.catalog.schema(schema)?;
        Some((schema, schema.enums.iter().find(|e| e.name == name)?))
    }

    /// The table or view, and its schema, whose row type `data_type` names: `schema.name`, or bare for the default
    /// schema. Only on PostgreSQL, where a type of PostgreSQL's own (`line`) is never a table's, whatever its name.
    fn row_type(&self, data_type: &str) -> Option<(&'a plugin::Schema, &'a plugin::Table)> {
        if self.engine != Engine::PostgreSql || !self.engine.is_registered(data_type) {
            return None;
        }
        let (schema, name) = data_type.rsplit_once('.').unwrap_or(("", data_type));
        let schema = self.catalog.schema(schema)?;
        let table =
            (schema.tables.iter()).find(|table| table.rel.as_ref().is_some_and(|relation| relation.name == name))?;
        Some((schema, table))
    }

    /// Why a driver would read a row of `table` otherwise than its model reads the table's columns, if it would. Inside
    /// a row psycopg loads each column by its own type, where alone PostgreSQL describes a domain's column by its base
    /// type; SQLAlchemy converts none of its columns; and asyncpg decodes it in binary.
    fn row_problem(&self, table: &plugin::Table) -> Option<String> {
        // psycopg reads the text of a row whose one column is NULL, `()`, as a row of no columns
        if let [column] = table.columns.as_slice()
            && !column.not_null
        {
            return Some(format!(
                "whose one column \"{}\" psycopg reads as no column where it is NULL",
                column.name
            ));
        }
        let unknown = self.config.unknown_type.map(UnknownType::ty);
        table.columns.iter().find_map(|column| {
            let data_type = column.data_type();
            let problem = if self.row_type(&data_type).is_some() {
                "holds rows of a table"
            } else {
                let field = self.field(column.name.clone(), column, &sqlc_typing::Column::default());
                match field.map(|field| field.ty.element) {
                    Err(_) => "has no verified Python type",
                    Ok(element) if Some(&element) == unknown.as_ref() || *element.wire() == Type::OBJECT => {
                        "has a type a driver reads as its text inside a row, as it does a domain's"
                    }
                    Ok(element) if matches!(element.wire(), Type::Library { sql_type: Some(_), .. }) => {
                        "is read through SQLAlchemy's own type, which it applies to a column of the result alone"
                    }
                    Ok(_) => self.engine.row_problem(&data_type, self.config.may_run_asyncpg())?,
                }
            };
            Some(format!("whose column \"{}\" {problem}", column.name))
        })
    }

    /// Whether a schema of the catalog declares `data_type`, `schema.name` or bare for the default schema, as an enum
    /// or a composite.
    fn declares(&self, data_type: &str) -> bool {
        let (schema, name) = data_type.rsplit_once('.').unwrap_or(("", data_type));
        (self.catalog.schema(schema)).is_some_and(|schema| {
            schema.enums.iter().any(|e| e.name == name) || schema.composite_types.iter().any(|c| c.name == name)
        })
    }
}
