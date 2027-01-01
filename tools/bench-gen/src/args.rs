//! Minimal hand-rolled flag parser (no external dependencies).

use std::collections::HashMap;
use std::path::PathBuf;

pub struct Args {
    flags: HashMap<String, String>,
    positional: Vec<String>,
}

impl Args {
    pub fn parse(argv: &[String]) -> Result<Args, String> {
        let mut flags = HashMap::new();
        let mut positional = Vec::new();
        let mut i = 0;
        while i < argv.len() {
            let a = &argv[i];
            if let Some(rest) = a.strip_prefix("--") {
                let (key, value) = match rest.split_once('=') {
                    Some((k, v)) => (k.to_string(), v.to_string()),
                    None => {
                        i += 1;
                        let v = argv
                            .get(i)
                            .ok_or_else(|| format!("missing value for --{rest}"))?
                            .clone();
                        (rest.to_string(), v)
                    }
                };
                if flags.insert(key.clone(), value).is_some() {
                    return Err(format!("duplicate flag --{key}"));
                }
            } else {
                positional.push(a.clone());
            }
            i += 1;
        }
        Ok(Args { flags, positional })
    }

    pub fn value(&self, name: &str) -> Option<&str> {
        self.flags.get(name).map(String::as_str)
    }

    pub fn u64(&self, name: &str) -> Result<Option<u64>, String> {
        match self.value(name) {
            Some(v) => v
                .parse::<u64>()
                .map(Some)
                .map_err(|_| format!("--{name} expects a non-negative integer, got `{v}`")),
            None => Ok(None),
        }
    }

    pub fn require_out(&self) -> Result<PathBuf, String> {
        self.value("out")
            .map(PathBuf::from)
            .ok_or_else(|| "missing required --out DIR".to_string())
    }

    pub fn reject_unknown(&self, allowed: &[&str]) -> Result<(), String> {
        for k in self.flags.keys() {
            if !allowed.contains(&k.as_str()) {
                return Err(format!("unknown flag --{k}"));
            }
        }
        if !self.positional.is_empty() {
            return Err(format!(
                "unexpected positional argument(s): {:?}",
                self.positional
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_key_value_and_inline_flags() {
        let a = Args::parse(&argv(&["--commits", "100", "--seed=7", "extra"])).unwrap();
        assert_eq!(a.u64("commits").unwrap(), Some(100));
        assert_eq!(a.u64("seed").unwrap(), Some(7));
        assert_eq!(a.positional, vec!["extra".to_string()]);
    }

    #[test]
    fn rejects_missing_value_and_unknown_flag() {
        assert!(Args::parse(&argv(&["--commits"])).is_err());
        let a = Args::parse(&argv(&["--commits", "1"])).unwrap();
        assert!(a.reject_unknown(&["out"]).is_err());
        assert!(a.reject_unknown(&["commits"]).is_ok());
    }
}
