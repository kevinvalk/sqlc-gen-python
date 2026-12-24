use super::*;
use crate::api::fixtures::authors::{of_authors, param, query};
use crate::api::fixtures::{column, error_of};
use crate::engine::Engine;

fn check_parameters(engine: Engine, query: &plugin::Query) -> Result<()> {
    parameters(&engine.scan(&query.text), &plugin::Catalog::default(), query).map(drop)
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
            error_of(parameters(
                &Engine::MySql.scan(&query.text),
                &plugin::Catalog::default(),
                &query
            ))
            .contains("both a scalar and a sqlc.slice")
        );
    }
}

#[test]
fn a_parameter_binds_its_own_placeholder_whatever_number_sqlc_repeats() {
    let item = |number| {
        let column = plugin::Column {
            original_name: "id".into(),
            ..column("id", "bigint", true)
        };
        param(number, column)
    };
    let bound = |number, name: &str| param(number, column(name, "bigint", true));
    for (engine, sql, params, expected) in [
        // Every item of an IN list has the first one's number, or 0 where that is no placeholder
        (
            Engine::Sqlite,
            "SELECT 1 WHERE id IN (?, ?) AND n = ?",
            vec![item(1), item(1), item(3)],
            vec![(1, 0), (2, 1), (3, 2)],
        ),
        (
            Engine::MySql,
            "SELECT 1 WHERE n = ? AND id IN (1, ?, ?) AND n = ?",
            vec![item(1), item(0), item(0), item(4)],
            vec![(1, 0), (2, 1), (3, 2), (4, 3)],
        ),
        // A BETWEEN has one for each joined table with the column
        (
            Engine::MySql,
            "SELECT 1 FROM a JOIN b WHERE a.n BETWEEN ? AND ?",
            vec![
                bound(1, "from_n"),
                bound(1, "from_n"),
                bound(2, "to_n"),
                bound(2, "to_n"),
            ],
            vec![(1, 0), (1, 0), (2, 1), (2, 1)],
        ),
        // A call has one for each argument
        (
            Engine::PostgreSql,
            "SELECT 1 WHERE n = replace(note, $1, $1) AND id = $2",
            vec![bound(1, "replace"), bound(1, "replace"), item(2)],
            vec![(1, 0), (1, 0), (2, 1)],
        ),
    ] {
        let query = plugin::Query {
            params,
            ..query(":exec", sql)
        };
        let found: Vec<_> = (parameters(&engine.scan(sql), &plugin::Catalog::default(), &query)
            .unwrap()
            .iter())
        .map(|parameter| (parameter.number, parameter.argument))
        .collect();
        assert_eq!(found, expected, "{sql}");
    }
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
            "value = CASE WHEN coalesce($1, value) > 'a' THEN 'x' ELSE value",
        ),
        (Engine::PostgreSql, "value = CASE WHEN $1 IS NULL THEN 'x' ELSE value"),
        (Engine::PostgreSql, "value = CASE WHEN n > 1 THEN NOT $1 ELSE value"),
        (Engine::MySql, "value = CASE WHEN n BETWEEN ? AND ? THEN 'x' ELSE value"),
    ] {
        let parameters = (1..=engine.scan(sql).placeholders.len()).map(|number| param(number as i32, value()));
        check(engine, sql, parameters.collect()).unwrap_or_else(|error| panic!("{engine:?}: {sql}: {error}"));
    }

    // sqlc's MySQL reads no parameter in `NOT ?`, so the only one it reports is the second placeholder's. We leave the
    // first to the check that each placeholder has its own.
    let query = plugin::Query {
        params: vec![param(2, of_authors(column("id", "bigint", true)))],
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
