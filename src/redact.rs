//! Record-time redaction. A tape off a real session is a verbatim dump of real
//! work, so scrubbing happens as each line is written, never as a later pass:
//! an unscrubbed tape on disk is the failure. Traffic in flight is never
//! touched — rules apply to the tape's copy of a payload only.

use regex::Regex;
use serde_json::Value;

use crate::tape::Payload;

pub const REDACTED: &str = "[REDACTED]";

#[derive(Debug, Clone)]
pub struct Rule {
    pub id: String,
    kind: RuleKind,
}

#[derive(Debug, Clone)]
enum RuleKind {
    /// Matched case-insensitively against every object key at any depth, with
    /// `-` and `_` folded together so `*api_key*` also catches `X-API-Key`.
    KeyGlob(String),
    Regex {
        re: Regex,
        label: String,
    },
}

impl Rule {
    #[must_use]
    pub fn key_glob(glob: &str) -> Self {
        Self {
            id: format!("key:{glob}"),
            kind: RuleKind::KeyGlob(fold_key(glob)),
        }
    }

    pub fn regex(label: &str, pattern: &str) -> Result<Self, regex::Error> {
        Ok(Self {
            id: format!("regex:{}", label.to_ascii_lowercase()),
            kind: RuleKind::Regex {
                re: Regex::new(pattern)?,
                label: label.to_ascii_uppercase(),
            },
        })
    }

    /// `LABEL=PATTERN`, the `--redact-regex` spelling.
    pub fn parse_regex_spec(spec: &str) -> Result<Self, String> {
        let (label, pattern) = spec
            .split_once('=')
            .ok_or_else(|| format!("expected LABEL=PATTERN, got {spec:?}"))?;
        if label.is_empty() {
            return Err(format!("empty label in {spec:?}"));
        }
        Self::regex(label, pattern).map_err(|e| format!("{label}: {e}"))
    }

    fn apply(&self, value: &mut Value) -> bool {
        match &self.kind {
            RuleKind::KeyGlob(glob) => redact_keys(value, glob),
            RuleKind::Regex { re, label } => redact_strings(value, re, label),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Redactor {
    rules: Vec<Rule>,
}

impl Redactor {
    #[must_use]
    pub fn none() -> Self {
        Self::default()
    }

    /// The always-on set: credential-shaped keys, and value patterns for the
    /// secrets and identifiers an agent session is likely to carry.
    #[must_use]
    pub fn defaults() -> Self {
        let mut rules: Vec<Rule> = [
            "*secret*",
            "*password*",
            "*api_key*",
            "*apikey*",
            "*access_token*",
            "*refresh_token*",
            "authorization",
            "*email*",
        ]
        .into_iter()
        .map(Rule::key_glob)
        .collect();
        let patterns = [
            (
                "email",
                r"[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,}",
            ),
            (
                "jwt",
                r"\beyJ[A-Za-z0-9_-]{5,}\.eyJ[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]+",
            ),
            ("aws-access-key-id", r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b"),
            ("anthropic-api-key", r"\bsk-ant-[A-Za-z0-9_-]{20,}"),
            (
                "pem-private-key",
                r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY-----",
            ),
        ];
        for (label, pattern) in patterns {
            if let Ok(rule) = Rule::regex(label, pattern) {
                rules.push(rule);
            }
        }
        if let Some(rule) = home_dir_rule() {
            rules.push(rule);
        }
        Self { rules }
    }

    #[must_use]
    pub fn with_rule(mut self, rule: Rule) -> Self {
        self.rules.push(rule);
        self
    }

    #[must_use]
    pub fn rule_ids(&self) -> Vec<String> {
        self.rules.iter().map(|r| r.id.clone()).collect()
    }

    /// Redact in place; returns the ids of the rules that changed something,
    /// in rule order. A raw (non-JSON) payload has no keys to match and is
    /// left alone.
    pub fn apply(&self, payload: &mut Payload) -> Vec<String> {
        let Payload::Json(map) = payload else {
            return Vec::new();
        };
        let mut value = Value::Object(std::mem::take(map));
        let fired = self
            .rules
            .iter()
            .filter(|rule| rule.apply(&mut value))
            .map(|rule| rule.id.clone())
            .collect();
        if let Value::Object(redacted) = value {
            *map = redacted;
        }
        fired
    }
}

/// The recording user's home directory, rewritten to `~` so a tape carries
/// no account name in every path the agent touched. Skipped when `HOME` is
/// unset or too short to be a real home.
fn home_dir_rule() -> Option<Rule> {
    let home = std::env::var("HOME").ok()?;
    if home.trim_end_matches('/').len() < 2 {
        return None;
    }
    let pattern = format!("{}(?=/|$)", regex::escape(home.trim_end_matches('/')));
    Some(Rule {
        id: "home-dir".into(),
        kind: RuleKind::Regex {
            re: Regex::new(&pattern.replace("(?=/|$)", r"(/|\z)")).ok()?,
            label: "~".into(),
        },
    })
}

fn fold_key(text: &str) -> String {
    text.to_ascii_lowercase().replace('-', "_")
}

/// The value under a matching key is replaced by an empty value of the same
/// JSON type — a string by `[REDACTED]`, a list by `[]`, a number by `0` — so
/// a scrubbed tape still deserializes wherever the original did.
fn blank(value: &Value) -> Value {
    match value {
        Value::Null => Value::Null,
        Value::Bool(_) => Value::Bool(false),
        Value::Number(_) => Value::from(0),
        Value::String(_) => Value::String(REDACTED.into()),
        Value::Array(_) => Value::Array(Vec::new()),
        Value::Object(_) => Value::Object(serde_json::Map::new()),
    }
}

fn redact_keys(value: &mut Value, glob: &str) -> bool {
    match value {
        Value::Object(map) => {
            let mut changed = false;
            for (key, child) in map.iter_mut() {
                if glob_match(glob, &fold_key(key)) {
                    if *child != blank(child) {
                        *child = blank(child);
                        changed = true;
                    }
                } else {
                    changed |= redact_keys(child, glob);
                }
            }
            changed
        }
        Value::Array(items) => items
            .iter_mut()
            .fold(false, |acc, item| redact_keys(item, glob) | acc),
        _ => false,
    }
}

fn redact_strings(value: &mut Value, re: &Regex, label: &str) -> bool {
    match value {
        Value::String(text) => {
            if !re.is_match(text) {
                return false;
            }
            // why: the home-dir rule is a rewrite to `~`, not a masking; its
            // label is the replacement itself and its pattern keeps the
            // separator that followed the home path in group 1.
            let replacement = if label == "~" {
                "~$1".to_string()
            } else {
                format!("[REDACTED:{label}]")
            };
            *text = re.replace_all(text, replacement.as_str()).into_owned();
            true
        }
        Value::Object(map) => map.iter_mut().fold(false, |acc, (_, child)| {
            redact_strings(child, re, label) | acc
        }),
        Value::Array(items) => items
            .iter_mut()
            .fold(false, |acc, item| redact_strings(item, re, label) | acc),
        _ => false,
    }
}

/// `*` matches any run of characters; everything else is literal.
fn glob_match(pattern: &str, text: &str) -> bool {
    let (p, t) = (pattern.as_bytes(), text.as_bytes());
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && p[pi] == b'*' {
            star = Some((pi, ti));
            pi += 1;
        } else if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn payload(v: Value) -> Payload {
        let Value::Object(map) = v else {
            panic!("object")
        };
        Payload::Json(map)
    }

    #[test]
    fn glob_semantics() {
        assert!(glob_match("*token*", "access_token"));
        assert!(glob_match("*token*", "token"));
        assert!(glob_match("authorization", "authorization"));
        assert!(!glob_match("authorization", "authorizations"));
        assert!(glob_match("a*c", "abbbc"));
        assert!(!glob_match("a*c", "abbbd"));
        assert!(glob_match("*", ""));
    }

    #[test]
    fn key_glob_folds_case_and_separators_and_names_itself() {
        let redactor = Redactor::none().with_rule(Rule::key_glob("*api_key*"));
        let mut p = payload(
            json!({"params": {"X-API-Key": "s3cret", "nested": [{"api-key": [1, 2], "apiKey": "unfolded"}], "other": "kept"}}),
        );
        let fired = redactor.apply(&mut p);
        assert_eq!(fired, vec!["key:*api_key*"]);
        let map = p.as_object().unwrap();
        assert_eq!(map["params"]["X-API-Key"], REDACTED);
        assert_eq!(
            map["params"]["nested"][0]["api-key"],
            json!([]),
            "type is preserved"
        );
        assert_eq!(
            map["params"]["nested"][0]["apiKey"], "unfolded",
            "camel case is not a separator"
        );
        assert_eq!(map["params"]["other"], "kept");
    }

    #[test]
    fn regex_rule_masks_matches_inside_strings() {
        let redactor = Redactor::none()
            .with_rule(Rule::parse_regex_spec("email=[a-z]+@example\\.com").unwrap());
        let mut p = payload(json!({"org": "someone@example.com's Organization"}));
        assert_eq!(redactor.apply(&mut p), vec!["regex:email"]);
        assert_eq!(
            p.as_object().unwrap()["org"],
            "[REDACTED:EMAIL]'s Organization"
        );
    }

    #[test]
    fn nothing_fires_reports_empty() {
        let redactor = Redactor::defaults();
        let mut p =
            payload(json!({"jsonrpc": "2.0", "id": 1, "result": {"usage": {"inputTokens": 8}}}));
        assert_eq!(redactor.apply(&mut p), Vec::<String>::new());
        assert_eq!(p.as_object().unwrap()["result"]["usage"]["inputTokens"], 8);
    }

    #[test]
    fn raw_payloads_are_left_alone() {
        let mut p = Payload::Raw("token=abc".into());
        assert_eq!(Redactor::defaults().apply(&mut p), Vec::<String>::new());
        assert_eq!(p, Payload::Raw("token=abc".into()));
    }

    #[test]
    fn defaults_catch_an_account_email_both_ways() {
        let redactor = Redactor::defaults();
        let mut p = payload(
            json!({"params": {"account": {"email": "a.b@example.org", "organization": "a.b@example.org's Organization"}}}),
        );
        let fired = redactor.apply(&mut p);
        assert!(fired.contains(&"key:*email*".to_string()), "{fired:?}");
        assert!(fired.contains(&"regex:email".to_string()), "{fired:?}");
        let account = &p.as_object().unwrap()["params"]["account"];
        assert_eq!(account["email"], REDACTED);
        assert_eq!(account["organization"], "[REDACTED:EMAIL]'s Organization");
    }

    #[test]
    fn home_dir_becomes_tilde() {
        let Some(rule) = home_dir_rule() else { return };
        let home = std::env::var("HOME").unwrap();
        let redactor = Redactor::none().with_rule(rule);
        let mut p = payload(
            json!({"cwd": format!("{home}/Code/x"), "home": home.clone(), "not": format!("{home}xyz")}),
        );
        assert_eq!(redactor.apply(&mut p), vec!["home-dir"]);
        let map = p.as_object().unwrap();
        assert_eq!(map["cwd"], "~/Code/x");
        assert_eq!(map["home"], "~");
        assert_eq!(map["not"], format!("{home}xyz"));
    }
}
