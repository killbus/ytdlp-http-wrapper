//! Structural argv analysis using metadata exported by the selected yt-dlp.
//! This only identifies options and consumes their values; yt-dlp still owns
//! value conversion and download semantics. No subprocess runs per request.
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ArgumentSchema {
    version: u32,
    allow_interspersed_args: bool,
    options: Vec<OptionDefinition>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct OptionDefinition {
    names: Vec<String>,
    nargs: usize,
    update: bool,
    dynamic: bool,
}

#[derive(Debug, Default, Eq, PartialEq)]
pub struct Analysis {
    pub update_requested: bool,
    pub options: Vec<String>,
}

#[derive(Debug)]
pub struct ArgumentError {
    pub code: &'static str,
    pub message: String,
}

fn invalid(message: impl Into<String>) -> ArgumentError {
    ArgumentError {
        code: "ARG_PARSE",
        message: message.into(),
    }
}

fn rejected(name: &str) -> ArgumentError {
    ArgumentError {
        code: "ARG_REJECTED",
        message: format!("Argument '{name}' is not allowed by DENIED_ARGS policy"),
    }
}

impl ArgumentSchema {
    pub fn from_json(value: serde_json::Value) -> Result<Self, String> {
        let schema: Self = serde_json::from_value(value).map_err(|e| e.to_string())?;
        schema.validate()?;
        Ok(schema)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.version != 1 || self.options.is_empty() {
            return Err("missing or unsupported yt-dlp argument schema".into());
        }
        let mut names = BTreeSet::new();
        for option in &self.options {
            if option.names.is_empty() || option.nargs > 256 {
                return Err("invalid yt-dlp option definition".into());
            }
            for name in &option.names {
                if !(name.starts_with("--") && name.len() > 2
                    || name.starts_with('-') && name.len() == 2 && name != "--")
                    || !name.is_ascii()
                    || name.contains(['=', ' ', '\n', '\r'])
                    || !names.insert(name)
                {
                    return Err(format!("invalid or duplicate yt-dlp option {name:?}"));
                }
            }
        }
        Ok(())
    }

    fn matches(&self, name: &str) -> Vec<(&OptionDefinition, &str)> {
        let entries = || {
            self.options.iter().flat_map(|option| {
                option
                    .names
                    .iter()
                    .map(move |alias| (option, alias.as_str()))
            })
        };
        if let Some(exact) = entries().find(|(_, alias)| *alias == name) {
            return vec![exact];
        }
        if name.starts_with("--") && name.len() > 2 {
            // yt-dlp resolves an ambiguous abbreviation when all spellings
            // refer to the same Option object (unlike stock optparse).
            let mut matches: Vec<(&OptionDefinition, &str)> = Vec::new();
            for candidate in entries().filter(|(_, alias)| alias.starts_with(name)) {
                if !matches
                    .iter()
                    .any(|(option, _)| std::ptr::eq(*option, candidate.0))
                {
                    matches.push(candidate);
                }
            }
            matches
        } else {
            Vec::new()
        }
    }

    fn is_denied(&self, option: &OptionDefinition, denied: &[String]) -> bool {
        denied.iter().any(|entry| {
            let matches = self.matches(entry);
            matches.len() == 1 && std::ptr::eq(matches[0].0, option)
        })
    }

    fn resolve<'a>(
        &'a self,
        name: &str,
        denied: &[String],
    ) -> Result<(&'a OptionDefinition, &'a str), ArgumentError> {
        let matches = self.matches(name);
        if denied.iter().any(|entry| entry == name)
            || (!matches.is_empty()
                && matches
                    .iter()
                    .all(|(option, _)| self.is_denied(option, denied)))
        {
            return Err(rejected(name));
        }
        if matches.len() != 1 {
            // Preserve the update endpoint contract for ambiguous --up/--upd,
            // without allowing such input to reach either download backend.
            if !matches.is_empty() && matches.iter().all(|(option, _)| option.update) {
                return Err(ArgumentError {
                    code: "UPDATE_ARGUMENTS",
                    message: "Use --update or -U alone".into(),
                });
            }
            return Err(invalid(format!("Unknown or ambiguous option '{name}'")));
        }
        let (option, alias) = matches[0];
        if option.dynamic {
            return Err(invalid(format!(
                "Option '{name}' changes the argument grammar; expand its arguments explicitly"
            )));
        }
        Ok((option, alias))
    }

    pub fn analyze(&self, args: &[String], denied: &[String]) -> Result<Analysis, ArgumentError> {
        if self.version != 1 || self.options.is_empty() {
            return Err(ArgumentError {
                code: "ARGUMENT_SCHEMA_UNAVAILABLE",
                message: "The selected runtime has no validated argument schema".into(),
            });
        }
        let mut result = Analysis::default();
        let mut index = 0;
        while index < args.len() {
            let arg = &args[index];
            index += 1;
            if arg == "--" {
                break;
            }
            if let Some(long) = arg.strip_prefix("--") {
                let (name, attached) = match long.split_once('=') {
                    Some((name, _)) => (format!("--{name}"), true),
                    None => (arg.clone(), false),
                };
                let (option, alias) = self.resolve(&name, denied)?;
                result.options.push(alias.into());
                result.update_requested |= option.update;
                self.consume(option, attached, args.len(), &mut index, &name)?;
            } else if arg.starts_with('-') && arg != "-" {
                let mut cluster = arg[1..].char_indices().peekable();
                while let Some((_, ch)) = cluster.next() {
                    let name = format!("-{ch}");
                    let (option, alias) = self.resolve(&name, denied)?;
                    result.options.push(alias.into());
                    result.update_requested |= option.update;
                    if option.nargs > 0 {
                        self.consume(
                            option,
                            cluster.peek().is_some(),
                            args.len(),
                            &mut index,
                            &name,
                        )?;
                        break;
                    }
                }
            } else if !self.allow_interspersed_args {
                break;
            }
        }
        Ok(result)
    }

    fn consume(
        &self,
        option: &OptionDefinition,
        attached: bool,
        len: usize,
        index: &mut usize,
        name: &str,
    ) -> Result<(), ArgumentError> {
        if attached && option.nargs == 0 {
            return Err(invalid(format!("Option '{name}' does not take a value")));
        }
        let needed = option.nargs - usize::from(attached);
        if needed > len - *index {
            return Err(invalid(format!(
                "Option '{name}' needs {} value(s)",
                option.nargs
            )));
        }
        *index += needed;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
pub(crate) fn test_schema() -> ArgumentSchema {
    ArgumentSchema::from_json(
        serde_json::from_str(include_str!("../tests/fixtures/argument_schema.json"))
            .expect("valid fixture JSON"),
    )
    .expect("valid fixture grammar")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use proptest::prelude::*;

    fn analyze(args: &[&str], denied: &[String]) -> Result<Analysis, ArgumentError> {
        test_schema().analyze(
            &args.iter().map(|s| (*s).into()).collect::<Vec<_>>(),
            denied,
        )
    }

    #[test]
    fn consumed_sentinel_does_not_hide_following_denied_options() {
        let denied = crate::executor::default_denied_args();
        for args in [
            vec!["-o", "--", "--exec", "command"],
            vec!["--output", "--", "--exec=command"],
            vec!["-o--", "--exec", "command"],
            vec!["--output=--", "--exec", "command"],
        ] {
            assert_eq!(analyze(&args, &denied).unwrap_err().code, "ARG_REJECTED");
        }
        let result = analyze(&["--", "--exec", "-U"], &denied).unwrap();
        assert!(result.options.is_empty());
        assert!(!result.update_requested);
    }

    #[test]
    fn attached_values_and_exact_option_names_keep_their_identity() {
        let denied = crate::executor::default_denied_args();
        for args in [
            vec!["-oURL.%(ext)s"],
            vec!["-uUser", "--password", "dummy"],
            vec!["--netrc"],
            vec!["--downloader", "aria2c"],
            vec!["-o", "--update"],
        ] {
            assert!(
                !analyze(&args, &denied).unwrap().update_requested,
                "{args:?}"
            );
        }
        assert_eq!(
            analyze(&["--netrc"], &["--netrc".into()]).unwrap_err().code,
            "ARG_REJECTED"
        );
        assert_eq!(
            analyze(&["--ppa=x"], &["--postprocessor-args".into()])
                .unwrap_err()
                .code,
            "ARG_REJECTED"
        );
        assert_eq!(
            analyze(&["--external-downloader", "x"], &["--downloader".into()])
                .unwrap_err()
                .code,
            "ARG_REJECTED"
        );
    }

    #[test]
    fn clusters_and_multiple_values_follow_optparse_consumption() {
        for token in ["-Uv", "-vU", "-U", "--update", "--update-to=stable"] {
            assert!(analyze(&[token], &[]).unwrap().update_requested);
        }
        let result = analyze(
            &[
                "-voURL",
                "--replace-in-metadata",
                "title",
                "--",
                "-U",
                "--netrc",
            ],
            &[],
        )
        .unwrap();
        assert!(!result.update_requested);
        assert_eq!(
            result.options,
            ["-v", "-o", "--replace-in-metadata", "--netrc"]
        );
    }

    #[test]
    fn unresolvable_syntax_fails_closed() {
        for args in [
            vec!["--unknown"],
            vec!["--u"],
            vec!["-o"],
            vec!["--netrc=value"],
            vec!["--alias", "x", "--exec command"],
            vec!["-t", "mp3"],
            vec!["--config-locations", "config"],
        ] {
            assert_eq!(
                analyze(&args, &[]).unwrap_err().code,
                "ARG_PARSE",
                "{args:?}"
            );
        }
        assert_eq!(
            ArgumentSchema::default()
                .analyze(&[], &[])
                .unwrap_err()
                .code,
            "ARGUMENT_SCHEMA_UNAVAILABLE"
        );
    }

    proptest! {
        #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]
        #[test]
        fn arbitrary_attached_output_is_a_value(value in ".{1,100}") {
            let args = vec![format!("-o{value}"), "--exec=command".into()];
            let schema = test_schema();
            let result = schema.analyze(&args, &[]).unwrap();
            prop_assert_eq!(result.options, ["-o", "--exec"]);
            prop_assert!(!result.update_requested);
            prop_assert_eq!(schema.analyze(&args, &crate::executor::default_denied_args()).unwrap_err().code, "ARG_REJECTED");
        }
        #[test]
        fn sentinel_tail_is_always_positional(tail in prop::collection::vec(any::<String>(), 0..10)) {
            let mut args = vec!["-o".into(), "--".into(), "--".into()];
            args.extend(tail);
            let result = test_schema().analyze(&args, &crate::executor::default_denied_args()).unwrap();
            prop_assert_eq!(result.options, ["-o"]);
            prop_assert!(!result.update_requested);
        }
    }
}
