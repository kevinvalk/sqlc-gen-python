//! What each item of a result list is, by the one evaluator of its expression. sqlc reports the first arm of a UNION
//! and loses the expression behind a derived column, so we follow the visible projections through CTEs and derived
//! tables, so that those boundaries cannot turn a guessed type into an apparently declared one.

use std::collections::BTreeMap;
use std::rc::Rc;

use super::*;
use crate::plugin;
use crate::sqlc_typing::count_type;
use crate::sqlc_typing::tokens::column;

const DERIVED: (&str, &str) = (
    "comes from a derived expression whose type sqlc cannot establish",
    "cast the expression in its SELECT",
);
const UNION: (&str, &str) = (
    "has set-operation branches without one verified SQL type",
    "cast this column to the same type in every branch",
);

#[derive(Clone, Default)]
struct Field {
    name: String,
    ty: Option<String>,
    item: Column,
}

type Relations = BTreeMap<String, Option<Rc<Vec<Field>>>>;

struct Read<'a> {
    engine: Engine,
    aggregates: Aggregates,
    catalog: &'a plugin::Catalog,
    columns: usize,
}

/// Where an expression stands: how it finds a column of the rows its statement reads, and whether those rows are
/// grouped by their keys or by several sets of them.
#[derive(Clone, Copy)]
struct Scope<'s> {
    lookup: &'s dyn Fn(&[Leveled]) -> Option<Field>,
    relations: &'s Relations,
    grouping: Grouping,
}

impl Projection {
    /// We read the top-level branches once for the expressions, cardinality and embedded tables. A WITH needs
    /// its own scope for the expressions, since a CTE can hide the table sqlc embedded.
    pub fn read(tokens: &[Token], engine: Engine, catalog: &plugin::Catalog, columns: usize) -> Self {
        let read = Read {
            engine,
            aggregates: aggregates(engine),
            catalog,
            columns,
        };
        let tokens = leveled(tokens);
        let parts = branches(&tokens);
        let mut result = Self {
            set_operation: parts.len() > 1,
            ..Self::default()
        };
        let single = match parts.as_slice() {
            [part] => Branch::read(part, &read.aggregates),
            _ => None,
        };
        let relations = Relations::new();
        let fields = match &single {
            _ if tokens.first().is_some_and(|t| is(t.2, &["with"])) => read.query(&tokens, &relations, 0),
            Some(branch) => read.fields(branch, &relations, 0),
            None if result.set_operation => read.project(&parts, &relations, 0),
            None => None,
        };
        if let Some(branch) = single {
            result.single_row = branch.single_row(&tokens, &read.aggregates);
            result.may_omit_keys = branch.grouping == Grouping::Sets || branch.empty_aggregate;
            result.sources = branch.sources;
        }
        result.items = fields
            .filter(|fields| fields.len() == columns)
            .map(|fields| fields.into_iter().map(|field| field.item).collect());
        result
    }
}

impl Read<'_> {
    fn query(&self, tokens: &[Leveled], inherited: &Relations, depth: usize) -> Option<Vec<Field>> {
        // A recursive CTE can refer to itself. We only follow definitions already read at this level.
        if depth >= 48 {
            return None;
        }
        let mut relations = inherited.clone();
        let mut rest = tokens;
        if let [(_, _, with), tail @ ..] = rest
            && is(with, &["with"])
        {
            let recursive = tail.first().is_some_and(|t| is(t.2, &["recursive"]));
            rest = match tail {
                [(_, _, word), tail @ ..] if is(word, &["recursive"]) => tail,
                tail => tail,
            };
            loop {
                let [(_, _, name), after @ ..] = rest else { return None };
                let name = unquoted(name);
                let (names, after) = parenthesised(after).map_or((None, after), |(names, rest)| (Some(names), rest));
                let [(_, _, keyword), remaining @ ..] = after else {
                    return None;
                };
                if !is(keyword, &["as"]) {
                    return None;
                }
                let mut after = remaining;
                while let [(_, _, word), tail @ ..] = after
                    && is(word, &["not", "materialized"])
                {
                    after = tail;
                }
                let (body, after) = parenthesised(after)?;
                // Only a recursive CTE reads itself. In any other, its own name is still the table's:
                // `WITH accounts AS (INSERT INTO accounts ... RETURNING *)`
                if recursive {
                    relations.insert(name.clone(), None);
                }
                let body = lowered(body);
                let anchor = recursive.then(|| self.recursive_anchor(&body, &name)).flatten();
                let fields = match anchor {
                    Some(anchor) => self.anchored(anchor, &relations, depth),
                    None => self.query(&body, &relations, depth + 1),
                };
                relations.insert(name, renamed(fields, names).map(Rc::new));
                match after {
                    [(_, _, ","), tail @ ..] => rest = tail,
                    tail => {
                        rest = tail;
                        break;
                    }
                }
            }
        }

        self.project(&branches(rest), &relations, depth)
    }

    fn project(&self, parts: &[Vec<Leveled>], relations: &Relations, depth: usize) -> Option<Vec<Field>> {
        let mut output: Option<Vec<Field>> = None;
        for tokens in parts {
            let branch = Branch::read(tokens, &self.aggregates)?;
            let fields = self.fields(&branch, relations, depth)?;
            match &mut output {
                None => output = Some(fields),
                Some(first) if first.len() == fields.len() => {
                    for (left, right) in first.iter_mut().zip(fields) {
                        if left.ty.is_none() || left.ty != right.ty {
                            left.item.problem = Some(UNION);
                            left.ty = None;
                        }
                        left.item = std::mem::take(&mut left.item).union(right.item);
                    }
                }
                Some(_) => return None,
            }
        }
        output
    }

    fn fields(&self, branch: &Branch, relations: &Relations, depth: usize) -> Option<Vec<Field>> {
        if depth == 0 && branch.expressions().count() != self.columns {
            return None;
        }
        let mut local = relations.clone();
        // Derived tables expose the names of their own SELECT at the alias in the surrounding FROM.
        for (at, &(level, _, token)) in branch.tail.iter().enumerate() {
            if level != 0
                || token != "("
                || !at
                    .checked_sub(1)
                    .is_some_and(|i| is(branch.tail[i].2, &["from", "join", "lateral", ","]))
            {
                continue;
            }
            if let Some((body, after)) = parenthesised(&branch.tail[at..])
                && is_statement(body)
                && let Some(alias) = leading_alias(after)
            {
                let skip = if is(after[0].2, &["as"]) { 2 } else { 1 };
                let names = after.get(skip..).and_then(parenthesised).map(|(names, _)| names);
                let fields = self.query(&lowered(body), &local, depth + 1);
                local.insert(alias, renamed(fields, names).map(Rc::new));
            }
        }
        let sources = branch.rows();
        // A column we cannot place among derived rows, in a `FROM` we did not read, or of a qualifier no source
        // spells (of a `FROM` we did not read as it is written), may be any of theirs, an outer join's among them.
        // So may one of rows we did not read (a subquery in a join's parentheses, a function), and one of a table
        // we do not know (`pg_class`) where an outer join may leave that without a row.
        let unplaced = |parts: &[&str], sources: &[Source]| {
            let qualifier = parts.iter().rev().nth(1).map(|qualifier| unquoted(qualifier));
            let spelled = |source: &Source| {
                qualifier.is_none() || source.alias.as_ref().or(source.table.as_ref()) == qualifier.as_ref()
            };
            let unknown = |source: &Source| {
                spelled(source) && self.table(source).is_none() && (source.outer || source.table.is_none())
            };
            sources
                .iter()
                .any(|source| self.derived(source, &local).is_some() || unknown(source))
                || (qualifier.is_some() && !sources.iter().any(spelled))
        };
        // A name of no column that a table of the FROM goes by is its whole row, on PostgreSQL, which an outer join
        // alone leaves NULL (https://www.postgresql.org/docs/current/rowtypes.html#ROWTYPES-USAGE)
        let row = |tokens: &[Leveled]| {
            let [(_, Kind::Word, name)] = tokens else { return None };
            let name = unquoted(name);
            let source = sources?
                .iter()
                .find(|source| source.alias.as_ref().or(source.table.as_ref()) == Some(&name))?;
            (self.engine == Engine::PostgreSql && self.table(source).is_some()).then(|| Field {
                ty: source.table.clone(),
                item: Column::nullable(source.outer),
                name,
            })
        };
        let lookup = |tokens: &[Leveled]| {
            if let Some(field) = self.field(tokens, sources, &local) {
                return Some(field);
            }
            if let [(_, _, qualifier), (_, _, "."), name] = tokens
                && branch
                    .returning
                    .iter()
                    .flatten()
                    .any(|alias| unquoted(alias) == unquoted(qualifier))
                && let Some(field) = self.field(std::slice::from_ref(name), sources?.get(..1), &local)
            {
                return Some(field);
            }
            row(tokens).or_else(|| {
                let parts = column(tokens)?;
                let name = unquoted(parts.last()?);
                sources.is_none_or(|sources| unplaced(&parts, sources)).then(|| Field {
                    name,
                    item: Column::nullable(true),
                    ..Field::default()
                })
            })
        };
        let scope = Scope {
            lookup: &lookup,
            relations: &local,
            grouping: branch.grouping,
        };
        let mut fields = Vec::new();
        for tokens in branch.expressions() {
            if tokens.is_empty() {
                return None;
            }
            let (expression, alias) = aliased(tokens);
            if let [(_, _, "*")] | [(_, _, _), (_, _, "."), (_, _, "*")] = expression {
                let qualifier = (expression.len() == 3).then(|| unquoted(expression[0].2));
                // PostgreSQL lists a merged column once, before the rest of each side, which we do not model
                if qualifier.is_none() && sources?.iter().any(|source| source.merged) {
                    return None;
                }
                for source in sources? {
                    let exposed = source.alias.as_ref().or(source.table.as_ref());
                    if qualifier.is_some() && qualifier.as_ref() != exposed {
                        continue;
                    }
                    fields.extend(self.all(source, &local)?);
                }
                continue;
            }
            let mut field = self.expression(expression, scope, depth);
            if let Some(name) = alias {
                field.name = unquoted(name);
            }
            // The rows of a grouping set that leaves a key out hold NULL in it, and we do not tell which items are
            // keys. An aggregate is none, and a coalesce that ends in a default fills the NULL unless it is a key
            // itself. Only keys that are each a column of the rows we know, which a name finds before an alias,
            // prove it is not: any other may be its alias (which we do not read after a cast's type), its
            // expression, or a position, which may name another item of the same expression, NULL there too.
            if branch.grouping == Grouping::Sets {
                let alone = uncast(expression);
                let aggregate =
                    call(alone).is_some_and(|(name, windowed)| !windowed && self.aggregates.is_aggregate(&name));
                let mut keys = branch.keys.split(|&(_, _, token)| {
                    matches!(token, "(" | ")" | ",") || is(token, &["rollup", "cube", "grouping", "sets", "with"])
                });
                // A relation we could not read gives any name a column, of no type
                let defaulted = is_defaulted(alone)
                    && keys.all(|key| {
                        key.is_empty()
                            || self
                                .field(key, sources, &local)
                                .is_some_and(|column| column.ty.is_some())
                    });
                field.item.may_be_null |= !aggregate && !defaulted;
            }
            let form = form(tokens, &self.aggregates);
            field.item = Column {
                may_be_null: field.item.may_be_null,
                required_elements: field.item.required_elements,
                problem: field.item.problem.or(form.problem),
                ..form
            };
            if depth > 0 && field.ty.is_none() {
                field.item.problem = field.item.problem.or(Some(DERIVED));
            }
            fields.push(field);
        }
        Some(fields)
    }

    /// The fields of a recursive CTE, read off its nonrecursive term `anchor`, in parentheses as it may be. `None`
    /// where we cannot read it, as for a `VALUES`.
    fn anchored(&self, anchor: &[Leveled], relations: &Relations, depth: usize) -> Option<Vec<Field>> {
        let [anchor] = <[_; 1]>::try_from(branches(anchor)).ok()?;
        let mut fields = self.query(&anchor, relations, depth + 1)?;
        let items = &anchor[list(&anchor, verb(&anchor)?)?];
        let expressions = items.split(|&(d, _, t)| d == 0 && t == ",");
        if expressions.clone().count() != fields.len() {
            return None;
        }
        for (field, expression) in fields.iter_mut().zip(expressions) {
            if matches!(aliased(expression).0, [(_, _, value)] if is(value, &["null"])) {
                field.ty = Some("text".into());
                field.item.problem = None;
            }
            field.item.may_be_null = true;
            field.item.required_elements = false;
        }
        Some(fields)
    }

    /// PostgreSQL fixes a recursive CTE's types from its nonrecursive term. An untyped NULL in it is
    /// text (parse_cte.c, analyzeCTETargetList). A later iteration may supply NULL to any column.
    fn recursive_anchor<'a, 't>(&self, tokens: &'a [Leveled<'t>], name: &str) -> Option<&'a [Leveled<'t>]> {
        if self.engine != Engine::PostgreSql {
            return None;
        }
        let at = top(tokens, &["union"])?;
        let rhs = match &tokens[at + 1..] {
            [(_, _, word), tail @ ..] if is(word, &["all", "distinct"]) => tail,
            tail => tail,
        };
        if top(rhs, SET_OPERATIONS).is_some() || !rhs.first().is_some_and(|t| is(t.2, &["select"])) {
            return None;
        }
        let branch = Branch::read(rhs, &self.aggregates)?;
        branch
            .rows()?
            .iter()
            .any(|s| s.schema.is_none() && s.table.as_deref() == Some(name))
            .then_some(&tokens[..at])
    }

    fn declared(&self, column: &plugin::Column) -> Field {
        let mut ty = self.engine.type_name(&column.data_type());
        if self.engine == Engine::MySql && ty == "tinyint" && column.length == 1 {
            ty.push_str("(1)");
        }
        let unsigned = if column.unsigned { " unsigned" } else { "" };
        Field {
            name: column.name.clone(),
            ty: (!ty.is_empty()).then(|| {
                format!(
                    "{ty}{unsigned}{}",
                    "[]".repeat(usize::try_from(column.array_dims).unwrap_or(0).min(6))
                )
            }),
            item: Column::nullable(!column.not_null),
        }
    }

    fn derived<'a>(&self, source: &Source, relations: &'a Relations) -> Option<&'a Option<Rc<Vec<Field>>>> {
        if source.schema.is_some() {
            return None;
        }
        relations.get(source.table.as_ref().or(source.alias.as_ref())?)
    }

    fn table(&self, source: &Source) -> Option<&plugin::Table> {
        let table = source.table.as_ref()?;
        self.catalog.table(source.schema.as_deref().unwrap_or(""), table)
    }

    fn all(&self, source: &Source, relations: &Relations) -> Option<Vec<Field>> {
        let mut fields: Vec<Field> = match self.derived(source, relations) {
            Some(derived) => derived.as_ref()?.as_ref().clone(),
            None => self.table(source)?.columns.iter().map(|c| self.declared(c)).collect(),
        };
        for field in &mut fields {
            field.item.may_be_null |= source.outer;
        }
        Some(fields)
    }

    /// The column `tokens` name among `sources`, which an outer join may leave without a row.
    fn field(&self, tokens: &[Leveled], sources: Option<&[Source]>, relations: &Relations) -> Option<Field> {
        let parts = column(tokens)?;
        let name = unquoted(parts.last()?);
        let qualifier = parts.iter().rev().nth(1).map(|s| unquoted(s));
        let mut found = None;
        for source in sources? {
            if qualifier.is_some() && qualifier.as_ref() != source.alias.as_ref().or(source.table.as_ref()) {
                continue;
            }
            let candidate = match self.derived(source, relations) {
                Some(Some(fields)) => fields.iter().find(|f| f.name == name).cloned(),
                // A relation we could not read may well have the column
                Some(None) => Some(Field {
                    name: name.clone(),
                    item: Column {
                        may_be_null: true,
                        problem: Some(DERIVED),
                        ..Column::default()
                    },
                    ..Field::default()
                }),
                None => self
                    .table(source)
                    .and_then(|t| t.columns.iter().find(|c| c.name == name))
                    .map(|c| self.declared(c)),
            };
            if let Some(mut field) = candidate {
                if found.is_some() {
                    return None;
                }
                field.item.may_be_null |= source.outer;
                found = Some(field);
            }
        }
        found
    }

    /// What `tokens` evaluate to: their type where we can name it, and whether they may be NULL though sqlc reports NOT
    /// NULL. Anything we do not read may be NULL, and so may a word we cannot place below the top of the list, where
    /// sqlc's report no longer speaks of it.
    fn expression(&self, tokens: &[Leveled], scope: Scope, depth: usize) -> Field {
        if depth >= 48 || tokens.is_empty() {
            return Field {
                item: Column::nullable(true),
                ..Field::default()
            };
        }
        let recurse = |tokens: &[Leveled]| self.expression(tokens, scope, depth + 1);
        let valued = |ty: &str| Field {
            ty: Some(ty.into()),
            ..Field::default()
        };
        let nullable = |nullable: bool| Field {
            item: Column::nullable(nullable),
            ..Field::default()
        };
        if let Some((body, [])) = parenthesised(tokens) {
            if !is_statement(body) {
                return recurse(body);
            }
            // A scalar subquery is NULL without a row, which only a count of every row always has
            let counts = selects(body, &self.aggregates)
                .is_some_and(|(call, whole)| whole && is(&call, self.aggregates.never_null));
            return nullable(!counts);
        }
        // A sign keeps what it stands before
        if let [(_, _, "-" | "+"), signed @ ..] = tokens
            && !signed.is_empty()
        {
            return recurse(signed);
        }
        let level = tokens[0].0;
        if is_literal_case(tokens) {
            let values = case_literals(tokens).unwrap_or_default();
            return valued(match values.iter().all(|&(kind, _)| kind == Kind::String) {
                true => "text",
                false => "bool",
            });
        }
        if is(tokens[0].2, &["case"]) && after_case(tokens).is_some_and(|rest| rest.is_empty()) {
            // With an `ELSE` and a literal in every branch, none of them `NULL`, it always has a value
            let literal = |&(kind, _): &(Kind, &str)| matches!(kind, Kind::String | Kind::Number);
            return nullable(!case_literals(tokens).is_some_and(|values| values.iter().all(literal)));
        }
        // An operator within a `CASE` is its condition's or its branch's, not one of the whole
        let operator = |words: &[&str]| operators(tokens).find(|&at| is(tokens[at].2, words));
        if let Some(at) = operator(&["and", "or", "like", "ilike", "in", "between"]) {
            return Field {
                item: Column::nullable(
                    is(tokens[at].2, &["in", "between"])
                        || recurse(&tokens[..at]).item.may_be_null
                        || recurse(&tokens[at + 1..]).item.may_be_null,
                ),
                ..valued("bool")
            };
        }
        if is(tokens[0].2, &["not"]) {
            return Field {
                item: Column::nullable(recurse(&tokens[1..]).item.may_be_null),
                ..valued("bool")
            };
        }
        if let Some(at) = operator(&["is"]) {
            let tested = &tokens[at + 1..];
            let truth = match tested {
                [(_, _, not), truth @ ..] if is(not, &["not"]) => truth,
                truth => truth,
            };
            if matches!(truth, [(_, _, truth)] if is(truth, &["null", "true", "false", "unknown"])) {
                return valued("bool");
            }
        }
        if let Some(at) = operator(&[
            "+", "-", "*", "/", "%", "||", "=", "<>", "!=", "<", ">", "<=", ">=", "!",
        ]) && at > 0
        {
            let op = tokens[at].2;
            // SQLite's and MySQL's lexers read `>=`, `<>` and `!=` as two tokens
            let right = match &tokens[at + 1..] {
                [(_, _, "=" | ">"), right @ ..] if matches!(op, "<" | ">" | "!") => right,
                right => right,
            };
            let left = recurse(&tokens[..at]);
            let right = recurse(right);
            return Field {
                item: Column::nullable(
                    left.item.may_be_null
                        || right.item.may_be_null
                        || (self.engine != Engine::PostgreSql && matches!(op, "/" | "%")),
                ),
                ty: matches!(op, "=" | "<>" | "!=" | "<" | ">" | "<=" | ">=" | "!").then(|| "bool".into()),
                ..Field::default()
            };
        }
        if let Some((body, ty)) = cast(tokens) {
            let value = recurse(body);
            // MySQL casts what reads as no date or time to NULL with a warning, where every other cast of a value is
            // an error or a value
            const TIMES: &[&str] = &["date", "datetime", "time", "timestamp", "year"];
            let is_time = |ty: &str| is(ty.split([' ', '(']).next().unwrap_or_default(), TIMES);
            let unread = self.engine == Engine::MySql && is_time(&ty) && !value.ty.as_deref().is_some_and(is_time);
            return Field {
                ty: Some(self.engine.type_name(&ty)),
                item: Column {
                    problem: None,
                    may_be_null: value.item.may_be_null || unread,
                    ..value.item
                },
                ..value
            };
        }
        if let Some(field) = (scope.lookup)(tokens) {
            return field;
        }
        // A number is never NULL: `1.5` is three tokens
        if let [(_, Kind::Number, _), (_, _, "."), (_, Kind::Number, _)] = tokens {
            return Field::default();
        }
        if let [(_, kind, value)] = tokens {
            let ty = match kind {
                Kind::Number if value.parse::<i32>().is_ok() => Some(self.engine.type_name("int")),
                Kind::Number => return Field::default(),
                Kind::String => Some("text".into()),
                _ if is(value, &["true", "false"]) => Some("bool".into()),
                _ => None,
            };
            return Field {
                item: Column::nullable(
                    (depth > 0 && ty.is_none()) || is(value, &["null"]) || *kind == Kind::Placeholder,
                ),
                ty,
                name: unquoted(value),
            };
        }
        if let [(_, Kind::Word, name), after @ ..] = tokens
            && let Some((arguments, after)) = parenthesised(after)
        {
            if is(name, &["coalesce", "ifnull"]) && after.is_empty() {
                let arguments: Vec<Field> = (arguments.split(|&(d, _, t)| d == level + 1 && t == ","))
                    .map(recurse)
                    .collect();
                // Of arguments of one type it is of that type, which is the first's, as sqlc types it
                let ty =
                    (arguments[0].ty.clone()).filter(|ty| arguments.iter().all(|other| other.ty.as_ref() == Some(ty)));
                return Field {
                    name: unquoted(name),
                    ty,
                    item: Column::nullable(arguments.iter().all(|argument| argument.item.may_be_null)),
                };
            }
            if let Some(field) = self.aggregate(name, arguments, after, scope, depth) {
                return field;
            }
        }
        // An `EXISTS (...)`, an `ARRAY[...]` or an `ARRAY(...)` alone: an operator after it may still be NULL
        if is(tokens[0].2, &["exists", "array"]) && closes(&tokens[1..]) {
            let mut field = Field::default();
            if self.engine == Engine::PostgreSql
                && is(tokens[0].2, &["array"])
                && let Some((rows, [])) = parenthesised(&tokens[1..])
                && is_statement(rows)
                && let Some(fields) = self.query(&lowered(rows), scope.relations, depth + 1)
            {
                field.item.required_elements =
                    matches!(&fields[..], [f] if f.ty.is_some() && !f.item.may_be_null && f.item.problem.is_none());
            }
            return field;
        }
        // TODO: We might want to read an alias after `END` too, as `CASE ... END total` stays as sqlc reports it where
        // `CASE ... END AS total` is NULL unless each branch is a literal.
        let case = is(tokens[0].2, &["case"]) && case_literals(tokens).is_some();
        nullable(!case && (depth > 0 || column(tokens).is_none()))
    }

    /// The call of aggregate `name` (`arguments`, then what `after` holds) as a value of a group, or `None` where it is
    /// no aggregate: SQLite's `max` of several arguments is a function of each row. An aggregate of no rows is NULL,
    /// but for a count, and so is one of a group where no row gives it a value: we prove one for these aggregates of a
    /// group of their keys, unfiltered, where what they read is never NULL. A window preserves each row, and its frame
    /// may hold no value.
    fn aggregate(
        &self,
        name: &str,
        arguments: &[Leveled],
        after: &[Leveled],
        scope: Scope,
        depth: usize,
    ) -> Option<Field> {
        let aggregates = &self.aggregates;
        if !aggregates.is_aggregate(name) || (is(name, aggregates.scalar_of_several) && several(arguments)) {
            return None;
        }
        let (windowed, rest) = over(after);
        if !is_alias(rest) {
            return None;
        }
        if is(name, &["count"]) {
            return Some(Field {
                name: "count".into(),
                ty: Some(self.engine.type_name(count_type(self.engine))),
                ..Field::default()
            });
        }
        if is(name, aggregates.never_null) {
            return Some(Field::default());
        }

        let input = aggregate_input(arguments);
        let input_valued = !self.expression(input, scope, depth + 1).item.may_be_null;
        let filter = match after {
            [(_, _, filter), rest @ ..] if is(filter, &["filter"]) => {
                parenthesised(rest).map(|(predicate, _)| predicate)
            }
            _ => None,
        };
        // A LEFT JOIN supplies a NULL element even for a group that has a row. An aggregate FILTER can omit that row.
        let filtered = matches!(filter, Some([(_, _, w), field @ .., (_, _, i), (_, _, n), (_, _, nil)])
            if is(w, &["where"]) && is(i, &["is"]) && is(n, &["not"]) && is(nil, &["null"])
                && column(input).is_some_and(|words| Some(words) == column(field)));
        let grouped = scope.grouping == Grouping::Keys
            && !windowed
            && filter.is_none()
            && is(
                name,
                &[
                    "min", "max", "sum", "avg", "bool_and", "bool_or", "every", "bit_and", "bit_or", "bit_xor",
                ],
            );
        let mut field = Field::default();
        field.item.may_be_null = !(grouped && input_valued);
        field.item.required_elements =
            self.engine == Engine::PostgreSql && is(name, &["array_agg"]) && (input_valued || filtered);
        Some(field)
    }
}

/// DISTINCT, ALL and the aggregate's ORDER BY leave the input values themselves unchanged.
fn aggregate_input<'b, 't>(arguments: &'b [Leveled<'t>]) -> &'b [Leveled<'t>] {
    let arguments = match arguments {
        [(_, _, modifier), rest @ ..] if is(modifier, &["distinct", "all"]) => rest,
        other => other,
    };
    let depth = arguments.first().map_or(0, |&(d, _, _)| d);
    let order = arguments
        .windows(2)
        .position(|pair| pair[0].0 == depth && is(pair[0].2, &["order"]) && is(pair[1].2, &["by"]));
    &arguments[..order.unwrap_or(arguments.len())]
}

/// Where `tokens` stand at their own level, outside every `CASE` and its `END`.
fn operators<'b>(tokens: &'b [Leveled]) -> impl Iterator<Item = usize> + 'b {
    let level = tokens.first().map_or(0, |&(d, _, _)| d);
    let mut open = 0usize;
    (0..tokens.len()).filter(move |&at| {
        if tokens[at].0 != level || is_name_at(tokens, at) {
            return false;
        }
        open += usize::from(is(tokens[at].2, &["case"]));
        let outside = open == 0;
        open -= usize::from(is(tokens[at].2, &["end"]) && open > 0);
        outside
    })
}

/// Whether `tokens` are one pair of parentheses or brackets and what it holds.
fn closes(tokens: &[Leveled]) -> bool {
    let [(depth, _, "(" | "["), held @ ..] = tokens else {
        return false;
    };
    (held.iter().position(|&(d, _, t)| d == *depth && matches!(t, ")" | "]")))
        .is_some_and(|close| close + 1 == held.len())
}

fn renamed(mut fields: Option<Vec<Field>>, names: Option<&[Leveled]>) -> Option<Vec<Field>> {
    if let Some(names) = names {
        for (field, name) in fields.as_mut()?.iter_mut().zip(names.split(|&(_, _, t)| t == ",")) {
            let [(_, _, name)] = name else { return None };
            field.name = unquoted(name);
        }
    }
    fields
}

/// An item and its alias: `AS alias`, or a name after a column, a literal or what parentheses close.
fn aliased<'a, 't>(tokens: &'a [Leveled<'t>]) -> (&'a [Leveled<'t>], Option<&'t str>) {
    let level = tokens.first().map_or(0, |t| t.0);
    match tokens {
        [expression @ .., (d, _, keyword), (_, _, name)] if *d == level && is(keyword, &["as"]) => {
            (expression, Some(name))
        }
        [expression @ .., (_, kind, alias)]
            if is_name(*kind)
                && !is(alias, &["end", "null", "true", "false"])
                && (expression
                    .last()
                    .is_some_and(|&(_, k, t)| t == ")" || matches!(k, Kind::String | Kind::Number))
                    || column(tokens).is_some_and(|c| c.last() != Some(alias))) =>
        {
            (expression, Some(alias))
        }
        _ => (tokens, None),
    }
}

/// What `tokens` are under the parentheses and casts around the whole of them, as neither changes a NULL.
fn uncast<'b, 't>(mut tokens: &'b [Leveled<'t>]) -> &'b [Leveled<'t>] {
    loop {
        tokens = match (parenthesised(tokens), cast(tokens)) {
            (Some((inner, [])), _) => inner,
            (_, Some((operand, _))) => operand,
            _ => return tokens,
        };
    }
}

/// Whether `tokens` are a `coalesce` whose last argument is a literal, signed or cast as it may be, which is never
/// NULL. Anything else may be, as `coalesce(max(x), max(y))` is NULL of no rows.
fn is_defaulted(tokens: &[Leveled]) -> bool {
    let [(_, _, name), rest @ ..] = tokens else {
        return false;
    };
    let Some((arguments, [])) = parenthesised(rest) else {
        return false;
    };
    let depth = arguments.first().map_or(0, |&(d, _, _)| d);
    let last = (arguments.rsplit(|&(d, _, t)| d == depth && t == ","))
        .next()
        .unwrap_or_default();
    let value = match uncast(last) {
        [(_, _, "-" | "+"), number @ ..] if matches!(number, [(_, Kind::Number, _), ..]) => number,
        value => value,
    };
    let literal = match value {
        [(_, Kind::String | Kind::Number, _)] | [(_, Kind::Number, _), (_, _, "."), (_, Kind::Number, _)] => true,
        [(_, Kind::Word, value)] => is(value, &["true", "false"]),
        _ => false,
    };
    is(name, &["coalesce", "ifnull"]) && literal
}

/// What `tokens` cast, and the type they cast it to: `CAST(x AS type)` or `x::type`, with the type's modifiers.
fn cast<'a, 't>(tokens: &'a [Leveled<'t>]) -> Option<(&'a [Leveled<'t>], String)> {
    let (operand, ty) = match tokens {
        [(_, _, word), tail @ ..] if is(word, &["cast"]) => {
            let (inside, []) = parenthesised(tail)? else {
                return None;
            };
            let at = inside
                .iter()
                .rposition(|&(d, _, t)| d == tokens[0].0 + 1 && is(t, &["as"]))?;
            (&inside[..at], &inside[at + 1..])
        }
        _ => {
            let at = tokens
                .windows(2)
                .rposition(|w| w[0].0 == tokens[0].0 && w[0].2 == ":" && w[1].2 == ":")?;
            (&tokens[..at], &tokens[at + 2..])
        }
    };
    let names_type = |&(_, kind, t): &Leveled| {
        is_name(kind) || kind == Kind::Number || matches!(t, "." | "(" | ")" | "," | "[" | "]")
    };
    if ty.is_empty() || !ty.iter().all(names_type) {
        return None;
    }
    Some((operand, ty.iter().map(|t| t.2).collect::<Vec<_>>().join(" ")))
}
