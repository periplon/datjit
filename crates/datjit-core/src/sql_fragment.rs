//! Checks on the SQL that a schema passes through to the output: the `where` and `method`
//! of an index are written as they are, so neither may reach beyond its own statement.

use crate::error::DatjitError;
use crate::model::Entity;

/// Refuse any index of `entity` whose `where` or `method` could leave its statement.
///
/// Validation calls this to report the problem early, and the SQL writer calls it because
/// documents built through the API need not have been validated.
pub fn check_index_sql(ename: &str, entity: &Entity) -> Result<(), DatjitError> {
    for idx in &entity.indexes {
        let problem = idx
            .method
            .as_deref()
            .and_then(|m| method_problem(m.trim()).map(|p| ("method", p)))
            .or_else(|| {
                idx.where_clause
                    .as_deref()
                    .and_then(|w| predicate_problem(w.trim()).map(|p| ("where", p)))
            });
        if let Some((key, problem)) = problem {
            return Err(DatjitError::validation_entity(
                ename,
                format!("index {}: {key} {problem}", idx.name),
            ));
        }
    }
    Ok(())
}

/// An index method is a plain identifier. An empty one means the default method.
fn method_problem(method: &str) -> Option<String> {
    let plain = method
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !method.starts_with(|c: char| c.is_ascii_digit());
    (!plain).then(|| format!("must be a plain name, got {method:?}"))
}

/// Why `predicate` might not stay a single expression.
///
/// The dialect is not known here, so only text that PostgreSQL, MySQL and SQLite (and their
/// command line clients) split into the same tokens is accepted. That excludes what only
/// some of them treat as quoting: backslash escapes, `$tag$`, `` `name` `` and `[name]`.
/// Control characters are out because the clients act on some lines of their own, such as
/// `go` in `sqlite3`.
fn predicate_problem(predicate: &str) -> Option<String> {
    let refuse = |what: &str| Some(format!("must be one SQL expression without {what}"));
    if predicate.chars().any(char::is_control) {
        return refuse("line breaks or other control characters");
    }
    if predicate.contains('\\') {
        return refuse("backslashes");
    }

    let mut quote: Option<char> = None;
    let mut depth = 0usize;
    let mut chars = predicate.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(open) = quote {
            // A doubled quote closes and reopens, which leaves the state unchanged.
            if c == open {
                quote = None;
            }
            continue;
        }
        match (c, chars.peek()) {
            ('\'' | '"', _) => quote = Some(c),
            (';', _) => return refuse("';'"),
            ('-', Some('-')) | ('/', Some('*')) | ('#', _) => {
                return refuse("comments ('--', '/*', '#')")
            }
            ('$' | '`' | '[' | ']', _) => {
                return refuse("'$', '`' or brackets outside quotes");
            }
            ('(', _) => depth += 1,
            (')', _) => match depth.checked_sub(1) {
                Some(d) => depth = d,
                None => return refuse("unbalanced parentheses"),
            },
            _ => {}
        }
    }
    if quote.is_some() {
        return refuse("unterminated quotes");
    }
    if depth > 0 {
        return refuse("unbalanced parentheses");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Index, IndexSource};

    #[test]
    fn test_predicates_that_stay_one_expression() {
        for ok in [
            "",
            "status = 'active'",
            "deleted_at IS NULL",
            "(n > 1 OR n < -1) AND lower(\"Name\") <> 'it''s; -- /* # $$ [`'",
            "\"odd;\"\"name\" = 1",
            "n::int - 1 > 0 AND data ->> 'k' = 'é'",
        ] {
            assert_eq!(predicate_problem(ok), None, "{ok}");
        }
    }

    #[test]
    fn test_predicates_that_could_leave_the_statement() {
        for bad in [
            "n > 1 -- recent only",
            "n > 1; DROP TABLE users",
            "n > 1 /* x",
            "n > 1 # x",
            "n > 1\ngo\nDROP TABLE users",
            "n > 1\0",
            "code = 'a\\'; DROP TABLE users; --'",
            "code = E'\\''",
            "\\! id",
            "code = $$'$$; DROP TABLE users; --'",
            "[x'] > 1; DROP TABLE users; --'",
            "`x'` > 1; DROP TABLE users; --'",
            "n > 1) ; (",
            "(n > 1",
            "n > 1)",
            ")(",
            "code = 'a",
            "\"code = 1",
            "code = 'a''",
        ] {
            assert!(predicate_problem(bad).is_some(), "accepted {bad:?}");
        }
    }

    #[test]
    fn test_index_error_names_entity_index_and_key() {
        let mut entity = Entity::new("User");
        entity.indexes.push(Index {
            name: "by_id".into(),
            fields: vec!["id".into()],
            unique: false,
            where_clause: None,
            method: Some("btree (id); DROP TABLE users; --".into()),
            source: IndexSource::Manual,
        });
        let err = check_index_sql("User", &entity).unwrap_err().to_string();
        assert!(err.contains("User: index by_id: method must be"), "{err}");

        for (method, ok) in [
            ("gin", true),
            ("my_am2", true),
            ("2x", false),
            ("a b", false),
        ] {
            entity.indexes[0].method = Some(method.into());
            assert_eq!(check_index_sql("User", &entity).is_ok(), ok, "{method}");
        }
    }
}
