//! Reads a Dockerfile: lines, stages, quoting and `$variables`. What the instructions do is `plan`'s job.

use anyhow::{Context, Result, bail};

#[derive(Debug, PartialEq)]
pub struct Instr {
    pub line: usize,
    /// Upper case, e.g. `RUN`.
    pub name: String,
    /// `--flag=value` (or `--flag`, with an empty value) given before the arguments.
    pub flags: Vec<(String, String)>,
    pub rest: String,
}

pub struct Stage {
    pub line: usize,
    /// Image reference or earlier stage, variables not yet replaced.
    pub from: String,
    pub platform: Option<String>,
    pub name: Option<String>,
    pub instrs: Vec<Instr>,
}

pub struct Dockerfile {
    /// The `ARG`s before the first `FROM`.
    pub args: Vec<Instr>,
    pub stages: Vec<Stage>,
}

const KNOWN: [&str; 12] = ["RUN", "COPY", "ADD", "ENV", "ARG", "WORKDIR", "USER", "CMD", "ENTRYPOINT", "EXPOSE", "LABEL", "FROM"];

/// Refuses what forge does not support, so a build never quietly differs from what the file says.
pub fn parse(text: &str) -> Result<Dockerfile> {
    let mut file = Dockerfile { args: vec![], stages: vec![] };
    for (line, text) in logical_lines(text)? {
        let at = || format!("line {line}: {text}");
        let (name, rest) = text.split_once(char::is_whitespace).unwrap_or((&text, ""));
        let name = name.to_ascii_uppercase();
        if !KNOWN.contains(&name.as_str()) {
            bail!("line {line}: {name} is not supported (forge knows {})", KNOWN.join(", "));
        }
        let (flags, rest) = flags(rest.trim());
        if matches!(name.as_str(), "RUN" | "COPY" | "ADD") && has_heredoc(rest) {
            bail!("line {line}: heredocs (<<EOF) are not supported; join the lines with && and \\ instead");
        }
        if rest.is_empty() {
            bail!("line {line}: {name} needs an argument");
        }
        let instr = Instr { line, name, flags, rest: rest.to_string() };
        if instr.name == "FROM" {
            let w: Vec<&str> = instr.rest.split_whitespace().collect();
            let name = match w[..] {
                [_] => None,
                [_, as_, name] if as_.eq_ignore_ascii_case("as") => Some(name.to_ascii_lowercase()),
                _ => bail!("{}: want FROM IMAGE [AS NAME]", at()),
            };
            let mut platform = None;
            for (k, v) in instr.flags {
                match k.as_str() {
                    "platform" => platform = Some(v),
                    _ => bail!("line {line}: FROM --{k} is not supported"),
                }
            }
            file.stages.push(Stage { line, from: w[0].to_string(), platform, name, instrs: vec![] });
        } else if let Some(s) = file.stages.last_mut() {
            s.instrs.push(instr);
        } else if instr.name == "ARG" {
            file.args.push(instr);
        } else {
            bail!("{}: only ARG may come before the first FROM", at());
        }
    }
    if file.stages.is_empty() {
        bail!("no FROM instruction");
    }
    Ok(file)
}

/// Lines with `\` continuations joined, comments and blank lines dropped, and the number each starts at.
fn logical_lines(text: &str) -> Result<Vec<(usize, String)>> {
    let mut out = vec![];
    let mut open: Option<(usize, String)> = None;
    let mut directives = true;
    for (i, raw) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let line = raw.trim();
        if let Some(comment) = line.strip_prefix('#') {
            let directive = comment.split_once('=').map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim()));
            if directives && directive.is_some_and(|(k, v)| k == "escape" && v != "\\") {
                bail!("line {}: only \\ is supported as the escape character", i + 1);
            }
            continue;
        }
        directives = false;
        if line.is_empty() {
            continue;
        }
        let (n, mut joined) = open.take().unwrap_or((i + 1, String::new()));
        // Indentation is kept inside a continued line: it can matter to the shell.
        let part = if joined.is_empty() { line } else { raw.trim_end() };
        match part.strip_suffix('\\') {
            Some(head) => {
                joined.push_str(head);
                open = Some((n, joined));
            }
            None => {
                joined.push_str(part);
                out.push((n, joined));
            }
        }
    }
    out.extend(open); // a trailing `\` at the end of the file
    Ok(out)
}

fn flags(mut rest: &str) -> (Vec<(String, String)>, &str) {
    let mut flags = vec![];
    while let Some(f) = rest.strip_prefix("--") {
        let (flag, tail) = f.split_once(char::is_whitespace).unwrap_or((f, ""));
        let (k, v) = flag.split_once('=').unwrap_or((flag, ""));
        flags.push((k.to_string(), v.to_string()));
        rest = tail.trim_start();
    }
    (flags, rest)
}

/// `<<EOF`, `<<-EOF`, `<<"EOF"`; not `<<<` or a shift like `$((1<<2))`.
fn has_heredoc(s: &str) -> bool {
    s.match_indices("<<").any(|(i, _)| {
        let word = s[i + 2..].trim_start_matches(['-', '"', '\'']);
        !s[..i].ends_with('<') && word.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
    })
}

/// The JSON form of RUN, CMD, COPY, …: `["a", "b"]`.
pub fn json(rest: &str) -> Option<Vec<String>> {
    rest.starts_with('[').then(|| serde_json::from_str(rest).ok()).flatten()
}

/// Splits into words at unquoted spaces, removing quotes and replacing `$NAME`, `${NAME}`, `${NAME:-default}`
/// and `${NAME:+other}`, but not inside single quotes. A variable's value is never split.
pub fn words(text: &str, var: &dyn Fn(&str) -> Option<String>) -> Result<Vec<String>> {
    let c: Vec<char> = text.chars().collect();
    let mut out = vec![];
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        match ch {
            '\'' | '"' if quote.is_none() => {
                quote = Some(ch);
                word.get_or_insert_default();
            }
            _ if quote == Some(ch) => quote = None,
            '\\' if quote != Some('\'') && i + 1 < c.len() => {
                i += 1;
                // Inside double quotes a backslash is only special before these.
                if quote.is_some() && !matches!(c[i], '"' | '\\' | '$') {
                    word.get_or_insert_default().push('\\');
                }
                word.get_or_insert_default().push(c[i]);
            }
            '$' if quote != Some('\'') => {
                let (value, next) = variable(&c, i, var)?;
                // An unquoted variable with no value leaves no word behind.
                if !value.is_empty() || quote.is_some() {
                    word.get_or_insert_default().push_str(&value);
                }
                i = next;
                continue;
            }
            _ if quote.is_none() && ch.is_whitespace() => out.extend(word.take()),
            _ => word.get_or_insert_default().push(ch),
        }
        i += 1;
    }
    if let Some(q) = quote {
        bail!("unclosed {q} in {text}");
    }
    out.extend(word);
    Ok(out)
}

/// The value of the `$…` at `c[i]` and the index after it.
fn variable(c: &[char], i: usize, var: &dyn Fn(&str) -> Option<String>) -> Result<(String, usize)> {
    let name_end = |from: usize| (from..c.len()).find(|&j| !(c[j].is_ascii_alphanumeric() || c[j] == '_')).unwrap_or(c.len());
    if c.get(i + 1) != Some(&'{') {
        let end = name_end(i + 1);
        let name: String = c[i + 1..end].iter().collect();
        return Ok(if name.is_empty() { ("$".into(), i + 1) } else { (var(&name).unwrap_or_default(), end) });
    }
    let end = name_end(i + 2);
    let name: String = c[i + 2..end].iter().collect();
    let mut depth = 1;
    let close = (end..c.len()).find(|&j| {
        depth += match c[j] {
            '{' => 1,
            '}' => -1,
            _ => 0,
        };
        depth == 0
    });
    let close = close.with_context(|| format!("unclosed ${{{name}"))?;
    let op: String = c[end..close].iter().collect();
    let value = var(&name);
    let filled = value.as_ref().is_some_and(|v| !v.is_empty());
    let word = |w: &str| Ok::<_, anyhow::Error>(words(w, var)?.join(" "));
    let text = if op.is_empty() {
        value.unwrap_or_default()
    } else if let Some(w) = op.strip_prefix(":-") {
        if filled { value.unwrap() } else { word(w)? }
    } else if let Some(w) = op.strip_prefix(":+") {
        if filled { word(w)? } else { String::new() }
    } else if let Some(w) = op.strip_prefix('-') {
        match value {
            Some(v) => v,
            None => word(w)?,
        }
    } else {
        bail!("${{{name}{op}}} is not supported");
    };
    Ok((text, close + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_stages_flags_and_continued_lines() {
        let f = parse(
            "# syntax=docker/dockerfile:1\nARG V=1.27\n\nFROM --platform=$BUILDPLATFORM golang:$V as Build\nRUN --mount=type=cache,target=/x go \\\n  # a comment\n\n  build ./...\nFROM scratch\ncopy --from=build --chown=1:1 /a /b\n",
        )
        .unwrap();
        assert_eq!((f.args.len(), f.stages.len()), (1, 2));
        let s = &f.stages[0];
        assert_eq!((s.from.as_str(), s.name.as_deref(), s.platform.as_deref(), s.line), ("golang:$V", Some("build"), Some("$BUILDPLATFORM"), 4));
        assert_eq!(s.instrs, [Instr { line: 5, name: "RUN".into(), flags: vec![("mount".into(), "type=cache,target=/x".into())], rest: "go   build ./...".into() }]);
        let copy = &f.stages[1].instrs[0];
        assert_eq!((copy.name.as_str(), copy.flags.len(), copy.rest.as_str()), ("COPY", 2, "/a /b"));
    }

    #[test]
    fn refuses_what_it_cannot_do() {
        let err = |t: &str| parse(t).err().expect(t).to_string();
        assert!(err("FROM a\nVOLUME /x").contains("line 2: VOLUME is not supported"));
        assert!(err("FROM a\nRUN <<EOF\necho\nEOF").contains("heredocs"));
        assert!(err("RUN x").contains("before the first FROM"));
        assert!(err("# escape=`\nFROM a").contains("escape"));
        assert!(err("# nothing").contains("no FROM"));
        assert!(err("FROM a b").contains("want FROM"));
        assert!(err("FROM a\nCOPY").contains("needs an argument"));
        parse("FROM a\nRUN echo $((1<<2)) && cat <<<x").unwrap();
    }

    #[test]
    fn splits_words_and_replaces_variables() {
        let var = |n: &str| match n {
            "A" => Some("one two".to_string()),
            "EMPTY" => Some(String::new()),
            _ => None,
        };
        let w = |t: &str| words(t, &var).unwrap();
        assert_eq!(w(r#"a "b c" d\ e 'x $A'"#), ["a", "b c", "d e", "x $A"]);
        assert_eq!(w("K=$A ${A}x $NO z"), ["K=one two", "one twox", "z"]);
        assert_eq!(w(r#"${NO:-d} ${EMPTY:-e} ${EMPTY-f}"" ${A:+yes} ${NO:+no} ${NO:-${A}}"#), ["d", "e", "", "yes", "one two"]);
        assert_eq!(w(r#"\$A "$" "a\nb" """#), ["$A", "$", "a\\nb", ""]);
        assert!(words("'open", &var).is_err() && words("${A", &var).is_err() && words("${A%x}", &var).is_err());
    }
}
