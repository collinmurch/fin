use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

pub const MARKER: &str = "fin.toml";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Env {
    Sandbox,
    Production,
}

impl Env {
    pub fn parse(s: &str) -> Result<Env> {
        match s {
            "sandbox" => Ok(Env::Sandbox),
            "production" => Ok(Env::Production),
            _ => Err(Error::msg(format!(
                "environment must be sandbox or production, not '{s}'"
            ))),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Env::Sandbox => "sandbox",
            Env::Production => "production",
        }
    }

    pub fn host(self) -> &'static str {
        match self {
            Env::Sandbox => "https://sandbox.plaid.com",
            Env::Production => "https://production.plaid.com",
        }
    }
}

impl fmt::Display for Env {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The folder that holds fin.toml, the gitignored .env, and data/<env>.db.
pub struct Home {
    pub dir: PathBuf,
    pub env: Env,
}

impl Home {
    /// FIN_HOME if set, else the nearest folder at or above the current directory
    /// that has a fin.toml. `env` overrides the one in fin.toml.
    pub fn find(env: Option<Env>) -> Result<Home> {
        let dir = locate()?.ok_or_else(|| {
            Error::msg(format!(
                "no {MARKER} here or in any parent folder; cd into your finance folder, \
                 or run `fin init` to start one here"
            ))
        })?;
        Home::open(dir, env)
    }

    /// For `fin init`: the existing home if there is one, else a new fin.toml in the
    /// current directory.
    pub fn find_or_create(env: Option<Env>) -> Result<Home> {
        if let Some(dir) = locate()? {
            return Home::open(dir, env);
        }
        let dir = std::env::current_dir()?;
        let env = env.unwrap_or(Env::Production);
        std::fs::write(dir.join(MARKER), format!("env = \"{env}\"\n"))?;
        println!("Created {}.", dir.join(MARKER).display());
        Ok(Home { dir, env })
    }

    fn open(dir: PathBuf, env: Option<Env>) -> Result<Home> {
        let path = dir.join(MARKER);
        let text = std::fs::read_to_string(&path)
            .map_err(|e| Error::msg(format!("{}: {e}", path.display())))?;
        let from_file =
            parse_marker(&text).map_err(|e| Error::msg(format!("{}: {e}", path.display())))?;
        Ok(Home {
            env: env.unwrap_or(from_file),
            dir,
        })
    }

    pub fn db_path(&self) -> PathBuf {
        self.dir
            .join("data")
            .join(format!("{}.db", self.env.name()))
    }

    /// Plaid keys for `fin init`, from the process environment or the home's .env. The
    /// secret differs per environment, so PLAID_SECRET_<ENV> wins over PLAID_SECRET.
    pub fn plaid_keys(&self) -> Option<(String, String)> {
        let file = read_env_file(&self.dir.join(".env"));
        let get = |k: &str| {
            std::env::var(k)
                .ok()
                .or_else(|| file.get(k).cloned())
                .filter(|v| !v.is_empty())
        };
        let id = get("PLAID_CLIENT_ID")?;
        let secret = get(&format!("PLAID_SECRET_{}", self.env.name().to_uppercase()))
            .or_else(|| get("PLAID_SECRET"))?;
        Some((id, secret))
    }
}

fn locate() -> Result<Option<PathBuf>> {
    if let Some(dir) = std::env::var_os("FIN_HOME").filter(|v| !v.is_empty()) {
        let dir = PathBuf::from(dir);
        if !dir.join(MARKER).is_file() {
            return Err(Error::msg(format!(
                "FIN_HOME is {} but it has no {MARKER}",
                dir.display()
            )));
        }
        return Ok(Some(dir));
    }
    Ok(search_up(&std::env::current_dir()?))
}

fn search_up(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .find(|d| d.join(MARKER).is_file())
        .map(Path::to_path_buf)
}

/// fin.toml holds one setting, `env = "production"` or `"sandbox"`. Anything else is
/// rejected so a typo can't silently pick the wrong database.
fn parse_marker(text: &str) -> Result<Env> {
    let mut env = None;
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        match line.split_once('=').map(|(k, v)| (k.trim(), v.trim())) {
            Some(("env", v)) => env = Some(Env::parse(v.trim_matches('"'))?),
            _ => return Err(Error::msg(format!("unexpected line '{line}'"))),
        }
    }
    env.ok_or_else(|| Error::msg("missing env = \"production\" (or \"sandbox\")"))
}

fn read_env_file(path: &Path) -> HashMap<String, String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| {
            let v = v.trim().trim_matches(|c| c == '"' || c == '\'');
            (k.trim().to_owned(), v.to_owned())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_parses_env_and_rejects_anything_else() {
        assert_eq!(
            parse_marker("# mine\nenv = \"sandbox\"\n").unwrap(),
            Env::Sandbox
        );
        assert_eq!(parse_marker("env=production").unwrap(), Env::Production);
        assert!(parse_marker("").is_err());
        assert!(parse_marker("env = \"prod\"").is_err());
        assert!(parse_marker("env = \"production\"\nenvv = \"sandbox\"").is_err());
    }

    #[test]
    fn search_finds_the_nearest_marker_above() {
        let root = std::env::temp_dir().join(format!("fin-home-{}", std::process::id()));
        let deep = root.join("finance/notes/2026");
        std::fs::create_dir_all(&deep).unwrap();
        assert_eq!(search_up(&deep), None);
        std::fs::write(root.join("finance").join(MARKER), "env = \"production\"").unwrap();
        assert_eq!(search_up(&deep), Some(root.join("finance")));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
