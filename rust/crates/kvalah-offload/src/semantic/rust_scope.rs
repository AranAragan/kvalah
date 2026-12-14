//! Closed Rust 2024 subset. A complete scalar function, optional local generic
//! identity module and named alias. Scope nodes are created AFTER initializers.
//! No guesses for other grammars, macros, module discovery or type dispatch.
use super::{Binding, Control, Definition, Error, Key, Location, Result, Unit, Usage, sha};

const MAX_TOKENS: usize = 2048;
const TYPES: &[&str] = &["bool", "u32", "u64", "i32", "i64"];
const RESERVED: &str = "as break const continue crate else enum extern false fn for if impl in let loop match mod move mut pub ref return self Self static struct super trait true type unsafe use where while async await dyn abstract become box do final macro override priv typeof unsized virtual yield try gen union raw safe macro_rules yeet";

#[derive(Clone, Copy)]
struct Token<'a> {
    text: &'a str,
    byte: usize,
}

fn lex(source: &str) -> Result<Vec<Token<'_>>> {
    if !source.is_ascii() || source.len() > 32768 {
        return Err(Error::ParseFailed);
    }
    let bytes = source.as_bytes();
    let mut tokens = vec![];
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        match bytes[i] {
            b' ' | b'\n' | b'\t' | b'\r' => {
                i += 1;
                continue;
            }
            b'a'..=b'z' | b'A'..=b'Z' => {
                i += 1;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
            }
            b'-' if bytes.get(i + 1) == Some(&b'>') => i += 2,
            b':' if bytes.get(i + 1) == Some(&b':') => i += 2,
            b'(' | b')' | b'{' | b'}' | b'<' | b'>' | b':' | b'=' | b'|' | b';' => i += 1,
            _ => return Err(Error::ParseFailed),
        }
        if i - start > 80 || tokens.len() == MAX_TOKENS {
            return Err(Error::Budget);
        }
        tokens.push(Token {
            text: &source[start..i],
            byte: start,
        });
    }
    Ok(tokens)
}

struct Parser<'a> {
    tokens: std::iter::Peekable<std::vec::IntoIter<Token<'a>>>,
    unit: Unit,
    key: &'a Key,
}

impl<'a> Parser<'a> {
    fn eat(&mut self, word: &str) -> bool {
        self.tokens.next_if(|tok| tok.text == word).is_some()
    }
    fn need(&mut self, word: &str) -> Result<()> {
        self.eat(word).then_some(()).ok_or(Error::ParseFailed)
    }
    fn name(&mut self) -> Result<Token<'a>> {
        self.tokens
            .next()
            .filter(|t| {
                t.text.as_bytes()[0].is_ascii_alphabetic()
                    && !RESERVED.split_ascii_whitespace().any(|k| k == t.text)
                    && !TYPES.contains(&t.text)
            })
            .ok_or(Error::ParseFailed)
    }
    fn bind(&mut self, scope: usize, token: Token<'_>, annotation: &str) -> Result<usize> {
        let idx = self.unit.defs.len();
        let id = sha(&serde_json::to_vec(&(self.key, token.byte)).map_err(|_| Error::ParseFailed)?);
        self.unit.bind(scope, token.text, Binding::Def(idx));
        self.unit.defs.push(Definition {
            id,
            name: token.text.into(),
            location: Location {
                path: self.key.path.clone(),
                byte: token.byte,
            },
            annotation: Some(annotation.into()),
            exported: false,
        });
        Ok(idx)
    }
    fn usage(&mut self, origin: usize, token: Token<'_>, call: bool) -> Result<()> {
        let mut scope = Some(origin);
        while let Some(s) = scope {
            if let Some(binding) = self.unit.scopes[s].names.get(token.text) {
                let Binding::Def(index) = binding else {
                    return Err(Error::ParseFailed);
                };
                let callable = matches!(
                    self.unit.defs[*index].annotation.as_deref(),
                    Some("closure" | "fn")
                );
                if callable != call {
                    return Err(Error::ParseFailed);
                }
                self.unit.uses.push(Usage {
                    scope: origin,
                    name: token.text.into(),
                    byte: token.byte,
                    call,
                });
                return Ok(());
            }
            scope = self.unit.scopes[s].parent;
        }
        Err(Error::ParseFailed)
    }
    fn expression(&mut self, scope: usize) -> Result<()> {
        let head = self.name()?;
        let call = self.eat("(");
        self.usage(scope, head, call)?;
        if call {
            let arg = self.name()?;
            self.usage(scope, arg, false)?;
            self.need(")")?;
        }
        Ok(())
    }
    // A named import is followed to its actual definition only when the
    // complete module, public function and matching import are all here.
    fn module(&mut self) -> Result<(&'a str, &'a str)> {
        let module = self.name()?;
        self.need("{")?;
        self.need("pub")?;
        self.need("fn")?;
        let fun = self.name()?;
        let namespace = self.unit.add_scope(None, None);
        let id = self.bind(namespace, fun, "fn")?;
        self.need("<")?;
        let generic = self.name()?;
        self.need(">")?;
        self.need("(")?;
        let arg = self.name()?;
        if [generic.text, fun.text].contains(&arg.text) || generic.text == fun.text {
            return Err(Error::ParseFailed);
        }
        self.need(":")?;
        self.need(generic.text)?;
        self.need(")")?;
        self.need("->")?;
        self.need(generic.text)?;
        self.need("{")?;
        let local = self
            .unit
            .add_scope(None, Some(self.unit.defs[id].id.clone()));
        self.bind(local, arg, generic.text)?;
        let tail = self.name()?;
        self.usage(local, tail, false)?;
        self.need("}")?;
        self.need("}")?;
        self.need("use")?;
        self.need("crate")?;
        self.need("::")?;
        self.need(module.text)?;
        self.need("::")?;
        self.need(fun.text)?;
        self.need("as")?;
        let alias = self.name()?;
        self.need(";")?;
        if alias.text == module.text {
            return Err(Error::ParseFailed);
        }
        self.unit.bind(0, alias.text, Binding::Def(id));
        Ok((module.text, alias.text))
    }
    fn program(mut self, c: &Control) -> Result<Unit> {
        self.unit.add_scope(None, None);
        let helper = if self.eat("mod") {
            Some(self.module()?)
        } else {
            None
        };
        self.eat("pub");
        self.need("fn")?;
        let name = self.name()?;
        if helper.is_some_and(|(m, a)| name.text == m || name.text == a) {
            return Err(Error::ParseFailed);
        }
        self.need("(")?;
        let arg = self.name()?;
        if arg.text == name.text {
            return Err(Error::ParseFailed);
        }
        self.need(":")?;
        let ty = self
            .tokens
            .next()
            .filter(|v| TYPES.contains(&v.text))
            .ok_or(Error::ParseFailed)?
            .text;
        self.need(")")?;
        self.need("->")?;
        self.need(ty)?;
        self.need("{")?;
        let mut scope = self.unit.add_scope(Some(0), None);
        self.bind(scope, arg, ty)?;
        let mut count = 0;
        while self.eat("let") {
            c.check()?;
            count += 1;
            if count > 64 {
                return Err(Error::Budget);
            }
            let variable = self.name()?;
            self.need("=")?;
            let annotation = if self.eat("|") {
                let param = self.name()?;
                self.need(":")?;
                self.need(ty)?;
                self.need("|")?;
                let local = self.unit.add_scope(Some(scope), None);
                self.bind(local, param, ty)?;
                self.expression(local)?;
                "closure"
            } else {
                self.expression(scope)?;
                ty
            };
            self.need(";")?;
            scope = self.unit.add_scope(Some(scope), None);
            self.bind(scope, variable, annotation)?;
        }
        if helper.is_none() && count == 0 {
            return Err(Error::ParseFailed);
        }
        self.expression(scope)?;
        self.need("}")?;
        if self.tokens.next().is_some() || self.unit.tainted {
            return Err(Error::ParseFailed);
        }
        c.check()?;
        Ok(self.unit)
    }
}

pub(super) fn parse(key: &Key, source: &str, c: &Control) -> Result<Unit> {
    c.check()?;
    Parser {
        tokens: lex(source)?.into_iter().peekable(),
        unit: Unit::default(),
        key,
    }
    .program(c)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Workspace,
        semantic::{Index, Resolution},
    };
    use std::{fs, time::Duration};

    const SOURCE: &str = concat!(
        "mod tools { pub fn echo<T>(arg: T) -> T { arg } }\n",
        "use crate::tools::echo as relay;\n",
        "pub fn f(x: u32) -> u32 {\n",
        "    let x = relay(x);\n",
        "    let kept = |v: u32| x;\n",
        "    let same = |x: u32| x;\n",
        "    let y = same(x);\n",
        "    kept(y)\n}\n"
    );

    #[test]
    fn complete_lexical_scopes_only() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("lib.rs");
        let w = Workspace::open(d.path(), &[]).unwrap();
        let mut index = Index::default();
        let mode = Resolution::LocalOnly;
        let c = Control::new(Duration::from_secs(3));
        fs::write(&path, SOURCE).unwrap();
        let view = index.refresh(&w, &["lib.rs"], mode, &c).unwrap();
        let target: Vec<_> = view
            .references
            .iter()
            .map(|r| {
                let d = view.definition_at("lib.rs", r.location.byte).unwrap();
                (r.location.byte, d.location.byte)
            })
            .collect();
        let x: Vec<_> = SOURCE.match_indices('x').map(|(i, _)| i).collect();
        assert_eq!(x.len(), 7);
        let loc = |s| SOURCE.find(s).unwrap();
        assert_eq!(
            target,
            vec![
                (loc("arg }"), loc("arg:")),
                (loc("relay("), loc("echo<")),
                (x[2], x[0]),
                (x[3], x[1]),
                (x[5], x[4]),
                (loc("same("), loc("same =")),
                (x[6], x[1]),
                (loc("kept("), loc("kept =")),
                (loc("y)\n"), loc("y =")),
            ]
        );
        assert_eq!(
            index.refresh(&w, &["lib.rs"], mode, &c).unwrap().cache_hits,
            1
        );
        for bad in [
            SOURCE.replace("tools::echo", "tools::other"),
            SOURCE.replace("let x = relay(x)", "let x = relay(z)"),
            SOURCE.replace("same(x)", "x(x)"),
            SOURCE.replace("kept(y)", "v"),
            SOURCE.replace("same(x)", "same"),
            SOURCE.replace("T { arg", "T { other"),
            SOURCE.replace("u32| x", "u64| x"),
            SOURCE.replace("kept(y)", "m!()"),
        ] {
            fs::write(&path, bad).unwrap();
            assert!(index.refresh(&w, &["lib.rs"], mode, &c).is_err());
        }
    }
}
