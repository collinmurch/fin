use crate::error::{Error, Result};

/// A command's flags (`--name value` or `--name=value`, values trimmed) and its other words.
pub struct Args<'a> {
    flags: Vec<(&'a str, &'a str)>,
    pub words: Vec<&'a str>,
}

impl<'a> Args<'a> {
    /// Refuses any flag not in `known`.
    pub fn parse(args: &[&'a str], known: &[&str]) -> Result<Args<'a>> {
        let mut out = Args {
            flags: Vec::new(),
            words: Vec::new(),
        };
        let mut it = args.iter().copied();
        while let Some(a) = it.next() {
            if !a.starts_with("--") {
                out.words.push(a);
                continue;
            }
            let (name, inline) = match a.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (a, None),
            };
            if !known.contains(&name) {
                return Err(Error::msg(format!("unknown option {name}")));
            }
            let value = match inline {
                Some(v) => v,
                None => it
                    .next()
                    .ok_or_else(|| Error::msg(format!("{name} needs a value")))?,
            };
            out.flags.push((name, value.trim()));
        }
        Ok(out)
    }

    /// The flag's value; the last one when it's given twice.
    pub fn get(&self, name: &str) -> Option<&'a str> {
        self.flags
            .iter()
            .rev()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| *v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_take_a_value_either_way_and_unknown_ones_are_refused() {
        let a = Args::parse(
            &[
                "add",
                "--note",
                " x ",
                "words",
                "--category=rent",
                "--note=y",
            ],
            &["--note", "--category"],
        )
        .unwrap();
        assert_eq!(a.words, ["add", "words"]);
        assert_eq!(
            (a.get("--category"), a.get("--note")),
            (Some("rent"), Some("y"))
        );
        assert_eq!(a.get("--from"), None);
        assert!(Args::parse(&["--from", "x"], &["--note"]).is_err());
        assert!(Args::parse(&["--note"], &["--note"]).is_err());
    }
}
