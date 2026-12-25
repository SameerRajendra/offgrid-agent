//! Reads the files in `configs/`. Values that differ per computer or person are
//! not written there: `${name}` stands for an entry of `local.toml` in the same
//! folder (not in Git; see `local.example.toml`), or else for an environment
//! variable. `${project}` is the folder above `configs`.

use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use serde::de::DeserializeOwned;
use toml::{Table, Value};

pub const LOCAL_FILE: &str = "local.toml";

/// Parses a TOML file with its `${name}`s filled in.
pub fn load<T: DeserializeOwned>(path: &Path) -> Result<T> {
    load_table(path)?.try_into().with_context(|| format!("parsing {}", path.display()))
}

/// The same, before it is turned into a type.
pub fn load_table(path: &Path) -> Result<Table> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let table = read(path)?;
    let local = dir.join(LOCAL_FILE);
    let mut vars = if local.is_file() { read(&local)? } else { Table::new() };
    if !vars.contains_key("project") {
        let dir = dunce::canonicalize(dir).with_context(|| format!("reading {}", dir.display()))?;
        vars.insert("project".into(), dir.parent().unwrap_or(&dir).display().to_string().into());
    }
    match fill(Value::Table(table), &vars, &mut vec![]) {
        Ok(Value::Table(t)) => Ok(t),
        Ok(_) => unreachable!("a table stays a table"),
        Err(e) => Err(e.context(format!("in {}", path.display()))),
    }
}

fn read(path: &Path) -> Result<Table> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    text.parse().with_context(|| format!("parsing {}", path.display()))
}

fn fill(v: Value, vars: &Table, inside: &mut Vec<String>) -> Result<Value> {
    Ok(match v {
        Value::String(s) => fill_text(&s, vars, inside)?,
        Value::Array(a) => Value::Array(a.into_iter().map(|v| fill(v, vars, inside)).collect::<Result<_>>()?),
        Value::Table(t) => Value::Table(t.into_iter().map(|(k, v)| Ok((k, fill(v, vars, inside)?))).collect::<Result<_>>()?),
        other => other,
    })
}

/// A text that is only `${name}` becomes the value itself, so a list stays a list.
fn fill_text(s: &str, vars: &Table, inside: &mut Vec<String>) -> Result<Value> {
    let mut out = String::new();
    let mut rest = s;
    while let Some(at) = rest.find("${") {
        let after = &rest[at + 2..];
        let name = after.find('}').map(|end| &after[..end]).filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
        let Some(name) = name else {
            out.push_str(&rest[..at + 2]);
            rest = after;
            continue;
        };
        let value = lookup(name, vars, inside)?;
        if s.len() == name.len() + 3 {
            return Ok(value);
        }
        out.push_str(&rest[..at]);
        match value {
            Value::String(v) => out.push_str(&v),
            Value::Array(_) | Value::Table(_) => bail!("${{{name}}} is a list, so it can't be part of the text {s:?}"),
            v => out.push_str(&v.to_string()),
        }
        rest = &after[name.len() + 1..];
    }
    out.push_str(rest);
    Ok(Value::String(out))
}

fn lookup(name: &str, vars: &Table, inside: &mut Vec<String>) -> Result<Value> {
    if inside.iter().any(|n| n == name) {
        bail!("${{{name}}} refers to itself in {LOCAL_FILE}");
    }
    let Some(v) = vars.get(name) else {
        return std::env::var(name)
            .map(Value::String)
            .map_err(|_| anyhow!("${{{name}}} is not set: add it to {LOCAL_FILE} in the same folder (copy local.example.toml to start one)"));
    };
    inside.push(name.into());
    let v = fill(v.clone(), vars, inside);
    inside.pop();
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(config: &str, local: Option<&str>) -> Result<Table> {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("configs");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("a.toml"), config).unwrap();
        if let Some(l) = local {
            std::fs::write(dir.join(LOCAL_FILE), l).unwrap();
        }
        load_table(&dir.join("a.toml"))
    }

    #[test]
    fn fills_in_local_values() {
        let t = with(
            "a = '${home}\\data'\nb = '${folders}'\nc = ['${home}', 'x']\nn = 3\n[[s]]\nargs = ['--p=${port}']",
            Some("base = 'E:\\me'\nhome = '${base}\\agent'\nfolders = ['${base}', 'F:\\']\nport = 81"),
        )
        .unwrap();
        assert_eq!(t["a"].as_str(), Some("E:\\me\\agent\\data"));
        assert_eq!(t["b"], Value::from(vec!["E:\\me", "F:\\"]));
        assert_eq!(t["c"], Value::from(vec!["E:\\me\\agent", "x"]));
        assert_eq!(t["n"].as_integer(), Some(3));
        assert_eq!(t["s"][0]["args"][0].as_str(), Some("--p=81"));
    }

    #[test]
    fn project_and_environment_need_no_local_file() {
        let t = with("p = '${project}'\ne = '${PATH}'\nplain = 'costs ${ 5, $label1'", None).unwrap();
        assert!(Path::new(t["p"].as_str().unwrap()).is_absolute() && !t["p"].as_str().unwrap().ends_with("configs"));
        assert!(!t["e"].as_str().unwrap().contains("${"));
        assert_eq!(t["plain"].as_str(), Some("costs ${ 5, $label1"));
    }

    #[test]
    fn says_what_is_wrong() {
        let e = |c, l| format!("{:#}", with(c, l).unwrap_err());
        let m = e("a = '${no_such_value}'", None);
        assert!(m.contains("${no_such_value} is not set") && m.contains("local.example.toml") && m.contains("a.toml"), "{m}");
        assert!(e("a = '${x}'", Some("x = '${y}'\ny = '${x}'")).contains("refers to itself"));
        assert!(e("a = '${x}/b'", Some("x = ['1']")).contains("is a list"));
    }

    /// Every name the shared configs use is in the example, and nothing personal is in them.
    #[test]
    fn the_example_covers_the_shared_configs() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2).unwrap().join("configs");
        let t = tempfile::tempdir().unwrap();
        std::fs::copy(repo.join("local.example.toml"), t.path().join(LOCAL_FILE)).unwrap();
        let drive = regex::Regex::new(r"\b[A-Za-z]:[\\/]").unwrap();
        for f in ["agent.toml", "mcp.toml", "triage.toml"] {
            let text = std::fs::read_to_string(repo.join(f)).unwrap();
            assert!(!drive.is_match(&text), "{f} has a path of one computer; put it in local.toml");
            std::fs::write(t.path().join(f), text).unwrap();
            load_table(&t.path().join(f)).unwrap();
        }
    }
}
