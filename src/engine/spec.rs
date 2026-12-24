use super::*;

#[test]
fn postgresql_mysql_and_sqlite_are_supported() {
    let request = |engine: &str| plugin::GenerateRequest {
        settings: Some(plugin::Settings {
            engine: engine.into(),
            ..plugin::Settings::default()
        }),
        ..plugin::GenerateRequest::default()
    };
    for engine in [Engine::PostgreSql, Engine::Sqlite, Engine::MySql] {
        assert_eq!(Engine::of(&request(engine.name())).unwrap(), engine);
    }
    for engine in ["oracle", ""] {
        assert_eq!(
            Engine::of(&request(engine)).unwrap_err().to_string(),
            format!(r#"engine "{engine}" is not supported; only postgresql, mysql and sqlite are"#)
        );
    }
}

#[test]
fn a_statements_placeholders_must_be_exactly_the_parameters_sqlc_reported() {
    let cut = |engine: Engine, text: &str, params: &[Bind]| engine.sql(text, params).map_err(|error| error.to_string());
    let ids = binds(&[(1, "id")]);
    assert!(cut(Engine::PostgreSql, "SELECT $1", &ids).is_ok());
    // A parameter whose only placeholder is in a string
    let missing = cut(Engine::PostgreSql, "SELECT '$1'", &ids).unwrap_err();
    assert!(missing.contains("has no placeholder for it"), "{missing}");
    // A placeholder without a parameter would bind another's value
    let extra = cut(Engine::PostgreSql, "SELECT $1, $2", &ids).unwrap_err();
    assert!(extra.contains("$2, which sqlc reported no parameter for"), "{extra}");
    // sqlc rewrites the parameters of a MERGE and reports none
    let merge = cut(
        Engine::PostgreSql,
        "MERGE INTO a USING b ON a.id = $1 WHEN MATCHED THEN DELETE",
        &[],
    )
    .unwrap_err();
    assert!(merge.contains("no parameter in a MERGE"), "{merge}");
    let misnumbered = cut(Engine::Sqlite, "SELECT ?1, ?3", &ids);
    assert!(
        misnumbered
            .unwrap_err()
            .contains("?3, which sqlc reported no parameter for")
    );
    let expression = cut(Engine::MySql, "SELECT 1 WHERE id + 1 IN (/*SLICE:ids*/?)", &[]).unwrap_err();
    assert!(
        expression.contains("an IN or a BETWEEN without a plain column on its left"),
        "{expression}"
    );
    let executable = cut(
        Engine::MySql,
        "SELECT ? /*! AND a = ? */",
        &binds(&[(1, "a"), (2, "b")]),
    )
    .unwrap_err();
    assert!(
        executable.contains("we read no placeholder inside /*! ... */"),
        "{executable}"
    );
    // A slice's placeholder follows the marker sqlc writes before it
    let slice = [Bind {
        number: 1,
        argument: 0,
        name: "ids",
        slice: Some("ids"),
    }];
    assert!(cut(Engine::Sqlite, "SELECT 1 WHERE id IN (/*SLICE:ids*/?)", &slice).is_ok());
    let unmarked = cut(Engine::Sqlite, "SELECT 1 WHERE id IN (?)", &slice).unwrap_err();
    assert!(unmarked.contains("has no marker /*SLICE:ids*/"), "{unmarked}");
    // An empty list is a subquery of no rows, which is no item among others
    let shared = cut(Engine::Sqlite, "SELECT 1 WHERE id IN (/*SLICE:ids*/?, 3)", &slice).unwrap_err();
    assert!(shared.contains("sqlc.slice(ids) shares its parentheses"), "{shared}");
    assert!(cut(Engine::Sqlite, "SELECT 1 WHERE id IN ( /*SLICE:ids*/? )", &slice).is_ok());
    // Expanding the slice would rewrite the string too
    let spelt = cut(
        Engine::Sqlite,
        "SELECT '/*SLICE:ids*/' WHERE id IN (/*SLICE:ids*/?)",
        &slice,
    );
    assert!(
        spelt
            .unwrap_err()
            .contains("where sqlc reported no sqlc.slice, as in a string or a comment"),
        "a marker in a string"
    );
    // SQLite numbers the second use of a slice 3, which sqlc reports as `name`: no string or comment is involved
    let reused = cut(
        Engine::Sqlite,
        "SELECT 1 WHERE a IN (/*SLICE:ids*/?) AND b = ?2 AND (c IN (/*SLICE:ids*/?) OR d = ?3)",
        &[slice[0], binds(&[(2, "qty")])[0], binds(&[(3, "name")])[0]],
    );
    assert!(
        reused.unwrap_err().contains("use a sqlc.slice once"),
        "a slice used twice"
    );
}

#[test]
fn a_statement_starts_after_the_semicolons_before_it() {
    for engine in [Engine::PostgreSql, Engine::MySql, Engine::Sqlite] {
        for stray in [";\n;", "/* c */ ;", "; -- c\n;"] {
            let sql = engine.sql(&format!("{stray}\nSELECT 1"), &[]).unwrap();
            assert_eq!(sql.text(), "\nSELECT 1", "{stray}");
        }
    }
}

#[test]
fn we_reject_sqlc_calls_that_survived_preprocessing() {
    for engine in [Engine::PostgreSql, Engine::MySql, Engine::Sqlite] {
        for (sql, call) in [
            ("SELECT sqlc.arg(n)", "sqlc.arg"),
            ("SELECT SQLC . narg ('x')", "SQLC.narg"),
            ("SELECT 1 WHERE id IN (sqlc.slice(ids))", "sqlc.slice"),
            ("SELECT sqlc.embed(a) FROM a", "sqlc.embed"),
        ] {
            let error = engine.sql(sql, &[]).unwrap_err().to_string();
            assert!(
                error.starts_with(&format!("sqlc did not rewrite {call}")),
                "{sql}: {error}"
            );
        }
        for sql in [
            "SELECT sqlc.arg, sqlc.slice FROM sqlc",
            "SELECT sqlc.argument, sqlc_arg(1)",
            r#"SELECT "sqlc".arg(1)"#,
            "SELECT 'sqlc.arg(a)' -- sqlc.arg(a)",
        ] {
            assert!(engine.sql(sql, &[]).is_ok(), "{sql}");
        }
    }
}

#[test]
fn a_merge_is_found_as_code() {
    for sql in [
        "MERGE INTO t USING s ON true WHEN MATCHED THEN DELETE",
        "WITH s AS (SELECT 1) merge /* c */ into t USING s ON true WHEN MATCHED THEN DELETE",
    ] {
        assert!(Engine::PostgreSql.scan(sql).merges(), "{sql}");
    }
    for sql in [
        "SELECT 'MERGE INTO'",
        "SELECT merge FROM t -- merge into\n",
        r#"SELECT "merge" into"#,
    ] {
        assert!(!Engine::PostgreSql.scan(sql).merges(), "{sql}");
    }
}

#[test]
fn a_placeholder_binds_its_number_or_one_past_the_largest_before_it() {
    let numbers = |engine: Engine, sql: &str| {
        (engine.scan(sql).placeholders.into_iter())
            .map(|(_, number)| number)
            .collect::<Vec<_>>()
    };
    assert_eq!(numbers(Engine::PostgreSql, "SELECT $2, $1, $2"), [2, 1, 2]);
    assert_eq!(numbers(Engine::Sqlite, "SELECT ?, ?3, ?, ?1"), [1, 3, 4, 1]);
    assert_eq!(numbers(Engine::MySql, "SELECT ?, ?, ?"), [1, 2, 3]);
    // A number too large binds no parameter of sqlc's, and neither does a bare `?` after it
    assert_eq!(numbers(Engine::Sqlite, "SELECT ?99999999999, ?"), [i32::MAX, i32::MAX]);
}

#[test]
fn a_name_is_spelled_as_sqlcs_catalog_spells_it() {
    let texts = |engine: Engine, sql: &str| {
        (engine.scan(sql).tokens().iter())
            .map(|token| token.text.clone())
            .collect::<Vec<_>>()
    };
    for engine in [Engine::PostgreSql, Engine::Sqlite] {
        assert_eq!(
            texts(engine, r#"SELECT Users.Name, "Posts"."Title" FROM Users"#),
            [
                "select",
                "users",
                ".",
                "name",
                ",",
                r#""Posts""#,
                ".",
                r#""Title""#,
                "from",
                "users"
            ],
            "{engine:?}"
        );
    }
    assert_eq!(
        texts(Engine::MySql, "SELECT Users.Name, `Posts`.`Title`, 'Text' FROM Users"),
        [
            "select", "users", ".", "name", ",", "`posts`", ".", "`title`", ",", "'Text'", "from", "users"
        ]
    );
}
