use super::*;

#[test]
fn we_reject_older_sqlc_releases_before_generating_any_files() {
    let request = |version: &str| GenerateRequest {
        sqlc_version: version.into(),
        ..GenerateRequest::default()
    };
    for version in ["v1.31.1", "1.31.0", "v1.9.0"] {
        let error = crate::generate(&request(version)).unwrap_err().to_string();
        assert!(
            error.contains("requires sqlc v1.32.0") && error.contains(version),
            "{error}"
        );
    }
    for version in ["v1.32.0", "v1.33.0", "devel", ""] {
        request(version).check_sqlc_version().unwrap();
    }
}

#[test]
fn we_reject_what_the_experimental_analyzer_reports() {
    let typed = || {
        Some(TypeExpr {
            name: "int".into(),
            ..TypeExpr::default()
        })
    };
    let column = Column {
        type_expr: typed(),
        ..Column::default()
    };
    let parameter = Parameter {
        column: Some(column.clone()),
        ..Parameter::default()
    };
    let of_query = |query| GenerateRequest {
        queries: vec![query],
        ..GenerateRequest::default()
    };
    for request in [
        of_query(Query {
            columns: vec![column.clone()],
            ..Query::default()
        }),
        of_query(Query {
            params: vec![parameter],
            ..Query::default()
        }),
        // With `models.only` the queries hold no column
        GenerateRequest {
            catalog: Some(Catalog {
                schemas: vec![Schema {
                    tables: vec![Table {
                        columns: vec![column],
                        ..Table::default()
                    }],
                    ..Schema::default()
                }],
                ..Catalog::default()
            }),
            ..GenerateRequest::default()
        },
    ] {
        let error = request.check_analyzer().unwrap_err().to_string();
        assert!(error.contains("remove coreanalyzer from SQLCEXPERIMENT"), "{error}");
    }
}

fn schema(name: &str) -> Schema {
    Schema {
        name: name.into(),
        ..Schema::default()
    }
}

fn catalog(default_schema: &str) -> Catalog {
    Catalog {
        default_schema: default_schema.into(),
        schemas: ["public", "pg_catalog", "analytics", "information_schema"]
            .map(schema)
            .to_vec(),
        ..Catalog::default()
    }
}

#[test]
fn an_unqualified_reference_means_the_default_schema() {
    let public = Identifier {
        schema: "public".into(),
        name: "authors".into(),
        ..Identifier::default()
    };
    let unqualified = Identifier {
        schema: String::new(),
        ..public.clone()
    };

    assert!(unqualified.is(&public, &catalog("public")));
    assert!(!unqualified.is(&public, &catalog("analytics")));
    assert_eq!(catalog("public").schema("").map(|s| s.name.as_str()), Some("public"));
}

#[test]
fn the_empty_public_schema_does_not_hide_the_tables_sqlc_appends() {
    let mut catalog = catalog("public");
    catalog.schemas.push(Schema {
        tables: vec![Table {
            rel: Some(Identifier {
                name: "authors".into(),
                ..Identifier::default()
            }),
            ..Table::default()
        }],
        ..schema("public")
    });
    assert!(catalog.table("", "authors").is_some());
}

#[test]
fn the_engines_own_schemas_are_never_walked() {
    let catalog = catalog("public");

    let names: Vec<&str> = catalog.user_schemas().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["public", "analytics"]);
    assert!(catalog.schema("pg_catalog").is_none());
}

#[test]
fn sqlc_sends_a_plugin_no_overrides_or_renames_of_its_own() {
    // We rely on our own `overrides` and `rename` options being the only ones, so a sqlc that sends sqlc-gen-go's has
    // to be supported before we pin it.
    let proto = include_str!("../protos/sqlc.proto");
    let settings = &proto[proto.find("message Settings {").unwrap()..];
    let fields: Vec<&str> = (settings.lines().skip(1))
        .take_while(|line| *line != "}")
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect();
    for field in ["rename", "overrides"] {
        assert!(
            !fields.iter().any(|line| line.contains(&format!(" {field} ="))),
            "sqlc now sends {field} to plugins"
        );
    }
}
