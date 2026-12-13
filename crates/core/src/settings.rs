//! Settings that describe themselves, so that a page can show them without knowing the
//! plugin. A plugin publishes a [`Settings`]; the host checks values against it and hands
//! it to frontends as JSON Schema. See `docs/settings.md`.

use crate::messages::{ListenInfo, Listening, TopicInfo};
use crate::provider::ModelDescriptor;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use thiserror::Error;

/// The values of one group of settings, by key.
pub type Values = Map<String, Value>;

/// One group of settings, as its owner publishes it. The default has none.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Settings {
    /// A few words. A page falls back on the name of the plugin.
    pub title: &'static str,
    pub about: &'static str,
    /// In the order to show them.
    pub fields: Vec<Field>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    pub key: &'static str,
    pub title: &'static str,
    pub about: &'static str,
    pub kind: Kind,
    /// Used when the config says nothing.
    pub default: Value,
    access: Access,
    risk: Option<(Value, &'static str)>,
    needs: Vec<&'static str>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    Flag,
    /// A whole number, with the least and the most it may be.
    Number(u32, u32),
    /// One line of text. The number is the most characters.
    Text(usize),
    /// One of these words.
    Choice(&'static [&'static str]),
    /// Several lines of text.
    List,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Access {
    Open,
    Fixed,
    /// The environment variable that holds it.
    Secret(&'static str),
}

impl Field {
    pub fn new(key: &'static str, title: &'static str, about: &'static str, kind: Kind, default: impl Into<Value>) -> Self {
        Self { key, title, about, kind, default: default.into(), access: Access::Open, risk: None, needs: vec![] }
    }

    /// A key or password. It is read from an environment variable, is refused in the
    /// config, and frontends only learn whether it is set.
    pub fn secret(key: &'static str, title: &'static str, about: &'static str, variable: &'static str) -> Self {
        Self { access: Access::Secret(variable), ..Self::new(key, title, about, Kind::Flag, false) }
    }

    /// Shown, but changed only in the config file.
    pub fn fixed(self) -> Self {
        Self { access: Access::Fixed, ..self }
    }

    /// Changing it to `value` needs a second yes from a person who has read `why`.
    pub fn risky(self, value: impl Into<Value>, why: &'static str) -> Self {
        Self { risk: Some((value.into(), why)), ..self }
    }

    /// Turning it on needs a plugin that provides `contract`. May be used repeatedly.
    pub fn needs(mut self, contract: &'static str) -> Self {
        self.needs.push(contract);
        self
    }

    /// What to tell a person before it is set to `value`.
    pub fn risk_of(&self, value: &Value) -> Option<&'static str> {
        self.risk.as_ref().filter(|(risky, _)| risky == value).map(|(_, why)| *why)
    }

    /// The contracts that `value` needs a plugin for.
    pub fn needed_by(&self, value: &Value) -> &[&'static str] {
        if *value == Value::Bool(true) { &self.needs } else { &[] }
    }

    fn check(&self, value: &Value) -> Result<(), String> {
        let key = self.key;
        let text = |v: &Value| v.as_str().is_some_and(|s| !s.chars().any(char::is_control));
        let ok = match &self.kind {
            Kind::Flag => value.is_boolean(),
            Kind::Number(least, most) => {
                return match value.as_u64() {
                    Some(n) if (u64::from(*least)..=u64::from(*most)).contains(&n) => Ok(()),
                    _ => Err(format!("{key} must be from {least} to {most}")),
                }
            }
            Kind::Text(most) => {
                if !text(value) || value.as_str().is_some_and(|s| s.chars().count() > *most) {
                    return Err(format!("{key} must be one line of at most {most} characters"));
                }
                true
            }
            Kind::Choice(words) => {
                if !value.as_str().is_some_and(|v| words.contains(&v)) {
                    return Err(format!("{key} must be one of: {}", words.join(", ")));
                }
                true
            }
            Kind::List => value.as_array().is_some_and(|items| items.iter().all(text)),
        };
        ok.then_some(()).ok_or_else(|| {
            let what = if self.kind == Kind::Flag { "true or false" } else { "a list of texts" };
            format!("{key} must be {what}")
        })
    }

    fn schema(&self) -> Value {
        let mut schema = match &self.kind {
            Kind::Flag => json!({ "type": "boolean" }),
            Kind::Number(least, most) => json!({ "type": "integer", "minimum": least, "maximum": most }),
            Kind::Text(most) => json!({ "type": "string", "maxLength": most }),
            Kind::Choice(words) => json!({ "type": "string", "enum": words }),
            Kind::List => json!({ "type": "array", "items": { "type": "string" } }),
        };
        schema["title"] = json!(self.title);
        schema["description"] = json!(self.about);
        match self.access {
            Access::Open => schema["default"] = self.default.clone(),
            Access::Fixed => {
                schema["default"] = self.default.clone();
                schema["readOnly"] = json!(true);
            }
            Access::Secret(variable) => {
                schema["readOnly"] = json!(true);
                schema["x-secret"] = json!(variable);
            }
        }
        if let Some((value, why)) = &self.risk {
            schema["x-risk"] = json!({ "value": value, "why": why });
        }
        schema
    }
}

impl Settings {
    pub fn field(&self, key: &str) -> Option<&Field> {
        self.fields.iter().find(|f| f.key == key)
    }

    /// Whether `values`, as written in the config, are allowed. Says why not.
    pub fn check(&self, values: &Values) -> Result<(), String> {
        for (key, value) in values {
            let field = self.field(key).ok_or_else(|| format!("there is no setting '{key}'"))?;
            if let Access::Secret(variable) = field.access {
                return Err(format!("{key} must not be in the config; set {variable} in the environment"));
            }
            field.check(value)?;
        }
        Ok(())
    }

    /// Whether a frontend may make these changes.
    pub fn check_change(&self, changes: &Values) -> Result<(), String> {
        self.check(changes)?;
        match changes.keys().find(|key| self.field(key).is_some_and(|f| f.access != Access::Open)) {
            Some(key) => Err(format!("{key} can only be changed in the config file")),
            None => Ok(()),
        }
    }

    /// `values` with defaults for what they leave out. Secrets are only whether they are
    /// set, according to `is_set`.
    pub fn filled(&self, values: &Values, is_set: impl Fn(&str) -> bool) -> Values {
        let value = |f: &Field| match f.access {
            Access::Secret(variable) => Value::Bool(is_set(variable)),
            _ => values.get(f.key).unwrap_or(&f.default).clone(),
        };
        self.fields.iter().map(|f| (f.key.to_string(), value(f))).collect()
    }

    /// JSON Schema, with three words of our own: `x-order`, `x-secret` and `x-risk`.
    pub fn schema(&self) -> Value {
        let properties: Map<_, _> = self.fields.iter().map(|f| (f.key.to_string(), f.schema())).collect();
        json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "title": self.title,
            "description": self.about,
            "additionalProperties": false,
            "properties": properties,
            // JSON objects have no order.
            "x-order": self.fields.iter().map(|f| f.key).collect::<Vec<_>>(),
        })
    }
}

/// What a frontend shows.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Overview {
    /// The core's own, by table in the config.
    pub sections: Vec<Group>,
    pub plugins: Vec<PluginGroup>,
    /// Models that a card can be given to instead of the usual one.
    pub choices: Vec<ModelChoice>,
    /// What the core publishes to plugins.
    pub publishes: Vec<TopicInfo>,
    /// Whether the config differs from what the host runs with.
    pub restart_needed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Group {
    pub id: String,
    pub schema: Value,
    pub values: Values,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PluginGroup {
    #[serde(flatten)]
    pub group: Group,
    pub contract: String,
    pub version: String,
    pub enabled: bool,
    /// What it may do once enabled, in words.
    pub permissions: Vec<String>,
    pub publishes: Vec<TopicInfo>,
    pub listens: Vec<ListenInfo>,
    /// What goes wrong with it in the running host.
    pub trouble: Option<String>,
    /// Why a frontend cannot turn it on or off as things are.
    pub locked: Option<String>,
}

/// A model that cards can choose.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelChoice {
    /// What cards name it by.
    pub id: String,
    /// The provider's name, such as `ollama`.
    pub provider: String,
    pub address: String,
    pub model: String,
    pub context_tokens: u32,
    /// Most whole US dollars to spend there in a calendar month.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_usd: Option<u32>,
    /// Where cards go on, in this order, when there is no credit left or the limit is
    /// reached: the same model at other providers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub then: Vec<ModelPlace>,
}

/// One more provider for a [`ModelChoice`], with the same fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPlace {
    pub provider: String,
    pub address: String,
    pub model: String,
    pub context_tokens: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_usd: Option<u32>,
}

/// What one provider has at an address.
#[derive(Debug, Clone, Serialize)]
pub struct ModelsOffered {
    /// Its name in a [`ModelChoice`].
    pub provider: String,
    pub title: String,
    pub address: String,
    pub models: Vec<ModelDescriptor>,
    /// Why there are none.
    pub why: Option<String>,
}

/// What a person wants changed. Only what is named changes.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Change {
    pub sections: BTreeMap<String, Values>,
    pub plugins: BTreeMap<String, PluginChange>,
    pub add_choices: Vec<ModelChoice>,
    /// By id.
    pub drop_choices: Vec<String>,
    /// The questions that were shown and answered with yes, word for word.
    pub agreed: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct PluginChange {
    pub enabled: Option<bool>,
    pub settings: Values,
    /// By topic. When a plugin is turned on, what is not named here is allowed.
    pub listens: BTreeMap<String, Listening>,
}

#[derive(Error, Debug, PartialEq)]
pub enum SettingsError {
    #[error("{0}")]
    Refused(String),
    /// Nothing was changed. Ask a person each of these, and send them back as `agreed`.
    #[error("this needs a clear yes first")]
    NeedsAgreement(Vec<String>),
    #[error("{0}")]
    Failed(String),
}

/// The host's settings, as lent to a frontend.
pub trait SettingsStore: Send + Sync {
    fn overview(&self) -> Result<Overview, SettingsError>;

    /// Write `change` to the config, for the next start. All of it or nothing. The result
    /// is a config that the host can start with. Returns what was done, in words.
    fn change(&self, change: &Change) -> Result<Vec<String>, SettingsError>;

    /// What each provider has at an address. It is asked there and then.
    fn models_at(&self, _address: &str) -> Result<Vec<ModelsOffered>, SettingsError> {
        Err(SettingsError::Refused("this host cannot look for models".into()))
    }

    /// What every provider has that is set up, each at its own address.
    fn models_known(&self) -> Result<Vec<ModelsOffered>, SettingsError> {
        Err(SettingsError::Refused("this host cannot look for models".into()))
    }

    /// Whether [`prepare`](Self::prepare) is of use.
    fn can_prepare(&self) -> bool {
        false
    }

    /// Fetch what checking `project` needs, from the network. May take minutes.
    fn prepare(&self, _project: &str) -> Result<String, SettingsError> {
        Err(SettingsError::Refused("there is nothing to prepare".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings {
            title: "Test",
            about: "For tests.",
            fields: vec![
                Field::new("on", "On", "Whether it runs.", Kind::Flag, false).risky(true, "It runs.").needs("a.b"),
                Field::new("most", "Most", "", Kind::Number(1, 9), 3),
                Field::new("how", "How", "", Kind::Choice(&["a", "b"]), "a"),
                Field::new("name", "Name", "", Kind::Text(4), ""),
                Field::new("lines", "Lines", "", Kind::List, json!([])).fixed(),
                Field::secret("key", "Key", "", "SOME_KEY"),
            ],
        }
    }

    fn values(v: Value) -> Values {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn values_are_checked_against_the_description() {
        let s = settings();
        s.check(&values(json!({ "on": true, "most": 9, "how": "b", "name": "üöäß", "lines": ["x"] }))).unwrap();
        for (bad, why) in [
            (json!({ "on": "yes" }), "on must be true or false"),
            (json!({ "most": 0 }), "most must be from 1 to 9"),
            (json!({ "most": 10 }), "most must be from 1 to 9"),
            (json!({ "most": 1.5 }), "most must be from 1 to 9"),
            (json!({ "most": -1 }), "most must be from 1 to 9"),
            (json!({ "how": "c" }), "how must be one of: a, b"),
            (json!({ "name": "12345" }), "at most 4"),
            (json!({ "name": "a\nb" }), "one line"),
            (json!({ "lines": [1] }), "a list of texts"),
            (json!({ "other": 1 }), "no setting 'other'"),
            (json!({ "key": "hunter2" }), "set SOME_KEY in the environment"),
        ] {
            let e = s.check(&values(bad.clone())).unwrap_err();
            assert!(e.contains(why), "{bad}: {e}");
            assert!(!e.contains("hunter2"));
        }
    }

    #[test]
    fn some_settings_are_not_for_frontends_to_change() {
        let s = settings();
        s.check_change(&values(json!({ "most": 2 }))).unwrap();
        assert!(s.check_change(&values(json!({ "lines": [] }))).unwrap_err().contains("only be changed in the config file"));
        assert!(s.check_change(&values(json!({ "key": true }))).is_err());
    }

    #[test]
    fn a_secret_is_only_shown_as_set_or_not() {
        let s = settings();
        // Even if it is in the config against the rules.
        let shown = s.filled(&values(json!({ "key": "hunter2", "most": 5 })), |v| v == "SOME_KEY");
        assert_eq!(Value::Object(shown), json!({
            "on": false, "most": 5, "how": "a", "name": "", "lines": [], "key": true
        }));
    }

    #[test]
    fn defaults_are_allowed_values() {
        let s = settings();
        for f in s.fields.iter().filter(|f| f.key != "key") {
            f.check(&f.default).unwrap();
        }
    }

    #[test]
    fn the_description_is_published_as_json_schema() {
        let schema = settings().schema();
        assert_eq!(schema["x-order"], json!(["on", "most", "how", "name", "lines", "key"]));
        let p = &schema["properties"];
        assert_eq!(p["most"], json!({
            "type": "integer", "minimum": 1, "maximum": 9, "title": "Most", "description": "", "default": 3
        }));
        assert_eq!(p["how"]["enum"], json!(["a", "b"]));
        assert_eq!(p["on"]["x-risk"], json!({ "value": true, "why": "It runs." }));
        assert_eq!((&p["lines"]["readOnly"], &p["key"]["x-secret"]), (&json!(true), &json!("SOME_KEY")));
    }

    #[test]
    fn only_the_risky_value_is_risky() {
        let s = settings();
        let on = s.field("on").unwrap();
        assert_eq!((on.risk_of(&json!(true)), on.risk_of(&json!(false))), (Some("It runs."), None));
        assert_eq!((on.needed_by(&json!(true)), on.needed_by(&json!(false))), (&["a.b"][..], &[][..]));
    }
}
