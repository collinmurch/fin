use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::error::{Error, Result};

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
                "env must be sandbox or production, not '{s}'"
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

/// What ~/.config/fin/config.toml says: the finance folder, which Plaid environment, and how
/// long one Touch ID keeps fin unlocked.
pub struct Config {
    pub home: PathBuf,
    pub env: Env,
    pub session: Duration,
}

const DEFAULT_SESSION: Duration = Duration::from_secs(3600);

impl Config {
    pub fn path() -> Result<PathBuf> {
        let user_home = std::env::var_os("HOME").ok_or_else(|| Error::msg("HOME is not set"))?;
        Ok(Path::new(&user_home).join(".config/fin/config.toml"))
    }

    pub fn load() -> Result<Config> {
        let path = Config::path()?;
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::msg(format!(
                    "no {}; run `fin init` in the folder that should hold your finances",
                    path.display()
                )));
            }
            Err(e) => return Err(Error::msg(format!("{}: {e}", path.display()))),
        };
        Config::parse(&text).map_err(|e| Error::msg(format!("{}: {e}", path.display())))
    }

    /// For `fin init`: the saved config, or a new one pointing at the current folder.
    pub fn load_or_create() -> Result<Config> {
        let path = Config::path()?;
        if path.exists() {
            return Config::load();
        }
        let config = Config {
            home: std::env::current_dir()?,
            env: Env::Production,
            session: DEFAULT_SESSION,
        };
        std::fs::create_dir_all(path.parent().expect("config path has a parent"))?;
        std::fs::write(&path, config.to_text())?;
        println!(
            "Saved {} as your finance folder in {}.",
            config.home.display(),
            path.display()
        );
        Ok(config)
    }

    /// Where the running session listens; one per environment, since each has its own key.
    pub fn session_socket(&self) -> Result<PathBuf> {
        Ok(Config::path()?.with_file_name(format!("session.{}.sock", self.env)))
    }

    pub fn db_path(&self) -> PathBuf {
        self.home
            .join("data")
            .join(format!("{}.db", self.env.name()))
    }

    fn to_text(&self) -> String {
        format!(
            "home = \"{}\"\nenv = \"{}\"\nsession = \"{}\"\n",
            self.home.display(),
            self.env,
            duration_text(self.session)
        )
    }

    /// Only known keys are accepted, so a typo can't silently pick the wrong database.
    fn parse(text: &str) -> Result<Config> {
        let (mut home, mut env, mut session) = (None, Env::Production, DEFAULT_SESSION);
        for line in text.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (key, value) = line
                .split_once('=')
                .map(|(k, v)| (k.trim(), v.trim().trim_matches('"')))
                .ok_or_else(|| Error::msg(format!("unexpected line '{line}'")))?;
            match key {
                "home" => home = Some(PathBuf::from(value)),
                "env" => env = Env::parse(value)?,
                "session" => session = parse_duration(value)?,
                _ => return Err(Error::msg(format!("unknown setting '{key}'"))),
            }
        }
        let home = home.ok_or_else(|| Error::msg("missing home = \"/path/to/finance\""))?;
        if !home.is_absolute() {
            return Err(Error::msg("home must be an absolute path"));
        }
        Ok(Config { home, env, session })
    }
}

/// "30m", "1h", "8h"; "0" means every command asks for Touch ID.
fn parse_duration(s: &str) -> Result<Duration> {
    let bad = || {
        Error::msg(format!(
            "session must look like \"30m\" or \"1h\", not '{s}'"
        ))
    };
    if s == "0" {
        return Ok(Duration::ZERO);
    }
    let (n, unit) = s.split_at(s.len().saturating_sub(1));
    let n: u64 = n.parse().map_err(|_| bad())?;
    let secs = match unit {
        "s" => n,
        "m" => n * 60,
        "h" => n * 3600,
        _ => return Err(bad()),
    };
    Ok(Duration::from_secs(secs))
}

pub fn duration_text(d: Duration) -> String {
    match d.as_secs() {
        0 => "0".into(),
        s if s % 3600 == 0 => format!("{}h", s / 3600),
        s if s % 60 == 0 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_needs_an_absolute_home_and_rejects_unknown_settings() {
        let c = Config::parse("# mine\nhome = \"/x/finance\"\nenv = \"sandbox\"\n").unwrap();
        assert_eq!((c.home, c.env), (PathBuf::from("/x/finance"), Env::Sandbox));
        let c = Config::parse("home=/x/finance").unwrap();
        assert_eq!(c.env, Env::Production);
        assert_eq!(c.session, Duration::from_secs(3600));
        let c2 = Config::parse("home = \"/x\"\nsession = \"90m\"").unwrap();
        assert_eq!(c2.session, Duration::from_secs(5400));
        assert_eq!(duration_text(c2.session), "90m");
        assert_eq!(
            Config::parse("home=/x\nsession=0").unwrap().session,
            Duration::ZERO
        );
        assert_eq!(c.db_path(), PathBuf::from("/x/finance/data/production.db"));
        for bad in [
            "",
            "home = \"finance\"",
            "home = \"/x\"\nenv = \"prod\"",
            "home = \"/x\"\nhomee = \"/y\"",
            "home = \"/x\"\nsession = \"1 hour\"",
            "home = \"/x\"\nsession = \"h\"",
        ] {
            assert!(Config::parse(bad).is_err(), "accepted: {bad}");
        }
        let round = Config::parse(&c.to_text()).unwrap();
        assert_eq!((round.home, round.session), (c.home, c.session));
    }
}
