use crate::engine::{Engine, Piece, binds};

/// The names of the parameters `sql` binds in order, with `?` number `n` named `pn`.
fn bound(sql: &str, count: i32) -> Vec<String> {
    let names: Vec<String> = (1..=count).map(|n| format!("p{n}")).collect();
    let params: Vec<(i32, &str)> = (1..=count).zip(names.iter().map(String::as_str)).collect();
    (Engine::MySql.sql(sql, &binds(&params)).unwrap().0.into_iter())
        .filter_map(|piece| match piece {
            Piece::Param { name, .. } => Some(name),
            _ => None,
        })
        .collect()
}

#[test]
fn each_placeholder_is_the_next_parameter() {
    assert_eq!(bound("SELECT ? FROM t WHERE a = ?", 2), ["p1", "p2"]);
    let text = "SELECT 'é', ? WHERE x = ?";
    let sql = Engine::MySql.sql(text, &binds(&[(1, "a"), (2, "b")])).unwrap();
    assert_eq!(sql.text(), text);
}

#[test]
fn a_placeholder_is_only_code() {
    for sql in [
        "SELECT '?'",
        "SELECT 'it''s ?'",
        r"SELECT 'it\'s ?'",
        r#"SELECT "a?""#,
        r#"SELECT "it\"s ?""#,
        "SELECT `a?`",
        "SELECT 1 # ?\n",
        "SELECT 1 -- ?\n",
        "SELECT /* ? */ 1",
    ] {
        assert_eq!(bound(sql, 0), [""; 0], "{sql}");
    }
    // `--` without a space is two minus signs, not a comment
    assert_eq!(bound("SELECT 1--?", 1), ["p1"]);
    // A backslash escapes the quote in a string, never in an identifier
    assert_eq!(bound(r"SELECT `a\`, ?", 1), ["p1"]);
}

#[test]
fn only_an_executable_comment_makes_a_projection_unknown() {
    let engine = crate::engine::Engine::MySql;
    for marker in ["/*!", "/*M!"] {
        for sql in [
            format!("SELECT '{marker}'"),
            format!("SELECT 1 -- {marker}"),
            format!("SELECT `{marker}`"),
        ] {
            assert!(!engine.scan(&sql).tokens().is_empty(), "{sql}");
        }
        assert!(
            engine
                .scan(&format!("SELECT {marker} DISTINCT */ id FROM t"))
                .tokens()
                .is_empty()
        );
    }
}
