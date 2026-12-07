//! Handlebars, as dotprompt writes it, to the Jinja our core renders. Only what a prompt uses:
//! interpolation, `if`/`unless`/`each` with `else`, comments, whitespace control, and the
//! dotprompt helpers `role` and `history`. Anything else is refused by name and line rather
//! than translated into something that renders differently. See D-046.

use std::fmt::Write as _;

/// What the converted body needs from its frontmatter.
pub struct Converted {
    pub body: String,
    /// `{{history}}` became `{{ history(messages) }}`: `messages` must be declared.
    pub uses_history: bool,
}

/// The input that dotprompt's `{{history}}` reads: the render's `messages`.
pub const HISTORY_INPUT: &str = "messages";

struct Each {
    /// Byte offset in the output where this loop's `{% for %}` tag starts, so it can be rewritten
    /// as an `items` loop once the body turns out to read `@key`.
    open_at: usize,
    open_len: usize,
    item: String,
    collection: String,
    uses_key: bool,
}

enum Block {
    If(String),
    Each(Each),
}

impl Block {
    fn name(&self) -> &str {
        match self {
            Block::If(name) => name,
            Block::Each(_) => "each",
        }
    }
}

struct Converter<'a> {
    /// Declared inputs. Inside `#each`, a bare name that is not one of these is the item's field,
    /// which is how Handlebars resolves it.
    inputs: &'a [String],
    out: String,
    stack: Vec<Block>,
    errors: Vec<String>,
    uses_history: bool,
    line: usize,
}

/// Converts `source`. Errors name the line and the construct, one per problem found.
pub fn to_jinja(source: &str, inputs: &[String]) -> Result<Converted, Vec<String>> {
    let mut c = Converter {
        inputs,
        out: String::with_capacity(source.len() + 64),
        stack: Vec::new(),
        errors: Vec::new(),
        uses_history: false,
        line: 1,
    };
    let mut rest = source;
    while let Some(at) = rest.find("{{") {
        let escaped = rest[..at].ends_with('\\');
        let text = if escaped {
            &rest[..at - 1]
        } else {
            &rest[..at]
        };
        c.literal(text);
        c.line += rest[..at].matches('\n').count();
        rest = &rest[at..];

        let (close, triple) = if rest.starts_with("{{{") {
            ("}}}", true)
        } else if rest.starts_with("{{!--") {
            ("--}}", false)
        } else {
            ("}}", false)
        };
        let Some(end) = rest.find(close) else {
            c.error("a `{{` is never closed");
            rest = "";
            break;
        };
        let tag = &rest[..end + close.len()];
        rest = &rest[end + close.len()..];
        if escaped {
            // `\{{name}}` renders the braces and the name as they are.
            c.literal(tag);
        } else {
            let inner = &tag[if triple { 3 } else { 2 }..tag.len() - close.len()];
            c.tag(inner, close == "--}}");
        }
        c.line += tag.matches('\n').count();
    }
    c.literal(rest);
    for open in c.stack.iter().rev() {
        c.errors
            .push(format!("`{{{{#{}}}}}` is never closed", open.name()));
    }
    if c.errors.is_empty() {
        Ok(Converted {
            body: c.out,
            uses_history: c.uses_history,
        })
    } else {
        Err(c.errors)
    }
}

impl Converter<'_> {
    fn error(&mut self, message: &str) {
        self.errors.push(format!("line {}: {message}", self.line));
    }

    /// Text outside tags. Jinja would read `{%` and `{#` in it as syntax; Handlebars does not.
    fn literal(&mut self, text: &str) {
        let mut rest = text;
        while let Some(at) = rest.find('{') {
            self.out.push_str(&rest[..at]);
            let tail = &rest[at..];
            let special = ["{%", "{#", "{{"].into_iter().find(|s| tail.starts_with(s));
            match special {
                Some(s) => {
                    let _ = write!(self.out, "{{{{ '{s}' }}}}");
                    rest = &tail[2..];
                }
                None => {
                    self.out.push_str(&tail[..1]);
                    rest = &tail[1..];
                }
            }
        }
        self.out.push_str(rest);
    }

    fn tag(&mut self, inner: &str, long_comment: bool) {
        let (trim_left, inner) = match inner.strip_prefix('~') {
            Some(rest) => ("-", rest),
            None => ("", inner),
        };
        let (trim_right, inner) = match inner.strip_suffix('~') {
            Some(rest) => ("-", rest),
            None => ("", inner),
        };
        let inner = inner.trim();

        if long_comment || inner.starts_with('!') {
            let text = inner.trim_start_matches('!').trim_start_matches("--");
            let _ = write!(
                self.out,
                "{{#{trim_left} {} {trim_right}#}}",
                text.replace("#}", "# }").trim()
            );
            return;
        }
        if let Some(open) = inner.strip_prefix('#') {
            return self.open(open.trim(), trim_left, trim_right);
        }
        if let Some(name) = inner.strip_prefix('/') {
            return self.close(name.trim(), trim_left, trim_right);
        }
        if inner == "else" || inner == "^" {
            let _ = write!(self.out, "{{%{trim_left} else {trim_right}%}}");
            return;
        }
        if inner.starts_with('>') {
            return self.error(&format!(
                "partials (`{{{{{inner}}}}}`) are not imported yet"
            ));
        }
        let words = words(inner);
        match words.as_slice() {
            [helper, role] if helper == "role" => match unquote(role) {
                Some(role) if ["system", "user", "model", "assistant"].contains(&role) => {
                    // dotprompt calls the model's turns `model`; our core calls them `assistant`.
                    let role = if role == "model" { "assistant" } else { role };
                    let _ = write!(
                        self.out,
                        "{{{{{trim_left} role(\"{role}\") {trim_right}}}}}"
                    );
                }
                _ => self.error(&format!(
                    "`{{{{{inner}}}}}`: role takes \"system\", \"user\" or \"model\""
                )),
            },
            [helper] if helper == "history" => {
                self.uses_history = true;
                let _ = write!(
                    self.out,
                    "{{{{{trim_left} history({HISTORY_INPUT}) {trim_right}}}}}"
                );
            }
            [helper, ..] if ["json", "media", "section"].contains(&helper.as_str()) => {
                self.error(&format!("the `{helper}` helper has no equivalent here yet"));
            }
            [path] => {
                if let Some(expr) = self.path(path) {
                    let _ = write!(self.out, "{{{{{trim_left} {expr} {trim_right}}}}}");
                }
            }
            _ => self.error(&format!(
                "`{{{{{inner}}}}}` calls a custom helper, which cannot be imported"
            )),
        }
    }

    fn open(&mut self, open: &str, trim_left: &str, trim_right: &str) {
        let words = words(open);
        let Some((helper, args)) = words.split_first() else {
            return self.error("an empty `{{#}}` block");
        };
        let condition = match (helper.as_str(), args) {
            ("if", [value]) => self.value(value),
            ("unless", [value]) => self.value(value).map(|v| format!("not {v}")),
            ("ifEquals" | "unlessEquals", [a, b]) => {
                let op = if helper == "ifEquals" { "==" } else { "!=" };
                match (self.value(a), self.value(b)) {
                    (Some(a), Some(b)) => Some(format!("{a} {op} {b}")),
                    _ => None,
                }
            }
            ("each", [collection, rest @ ..]) => {
                let item = match rest {
                    [] => format!("item{}", self.depth_suffix()),
                    [as_kw, name, ..] if as_kw == "as" => name.trim_matches('|').to_string(),
                    _ => {
                        return self
                            .error(&format!("`{{{{#{open}}}}}` is not an `each` we can read"));
                    }
                };
                let Some(collection) = self.value(collection) else {
                    return;
                };
                let tag = format!("{{%{trim_left} for {item} in {collection} {trim_right}%}}");
                self.stack.push(Block::Each(Each {
                    open_at: self.out.len(),
                    open_len: tag.len(),
                    item,
                    collection,
                    uses_key: false,
                }));
                self.out.push_str(&tag);
                return;
            }
            ("with", _) => {
                return self
                    .error("`#with` blocks are not imported yet: use the full path instead");
            }
            _ => {
                return self.error(&format!(
                    "`{{{{#{open}}}}}` is a block helper we cannot import"
                ));
            }
        };
        if let Some(condition) = condition {
            let _ = write!(self.out, "{{%{trim_left} if {condition} {trim_right}%}}");
            self.stack.push(Block::If(helper.clone()));
        }
    }

    fn close(&mut self, name: &str, trim_left: &str, trim_right: &str) {
        let Some(open) = self.stack.pop() else {
            return self.error(&format!("`{{{{/{name}}}}}` closes nothing"));
        };
        if open.name() != name {
            return self.error(&format!(
                "`{{{{/{name}}}}}` closes `{{{{#{}}}}}`",
                open.name()
            ));
        }
        match open {
            Block::If(_) => {
                let _ = write!(self.out, "{{%{trim_left} endif {trim_right}%}}");
            }
            Block::Each(each) => {
                if each.uses_key {
                    let opener = &self.out[each.open_at..each.open_at + each.open_len];
                    let rewritten = opener.replacen(
                        &format!(" for {} in {} ", each.item, each.collection),
                        &format!(" for key, {} in {}|items ", each.item, each.collection),
                        1,
                    );
                    self.out
                        .replace_range(each.open_at..each.open_at + each.open_len, &rewritten);
                }
                let _ = write!(self.out, "{{%{trim_left} endfor {trim_right}%}}");
            }
        }
    }

    fn depth_suffix(&self) -> String {
        let depth = self
            .stack
            .iter()
            .filter(|b| matches!(b, Block::Each(_)))
            .count();
        if depth == 0 {
            String::new()
        } else {
            (depth + 1).to_string()
        }
    }

    /// A literal or a path, as a Jinja expression.
    fn value(&mut self, word: &str) -> Option<String> {
        if word.starts_with('"') || word.starts_with('\'') {
            return Some(word.to_string());
        }
        match word {
            "true" | "false" => return Some(word.to_string()),
            "null" | "undefined" => return Some("none".into()),
            _ if word.parse::<f64>().is_ok() => return Some(word.to_string()),
            _ => {}
        }
        self.path(word)
    }

    /// A Handlebars path, resolved the way Handlebars resolves it inside `#each`.
    fn path(&mut self, path: &str) -> Option<String> {
        if !path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.@/".contains(c))
        {
            self.error(&format!("`{path}` is not a path we can read"));
            return None;
        }
        let innermost = self.stack.iter_mut().rev().find_map(|b| match b {
            Block::Each(each) => Some(each),
            Block::If(_) => None,
        });
        if let Some(rest) = path.strip_prefix("@root.") {
            return Some(rest.to_string());
        }
        if let Some(rest) = path.strip_prefix("../") {
            // One level up from the innermost loop: the root when there is only one.
            return Some(rest.to_string());
        }
        match (path, innermost) {
            ("@index", Some(_)) => Some("loop.index0".into()),
            ("@first", Some(_)) => Some("loop.first".into()),
            ("@last", Some(_)) => Some("loop.last".into()),
            ("@key", Some(each)) => {
                each.uses_key = true;
                Some("key".into())
            }
            ("this", Some(each)) => Some(each.item.clone()),
            (_, Some(each)) if path.starts_with("this.") => {
                Some(format!("{}.{}", each.item, &path[5..]))
            }
            (_, Some(each)) => {
                let head = path.split('.').next().unwrap_or(path);
                if self.inputs.iter().any(|i| i == head) || head == each.item {
                    Some(path.to_string())
                } else {
                    Some(format!("{}.{path}", each.item))
                }
            }
            (_, None) if path.starts_with('@') || path.starts_with("this") => {
                if path == "this" || path.starts_with('@') {
                    self.error(&format!("`{path}` outside `#each` has no equivalent"));
                    None
                } else {
                    Some(path[5..].to_string())
                }
            }
            (_, None) => Some(path.to_string()),
        }
    }
}

/// Splits on whitespace, keeping quoted strings whole.
fn words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    for c in text.chars() {
        match quote {
            Some(q) => {
                current.push(c);
                if c == q {
                    quote = None;
                }
            }
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                current.push(c);
            }
            None if c.is_whitespace() => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            }
            None => current.push(c),
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn unquote(word: &str) -> Option<&str> {
    word.strip_prefix('"')
        .and_then(|w| w.strip_suffix('"'))
        .or_else(|| word.strip_prefix('\'').and_then(|w| w.strip_suffix('\'')))
}
