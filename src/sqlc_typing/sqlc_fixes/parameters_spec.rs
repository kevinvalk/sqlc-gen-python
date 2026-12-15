use super::*;
use crate::api::fixtures::authors::{of_authors, param, query};
use crate::api::fixtures::{column, error_of};

fn check_parameters(engine: Engine, query: &plugin::Query) -> Result<()> {
    super::check_parameters(&engine.scan(&query.text), query)
}

fn compared(sql: &str) -> Vec<(i32, String)> {
    let statement = Engine::PostgreSql.scan(sql);
    row_parameters(&leveled(&statement.code), &statement.placeholders)
}

#[test]
fn a_missing_parameter_type_cannot_turn_a_scalar_bind_into_a_slice() {
    let scalar = plugin::Column {
        is_named_param: true,
        ..column("ids", "any", false)
    };
    let slice = plugin::Column {
        is_named_param: true,
        is_sqlc_slice: true,
        ..column("ids", "int", true)
    };
    for (first, second) in [(&scalar, &slice), (&slice, &scalar)] {
        let query = plugin::Query {
            params: vec![param(1, first.clone()), param(2, second.clone())],
            ..Default::default()
        };
        assert!(
            error_of(parameter_columns(&Engine::MySql.scan(&query.text), &query))
                .contains("both a scalar and a sqlc.slice")
        );
    }
}

#[test]
fn postgres_expression_names_have_no_special_meaning_on_mysql_or_sqlite() {
    let query = plugin::Query {
        params: vec![param(
            1,
            plugin::Column {
                is_named_param: true,
                ..column("pg_catalog_id", "integer", true)
            },
        )],
        ..Default::default()
    };
    for engine in [Engine::MySql, Engine::Sqlite] {
        assert_eq!(
            parameter_columns(&engine.scan(&query.text), &query).unwrap()[0].name,
            "pg_catalog_id"
        );
    }
}

#[test]
fn a_row_comparison_refuses_a_parameter_that_sqlc_typed_by_another_column() {
    let wrong = || {
        param(
            2,
            of_authors(plugin::Column {
                original_name: "name".into(),
                ..column("before", "text", true)
            }),
        )
    };
    let run = |right: &str| {
        let query = plugin::Query {
            params: vec![param(1, column("name", "text", true)), wrong()],
            ..query(
                ":exec",
                &format!("DELETE FROM authors WHERE (name, id) < ($1, {right})"),
            )
        };
        check_parameters(Engine::PostgreSql, &query)
    };
    assert!(error_of(run("$2")).contains("sqlc typed it by \"name\""));
    run("$2::bigint").unwrap();
}

#[test]
fn a_parameter_that_a_case_compares_or_tests_needs_its_own_type() {
    // What sqlc sends for each parameter of `SET value = CASE ...`, on every engine
    let value = || plugin::Column {
        original_name: "value".into(),
        table: Some(plugin::Identifier {
            name: "testing".into(),
            ..Default::default()
        }),
        ..column("value", "text", false)
    };
    let check = |engine: Engine, sql: &str, parameters: Vec<plugin::Parameter>| {
        check_parameters(
            engine,
            &plugin::Query {
                params: parameters,
                ..query(":exec", &format!("UPDATE testing SET {sql} END"))
            },
        )
    };
    for (engine, sql, refused) in [
        (
            Engine::PostgreSql,
            "value = CASE $1 WHEN true THEN 'Hello' ELSE value",
            "$1",
        ),
        (
            Engine::PostgreSql,
            "value = CASE ($1) WHEN true THEN 'Hello' ELSE value",
            "$1",
        ),
        (Engine::PostgreSql, "value = CASE n WHEN $1 THEN 'x' ELSE value", "$1"),
        (
            Engine::MySql,
            "value = CASE ? WHEN true THEN 'Hello' ELSE value",
            "? #1",
        ),
        (Engine::MySql, "value = CASE WHEN ? THEN 'Hello' ELSE value", "? #1"),
        (
            Engine::Sqlite,
            "value = CASE ?1 WHEN true THEN 'Hello' ELSE value",
            "?1",
        ),
        // A condition of several, which tests each as a bool
        (Engine::PostgreSql, "value = CASE WHEN NOT $1 THEN 'x' ELSE value", "$1"),
        (
            Engine::PostgreSql,
            "value = CASE WHEN $1 AND flag THEN 'x' ELSE value",
            "$1",
        ),
        (
            Engine::PostgreSql,
            "value = CASE WHEN flag OR $1 THEN 'x' ELSE value",
            "$1",
        ),
        (
            Engine::PostgreSql,
            "value = CASE WHEN $1 IS TRUE THEN 'x' ELSE value",
            "$1",
        ),
        (
            Engine::PostgreSql,
            "value = CASE WHEN $1 IS NOT FALSE THEN 'x' ELSE value",
            "$1",
        ),
        (
            Engine::PostgreSql,
            "value = CASE WHEN coalesce($1, false) THEN 'x' ELSE value",
            "$1",
        ),
        (
            Engine::PostgreSql,
            "value = CASE WHEN (NOT $1 OR flag) THEN 'x' ELSE value",
            "$1",
        ),
        (
            Engine::PostgreSql,
            "value = CASE WHEN n BETWEEN 1 AND 2 AND $1 THEN 'x' ELSE value",
            "$1",
        ),
        (
            Engine::MySql,
            "value = CASE WHEN ? AND flag THEN 'x' ELSE value",
            "? #1",
        ),
        (Engine::MySql, "value = CASE WHEN flag OR ? THEN 'x' ELSE value", "? #1"),
        (Engine::Sqlite, "value = CASE WHEN NOT ?1 THEN 'x' ELSE value", "?1"),
    ] {
        let error = error_of(check(engine, sql, vec![param(1, value())]));
        assert!(
            error.contains(&format!(
                "parameter {refused} was given the type of its CASE, text, but the CASE compares or tests it"
            )),
            "{engine:?}: {sql}: {error}"
        );
    }
    // A bare `?` binds the parameter after the largest before it
    let error = error_of(check(
        Engine::Sqlite,
        "id = ?, value = CASE ? WHEN 1 THEN 'one' ELSE value",
        vec![param(1, column("id", "INTEGER", true)), param(2, value())],
    ));
    assert!(error.contains("parameter ?2 was given"), "{error}");

    // Where the `CASE` is given to no column, sqlc types the parameter by the cast of the `CASE`, and where there is no
    // cast either it guesses, which the error about a guess reports
    for (engine, sql, typed, refused) in [
        (
            Engine::PostgreSql,
            "SELECT CASE WHEN NOT $1 THEN label ELSE 'y' END::text AS v FROM t",
            "text",
            "$1",
        ),
        (
            Engine::MySql,
            "SELECT CAST(CASE WHEN ? THEN 1 ELSE 0 END AS SIGNED) AS v FROM t",
            "bigint signed",
            "? #1",
        ),
        (
            Engine::Sqlite,
            "SELECT CAST(CASE WHEN NOT ?1 THEN label ELSE 'y' END AS TEXT) AS v FROM t",
            "text",
            "?1",
        ),
    ] {
        let query = plugin::Query {
            params: vec![param(1, column("", typed, true))],
            ..query(":many", sql)
        };
        let error = error_of(check_parameters(engine, &query));
        assert!(
            error.contains(&format!("parameter {refused} was given the type of its CASE")),
            "{engine:?}: {sql}: {error}"
        );
    }
    let guessed = plugin::Query {
        params: vec![param(1, column("", "any", false))],
        ..query(
            ":many",
            "SELECT id FROM t WHERE CASE WHEN NOT $1 THEN flag ELSE true END",
        )
    };
    check_parameters(Engine::PostgreSql, &guessed).unwrap();

    // What a branch gives is a value of the column, a cast gives a parameter a type of its own, and so does a
    // comparison in a condition, which sqlc types by the other operand. A test for NULL takes a value of any type.
    for (engine, sql) in [
        (Engine::PostgreSql, "value = CASE n WHEN 1 THEN $1 ELSE value"),
        (
            Engine::PostgreSql,
            "value = CASE $1::bool WHEN true THEN 'Hello' ELSE value",
        ),
        (
            Engine::MySql,
            "value = CASE CAST(? AS SIGNED) WHEN 1 THEN 'Hello' ELSE value",
        ),
        (Engine::Sqlite, "value = CASE WHEN ?1 = value THEN 'Hello' ELSE value"),
        (Engine::PostgreSql, "value = CASE WHEN n = $1 THEN 'x' ELSE value"),
        (
            Engine::PostgreSql,
            "value = CASE WHEN n > $1 AND flag THEN 'x' ELSE value",
        ),
        (
            Engine::PostgreSql,
            "value = CASE WHEN n IN ($1, $2) THEN 'x' ELSE value",
        ),
        (
            Engine::PostgreSql,
            "value = CASE WHEN n BETWEEN $1 AND $2 THEN 'x' ELSE value",
        ),
        (
            Engine::PostgreSql,
            "value = CASE WHEN coalesce($1, n) > 3 THEN 'x' ELSE value",
        ),
        (Engine::PostgreSql, "value = CASE WHEN $1 IS NULL THEN 'x' ELSE value"),
        (Engine::PostgreSql, "value = CASE WHEN n > 1 THEN NOT $1 ELSE value"),
        (Engine::MySql, "value = CASE WHEN n BETWEEN ? AND ? THEN 'x' ELSE value"),
    ] {
        let parameters = (1..=engine.scan(sql).placeholders.len()).map(|number| param(number as i32, value()));
        check(engine, sql, parameters.collect()).unwrap_or_else(|error| panic!("{engine:?}: {sql}: {error}"));
    }

    // sqlc's MySQL reads no parameter in `NOT ?`, so that the first it reports is the next placeholder's, and we leave
    // that to the check that each placeholder has its own
    let query = plugin::Query {
        params: vec![param(1, of_authors(column("id", "bigint", true)))],
        ..query(
            ":exec",
            "UPDATE authors SET bio = CASE WHEN NOT ? THEN 'x' ELSE bio END WHERE id = ?",
        )
    };
    check_parameters(Engine::MySql, &query).unwrap();
}

#[test]
fn a_case_parameter_already_of_the_type_its_case_tests_or_compares_it_as_is_right() {
    // sqlc types the parameter by the column, `SET flag = CASE ...` or `SET label = CASE ...`, as it reports
    let set = |engine: Engine, sql: &str, data_type: &str| {
        let column = plugin::Column {
            table: Some(plugin::Identifier {
                name: "t".into(),
                ..Default::default()
            }),
            ..column("c", data_type, false)
        };
        check_parameters(
            engine,
            &plugin::Query {
                params: vec![param(1, column)],
                ..query(":exec", &format!("UPDATE t SET {sql} END"))
            },
        )
    };
    // A searched `CASE` tests a bool, and PostgreSQL types the operand of a simple one `text`, which compares with a
    // string as a string on every engine
    for (engine, sql, data_type) in [
        (Engine::PostgreSql, "flag = CASE WHEN $1 THEN true ELSE flag", "bool"),
        (
            Engine::PostgreSql,
            "flag = CASE WHEN NOT $1 THEN true ELSE flag",
            "bool",
        ),
        (Engine::Sqlite, "flag = CASE WHEN ? THEN 1 ELSE flag", "BOOLEAN"),
        (
            Engine::PostgreSql,
            "label = CASE $1 WHEN 'a' THEN 'x' WHEN 'b' THEN 'y' ELSE label",
            "text",
        ),
        (Engine::MySql, "label = CASE ? WHEN 'a' THEN 'x' ELSE label", "varchar"),
    ] {
        set(engine, sql, data_type).unwrap_or_else(|error| panic!("{engine:?}: {sql}: {error}"));
    }
    // A string compared with a number, a value a simple `CASE` compares with its operand, which takes the operand's
    // type, and an operand compared with what we cannot tell the type of
    for (sql, data_type) in [
        ("label = CASE $1 WHEN 1 THEN 'x' ELSE label", "text"),
        ("flag = CASE n WHEN $1 THEN true ELSE flag", "bool"),
        ("label = CASE $1 WHEN other THEN 'x' ELSE label", "text"),
        ("label = CASE WHEN $1 THEN 'x' ELSE label", "text"),
    ] {
        let error = error_of(set(Engine::PostgreSql, sql, data_type));
        assert!(error.contains("but the CASE compares or tests it"), "{sql}: {error}");
    }
}

#[test]
fn a_postgres_parameter_needs_its_own_type_when_its_operand_differs() {
    for (comparison, ty) in [
        ("issued + $1", "date"),
        ("starts_at - $1", "timetz"),
        ("issued::date = $1", "timestamp"),
        ("CAST(issued AS date) = $1", "timestamp"),
        ("settings ? $1", "jsonb"),
        ("tags[$1]", "text"),
    ] {
        let column = of_authors(plugin::Column {
            is_array: comparison.starts_with("tags"),
            ..column("p", ty, true)
        });
        let check = |sql: &str| {
            check_parameters(
                Engine::PostgreSql,
                &plugin::Query {
                    params: vec![param(1, column.clone())],
                    ..query(":many", sql)
                },
            )
        };
        assert!(error_of(check(comparison)).contains("explicitly cast"), "{comparison}");
        check(&comparison.replace("$1", "$1::int")).unwrap();
    }
}

#[test]
fn a_postgres_parameter_is_not_typed_by_a_column_inside_what_it_is_held_against() {
    // sqlc types `$1` by the first column in the other operand, whatever that operand is
    for (comparison, ty, is_array, reason) in [
        ("id = ANY($1)", "pg_catalog.int8", false, "take an array"),
        ("$1 = ANY(tags)", "text", true, "each element"),
        ("$1 > ALL (tags)", "text", true, "each element"),
        ("tags[1] = $1", "text", true, "one element"),
        ("tags @> ARRAY[$1, 'x']", "text", true, "ARRAY[...]"),
        ("tags[$1 : 2] = '{}'", "text", true, "subscript takes an integer"),
        ("settings ->> 'email' = $1", "jsonb", false, "give text"),
        ("$1 = settings #>> '{a,b}'", "jsonb", false, "give text"),
        ("settings - $1 = '{}'", "jsonb", false, "a key, a path or a jsonpath"),
        ("length(name) > $1", "text", false, "a function's result"),
        ("lower(span) = $1", "int4range", false, "a function's result"),
        ("max(length(name)) > $1", "text", false, "a function's result"),
        ("date(issued) = $1", "timestamp", false, "a function's result"),
        (
            "issued::date IN ($1)",
            "timestamp",
            false,
            "casts the column to another type",
        ),
        (
            "(n::text) LIKE $1",
            "pg_catalog.int4",
            false,
            "casts the column to another type",
        ),
        (
            "n::double precision = $1",
            "pg_catalog.int4",
            false,
            "casts the column to another type",
        ),
        (
            "current_date - born > $1",
            "date",
            false,
            "arithmetic gives another type",
        ),
    ] {
        let column = of_authors(plugin::Column {
            is_array,
            ..column("p", ty, true)
        });
        let check = |sql: &str| {
            let sql = format!("SELECT id FROM authors WHERE {sql}");
            check_parameters(
                Engine::PostgreSql,
                &plugin::Query {
                    params: vec![param(1, column.clone())],
                    ..query(":many", &sql)
                },
            )
        };
        assert!(error_of(check(comparison)).contains(reason), "{comparison}");
        check(&comparison.replace("$1", "$1::text")).unwrap();
    }

    // The column itself, a function that keeps its type, or a cast to the type it has
    for (comparison, ty) in [
        ("name = $1", "text"),
        ("lower(name) = $1", "text"),
        ("max(n) < $1", "pg_catalog.int4"),
        ("coalesce(nick, name) LIKE $1", "text"),
        ("n::int4 = $1", "pg_catalog.int4"),
        ("id IN ($1)", "pg_catalog.int8"),
        ("tags = $1", "text"),
    ] {
        let column = of_authors(plugin::Column {
            is_array: comparison.starts_with("tags"),
            ..column("p", ty, true)
        });
        let sql = format!("SELECT id FROM authors WHERE {comparison}");
        check_parameters(
            Engine::PostgreSql,
            &plugin::Query {
                params: vec![param(1, column)],
                ..query(":many", &sql)
            },
        )
        .unwrap_or_else(|error| panic!("{comparison}: {error}"));
    }
}

#[test]
fn row_comparisons_pair_each_uncast_placeholder_with_its_own_column() {
    for sql in [
        "SELECT * FROM t WHERE (t.at, t.\"ID\") < ($1, $2)",
        "SELECT * FROM t WHERE RoW($1, $2) >= rOw(t.at, t.\"ID\")",
    ] {
        assert_eq!(compared(sql), [(1, "at".into()), (2, "ID".into())]);
    }
    assert_eq!(
        compared("SELECT * FROM t WHERE (at, id) < ($1, $2::uuid)"),
        [(1, "at".into())]
    );
    assert!(compared("SELECT make_pair(at, id) = ($1, $2) FROM t").is_empty());
}
