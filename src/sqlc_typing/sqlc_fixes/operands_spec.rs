use super::*;
use crate::api::fixtures::authors::{param, query};
use crate::api::fixtures::{column, error_of, public, table};
use crate::sqlc_typing::parameters;

/// A table with a column of each kind that an operand can mix, of the engine's own types.
fn catalog(engine: Engine) -> plugin::Catalog {
    let types: &[(&str, &str)] = match engine {
        Engine::PostgreSql => &[
            ("id", "pg_catalog.int8"),
            ("quantity", "pg_catalog.int4"),
            ("price", "pg_catalog.numeric"),
            ("rate", "pg_catalog.float8"),
            ("name", "text"),
            ("code", "pg_catalog.varchar"),
            ("state", "item_state"),
            ("born", "timestamptz"),
            ("local", "timestamp"),
            ("day", "date"),
            ("opens", "pg_catalog.timetz"),
            ("lasts", "pg_catalog.interval"),
            ("settings", "jsonb"),
            ("span", "int4range"),
            ("flag", "pg_catalog.bool"),
            ("limit", "pg_catalog.numeric"),
        ],
        Engine::MySql => &[
            ("id", "bigint"),
            ("quantity", "int"),
            ("price", "decimal"),
            ("rate", "double"),
            ("name", "varchar"),
            ("born", "datetime"),
            ("day", "date"),
            ("flag", "bool"),
            ("settings", "json"),
        ],
        Engine::Sqlite => &[
            ("id", "INTEGER"),
            ("quantity", "BIGINT"),
            ("rate", "REAL"),
            ("name", "VARCHAR(20)"),
            ("born", "TEXT"),
            ("settings", "TEXT"),
        ],
    };
    let mut columns: Vec<_> = types.iter().map(|(name, ty)| column(name, ty, true)).collect();
    if engine == Engine::PostgreSql {
        columns.push(plugin::Column {
            is_array: true,
            ..column("tags", "text", true)
        });
    }
    let other = vec![column("rate", "text", true), column("sold", "date", true)];
    plugin::Catalog {
        default_schema: "public".into(),
        schemas: public(vec![table("item", columns), table("other", other)]),
        ..Default::default()
    }
}

/// What sqlc sends for a parameter that it typed by the column `name` of `item`.
fn typed_by(engine: Engine, name: &str) -> plugin::Column {
    let catalog = catalog(engine);
    let own = (catalog.table("", "item").unwrap().columns.iter()).find(|own| own.name == name);
    plugin::Column {
        original_name: name.into(),
        table: Some(plugin::Identifier {
            name: "item".into(),
            ..Default::default()
        }),
        ..own.unwrap().clone()
    }
}

/// Checks a comparison in a query of `item i`, whose parameters sqlc reported as `column`.
fn check_column(engine: Engine, comparison: &str, column: &plugin::Column) -> Result<()> {
    let text = format!("SELECT i.id FROM item AS i JOIN other o ON true WHERE {comparison}");
    let statement = engine.scan(&text);
    let query = plugin::Query {
        params: (statement.placeholders.iter())
            .map(|&(_, number)| param(number, column.clone()))
            .collect(),
        ..query(":many", &text)
    };
    parameters(&statement, &catalog(engine), &query).map(drop)
}

fn check_comparison(engine: Engine, comparison: &str, typed: &str) -> Result<()> {
    check_column(engine, comparison, &typed_by(engine, typed))
}

fn refuses(engine: Engine, cases: &[(&str, &str, &str)]) {
    for (comparison, typed, reason) in cases {
        let Err(error) = check_comparison(engine, comparison, typed) else {
            panic!("{engine:?}: {comparison} is accepted");
        };
        let error = format!("{error:#}");
        assert!(
            error.contains(&format!("{reason}; cast the parameter")),
            "{engine:?}: {comparison}: {error}"
        );
    }
}

fn accepts(engine: Engine, cases: &[(&str, &str)]) {
    for (comparison, typed) in cases {
        check_comparison(engine, comparison, typed).unwrap_or_else(|error| panic!("{engine:?}: {comparison}: {error}"));
    }
}

const UNKNOWN: &str = "we cannot tell the type of what it is used with";

#[test]
fn a_parameter_has_the_type_of_the_operand_it_is_compared_with_and_not_of_a_column_in_it() {
    refuses(
        Engine::PostgreSql,
        &[
            // A cast
            ("born::date = $1", "born", "used with date"),
            ("$1 <= CAST(born AS date)", "born", "used with date"),
            ("quantity::double precision = $1", "quantity", "used with float8"),
            ("date(born) = $1", "born", "used with date"),
            ("born::timestamp = $1", "born", "used with timestamp"),
            (
                "born::timestamp(3) without time zone = $1",
                "born",
                "used with timestamp",
            ),
            ("state::text = $1", "state", "used with text"),
            ("(price::int) * quantity > $1", "price", "used with int4"),
            ("quantity::numeric(10, 2) * 2 > $1", "quantity", "used with numeric"),
            // Arithmetic, of the widest number in it
            ("quantity * price > $1", "quantity", "used with numeric"),
            ("quantity * 1.5 > $1", "quantity", "used with numeric"),
            ("i.quantity * i.limit > $1", "quantity", "used with numeric"),
            ("i.price * i.rate > $1", "price", "used with float8"),
            ("quantity ^ 2 > $1", "quantity", "used with float8"),
            ("born - local > $1", "born", UNKNOWN),
            ("day + interval '1 day' > $1", "day", UNKNOWN),
            ("current_date - day > $1", "day", UNKNOWN),
            ("quantity * i.missing > $1", "quantity", UNKNOWN),
            ("o.rate * quantity > $1", "quantity", UNKNOWN),
            // What is true or false
            ("$1 IN (quantity, price)", "quantity", "used with numeric"),
            ("(name IS NULL) = $1", "name", "used with bool"),
            ("$1 = (quantity > 3 AND flag)", "quantity", "used with bool"),
            ("(tags @> '{a}') = $1", "tags", "used with bool"),
            // One of several values
            ("coalesce(quantity, price) > $1", "quantity", "used with numeric"),
            (
                "price < coalesce($1, quantity * price)",
                "quantity",
                "used with numeric",
            ),
            ("born::date = coalesce($1, NULL, born::date)", "born", "used with date"),
            ("greatest(born, local) > $1", "born", UNKNOWN),
            (
                "CASE WHEN name = 'a' THEN price ELSE 0 END > $1",
                "name",
                "used with numeric",
            ),
            (
                "$1 = CASE name WHEN 'a' THEN 1 ELSE quantity END",
                "name",
                "used with int4",
            ),
            // A function of another type, or one whose type we do not know
            ("length(name) > $1", "name", "used with int4"),
            ("lower(span) = $1", "span", "used with text"),
            ("max(age(born)) > $1", "born", UNKNOWN),
            ("max(born::date) = $1", "born", "used with date"),
            ("sum(quantity * price) > $1", "quantity", "used with numeric"),
            ("round(quantity) > $1", "quantity", UNKNOWN),
            ("count(quantity) > $1", "quantity", UNKNOWN),
            ("count(*) FILTER (WHERE name = 'sold') > $1", "name", UNKNOWN),
            // An element, a member, a subquery
            (
                "tags[1] = $1",
                "tags",
                "typed by its column as text[], but it is used with text",
            ),
            ("$1 = ANY(tags)", "tags", "used with text"),
            ("$1 > ALL (tags)", "tags", "used with text"),
            ("settings ->> 'email' = $1", "settings", "used with text"),
            ("$1 = settings #>> '{a,b}'", "settings", "used with text"),
            (
                "(SELECT max(price) AS top FROM item) > $1",
                "quantity",
                "used with numeric",
            ),
            ("(SELECT count(*) FROM item WHERE name = 'x') > $1", "name", UNKNOWN),
            ("(SELECT id FROM item UNION SELECT 1.5) > $1", "id", UNKNOWN),
        ],
    );
    refuses(
        Engine::MySql,
        &[
            ("year(born) = ?", "born", UNKNOWN),
            ("? < date(born)", "born", "used with date"),
            ("CAST(born AS DATE) = ?", "born", "used with date"),
            ("CAST(name AS SIGNED) = ?", "name", "used with bigint"),
            ("length(name) <=> ?", "name", "used with integer"),
            ("quantity / 2 > ?", "quantity", "used with decimal"),
            ("(name || 'x') = ?", "name", "used with bool"),
            ("name IS NULL = ?", "name", "used with bool"),
            ("quantity / 2 > ? || flag", "quantity", "used with decimal"),
            ("flag && date(born) = ?", "born", "used with date"),
            ("day + INTERVAL 7 HOUR > ?", "day", UNKNOWN),
            ("name IS NOT NULL = ?", "name", "used with bool"),
        ],
    );
    refuses(
        Engine::Sqlite,
        &[
            ("julianday(name) - julianday(born) > ?", "name", UNKNOWN),
            ("length(name) IS ?", "name", "used with integer"),
            ("quantity & 0x1e = ?", "name", "used with BIGINT"),
            ("CAST(name AS INTEGER) = ?", "name", "used with integer"),
            ("quantity * 1.5 = ?", "quantity", "used with real"),
            ("sum(name) > ?", "name", UNKNOWN),
            // SQLite gives the value itself, a number too
            ("settings ->> '$.age' = ?", "settings", UNKNOWN),
        ],
    );
}

#[test]
fn a_parameter_compared_with_the_type_of_its_column_is_right() {
    accepts(
        Engine::PostgreSql,
        &[
            ("name = $1", "name"),
            ("tags = $1", "tags"),
            ("i.lasts = $1", "lasts"),
            ("lower(name) = $1", "name"),
            ("name::varchar(20) = $1", "name"),
            ("name || ' ' || code = $1", "name"),
            ("name COLLATE \"C\" > $1", "name"),
            ("quantity::int4 = $1", "quantity"),
            ("date(day) = $1", "day"),
            ("quantity % 2 = $1", "quantity"),
            ("price * (1 - quantity) > $1", "price"),
            ("i.rate * price > $1", "rate"),
            ("-price < $1", "price"),
            ("lasts + lasts > $1", "lasts"),
            ("born + interval '1 day' > $1", "born"),
            ("born - $1::int * interval '1 day' > $2", "born"),
            ("date_trunc('day', born) = $1", "born"),
            ("max(quantity) < $1", "quantity"),
            ("coalesce(name, code, 'none') = $1", "name"),
            ("nullif(state, 'sold') = $1", "state"),
            ("round(price, 2) = $1", "price"),
            ("sum(price)::numeric(10, 2) > $1", "price"),
            ("sum(price) FILTER (WHERE quantity IN (1, 2)) > $1", "price"),
            ("CASE WHEN price > 3 THEN price ELSE 0 END > $1", "price"),
            ("settings -> 'a' = $1", "settings"),
            ("(SELECT DISTINCT price FROM item WHERE name = 'x') > $1", "price"),
            ("(name IS NULL OR flag) = $1", "flag"),
            ("$1 IS NULL OR name = $1", "name"),
            ("name = coalesce($1, name)", "name"),
            ("price > coalesce($1, 0)", "price"),
            ("coalesce(born, now()) > $1", "born"),
            ("$1 IN (name, code, 'none')", "name"),
            ("id IN (SELECT $1 FROM generate_series(1, 3))", "quantity"),
            ("true UNION ALL (SELECT id FROM item LIMIT $1)", "quantity"),
        ],
    );
    accepts(
        Engine::MySql,
        &[
            ("sum(price * (1 - quantity)) > ?", "price"),
            ("sum(quantity) > ?", "quantity"),
            ("lower(trim(name)) = ?", "name"),
            ("left(name, instr(name, ' ') - 1) = ?", "name"),
            ("CAST(name AS CHAR) = ?", "name"),
            ("CAST(quantity AS SIGNED) - CAST(id AS SIGNED) > ?", "quantity"),
            ("born + INTERVAL 1 DAY > ?", "born"),
            ("day + INTERVAL 7 DAY > ?", "day"),
            ("date_sub(day, INTERVAL quantity MONTH) > ?", "day"),
            ("coalesce(born, now()) > ?", "born"),
            ("mod(id, 10) = ?", "id"),
            ("id DIV 10 = ?", "id"),
            ("if(price > 0, price, 0) > ?", "price"),
            ("json_extract(settings, '$.a') = ?", "settings"),
            ("flag && name = ?", "name"),
            ("flag XOR name = ?", "name"),
            ("true ON DUPLICATE KEY UPDATE quantity = ?", "quantity"),
            ("(quantity IS NULL) < ?", "quantity"),
            ("date_add(born, INTERVAL 1 DAY) > ?", "born"),
            ("settings ->> '$.a' = ?", "settings"),
        ],
    );
    accepts(
        Engine::Sqlite,
        &[
            ("date(born) = ?", "born"),
            ("ifnull(max(id), 0) >= ?", "id"),
            ("CAST(id AS INTEGER) == ?", "quantity"),
            ("name || born = ?", "name"),
            ("name = ? COLLATE NOCASE", "name"),
        ],
    );
}

#[test]
fn each_way_to_compare_a_parameter_reads_the_operand() {
    for comparison in [
        "length(name) <> $1",
        "$1 IS DISTINCT FROM length(name)",
        "length(name) IS NOT DISTINCT FROM $1",
        "flag OR NOT $1 = length(name)",
        "length(name) NOT IN ($1)",
        "length(name) IN (5, $1)",
        "length(name) BETWEEN 1 AND $1",
        "flag AND length(name) NOT BETWEEN ($1) AND 9",
        "length(name) BETWEEN SYMMETRIC 9 AND $1",
        "$1::int IS NULL OR length(name) = ($1)",
    ] {
        refuses(Engine::PostgreSql, &[(comparison, "name", "used with int4")]);
        accepts(
            Engine::PostgreSql,
            &[(&comparison.replace("$1", "$1::int") as &str, "name")],
        );
    }
    refuses(
        Engine::PostgreSql,
        &[("quantity::text LIKE $1", "quantity", "a pattern is text")],
    );
    refuses(Engine::MySql, &[("born NOT LIKE ?", "born", "a pattern is text")]);
    accepts(Engine::MySql, &[("name LIKE ?", "name")]);
}

#[test]
fn a_parameter_in_a_calculation_has_the_type_of_what_it_is_calculated_with() {
    refuses(
        Engine::PostgreSql,
        &[
            ("quantity * price * $1 > 5", "quantity", "used with numeric"),
            (
                "price > quantity + quantity * i.rate - $1",
                "quantity",
                "used with float8",
            ),
            ("$1 * coalesce(price, 0) > 5", "quantity", "used with numeric"),
            ("born::date - $1 > 5", "born", "used with date"),
            ("quantity || $1 = 'a'", "quantity", "|| joins texts"),
        ],
    );
    refuses(
        Engine::Sqlite,
        &[("unixepoch(born) + ? < unixepoch('now')", "born", "used with integer")],
    );
    accepts(
        Engine::PostgreSql,
        &[
            ("price > $1 * quantity", "quantity"),
            ("quantity * $1 > price", "quantity"),
            // PostgreSQL types it by what the one operator takes, before the wider number
            ("price + quantity * $1 > 5", "quantity"),
            ("$1 + quantity + price > 5", "quantity"),
            ("$1 * quantity * price > 5", "quantity"),
            ("$1 + quantity * price > 5", "price"),
            ("quantity > (-$1)", "quantity"),
            ("tags || $1 = tags", "tags"),
        ],
    );
}

#[test]
fn a_parameter_in_a_row_has_the_type_of_what_stands_in_its_place() {
    // sqlc types each by the first column of the row
    for row in [
        "(i.name, i.\"id\") < ('a', $1)",
        "RoW('a', $1) >= rOw(name, id)",
        "((name, (id))) > (('a', ($1)))",
        "(name, id) IS NOT DISTINCT FROM ('a', $1)",
        "flag AND (name, id) IN (('a', 1), ROW('b', $1)) AND flag",
        "(name, id) NOT BETWEEN ('a', 1) AND ('b', $1)",
        "(name, id) = ('a', coalesce($1, 0))",
    ] {
        refuses(Engine::PostgreSql, &[(row, "name", "used with int8")]);
        accepts(
            Engine::PostgreSql,
            &[
                (row, "id"),
                (&row.replace("$1", "$1::int8") as &str, "name"),
                // One type in Python
                (&row.replace("name", "quantity") as &str, "quantity"),
            ],
        );
    }
    refuses(
        Engine::PostgreSql,
        &[
            ("(born, lower(name)) = ($1::timestamptz, $2)", "born", "used with text"),
            ("(born, local) > (now(), $1)", "born", "used with timestamp"),
            ("(quantity, missing) > (1, $1)", "quantity", UNKNOWN),
        ],
    );
    accepts(
        Engine::PostgreSql,
        &[
            ("make_pair(name, id) = ('a', $1)", "name"),
            ("(name, id) IN (SELECT code, id FROM item WHERE name = $1)", "name"),
        ],
    );

    refuses(
        Engine::Sqlite,
        &[
            ("(name, id) IS ('a', ?)", "name", "used with INTEGER"),
            // The rest of `UPDATE item SET (name, id) = ('a', ?)`
            (
                "true UNION UPDATE item SET (name, id) = ('a', ?)",
                "name",
                "used with INTEGER",
            ),
        ],
    );
}

#[test]
fn an_assignment_compares_nothing() {
    let assigns = |comparison: &str| format!("true ON DUPLICATE KEY UPDATE id = 1, flag = {comparison}");
    refuses(
        Engine::MySql,
        &[(&assigns("quantity / 2 > ?"), "quantity", "used with decimal")],
    );
    accepts(Engine::MySql, &[(&assigns("born > ?"), "born")]);
}

#[test]
fn the_error_casts_the_parameter_as_the_query_names_it() {
    let hint = |engine: Engine, comparison: &str, name: &str| {
        let column = plugin::Column {
            name: name.into(),
            is_named_param: !name.is_empty(),
            ..typed_by(engine, "quantity")
        };
        let error = error_of(check_column(engine, comparison, &column));
        error.rsplit("; ").next().unwrap().to_string()
    };
    for (engine, comparison, name, expected) in [
        (Engine::PostgreSql, "quantity * price > $1", "", "$1::numeric"),
        (
            Engine::PostgreSql,
            "quantity * price > $1",
            "least",
            "@least::numeric, or sqlc.narg('least')::numeric if it can be NULL",
        ),
        (Engine::PostgreSql, "quantity = ANY($1)", "", "$1::<type>[]"),
        (Engine::PostgreSql, "age(born) > $1", "", "$1::<type>"),
        // A bare DECIMAL rounds to an integer!
        (
            Engine::MySql,
            "quantity * price > ?",
            "least",
            "CAST(sqlc.arg(least) AS DECIMAL(<precision>, <scale>)), or CAST(sqlc.narg('least') AS \
             DECIMAL(<precision>, <scale>)) if it can be NULL",
        ),
        (Engine::Sqlite, "quantity * i.rate > ?1", "", "CAST(?1 AS REAL)"),
    ] {
        assert_eq!(
            hint(engine, comparison, name),
            format!("cast the parameter at its use, as {expected}")
        );
    }
}

#[test]
fn a_deep_operand_does_not_overflow_the_stack() {
    let deep = format!("{}name{} = $1", "lower(".repeat(20_000), ")".repeat(20_000));
    refuses(Engine::PostgreSql, &[(&deep, "name", UNKNOWN)]);
}

#[test]
fn an_operator_that_takes_another_type_needs_a_cast() {
    refuses(
        Engine::PostgreSql,
        &[
            ("day + $1 > day", "day", "a different operand type"),
            ("opens - $1 > opens", "opens", "takes an interval"),
            ("id = ANY($1)", "id", "take an array"),
            (
                "tags @> ARRAY[$1, 'x']",
                "tags",
                "ARRAY[...] takes the elements of the array",
            ),
            ("tags[$1 : 2] = '{}'", "tags", "an array subscript takes an integer"),
            ("settings ? $1", "settings", "a JSON lookup takes a key, index or path"),
            ("settings - $1 = '{}'", "settings", "takes a key, a path or a jsonpath"),
        ],
    );
}

#[test]
fn a_function_of_several_types_does_not_type_its_parameter() {
    // sqlc reports the first by name of the types the function takes, and no column
    let check = |sql: &str, ty: &str| {
        let query = plugin::Query {
            params: vec![param(1, column("p", ty, true))],
            ..query(":many", &format!("SELECT id FROM item WHERE {sql}"))
        };
        let statement = Engine::PostgreSql.scan(&query.text);
        parameters(&statement, &plugin::Catalog::default(), &query).map(drop)
    };
    for (sql, ty) in [
        ("name = md5($1)", "bytea"),
        ("trim(both $1 from name) = 'x'", "bytea"),
        ("name LIKE $1 ESCAPE '!'", "bytea"),
        ("name LIKE 'a!%' ESCAPE $1", "bytea"),
        ("body @@ to_tsvector($1)", "json"),
        ("extract(year FROM $1) = 2024", "date"),
    ] {
        let error = error_of(check(sql, ty));
        assert!(
            error.contains(&format!("typed as {ty}, but its function takes other types as well")),
            "{sql}: {error}"
        );
        check(&sql.replace("$1", "$1::text"), "text").unwrap();
    }
    for (sql, ty) in [
        ("data = $1", "bytea"),
        ("encode($1, 'hex') = name", "bytea"),
        ("json_array_length($1) > 1", "json"),
        ("body @@ to_tsvector('english', $1)", "text"),
    ] {
        check(sql, ty).unwrap();
    }
}

#[test]
fn a_parameter_sqlc_took_from_an_operator_is_an_error() {
    let check = |comparison: &str, ty: &str, is_array| {
        let allowed = plugin::Column {
            is_array,
            is_named_param: true,
            ..column("allowed", ty, true)
        };
        let query = plugin::Query {
            params: vec![param(1, allowed)],
            ..query(":many", &format!("SELECT id FROM authors WHERE {comparison}"))
        };
        let statement = Engine::PostgreSql.scan(&query.text);
        parameters(&statement, &plugin::Catalog::default(), &query).map(drop)
    };
    // `tags <@allowed`, `span <@allowed` and `body @@allowed` as written
    for (comparison, ty, is_array, operator) in [
        ("tags <$1", "text", true, "<"),
        ("span <$1", "int4range", false, "<"),
        ("body @$1", "text", false, "@"),
        ("tags <$1::text[]", "text", true, "<"),
    ] {
        let error = error_of(check(comparison, ty, is_array));
        assert!(
            error.contains(&format!(
                "sqlc reads {operator}@allowed as {operator} and the parameter"
            )),
            "{comparison}: {error}"
        );
    }
    check("n <$1", "int4", false).unwrap();
    check("tags < $1", "text", true).unwrap();
    check("body @$1::text", "text", false).unwrap();
}
