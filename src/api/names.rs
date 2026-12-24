use std::collections::HashMap;

use anyhow::{Result, bail};
use heck::{ToShoutySnakeCase, ToSnakeCase, ToUpperCamelCase};
use ruff_python_stdlib::keyword::is_keyword;

use super::models::Member;
use crate::config::Records;
use crate::problem::Problem;
use crate::python;
use crate::python::vocabulary::{
    BOOL, BYTES, CLASSMETHOD, DICT, FLOAT, FROM_ROW, INT, LIST, OBJECT, STR, Symbol, TUPLE,
};

#[cfg(test)]
#[path = "names_spec.rs"]
mod spec;

/// What a class body reads, which a field must not hide: in one, `str: str` makes every later `str` annotation mean the
/// field to mypy and pyright, and `classmethod: str` the decorator of `from_row`. What the code imports is
/// [`python::is_imported`]'s to say.
const CLASS_BODY: &[Symbol] = &[
    BOOL,
    BYTES,
    CLASSMETHOD,
    DICT,
    FLOAT,
    FROM_ROW,
    INT,
    LIST,
    OBJECT,
    STR,
    TUPLE,
];

/// What a field of a `pydantic.BaseModel` must not hide, which is every public attribute of one: pydantic warns that a
/// field shadows the attribute, and a field named `model_config` would replace the configuration. A name that only
/// starts as one (`model_dump_at`) hides nothing, so a record protects no namespace (`render::record`).
const PYDANTIC_MODEL: &[&str] = &[
    "construct",
    "copy",
    "dict",
    "from_orm",
    "json",
    "model_computed_fields",
    "model_config",
    "model_construct",
    "model_copy",
    "model_dump",
    "model_dump_json",
    "model_extra",
    "model_fields",
    "model_fields_set",
    "model_json_schema",
    "model_parametrized_name",
    "model_post_init",
    "model_rebuild",
    "model_validate",
    "model_validate_json",
    "model_validate_strings",
    "parse_file",
    "parse_obj",
    "parse_raw",
    "schema",
    "schema_json",
    "update_forward_refs",
    "validate",
];

/// Where a name is bound, which decides what it must not hide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Binding {
    Field,
    Parameter { asynchronous: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Repeats {
    /// A table's columns, where two columns that spell one field are an error.
    Forbidden,
    /// A result's columns or a query's parameters, where we number repeats as sqlc's Go codegen does
    /// (`columnsToStruct`): `issued_on`, `issued_on_2`, ...
    Numbered,
}

/// The Python names of a list of columns or parameters, in order. Each is its snake_case spelling, or `column_<n>` for
/// one sqlc left unnamed as sqlc's Go codegen does, and a keyword or a name the generated code reads where it is bound
/// ([`CLASS_BODY`], a local of the function ([`python::hides_local`]), an import, or a pydantic model's own
/// attribute in one, [`PYDANTIC_MODEL`]) takes PEP 8's trailing underscore (`from_`, `str_`). Anything else that is not
/// a public Python name is an error and never a guess, and so are two names that end up the same.
pub fn names(spellings: &[&str], repeats: Repeats, binding: Binding, records: Records) -> Result<Vec<String>> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    let names = (spellings.iter().enumerate())
        .map(|(i, spelling)| {
            let name = match spelling.is_empty() {
                true => format!("column_{}", i + 1),
                false => snake_case(spelling),
            };
            let count = seen.entry(name.clone()).or_default();
            *count += 1;
            let name = match (repeats, *count) {
                (Repeats::Numbered, repeat @ 2..) => format!("{name}_{repeat}"),
                _ => name,
            };
            let reads = |body: &[Symbol]| body.iter().any(|reserved| reserved.as_ref() == name);
            // Ruff's ASYNC109 reserves a coroutine's `timeout` for cancellation. A SQL parameter of that name
            // still binds the same placeholder when we spell its Python name with a trailing underscore.
            let local = match binding {
                Binding::Field => false,
                Binding::Parameter { asynchronous } => {
                    python::hides_local(&name) || (asynchronous && name == "timeout")
                }
            };
            let is_pydantic = records == Records::Pydantic && PYDANTIC_MODEL.contains(&name.as_str());
            let reserved = reads(CLASS_BODY) || local || is_pydantic || python::is_imported(&name);
            let name = match is_keyword(&name) || reserved {
                true => name + "_",
                false => name,
            };
            usable(spelling, name)
        })
        .collect::<Result<Vec<_>>>()?;
    distinct(spellings, names)
}

/// An enum's members, in order: the words of each label, as `spelling` spells it, in UPPER_SNAKE_CASE and split as
/// snake_case splits them (`in shock`, `in-shock` and `inShock` are all `IN_SHOCK`).
///
/// A name that is not public ([`python::is_public_name`]) is an error, as it is for a column: an empty one or one
/// starting with a digit is no identifier, one that is not ASCII (`größe`) would lose its letters to become one, and
/// one starting with `_` is reserved (`_sunder_`), mangled (`__x`) or private to pyright and ruff (`_1ST`). Two labels
/// that make one name are an error too, as Go's `value_<i>` numbering gives a member nobody could guess.
pub fn members<'l>(labels: &'l [String], spelling: impl Fn(&'l str) -> &'l str) -> Result<Vec<Member>> {
    let names = (labels.iter())
        .map(|label| {
            // We test the spelling before upper-casing it, which makes some ASCII (`straße` is `STRASSE`), so that a
            // label follows the rule of a column, whose name keeps its case.
            let spelling = spelling(label);
            let name = match spelling.is_ascii() {
                true => plurals(spelling).to_shouty_snake_case(),
                false => spelling.into(),
            };
            usable(label, name)
        })
        .collect::<Result<_>>()?;
    let names = distinct(labels, names)?;
    Ok((names.into_iter().zip(labels))
        .map(|(name, value)| Member {
            name,
            value: value.clone(),
        })
        .collect())
}

pub(super) fn snake_case(name: &str) -> String {
    plurals(name).to_snake_case()
}

pub(super) fn pascal_case(name: &str) -> String {
    plurals(name).to_upper_camel_case()
}

/// `name` with each plural acronym in capitals, as heck would take the `s` of `ByIDs` into a word of its own: `by_i_ds`.
fn plurals(name: &str) -> String {
    let letters: Vec<char> = name.chars().collect();
    (letters.iter().enumerate())
        .map(|(at, &letter)| {
            let next = letters.get(at + 1);
            // The `As` of `ByIDAsAdmin` is a word
            let is_as = letters[..at].ends_with(&['A']) && next.is_some_and(char::is_ascii_uppercase);
            let is_plural = letter == 's'
                && at >= 2
                && letters[at - 2..at].iter().all(char::is_ascii_uppercase)
                && !next.is_some_and(char::is_ascii_lowercase)
                && !is_as;
            if is_plural { 'S' } else { letter }
        })
        .collect()
}

fn usable(spelling: &str, name: String) -> Result<String> {
    match python::is_public_name(&name) {
        true => Ok(name),
        false => bail!(Problem::new(
            format!("\"{spelling}\" does not become a usable Python name"),
            format!("give it one with the rename option, under the key \"{spelling}\"")
        )),
    }
}

/// Fails when two of the names are one, as in one scope the second would silently replace the first.
fn distinct(spellings: &[impl AsRef<str>], names: Vec<String>) -> Result<Vec<String>> {
    let mut seen: HashMap<&str, &str> = HashMap::new();
    for (spelling, name) in spellings.iter().zip(&names) {
        if let Some(first) = seen.insert(name, spelling.as_ref()) {
            bail!(
                "\"{first}\" and \"{}\" both become the Python name \"{name}\"",
                spelling.as_ref()
            );
        }
    }
    Ok(names)
}
