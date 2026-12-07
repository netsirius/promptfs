//! Shared partials: `{% include "support/tone" %}`, `{% import "support/macros" as m %}`,
//! `{% from "…" import x %}` and `{% extends "…" %}` load `partials/<id>.jinja`. See D-050.
//!
//! The same rules as `knowledge()` (D-049): the id is a string literal, so the partials a prompt
//! uses are known before it renders, and they are read at the prompt's own commit.

use crate::knowledge::{DependencyProblem, for_each_tag, line_of, literal};

/// Where partials live in a managed repository. Contract, like `prompts/`.
pub const PARTIALS_ROOT: &str = "partials";

/// Not `.md`: an OKF consumer reading the repository would take a Markdown file without a
/// `type` for a broken concept (D-040).
pub const PARTIAL_SUFFIX: &str = ".jinja";

/// The statements that load another template, each followed by its name.
const LOADERS: [&str; 4] = ["include", "import", "from", "extends"];

/// The repository path of a partial (`support/tone` → `partials/support/tone.jinja`).
pub fn partial_path(id: &str) -> String {
    format!("{PARTIALS_ROOT}/{id}{PARTIAL_SUFFIX}")
}

/// One statement that loads a partial.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncludeRef {
    pub id: String,
    /// 1-based, counted in the scanned text.
    pub line: usize,
}

/// Every partial a Jinja body loads, in order. A loader whose name is not a string literal is
/// an error with its line: a partial the builder cannot see would fail only in production.
pub fn scan(body: &str) -> Result<Vec<IncludeRef>, (usize, DependencyProblem)> {
    let mut refs = Vec::new();
    for_each_tag(body, |is_statement, inner, inner_start| {
        if !is_statement {
            return Ok(());
        }
        let trimmed = inner.trim_start_matches(['-', '+']);
        let statement = trimmed.trim_start();
        let Some(keyword) = LOADERS.into_iter().find(|keyword| {
            statement
                .strip_prefix(keyword)
                .is_some_and(|rest| rest.starts_with(char::is_whitespace))
        }) else {
            return Ok(());
        };
        let offset = inner.len() - statement.len();
        let line = line_of(body, inner_start + offset);
        let argument = statement[keyword.len()..].trim_start();
        let (id, _) = literal(argument).ok_or((line, DependencyProblem::IncludeNotLiteral))?;
        if !is_partial_id(id) {
            return Err((line, DependencyProblem::BadPartialId));
        }
        refs.push(IncludeRef {
            id: id.to_string(),
            line,
        });
        Ok(())
    })?;
    Ok(refs)
}

/// A relative path of plain segments, without the `.jinja`.
pub fn is_partial_id(id: &str) -> bool {
    let plain = |segment: &str| {
        !segment.is_empty()
            && segment != "."
            && segment != ".."
            && segment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    id.split('/').all(plain) && !id.ends_with(PARTIAL_SUFFIX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(body: &str) -> Vec<(String, usize)> {
        scan(body)
            .expect("scans")
            .into_iter()
            .map(|r| (r.id, r.line))
            .collect()
    }

    #[test]
    fn every_loading_statement_is_found_with_its_line() {
        let body = "{% include \"support/tone\" %}\n{%- import 'macros' as m -%}\n{% from \"x/y\" import z %}\n{% extends \"base\" %}";
        assert_eq!(
            ids(body),
            [
                ("support/tone".into(), 1),
                ("macros".into(), 2),
                ("x/y".into(), 3),
                ("base".into(), 4)
            ]
        );
    }

    #[test]
    fn prose_expressions_and_other_statements_are_not_loaders() {
        let body = "include this\n{{ include }}\n{% if included %}{% endif %}\n{% raw %}{% include \"no\" %}{% endraw %}";
        assert!(ids(body).is_empty());
    }

    #[test]
    fn a_dynamic_or_bad_name_is_refused_with_its_line() {
        assert_eq!(
            scan("a\n{% include name %}").unwrap_err(),
            (2, DependencyProblem::IncludeNotLiteral)
        );
        assert_eq!(
            scan("{% include [\"a\", \"b\"] %}").unwrap_err().1,
            DependencyProblem::IncludeNotLiteral
        );
        for bad in ["../x", "/abs", "tone.jinja", "a//b"] {
            assert_eq!(
                scan(&format!("{{% include \"{bad}\" %}}")).unwrap_err().1,
                DependencyProblem::BadPartialId,
                "{bad}"
            );
        }
    }
}
