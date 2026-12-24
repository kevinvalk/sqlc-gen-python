//! Each case is a statement and what we read of its result, through [`QueryResult::read`] as the generator does: sqlc
//! reporting each column as a NOT NULL `int` that a function returns, of tables whose columns are all NOT NULL but
//! `note` and `at` ([`catalog`]).

use super::Projection;
use crate::api::fixtures::{column, sql_schema, table};
use crate::engine::Engine;
use crate::plugin;
use crate::sqlc_typing::QueryResult;

/// For each column `null` or `value` (whether it may be NULL), then `+count` (sqlc's type of a count is right),
/// `+int` (so is its `int` of an integer literal), `+typed` (sqlc typed it by one operand), `+elements` (its array
/// holds no NULL) and `+problem` (we refuse its type); then `| one` where it returns exactly one row. `refused` where
/// we refuse the statement.
fn facts(engine: Engine, sql: &str, columns: usize) -> String {
    let query = plugin::Query {
        cmd: ":one".into(),
        text: sql.into(),
        columns: vec![
            plugin::Column {
                is_func_call: true,
                ..column("c", "int", true)
            };
            columns
        ],
        ..Default::default()
    };
    let Ok(result) = QueryResult::read(&engine.scan(&query.text), &query, &catalog()) else {
        return "refused".into();
    };
    let mut facts: Vec<String> = result
        .columns
        .iter()
        .zip(&query.columns)
        .map(|(column, reported)| {
            let applied = column.apply(engine, reported);
            let flags = [
                (!applied.is_func_call, "+count"),
                (applied.r#type != reported.r#type && applied.is_func_call, "+int"),
                (column.operand_typed, "+typed"),
                (column.required_elements, "+elements"),
                (column.problem.is_some(), "+problem"),
            ];
            let nullability = if column.may_be_null { "null" } else { "value" };
            (flags.iter().filter(|(on, _)| *on)).fold(nullability.to_string(), |facts, (_, flag)| facts + flag)
        })
        .collect();
    if result.single_row {
        facts.push("| one".into());
    }
    facts.join(" ")
}

/// Every table the cases name, in each schema they name, with the same columns.
fn catalog() -> plugin::Catalog {
    const TABLES: &[&str] = &[
        "a", "b", "B", "c", "d", "D", "e", "items", "k", "players", "replies", "samples", "scores", "staff", "t",
        "teams", "u",
    ];
    const COLUMNS: &[&str] = &[
        "a",
        "at",
        "b",
        "boss",
        "c",
        "case",
        "created_at",
        "d",
        "doc",
        "e",
        "end",
        "group",
        "id",
        "joined_at",
        "k",
        "kind",
        "label",
        "m",
        "n",
        "name",
        "note",
        "nullif",
        "num",
        "order",
        "over",
        "points",
        "price",
        "team_id",
        "union",
        "v",
        "w",
        "within",
        "won",
        "x",
        "y",
        "z",
    ];
    let tables = || {
        (TABLES.iter())
            .map(|name| {
                let columns = COLUMNS
                    .iter()
                    .map(|name| column(name, "int", !["note", "at"].contains(name)));
                table(name, columns.collect())
            })
            .collect()
    };
    plugin::Catalog {
        default_schema: "public".into(),
        schemas: (["public", "a", "app", "b", "data", "s"].iter())
            .map(|schema| sql_schema(schema, tables(), vec![]))
            .collect(),
        ..Default::default()
    }
}

/// Each of `cases` is a statement and its [`facts`].
fn check(engine: Engine, cases: &[(&str, &str)]) {
    let wrong: Vec<String> = (cases.iter())
        .filter_map(|&(sql, expected)| {
            let columns = expected.split(' ').take_while(|word| *word != "|").count();
            let read = facts(engine, sql, columns);
            (read != expected).then(|| format!("{sql}\n    expected {expected}\n    read     {read}"))
        })
        .collect();
    assert!(wrong.is_empty(), "\n{}\n", wrong.join("\n"));
}

#[test]
fn returning_reads_the_versions_of_the_target_row_that_exist() {
    check(
        Engine::PostgreSql,
        &[
            (
                "UPDATE t SET x = 1 RETURNING old.id, new.x, old.note",
                "value value null",
            ),
            (
                r#"UPDATE t SET x = 1 RETURNING WITH (OLD AS "before") before.id, "new".x"#,
                "value value",
            ),
            (
                "DELETE FROM t RETURNING WITH (OLD AS gone, NEW AS deleted) gone.name, deleted.name::text",
                "value null",
            ),
            (
                "INSERT INTO t(id) VALUES (1) RETURNING old.id::bigint, new.id",
                "null value",
            ),
            // An upsert has an old row where it updates one, so what a CTE takes from it is typed and may be NULL
            (
                "WITH s AS (INSERT INTO t(id) VALUES (1) ON CONFLICT (id) DO UPDATE SET x = 2 \
                 RETURNING old.x AS was, new.x) SELECT was, x FROM s",
                "null value",
            ),
        ],
    );
}

#[test]
fn an_integer_literal_has_its_own_type_only_when_every_branch_returns_one() {
    check(
        Engine::PostgreSql,
        &[
            ("SELECT (1) AS approved FROM t", "value+int"),
            ("SELECT 0 AS n UNION ALL SELECT 2147483647", "value+int"),
            ("SELECT 1 x, 2 AS y", "value+int value+int"),
            ("SELECT 1 AS n UNION ALL SELECT price FROM t", "value"),
            ("SELECT 1 + price FROM t", "value"),
            ("SELECT 1.5", "value"),
            ("SELECT 1e3", "value"),
            ("SELECT 9999999999999999999999999999", "value"),
            ("SELECT '1'", "value"),
        ],
    );
}

#[test]
fn a_literal_has_a_value_with_or_without_an_alias() {
    check(
        Engine::PostgreSql,
        &[
            (r"SELECT E'it\'s'::text AS escaped, $$a$$ AS quoted", "value value"),
            ("SELECT x * 2 total, 'a' b FROM t", "value value"),
            ("SELECT 'child' AS kind UNION ALL SELECT 'parent' kind", "value"),
        ],
    );
}

#[test]
fn an_item_is_a_count_where_it_is_a_bare_call_of_it() {
    check(
        Engine::PostgreSql,
        &[
            (
                "SELECT id, COUNT(*), count(x) AS n, sum(y) total FROM t",
                "value value+count value+count null | one",
            ),
            ("SELECT DISTINCT ON (a) a, count(*) FROM t", "value value+count"),
            // The main statement's list, after a CTE's own
            (
                "WITH c AS (SELECT sum(x) FROM t) SELECT count(*) FROM c",
                "value+count | one",
            ),
            (
                "INSERT INTO t (a) VALUES (1) RETURNING id, count(*)",
                "value value+count",
            ),
            // And behind a scalar subquery's parentheses, alone
            ("SELECT (SELECT count(*) FROM t) n", "value+count"),
        ],
    );
}

#[test]
fn a_count_is_one_of_the_rows_a_filter_keeps_or_a_window_holds() {
    check(
        Engine::PostgreSql,
        &[
            ("SELECT count(*) FILTER (WHERE x) FROM t", "value+count | one"),
            ("SELECT count(*) OVER () AS total FROM t", "value+count"),
            (
                "SELECT count(*) OVER w FROM t WINDOW w AS (PARTITION BY a)",
                "value+count",
            ),
            (
                "SELECT count(x) FILTER (WHERE y > 0) OVER (PARTITION BY a ORDER BY b) n FROM t",
                "value+count",
            ),
            ("SELECT (SELECT count(*) FILTER (WHERE x) FROM t)", "value+count"),
            // A window's rows are not one row, so a subquery of a count over one may have no row
            ("SELECT (SELECT count(*) OVER () FROM t LIMIT 1)", "null+count"),
        ],
    );
    // SQLite reads either word with nothing of its own after it as an alias, so the call stays an aggregate
    check(
        Engine::Sqlite,
        &[
            ("SELECT max(x) over FROM t", "null | one"),
            ("SELECT max(x) filter FROM t", "null | one"),
            ("SELECT x over FROM t", "value"),
        ],
    );
}

#[test]
fn a_call_with_more_after_it_is_no_count() {
    check(
        Engine::PostgreSql,
        &[
            ("SELECT count(*) + 1 FROM t", "value | one"),
            ("SELECT count(*)::int FROM t", "value | one"),
            ("SELECT count(*) OVER () + 1 FROM t", "value"),
            (r#"SELECT "count"(x) FROM t"#, "null"),
            ("SELECT (SELECT count(*) FROM t) + 1 FROM t", "value"),
            ("SELECT (SELECT count(*), 1 FROM t) FROM t", "null"),
        ],
    );
}

#[test]
fn a_list_that_is_not_an_item_per_column_is_not_read() {
    check(
        Engine::PostgreSql,
        &[
            ("SELECT a, count(*) FROM t", "null null null | one"),
            ("UPDATE t SET a = 1", "null"),
            // One such branch of a set operation is enough, as is one without a list
            ("SELECT a FROM t UNION SELECT a, b FROM u", "refused"),
            ("SELECT (SELECT a FROM t LIMIT 1) UNION ALL VALUES ('x')", "refused"),
        ],
    );
}

#[test]
fn a_list_with_an_empty_item_is_not_read() {
    // SQLite and MySQL allow a column named as a clause, which cuts the list before it
    check(
        Engine::Sqlite,
        &[
            ("SELECT a.id, offset FROM a LEFT JOIN b ON x JOIN c ON y", "null null"),
            ("SELECT a.id, fetch FROM a LEFT JOIN b ON x JOIN c ON y", "null null"),
        ],
    );
}

#[test]
fn an_item_is_typed_by_an_operand_where_it_is_a_coalesce_a_nullif_or_a_case_alone() {
    check(
        Engine::PostgreSql,
        &[
            (
                "SELECT coalesce(n, num), NULLIF(label, '') AS v, CASE WHEN a THEN d ELSE '2020-01-01' END v, \
                 (coalesce(n, num)), ((nullif(m, 0))) AS v, (CASE k WHEN 1 THEN CASE WHEN a THEN b END END) FROM t",
                "value+typed null+typed value+typed value+typed null+typed null+typed",
            ),
            (
                "INSERT INTO t (m) VALUES (1) RETURNING id, coalesce(m, 0.5) AS v",
                "value value+typed",
            ),
            // In any branch of a set operation, as sqlc reports the first branch's
            (
                "SELECT m FROM t UNION ALL SELECT coalesce(n, num) FROM t",
                "value+typed",
            ),
            // A cast names the type, anything else sqlc types as the expression it is, and a quoted name is a
            // function's
            (
                "SELECT coalesce(n, 0)::int, CAST(nullif(label, '') AS text), (CASE WHEN a THEN b END)::text, \
                 CASE WHEN a THEN 'a' ELSE 'b' END || 'x', nullif(label, '') = 'x', \"coalesce\"(n), t.case, ifnull, \
                 (SELECT coalesce(n, num) FROM t) FROM t",
                "value null null value null null value value null",
            ),
        ],
    );
}

#[test]
fn a_case_of_one_kind_of_literal_in_every_branch_is_typed_by_it() {
    check(
        Engine::PostgreSql,
        &[
            (
                "SELECT CASE WHEN n > 0 THEN 'a' ELSE 'b' END AS label, CASE k WHEN 1 THEN 'one' WHEN 2 THEN 'two' \
                 ELSE 'many' END, (CASE WHEN id = $1 THEN true ELSE FALSE END) FROM t",
                "value value value",
            ),
            // Not without an ELSE, of two kinds, or of another kind of value
            (
                "SELECT CASE WHEN a THEN 'a' END, CASE WHEN a THEN 'a' ELSE true END, CASE WHEN a THEN 'a' ELSE label \
                 END, CASE WHEN a THEN 'a' ELSE 'b'::varchar END, CASE WHEN a THEN 1 ELSE 2 END, \
                 CASE WHEN a THEN CASE WHEN b THEN 'a' ELSE 'b' END ELSE 'c' END FROM t",
                "null+typed null+typed null+typed null+typed value+typed null+typed",
            ),
        ],
    );
}

#[test]
fn a_nullif_is_null_where_its_arguments_are_equal() {
    check(
        Engine::PostgreSql,
        &[
            (
                "SELECT nullif(label, '')::text, CAST(NULLIF(m, 0) AS int), sum(nullif(m, 0))::int, \
                 coalesce(nullif(label, ''), 'none')::text, count(nullif(m, 0)), t.nullif, \
                 coalesce(nullif(label, ''), note)::text FROM t GROUP BY k",
                "null null null value value+count value null",
            ),
            // One tested for NULL is no value of the item
            (
                "SELECT (nullif(m, 0) IS NULL)::bool, (CASE WHEN nullif(label, '') IS NOT NULL THEN 1 ELSE 2 END)::int \
                 FROM t",
                "value value",
            ),
        ],
    );
}

#[test]
fn a_word_after_a_dot_or_an_as_is_a_name_and_ends_no_clause() {
    check(
        Engine::PostgreSql,
        &[
            ("SELECT max(k.x)::int AS m FROM k WHERE k.group = $1", "null | one"),
            ("SELECT max(k.x)::int AS group FROM k", "null | one"),
            ("SELECT k.order, (SELECT a FROM t LIMIT 1) AS n FROM k", "value null"),
            (
                "SELECT k.id AS limit, (SELECT a FROM t LIMIT 1) AS n FROM k",
                "value null",
            ),
            ("SELECT (SELECT a FROM t LIMIT 1) AS within FROM k", "null"),
        ],
    );
}

#[test]
fn a_numbers_dot_names_nothing_after_it() {
    check(
        Engine::PostgreSql,
        &[
            ("SELECT count(*) FROM t WHERE f > 1. GROUP BY y", "value+count"),
            ("SELECT count(*) FROM t WHERE f > 1. LIMIT 0", "value+count"),
        ],
    );
}

#[test]
fn a_bracket_holds_its_commas_as_a_parenthesis_does() {
    check(
        Engine::PostgreSql,
        &[(
            "SELECT ARRAY[1, 2]::int[] AS pair, max(x)::int AS m FROM k",
            "value null | one",
        )],
    );
}

#[test]
fn is_distinct_from_and_within_group_end_no_list() {
    check(
        Engine::PostgreSql,
        &[
            (
                "SELECT a IS DISTINCT FROM 'x' AS d, (SELECT b FROM u LIMIT 1) AS s FROM t",
                "null null",
            ),
            // Nor does WITHIN GROUP group the statement's rows
            (
                "SELECT percentile_disc(0.5) WITHIN GROUP (ORDER BY a), sum(b)::int FROM t",
                "null null",
            ),
        ],
    );
}

#[test]
fn a_set_operation_is_read_branch_by_branch() {
    // A count only if one in every branch, NULL if in any, a branch in parentheses too
    check(
        Engine::PostgreSql,
        &[
            ("SELECT count(*) FROM a UNION ALL SELECT count(*) FROM b", "value+count"),
            ("SELECT count(*) FROM a UNION SELECT 1 FROM b", "value+problem"),
            (
                "SELECT a FROM t UNION ALL SELECT (SELECT b FROM u LIMIT 1) FROM t",
                "null",
            ),
            (
                "(SELECT (SELECT b FROM u LIMIT 1) FROM t) UNION ALL (SELECT a FROM t) ORDER BY 1",
                "null",
            ),
            (
                "SELECT b.y FROM a JOIN b ON x UNION SELECT b.y FROM a LEFT JOIN b ON x",
                "null",
            ),
            // What an INSERT selects is no branch of it, as its list is what it returns
            (
                "INSERT INTO a (x) SELECT x FROM b UNION ALL SELECT x FROM c \
                 RETURNING id, (SELECT x FROM c LIMIT 1) AS n",
                "value null",
            ),
        ],
    );
}

#[test]
fn an_operator_within_a_case_is_its_own_and_not_the_items() {
    // PostgreSQL returns numeric in both branches, which no `bool` read off the `>` may hide
    check(
        Engine::PostgreSql,
        &[
            (
                "SELECT CASE WHEN a > 0 THEN 1 ELSE 0 END::int FROM t \
                 UNION ALL SELECT CASE WHEN a > 0 THEN 1 ELSE 0 END::numeric FROM t",
                "value+problem",
            ),
            (
                "SELECT CASE WHEN a IS NULL OR b = 1 THEN 1 ELSE 0 END::int FROM t \
                 UNION ALL SELECT CASE WHEN a > 0 THEN 1 ELSE 0 END::int FROM t",
                "value",
            ),
        ],
    );
}

#[test]
fn a_set_operations_word_that_is_a_name_splits_nothing() {
    check(
        Engine::PostgreSql,
        &[
            ("SELECT t.union, (SELECT max(x) FROM u) FROM t", "value null"),
            ("SELECT count(*) AS union FROM t", "value+count | one"),
        ],
    );
}

#[test]
fn parentheses_and_casts_are_read_through_however_deep() {
    let depth = 1_000;
    let parentheses = format!(
        "{}SELECT CAST((SELECT a FROM t LIMIT 1) AS int) AS a{}",
        "(".repeat(depth),
        ")".repeat(depth)
    );
    let casts = format!(
        "SELECT {}(SELECT a FROM t LIMIT 1){} AS a",
        "CAST(".repeat(depth),
        " AS int)".repeat(depth)
    );
    for sql in [parentheses, casts] {
        assert_eq!(facts(Engine::PostgreSql, &sql, 1), "null");
    }
}

#[test]
fn a_scalar_subquery_is_null_without_a_row_unless_it_counts_them_all() {
    // Wherever it stands in the item
    check(
        Engine::PostgreSql,
        &[
            ("SELECT (SELECT a FROM t LIMIT 1) AS a", "null"),
            ("SELECT (SELECT a FROM t LIMIT 1)::int AS a", "null"),
            ("SELECT CAST((SELECT a FROM t LIMIT 1) AS INTEGER) AS a", "null"),
            ("SELECT ((SELECT a FROM t LIMIT 1)) AS a", "null"),
            ("SELECT (WITH q AS (SELECT 1) SELECT a FROM t LIMIT 1) AS a", "null"),
            ("SELECT (SELECT max(a) FROM t) AS a", "null"),
            ("SELECT (SELECT count(*) FROM t GROUP BY a) n", "null+count"),
            (
                "SELECT (SELECT count(*) FROM t ORDER BY generate_series(1, 0)) n",
                "null+count",
            ),
            ("SELECT (SELECT count(*) FROM t HAVING count(*) > 1) n", "null+count"),
            ("SELECT (SELECT count(*) FROM t OFFSET 1) n", "null+count"),
            ("SELECT ((SELECT count(*) FROM t) LIMIT 0) n", "null+count"),
            ("SELECT (((SELECT count(*) FROM t)) LIMIT 0) n", "null+count"),
            ("SELECT (SELECT a FROM t LIMIT 1) + 1 AS a", "null"),
            ("SELECT 1 + (SELECT a FROM t LIMIT 1) AS a", "null"),
            ("SELECT f((SELECT max(x) FROM u)) FROM t", "null"),
            ("SELECT (SELECT count(*) FROM t) > 0 AS any", "value"),
            // One that is no value: a test of its rows, or their array
            ("SELECT EXISTS (SELECT a FROM t) AS found", "value | one"),
            ("SELECT a IN (SELECT b FROM u) FROM t", "null"),
            ("SELECT a = ANY (SELECT b FROM u) FROM t", "null"),
            ("SELECT ARRAY(SELECT b FROM u) FROM t", "value+elements"),
            ("SELECT (SELECT a FROM t LIMIT 1) IS NULL AS none", "value"),
        ],
    );
}

#[test]
fn an_ungrouped_aggregate_but_a_count_is_null_of_no_rows() {
    check(
        Engine::PostgreSql,
        &[
            ("SELECT sum(x) FROM t", "null | one"),
            (
                "SELECT max(x)::int, count(*), CAST(min(x) AS INTEGER), sum(x) + 1, \"max\"(x), max(x ORDER BY a, b) \
                 FROM t",
                "null value+count null null null null",
            ),
            // A group has a row at least
            ("SELECT sum(x)::int FROM t GROUP BY a", "value"),
            ("SELECT sum(b.x)::int FROM a JOIN b ON y GROUP BY a.id", "value"),
            // These still make a row of no rows: the empty grouping set, a HAVING or a WINDOW alone, another call's
            // OVER, or a column named `over`
            ("SELECT sum(x)::int FROM t GROUP BY ()", "null"),
            ("SELECT sum(x)::int FROM t GROUP BY DISTINCT ()", "null"),
            ("SELECT sum(x)::int FROM t GROUP BY ALL ()", "null"),
            ("SELECT sum(x)::int FROM t GROUP BY ROLLUP (a)", "null"),
            ("SELECT sum(x)::int FROM t GROUP BY GROUPING SETS ((a), ())", "null"),
            ("SELECT sum(x)::int FROM t HAVING count(*) < 10", "null"),
            ("SELECT sum(x)::int FROM t WINDOW w AS (PARTITION BY a)", "null"),
            ("SELECT (sum(x) + count(*) OVER ())::int FROM t", "null | one"),
            ("SELECT sum(t.over)::int FROM t", "null | one"),
        ],
    );
    // Of no rows SQLite's `total` is 0.0
    check(
        Engine::Sqlite,
        &[("SELECT total(x), sum(x) FROM t", "value null | one")],
    );
}

#[test]
fn a_column_beside_an_ungrouped_aggregate_is_null_of_no_rows_where_one_may_stand() {
    // SQLite and MySQL let a column stand there, and of no rows give it no row's value, where a literal keeps its own
    check(
        Engine::Sqlite,
        &[
            (
                "SELECT id, CAST(max(x) AS INTEGER) AS m, count(*) FROM k",
                "null null value+count | one",
            ),
            (
                "SELECT id, CAST(max(x) AS INTEGER) AS m, count(*) FROM k GROUP BY id",
                "value value value+count",
            ),
            ("SELECT 1, count(*) FROM k", "value+int value+count | one"),
            // A HAVING alone aggregates the rows too
            ("SELECT id, name, x FROM k HAVING count(*) >= 0", "null null null"),
            ("SELECT a.id, max(b.id) FROM a JOIN b ON x", "null null | one"),
        ],
    );
}

#[test]
fn sqlites_max_and_min_of_several_arguments_are_functions_of_each_row() {
    check(
        Engine::Sqlite,
        &[
            ("SELECT id, max(a, b), min(a, b) FROM k", "value null null"),
            ("SELECT coalesce(min(a, b), 0) FROM t", "value+typed"),
        ],
    );
}

#[test]
fn a_window_may_have_no_value_at_its_offset_or_in_its_frame() {
    check(
        Engine::PostgreSql,
        &[
            ("SELECT lag(x) OVER (ORDER BY id)::int FROM t", "null"),
            ("SELECT nth_value(x, 2) OVER w FROM t WINDOW w AS (ORDER BY id)", "null"),
            ("SELECT sum(x) FILTER (WHERE false) OVER () FROM t", "null"),
            (
                "SELECT min(x) OVER (ROWS BETWEEN 1 PRECEDING AND 1 PRECEDING) FROM t GROUP BY x",
                "null",
            ),
            (
                "SELECT coalesce(lead(x) OVER (), 0)::int, count(*) OVER () FROM t",
                "value value+count",
            ),
        ],
    );
}

#[test]
fn a_json_lookup_may_find_no_key_even_when_cast() {
    check(
        Engine::PostgreSql,
        &[(
            "SELECT (t.doc->>'author')::text, CAST(doc->'ids'->>0 AS int), doc #>> '{a,b}', \
             coalesce(doc->>'author', '')::text, (doc->>'author') IS NULL FROM t",
            "null null null value value",
        )],
    );
}

#[test]
fn a_group_needs_a_present_argument_to_guarantee_an_aggregate_value() {
    check(
        Engine::PostgreSql,
        &[
            (
                "SELECT max(s.at)::timestamptz, min(s.id)::int, max(s.at + interval '1 hour')::timestamptz, sum(1) \
                 FROM app.samples AS s GROUP BY s.kind",
                "null value null value",
            ),
            (
                "WITH samples AS (SELECT NULL::int AS id) SELECT max(id)::int FROM samples GROUP BY id",
                "null",
            ),
            (
                "SELECT max(s.id)::int FROM samples AS s(id, note) GROUP BY s.note",
                "null",
            ),
        ],
    );
}

#[test]
fn array_agg_keeps_null_inputs_unless_its_filter_omits_them() {
    check(
        Engine::PostgreSql,
        &[(
            "SELECT array_agg(s.note ORDER BY s.id)::text[], CAST(array_agg(s.id) AS int[]), \
             array_agg(DISTINCT s.note) FILTER (WHERE s.note IS NOT NULL)::text[], array_agg(r.id)::int[], count(*) \
             FROM samples s LEFT JOIN replies r ON r.id = s.id",
            "null null+elements null+elements null value+count | one",
        )],
    );
}

#[test]
fn a_cast_of_a_nullable_column_preserves_its_null() {
    check(
        Engine::PostgreSql,
        &[(
            "SELECT t.note::text AS n, CAST(t.id AS bigint), (t.note)::text, CAST(r.id AS int), \
             coalesce(t.note, '')::text FROM samples t LEFT JOIN replies r ON r.id = t.id",
            "null value null null value",
        )],
    );
    // The operand after the type is NULL
    check(
        Engine::PostgreSql,
        &[(
            "SELECT (now()::timestamptz AT TIME ZONE t.note)::timestamp, (t.id::text SIMILAR TO t.note)::bool \
             FROM samples t",
            "null null",
        )],
    );
}

#[test]
fn an_aggregate_of_a_group_is_null_where_the_group_may_hold_no_value_for_it() {
    check(
        Engine::PostgreSql,
        &[
            (
                "SELECT sum(points) FILTER (WHERE won)::bigint FROM scores GROUP BY team_id",
                "null",
            ),
            (
                "SELECT max(p.joined_at)::timestamptz FROM teams t LEFT JOIN players p ON p.team_id = t.id \
                 GROUP BY t.id",
                "null",
            ),
            (
                "SELECT max(t.created_at)::timestamptz FROM teams t RIGHT JOIN players p ON y GROUP BY p.id",
                "null",
            ),
            (
                "SELECT max(b.x)::int FROM a LEFT JOIN (b JOIN c ON x) ON y GROUP BY a.id",
                "null",
            ),
            (
                "SELECT (percentile_disc(0.5) WITHIN GROUP (ORDER BY points) FILTER (WHERE won))::int FROM scores \
                 GROUP BY team_id",
                "null",
            ),
            ("SELECT sum(CASE WHEN a THEN 1 END)::int FROM t GROUP BY k", "null"),
            // What a count counts does not make the count NULL
            (
                "SELECT count(*) FILTER (WHERE won) FROM teams t LEFT JOIN players p ON y GROUP BY t.id",
                "value+count",
            ),
            ("SELECT count(CASE WHEN a THEN 1 END) FROM t", "value+count | one"),
            (
                "SELECT count(DISTINCT CASE WHEN a THEN b ELSE NULL END) AS n FROM t GROUP BY k",
                "value+count",
            ),
            (
                "SELECT sum(CASE WHEN a THEN 1 ELSE 0 END)::int FROM t GROUP BY k",
                "value",
            ),
        ],
    );
}

#[test]
fn a_key_a_grouping_set_leaves_out_is_null() {
    check(
        Engine::PostgreSql,
        &[
            ("SELECT label FROM t GROUP BY ROLLUP (label)", "null"),
            ("SELECT label FROM t GROUP BY CUBE (label, kind)", "null"),
            ("SELECT label FROM t GROUP BY GROUPING SETS ((label), ())", "null"),
            (
                "SELECT label, count(*), sum(x)::int FROM t GROUP BY ROLLUP (label)",
                "null value+count null",
            ),
            ("SELECT label, sum(x)::int FROM t GROUP BY label", "value value"),
            // A key may be any expression, named by its alias, its position or itself
            (
                "SELECT 'x' AS k, count(*) FROM t GROUP BY ROLLUP (k)",
                "null value+count",
            ),
            (
                "SELECT CASE WHEN a > 0 THEN 'pos' ELSE 'neg' END AS sign, count(*) FROM t GROUP BY ROLLUP (sign)",
                "null value+count",
            ),
            (
                "SELECT CASE WHEN a > 0 THEN 'pos' ELSE 'neg' END, count(*) FROM t \
                 GROUP BY ROLLUP (CASE WHEN a > 0 THEN 'pos' ELSE 'neg' END)",
                "null value+count",
            ),
            (
                "SELECT a IS NULL AS missing, count(*) FROM t GROUP BY ROLLUP (missing)",
                "null value+count",
            ),
            (
                "SELECT 1 AS one, count(*) FROM t GROUP BY CUBE (1)",
                "null+int value+count",
            ),
            (
                "SELECT 'x' AS k, count(*) FROM t GROUP BY GROUPING SETS ((k), ())",
                "null value+count",
            ),
            (
                "SELECT 1::int AS one, count(*) FROM t GROUP BY ROLLUP (one)",
                "null value+count",
            ),
            (
                "SELECT 'x'::text AS k, count(*) FROM t GROUP BY ROLLUP (1)",
                "null value+count",
            ),
            (
                "SELECT a IS DISTINCT FROM 1 AS d1, count(*) FROM t GROUP BY ROLLUP (d1)",
                "null value+count",
            ),
            (
                "SELECT EXISTS (SELECT 1 FROM u) AS e1, count(*) FROM t GROUP BY ROLLUP (e1)",
                "null value+count",
            ),
            (
                "SELECT a + 1 AS b1, count(*) FROM t GROUP BY ROLLUP (b1)",
                "null value+count",
            ),
            // An aggregate is no key, cast as it may be
            (
                "SELECT label, count(*)::int, (sum(x))::int FROM t GROUP BY ROLLUP (label)",
                "null value null",
            ),
            // NOTE: We do not tell what names no key, so a literal, a `grouping(...)` and a window's count are widened
            // too.
            (
                "SELECT 'x' AS k, count(*) FROM t GROUP BY ROLLUP (label)",
                "null value+count",
            ),
            (
                "SELECT 1::int, grouping(label)::int, (count(*) OVER ())::int FROM t GROUP BY ROLLUP (label)",
                "null null null",
            ),
        ],
    );
    // MySQL's spelling, which needs no aggregate in the list either
    check(
        Engine::MySql,
        &[
            ("SELECT label FROM t GROUP BY label WITH ROLLUP", "null"),
            (
                "SELECT 'x' AS k, count(*) FROM t GROUP BY k WITH ROLLUP",
                "null value+count",
            ),
            (
                "SELECT CASE WHEN a > 0 THEN 'pos' ELSE 'neg' END AS sign, count(*) FROM t GROUP BY sign WITH ROLLUP",
                "null value+count",
            ),
            (
                "SELECT 1 AS one, count(*) FROM t GROUP BY 1 WITH ROLLUP",
                "null+int value+count",
            ),
        ],
    );
}

#[test]
fn a_coalesce_with_a_default_fills_a_key_a_grouping_set_leaves_out_unless_it_is_the_key() {
    check(
        Engine::PostgreSql,
        &[
            // A key that is a column of the rows, which a name finds before an alias, is no item of the list
            (
                "SELECT coalesce(label, 'all')::text AS label FROM t GROUP BY ROLLUP (label)",
                "value",
            ),
            (
                "SELECT (coalesce(label, 'all'))::text FROM t GROUP BY ROLLUP (label)",
                "value",
            ),
            (
                "SELECT coalesce(t.label, 'all')::text AS label FROM t GROUP BY GROUPING SETS ((t.label), ())",
                "value",
            ),
            (
                "SELECT coalesce(label, kind)::text, coalesce(label, 'all') || kind FROM t \
                 GROUP BY ROLLUP (label, kind)",
                "null null",
            ),
            // The item itself, by its alias, its position or its expression
            (
                "SELECT coalesce(label, 'none')::text AS r, count(*) FROM t GROUP BY ROLLUP (r)",
                "null value+count",
            ),
            (
                "SELECT coalesce(label, 'none')::text, count(*) FROM t GROUP BY ROLLUP (1)",
                "null value+count",
            ),
            (
                "SELECT coalesce(label, 'none')::text, count(*) FROM t GROUP BY ROLLUP (coalesce(label, 'none'))",
                "null value+count",
            ),
            // Or what may be it: an alias we do not read after a cast's type, or no column of rows we could not read
            (
                "SELECT coalesce(label, 'none')::text r, count(*) FROM t GROUP BY ROLLUP (r)",
                "null value+count",
            ),
            // And a position, which may be another item of the same expression, which is NULL in those rows too
            (
                "SELECT coalesce(label, 'none')::text AS a, coalesce(label, 'none')::text AS b, count(*)::int \
                 FROM t GROUP BY ROLLUP (1)",
                "null null value",
            ),
            (
                "SELECT coalesce(label, 'none')::text AS r, count(*) FROM (VALUES (1, 'a')) AS s (x, label) \
                 GROUP BY ROLLUP (r)",
                "null value+count",
            ),
        ],
    );
    check(
        Engine::MySql,
        &[
            (
                "SELECT CAST(ifnull(k, 0) AS signed) AS k FROM t GROUP BY k WITH ROLLUP",
                "value",
            ),
            (
                "SELECT CAST(ifnull(label, 0) AS signed) AS r FROM t GROUP BY r WITH ROLLUP",
                "null",
            ),
            (
                "SELECT CAST(ifnull(label, 0) AS signed) FROM t GROUP BY 1 WITH ROLLUP",
                "null",
            ),
            (
                "SELECT CAST(ifnull(note, 0) AS signed) AS a, CAST(ifnull(note, 0) AS signed) AS b FROM t \
                 GROUP BY 1 WITH ROLLUP",
                "null null",
            ),
        ],
    );
}

#[test]
fn a_case_is_null_where_it_may_take_no_branch_or_a_null_one() {
    // We prove a value only of literals
    check(
        Engine::PostgreSql,
        &[
            ("SELECT CASE WHEN a THEN b END FROM t", "null+typed"),
            ("SELECT (CASE WHEN a THEN b END)::int AS n FROM t", "null"),
            ("SELECT CASE WHEN a THEN b ELSE NULL END FROM t", "null+typed"),
            (
                "SELECT CASE WHEN a THEN NULL::text WHEN c THEN d ELSE '' END FROM t",
                "null+typed",
            ),
            (
                "SELECT CASE k WHEN 1 THEN CAST(NULL AS text) ELSE '' END FROM t",
                "null+typed",
            ),
            ("SELECT 1 + CASE WHEN a THEN b END FROM t", "null"),
            (
                "SELECT CASE WHEN a THEN CASE WHEN c THEN d END ELSE 0 END FROM t",
                "null+typed",
            ),
            ("SELECT CASE WHEN a THEN b", "null+typed"),
            ("SELECT CASE WHEN a THEN b ELSE c END FROM t", "null+typed"),
            (
                "SELECT CASE WHEN a IS NULL THEN 0 WHEN b IS NOT NULL THEN 1 ELSE 2 END FROM t",
                "value+typed",
            ),
            (
                "SELECT CASE WHEN t.end THEN t.case ELSE 0 END AS end FROM t",
                "null+typed",
            ),
            ("SELECT coalesce(CASE WHEN a THEN b END, 0) FROM t", "value+typed"),
        ],
    );
}

#[test]
fn the_literal_null_is_null_whatever_its_cast() {
    check(
        Engine::PostgreSql,
        &[
            (
                "SELECT NULL, NULL AS a, NULL::text AS b, NULL::numeric(12, 2), CAST(NULL AS text) c",
                "null null null null null",
            ),
            // In any branch of a set operation
            ("SELECT name FROM a UNION ALL SELECT NULL", "null+problem"),
            (
                "SELECT NULL IS NULL, 'NULL', nullable, t.null FROM t",
                "value value value value",
            ),
        ],
    );
}

#[test]
fn a_coalesce_has_a_value_where_an_argument_has_one() {
    check(
        Engine::PostgreSql,
        &[
            ("SELECT coalesce(sum(x), 0)::int FROM t", "value | one"),
            (
                "SELECT coalesce(sum(x), sum(y), 0::numeric(12, 2)) FROM t",
                "value+typed",
            ),
            (
                "SELECT coalesce(sum(x), 0::numeric), coalesce(max(name), ''::text) FROM t",
                "value+typed value+typed | one",
            ),
            ("SELECT coalesce(max(x), -1) FROM t", "value+typed | one"),
            (
                "SELECT coalesce(avg(x), 0.0), coalesce(max(x), -1.5::float8) FROM t",
                "value+typed value+typed | one",
            ),
            ("SELECT ifnull(max(x), '') FROM t", "value"),
            (
                "SELECT coalesce((SELECT a FROM u LIMIT 1), false) FROM t",
                "value+typed",
            ),
            ("SELECT coalesce((SELECT a FROM u LIMIT 1), t.b) FROM t", "value+typed"),
            ("SELECT coalesce(max(x), -'a') FROM t", "value+typed | one"),
            ("SELECT coalesce(max(x), max(y))::int FROM t", "null | one"),
            ("SELECT coalesce(max(x)) FROM t", "null+typed | one"),
            ("SELECT coalesce(max(x), 0 + max(y)) FROM t", "null+typed | one"),
        ],
    );
    // MySQL's `2nd` is a column, not a number
    check(
        Engine::MySql,
        &[("SELECT coalesce(max(a), 2nd) FROM t", "null+typed | one")],
    );
}

#[test]
fn a_select_that_aggregates_its_rows_returns_exactly_one() {
    check(
        Engine::PostgreSql,
        &[
            ("SELECT count(*) FROM t WHERE a = $1", "value+count | one"),
            ("SELECT coalesce(sum(x), 0)::numeric, max(y) FROM t", "value null | one"),
            ("SELECT CAST(coalesce(sum(x), 0) AS INTEGER) FROM t", "value | one"),
            ("SELECT 1 + count(*) FROM t", "value | one"),
            ("SELECT max(coalesce(a, b)) FROM t", "null | one"),
            (
                "WITH v AS (SELECT a FROM t) SELECT count(*) FROM v",
                "value+count | one",
            ),
            ("(SELECT count(*) FROM t)", "value+count | one"),
            // Not where it groups, filters or limits them, or aggregates none of them
            ("SELECT count(*) FROM t GROUP BY a", "value+count"),
            ("SELECT count(*) FROM t WHERE t.within GROUP BY t.y", "value+count"),
            ("SELECT count(*) FROM t HAVING count(*) > 1", "value+count"),
            ("SELECT count(*) FROM t LIMIT 0", "value+count"),
            ("(SELECT count(*) FROM t) LIMIT 0", "value+count"),
            ("((SELECT count(*) FROM t) LIMIT 0)", "value+count"),
            ("(((SELECT count(*) FROM t)) OFFSET 1)", "value+count"),
            ("SELECT coalesce(max(a) OVER (), 0)::int FROM t", "value"),
            ("SELECT a FROM t", "value"),
            ("SELECT 1", "value+int"),
            ("SELECT (SELECT count(*) FROM u) FROM t", "value+count"),
            ("UPDATE t SET a = 1 RETURNING (SELECT count(*) FROM t)", "value+count"),
        ],
    );
}

#[test]
fn a_schemas_own_function_named_like_an_aggregate_is_none() {
    check(
        Engine::PostgreSql,
        &[
            ("SELECT app.max(a, b) FROM t", "null"),
            ("SELECT pg_catalog.max(a) FROM t", "null | one"),
        ],
    );
}

#[test]
fn a_postgresql_set_returning_function_can_remove_an_aggregate_row() {
    check(
        Engine::PostgreSql,
        &[
            ("SELECT unnest(array_agg(id))::int FROM t", "null"),
            ("SELECT count(*), app.series() FROM t", "value+count null"),
            ("SELECT count(*), app.series((SELECT 1)) FROM t", "value+count null"),
            ("SELECT count(*) FROM t ORDER BY generate_series(1, 0)", "value+count"),
            ("SELECT EXISTS(SELECT 1) AND app.flags()", "null"),
        ],
    );
}

#[test]
fn exists_or_array_is_one_row_only_of_no_table_and_unfiltered() {
    check(
        Engine::PostgreSql,
        &[
            ("SELECT EXISTS (SELECT 1 FROM t) AS found", "value | one"),
            ("SELECT NOT EXISTS (SELECT 1 FROM t)", "value | one"),
            (
                "SELECT ARRAY(SELECT t FROM t)::t[] AS rows, EXISTS (SELECT 1 FROM u)",
                "value+elements value | one",
            ),
            ("SELECT ARRAY(SELECT t FROM t) || app.series()", "null"),
            ("SELECT ARRAY(SELECT t FROM t) FROM u", "value+elements"),
            (
                "SELECT EXISTS (SELECT 1 FROM u WHERE u.t = t.id) FROM t WHERE t.id = $1",
                "value",
            ),
            ("SELECT EXISTS (SELECT 1 FROM t) WHERE $1", "value"),
        ],
    );
}

#[test]
fn a_trigger_or_table_constraint_can_skip_an_insert_that_returns_its_row() {
    for engine in [Engine::PostgreSql, Engine::Sqlite] {
        check(engine, &[("INSERT INTO t VALUES (1) RETURNING id", "value")]);
    }
}

#[test]
fn a_column_is_null_where_every_source_it_may_be_of_may_be_without_a_row() {
    check(
        Engine::PostgreSql,
        &[
            (
                "SELECT a.x, b.y, c.z, 1 FROM a JOIN b ON x RIGHT JOIN c ON y",
                "null null value value+int",
            ),
            ("SELECT a.x, b.y, c.x FROM a FULL JOIN b ON x, c", "null null value"),
            (
                "UPDATE a SET x = 1 FROM b LEFT JOIN c ON y WHERE b.id = a.id RETURNING a.x, b.y, c.v",
                "value value null",
            ),
            // No FROM leaves nothing without a row
            ("SELECT x, y, 3", "value value value+int"),
        ],
    );
}

#[test]
fn a_comma_is_a_join_like_any_other_to_sqlite_alone() {
    // PostgreSQL and MySQL join before they read a comma, so that this reads `a, (b RIGHT JOIN c)`
    check(
        Engine::PostgreSql,
        &[("SELECT a.x, b.y, c.z FROM a, b RIGHT JOIN c ON y", "value null value")],
    );
    check(
        Engine::Sqlite,
        &[("SELECT a.x, b.y, c.z FROM a, b RIGHT JOIN c ON y", "null null value")],
    );
}

#[test]
fn what_a_left_join_brings_may_be_missing_once_a_join_follows_it() {
    check(
        Engine::Sqlite,
        &[
            (
                "SELECT a.v, b.v, c.v FROM a LEFT JOIN b ON y JOIN c ON z",
                "value null value",
            ),
            (
                "SELECT a.v, b.v FROM a LEFT JOIN b INDEXED BY i ON z JOIN c ON y",
                "value null",
            ),
            (
                "SELECT a.v, b.v FROM a LEFT JOIN b NOT INDEXED ON z JOIN c ON y",
                "value null",
            ),
        ],
    );
}

#[test]
fn a_name_of_another_case_is_the_name_sqlc_folds_it_to() {
    // sqlc's catalog spells the schema's `CREATE TABLE Posts (Title ...)` as `posts` and `title` on SQLite, and every
    // name in lowercase on MySQL, quoted or not
    check(
        Engine::Sqlite,
        &[
            ("SELECT A.V, B.V FROM A LEFT JOIN B ON y JOIN C ON z", "value null"),
            (
                "WITH X AS (SELECT b.v FROM a LEFT JOIN b ON y JOIN c ON z) SELECT x.V, v FROM X",
                "null null",
            ),
        ],
    );
    check(
        Engine::MySql,
        &[
            ("SELECT A.V, C.V FROM a JOIN b ON y RIGHT JOIN c ON z", "null value"),
            ("SELECT `A`.`V` FROM a JOIN b ON y RIGHT JOIN c ON z", "null"),
        ],
    );
    // PostgreSQL's quoted name keeps its case
    check(
        Engine::PostgreSql,
        &[(
            "SELECT \"B\".v, b.v FROM \"B\" JOIN a ON y RIGHT JOIN b ON z",
            "null value",
        )],
    );
}

#[test]
fn a_column_of_a_table_we_do_not_know_is_null_where_an_outer_join_may_leave_that_without_a_row() {
    check(
        Engine::PostgreSql,
        &[
            (
                "SELECT c.relname, relkind FROM pg_class c JOIN a ON y RIGHT JOIN b ON z",
                "null null",
            ),
            ("SELECT c.relname FROM pg_class c LEFT JOIN a ON y", "value"),
        ],
    );
}

#[test]
fn a_qualified_column_is_its_qualifiers_source() {
    check(
        Engine::PostgreSql,
        &[
            // Tables of one name are two sources only in two schemas
            (
                "SELECT x.label, y.label FROM a.items AS x LEFT JOIN b.items AS y ON y.id = x.id",
                "value null",
            ),
            ("SELECT label FROM a LEFT JOIN items ON z", "value"),
            // An alias is the only name of a table it renames
            (
                "SELECT e.name, m.name AS boss FROM staff e LEFT JOIN staff m ON m.id = e.boss",
                "value null",
            ),
            ("SELECT public.b.v, b.v FROM a x LEFT JOIN b ON z", "null null"),
            ("SELECT y.v, b.v FROM a x LEFT JOIN b AS y ON z", "null null"),
            (
                "SELECT a.v, b.v FROM a LEFT JOIN b TABLESAMPLE SYSTEM (1) ON z JOIN c ON y",
                "value null",
            ),
        ],
    );
}

#[test]
fn a_column_of_rows_we_do_not_read_may_be_null() {
    // The sum of no rows is NULL, though sqlc reports the subquery's cast NOT NULL
    check(
        Engine::PostgreSql,
        &[
            (
                "SELECT s.m FROM ((SELECT sum(a)::int AS m FROM t) s JOIN u ON true)",
                "null",
            ),
            ("SELECT m FROM (SELECT sum(a)::int AS m FROM t)", "null"),
            ("SELECT g FROM generate_series(1, 3) AS g", "null"),
        ],
    );
}

#[test]
fn a_star_over_a_join_that_merges_columns_is_not_read() {
    // PostgreSQL lists the column a `USING` or `NATURAL` join merges once, before the rest of each side, so that the
    // names a CTE gives the columns by position fall on others: here `c3` is the nullable `a.at`, not `a.b`
    check(
        Engine::PostgreSql,
        &[
            (
                "WITH q (c1, c2, c3) AS (SELECT * FROM a LEFT JOIN b USING (id)) SELECT c3 FROM q",
                "null+problem",
            ),
            (
                "WITH q (c1, c2, c3) AS (SELECT * FROM t JOIN (a NATURAL JOIN b) ON true) SELECT c3 FROM q",
                "null+problem",
            ),
            (
                "WITH q AS (SELECT a.* FROM a JOIN b USING (id)) SELECT q.x FROM q",
                "value",
            ),
        ],
    );
}

#[test]
fn a_list_that_ends_unclosed_is_not_read() {
    for sql in ["SELECT exists(", "SELECT ARRAY(", "SELECT ARRAY["] {
        assert!(
            facts(Engine::PostgreSql, sql, 1).split(' ').next() == Some("null"),
            "{sql}"
        );
    }
}

#[test]
fn a_subquerys_column_is_its_aliass() {
    check(
        Engine::PostgreSql,
        &[
            (
                "SELECT a.x, s.v FROM a LEFT JOIN (SELECT v FROM b) s ON y",
                "value null",
            ),
            (
                "SELECT s.v FROM a LEFT JOIN LATERAL ((SELECT v FROM b) LIMIT 1) s ON true",
                "null",
            ),
            (
                "SELECT v, w, r.w FROM (SELECT v FROM b) s LEFT JOIN (SELECT w FROM c) r ON y",
                "value null null",
            ),
        ],
    );
}

#[test]
fn a_derived_expression_is_refused_unless_we_can_name_its_type() {
    // sqlc reports what a subquery selects as the column it reads, so only its type tells it is no column
    check(
        Engine::PostgreSql,
        &[
            ("SELECT v FROM (SELECT n::int AS v FROM t) s", "value"),
            ("SELECT v FROM (SELECT n + 1 AS v FROM t) s", "value+problem"),
            // A coalesce of arguments of one type is of that type
            ("SELECT v FROM (SELECT coalesce(note, n) AS v FROM t) s", "value"),
            ("SELECT v FROM (SELECT coalesce(note, 0) AS v FROM t) s", "value"),
            (
                "SELECT v FROM (SELECT coalesce(note, 0.5) AS v FROM t) s",
                "value+problem",
            ),
            (
                "SELECT v FROM (SELECT coalesce(note, '') AS v FROM t) s",
                "value+problem",
            ),
        ],
    );
}

#[test]
fn a_subquery_has_the_type_of_its_item_wherever_it_stands() {
    check(
        Engine::PostgreSql,
        &[
            ("SELECT (SELECT coalesce(n, 0.5) FROM t LIMIT 1) AS v", "null+problem"),
            ("SELECT (SELECT coalesce(n, 0) FROM t LIMIT 1) AS v", "null"),
            (
                "SELECT (SELECT n FROM t UNION SELECT n::text FROM t LIMIT 1) AS v",
                "null+problem",
            ),
            ("SELECT v FROM (SELECT coalesce(n, 0.5) AS v FROM t)", "value+problem"),
            ("SELECT v FROM (SELECT n AS v FROM t)", "value"),
            // An alias needs no AS after a cast either
            (
                "SELECT v FROM (SELECT n::int v FROM t UNION SELECT x::double precision FROM t) s",
                "value+problem",
            ),
            (
                "SELECT v FROM (SELECT n::int v FROM t UNION SELECT x::int FROM t) s",
                "value",
            ),
            (
                "SELECT v FROM ((SELECT n AS v FROM t) UNION (SELECT n::text FROM t)) s",
                "value+problem",
            ),
            (
                "WITH s AS ((SELECT n AS v FROM t) UNION (SELECT n::text FROM t)) SELECT v FROM s",
                "value+problem",
            ),
            (
                "SELECT s.v FROM (a JOIN (SELECT coalesce(n, 0.5) AS v FROM t) s ON y)",
                "value+problem",
            ),
            (
                "SELECT s.v FROM a LEFT JOIN b JOIN (SELECT coalesce(n, 0.5) AS v FROM t) s ON x ON y",
                "null+problem",
            ),
            (
                "UPDATE a SET x = 1 FROM (SELECT coalesce(n, 0.5) AS v FROM t) s RETURNING s.v",
                "value+problem",
            ),
        ],
    );
    // A column beside an aggregate
    check(
        Engine::Sqlite,
        &[(
            "SELECT s.v, s.n, count(*) FROM (SELECT coalesce(n, 0.5) AS v, n FROM t) s",
            "null+problem null value+count | one",
        )],
    );
}

#[test]
fn a_cast_preserves_a_missing_join_column_and_a_default_fills_it() {
    check(
        Engine::PostgreSql,
        &[(
            "SELECT coalesce(b.v, 0) AS v, b.v IS NULL, b.v::text, b.v FROM a LEFT JOIN b ON y",
            "value+typed value null null",
        )],
    );
}

#[test]
fn a_parenthesised_join_exposes_its_members_on_their_own_sides() {
    check(
        Engine::PostgreSql,
        &[
            (
                "SELECT a.x, b.y, c.z FROM a LEFT JOIN (b JOIN c ON x) ON y",
                "value null null",
            ),
            (
                "UPDATE t SET x = 1 FROM a LEFT JOIN (b JOIN c ON x) ON y RETURNING a.x, b.y, c.z",
                "value null null",
            ),
            (
                "SELECT coalesce(b.y, 0), b.y + 1, 1 FROM a LEFT JOIN (b JOIN c ON x) ON y",
                "value+typed null value+int",
            ),
        ],
    );
}

#[test]
fn sqlc_types_a_binary_literal_as_text_and_a_mysql_concatenation_by_its_form() {
    check(
        Engine::MySql,
        &[
            (
                "SELECT 0x41, X'41' AS b, _binary 'a', 'a' || 'b' FROM t",
                "value+problem null+problem null+problem value+problem",
            ),
            // A string after AS is an alias
            ("SELECT x AS \"a\", 'b' AS c FROM t", "value value"),
        ],
    );
    // To SQLite `0x41` is an integer, and only `x` introduces a blob
    check(
        Engine::Sqlite,
        &[(
            "SELECT x'41', (X'41') AS b, 0x41, name, 'x', x 'alias' FROM t",
            "value+problem null+problem value value value null",
        )],
    );
}

#[test]
fn what_a_mysql_index_hint_is_for_names_no_clause() {
    check(
        Engine::MySql,
        &[
            ("SELECT max(x) FROM t GROUP BY k", "value"),
            (
                "SELECT max(x) FROM t USE INDEX FOR GROUP BY (i) WHERE x > 5",
                "null | one",
            ),
            (
                "SELECT max(x) FROM t FORCE INDEX FOR ORDER BY (i) WHERE x > 5",
                "null | one",
            ),
            (
                "SELECT max(x) FROM t IGNORE INDEX FOR JOIN (i) WHERE x > 5",
                "null | one",
            ),
            (
                "SELECT a.v, b.v FROM a LEFT JOIN b USE INDEX (i) ON z JOIN c ON y",
                "value null",
            ),
        ],
    );
}

#[test]
fn a_mysql_statement_with_a_comment_that_is_code_is_not_read() {
    // MySQL runs what `/*! ... */` holds while our lexer leaves it out: this is a `LEFT JOIN`, so `b` may be missing
    let joined = "SELECT a.id, b.id FROM a /*! LEFT */ JOIN b ON b.a_id = a.id";
    check(
        Engine::MySql,
        &[
            (joined, "null null"),
            ("SELECT count(*) FROM a /*! GROUP BY id */", "null"),
            // MariaDB, which sqlc's mysql engine and the drivers serve too, runs `/*M! ... */`
            ("SELECT count(*) FROM a /*M! GROUP BY id */", "null"),
        ],
    );
    assert!(present(Engine::MySql, joined).is_empty());
    // To PostgreSQL it is a comment
    assert_eq!(present(Engine::PostgreSql, joined), ["a", "b"]);
}

#[test]
fn a_join_after_what_ended_the_from_proves_it_was_no_end() {
    let joined = "SELECT a.id FROM a JOIN b ON offset = 1 RIGHT JOIN c ON c.id = a.id";
    check(Engine::MySql, &[(joined, "null")]);
    assert!(present(Engine::MySql, joined).is_empty());
}

#[test]
fn an_into_before_the_from_leaves_a_from_we_do_not_read() {
    check(
        Engine::MySql,
        &[(
            "SELECT a.x, b.y INTO OUTFILE '/tmp/rows' FROM a LEFT JOIN b ON x JOIN c ON y",
            "null null",
        )],
    );
}

/// The tables that each row of `sql`'s result has a row of.
fn present(engine: Engine, sql: &str) -> Vec<String> {
    Projection::read(engine.scan(sql).tokens(), engine, &catalog(), 0)
        .present_tables()
        .map(str::to_string)
        .collect()
}

/// Each of `cases` is a PostgreSQL statement and the tables [`present`] in it.
fn check_present(cases: &[(&str, &[&str])]) {
    for &(sql, tables) in cases {
        assert_eq!(present(Engine::PostgreSql, sql), tables, "{sql}");
    }
}

#[test]
fn a_table_named_outright_or_inner_joined_is_present() {
    check_present(&[
        (
            "SELECT * FROM a x JOIN s.b ON p, c CROSS JOIN \"D\" AS d NATURAL JOIN e",
            &["a", "b", "c", "D", "e"],
        ),
        // The list ends at its own FROM, and the clause at no column's name
        ("SELECT a IS DISTINCT FROM b FROM t WHERE c", &["t"]),
        ("SELECT * FROM a JOIN k ON k.order = a.id LEFT JOIN b ON z", &["a", "k"]),
        (
            "SELECT a.id FROM a JOIN b ON b.x = 1 WHERE EXISTS (SELECT 1 FROM c JOIN d ON y)",
            &["a", "b"],
        ),
        ("SELECT a.id, max(b.id) FROM a JOIN b ON x", &["a", "b"]),
        ("SELECT 1", &[]),
    ]);
}

#[test]
fn a_table_an_outer_join_may_leave_without_a_row_is_not() {
    check_present(&[
        // An inner join after it is of what it left
        (
            "SELECT * FROM a JOIN b ON x LEFT OUTER JOIN public.c ON y LEFT JOIN d ON z",
            &["a", "b"],
        ),
        (
            "SELECT * FROM a LEFT JOIN b ON left(a.x, 2) = b.y JOIN c ON z",
            &["a", "c"],
        ),
        ("SELECT * FROM a x LEFT JOIN a y ON z", &[]),
        // A right join reaches back to the last comma, and a full one leaves either side without a row
        ("SELECT * FROM a RIGHT JOIN b ON x", &["b"]),
        (
            "SELECT * FROM k, a JOIN b ON x RIGHT OUTER JOIN c ON y JOIN d ON z",
            &["k", "c", "d"],
        ),
        ("SELECT * FROM a JOIN b ON x FULL OUTER JOIN c ON y JOIN d ON z", &["d"]),
    ]);
}

#[test]
fn a_name_that_may_be_anothers_proves_no_table_present() {
    // An alias's, a subquery's, a function's or a CTE's
    check_present(&[
        ("SELECT * FROM b AS x LEFT JOIN c AS b ON y", &[]),
        ("SELECT * FROM b x LEFT JOIN (SELECT * FROM b) AS b ON y", &[]),
        ("SELECT * FROM b AS x JOIN (SELECT * FROM b) AS b ON true", &[]),
        ("SELECT * FROM b AS x JOIN recent_b() AS b ON true", &[]),
        ("WITH b AS (SELECT 1) SELECT * FROM b", &[]),
        ("SELECT * FROM a AS a JOIN b b ON x", &["a", "b"]),
        ("WITH v AS (SELECT 1) SELECT * FROM a JOIN v ON x", &["a"]),
        (
            "SELECT * FROM a LEFT JOIN LATERAL (SELECT * FROM b LIMIT 1) b ON true",
            &["a"],
        ),
        (
            "SELECT * FROM a JOIN (SELECT * FROM b) s ON x, generate_series(1, 3) g",
            &["a"],
        ),
    ]);
}

#[test]
fn a_from_that_is_not_read_proves_no_table_present() {
    // Nor does a set operation, whose branches differ
    check_present(&[
        ("SELECT * FROM a LEFT JOIN (b JOIN c ON x) AS joined ON y", &[]),
        ("SELECT * FROM a LEFT JOIN b JOIN c ON c.b = b.id ON b.a = a.id", &[]),
        ("SELECT * FROM a LEFT JOIN b CROSS JOIN c ON b.a = a.id", &[]),
        (
            "(SELECT * FROM a LEFT JOIN b ON x) UNION ALL (SELECT * FROM a JOIN b ON y)",
            &[],
        ),
    ]);
}

#[test]
fn a_statement_that_returns_the_rows_it_writes_has_its_table() {
    // And an UPDATE what its FROM joins
    check_present(&[
        ("INSERT INTO t (a) VALUES (1) RETURNING *", &["t"]),
        (
            "INSERT INTO t AS x (a) SELECT a FROM u LEFT JOIN t AS old ON y RETURNING *",
            &["t"],
        ),
        ("UPDATE ONLY s.t SET a = 1 RETURNING a", &["t"]),
        ("DELETE FROM t WHERE a RETURNING a", &["t"]),
        ("WITH v AS (SELECT 1) UPDATE t SET a = 1 FROM v RETURNING a", &["t"]),
        ("UPDATE t SET a = 1", &[]),
        (
            "UPDATE t SET a = u.a FROM u LEFT JOIN v ON x WHERE t.id = u.id RETURNING *",
            &["t", "u"],
        ),
        (
            "UPDATE t AS target SET a = 1 FROM u LEFT JOIN t ON t.id = u.id WHERE target.id = u.t RETURNING *",
            &["u"],
        ),
    ]);
}

#[test]
fn a_row_of_no_rows_has_no_table_where_a_column_may_stand_beside_an_aggregate() {
    assert!(present(Engine::Sqlite, "SELECT a.id, max(b.id) FROM a JOIN b ON x").is_empty());
    assert!(present(Engine::Sqlite, "SELECT id, name, x FROM k HAVING count(*) >= 0").is_empty());
    assert_eq!(
        present(
            Engine::Sqlite,
            "SELECT a.id, max(b.id) FROM a JOIN b ON x GROUP BY a.id"
        ),
        ["a", "b"]
    );
}

#[test]
fn the_name_of_a_table_that_is_no_column_is_its_whole_row_null_only_beside_an_outer_join() {
    check(
        Engine::PostgreSql,
        &[
            ("SELECT ARRAY(SELECT u FROM u)::u[] AS rows FROM t", "value+elements"),
            (
                "SELECT ARRAY(SELECT r FROM u AS r)::u[] AS rows FROM t",
                "value+elements",
            ),
            (
                "SELECT ARRAY(SELECT u FROM t LEFT JOIN u ON u.id = t.id)::u[] AS rows FROM t",
                "value",
            ),
            // Its alias hides the table's own name
            ("SELECT ARRAY(SELECT u FROM u AS r)::u[] AS rows FROM t", "value"),
        ],
    );
}

#[test]
fn an_embedded_table_is_renamed_where_the_statement_gives_its_name_to_another_relation() {
    // What sqlc sends for `sqlc.embed(users)`: the columns of what `users` is in the statement
    let renames =
        |engine: Engine, sql: &str| Projection::read(engine.scan(sql).tokens(), engine, &catalog(), 0).renames("users");
    for sql in [
        "SELECT users.total, users.label FROM overview AS users",
        "SELECT users.total, users.label FROM overview AS Users",
        "SELECT users.total, users.label FROM (SELECT total, label FROM overview) AS users",
        "WITH users AS (SELECT total AS id, label AS name FROM overview) SELECT users.id, users.name FROM users",
        "SELECT users.id, users.name FROM a JOIN (b JOIN overview users ON true) ON true",
        // Sources we do not read may give its name to another
        "SELECT users.id, users.name FROM users UNION ALL SELECT users.id, users.name FROM users",
    ] {
        assert!(renames(Engine::PostgreSql, sql), "{sql}");
    }
    for sql in [
        "SELECT users.id, users.name FROM users AS users",
        "SELECT users.id, users.name FROM users",
        // For `sqlc.embed(u)` sqlc embeds the table `users` that the alias stands for
        "SELECT u.id, u.name FROM users AS u",
        "SELECT users.id, users.name, o.total FROM users LEFT JOIN overview o ON true",
    ] {
        assert!(!renames(Engine::PostgreSql, sql), "{sql}");
    }
    // A column named as a clause cuts the list short, but not the FROM after it
    let cut = "SELECT pets.id, pets.owner, offset, users.id FROM pets JOIN users ON users.id = pets.owner";
    assert!(!renames(Engine::MySql, cut));
    assert!(renames(
        Engine::MySql,
        &cut.replace("JOIN users", "JOIN overview AS users")
    ));
}
