//! Declarative settings schema. Each provider describes its fields, and the
//! settings screen renders and edits them generically.

use toml::{Table, Value};

#[derive(Debug, Clone)]
pub struct Choice {
    pub value: String,
    pub label: String,
}

impl Choice {
    pub fn new(value: impl Into<String>, label: impl Into<String>) -> Self {
        Self { value: value.into(), label: label.into() }
    }

    pub fn same(value: &str) -> Self {
        Self::new(value, value)
    }

    pub fn list(pairs: &[(&str, &str)]) -> Vec<Choice> {
        pairs.iter().map(|(v, l)| Choice::new(*v, *l)).collect()
    }
}

#[derive(Debug, Clone)]
pub enum Kind {
    /// An API key. `env` names the environment variable used as a fallback.
    Secret {
        env: &'static str,
    },
    Text {
        default: &'static str,
        placeholder: &'static str,
    },
    Bool {
        default: bool,
    },
    Int {
        default: i64,
        min: i64,
        max: i64,
        step: i64,
    },
    Float {
        default: f64,
        min: f64,
        max: f64,
        step: f64,
    },
    Select {
        default: &'static str,
        options: Vec<Choice>,
        /// Allow a free-text value that is not in `options`.
        custom: bool,
        /// Options can also be fetched at runtime from this source.
        dynamic: Option<&'static str>,
    },
    /// Any number of choices, stored as a list of their values.
    MultiSelect {
        options: Vec<Choice>,
        /// Options can also be listed at runtime from this source.
        dynamic: Option<&'static str>,
    },
    /// A list of strings, edited as comma-separated text.
    Tags {
        placeholder: &'static str,
    },
}

/// What the app has to do after a field's value changes. A field declares
/// this itself, so the code that saves settings doesn't match on key names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Effect {
    /// Nothing right away; the value is read the next time it's needed.
    #[default]
    None,
    /// Restart a running recording so the change takes effect now.
    RestartRecording,
    /// Re-render the transcript view.
    Rerender,
}

#[derive(Debug, Clone)]
pub struct Field {
    pub key: &'static str,
    pub label: &'static str,
    pub help: &'static str,
    pub kind: Kind,
    pub effect: Effect,
}

impl Field {
    pub fn new(key: &'static str, label: &'static str, help: &'static str, kind: Kind) -> Self {
        Self { key, label, help, kind, effect: Effect::None }
    }

    pub fn with_effect(mut self, effect: Effect) -> Self {
        self.effect = effect;
        self
    }

    pub fn secret(env: &'static str) -> Self {
        Self::new("api_key", "API key", "Stored in the config file. Leave empty to use the environment variable.", Kind::Secret { env })
    }

    // Shorthands, so a provider's settings read as a list of fields rather
    // than nested `Kind` literals. Chain `.custom()`, `.dynamic()` or
    // `.with_effect()` for the less common options.

    pub fn text(key: &'static str, label: &'static str, help: &'static str, default: &'static str, placeholder: &'static str) -> Self {
        Self::new(key, label, help, Kind::Text { default, placeholder })
    }

    pub fn toggle(key: &'static str, label: &'static str, help: &'static str, default: bool) -> Self {
        Self::new(key, label, help, Kind::Bool { default })
    }

    pub fn int(key: &'static str, label: &'static str, help: &'static str, default: i64, (min, max, step): (i64, i64, i64)) -> Self {
        Self::new(key, label, help, Kind::Int { default, min, max, step })
    }

    pub fn float(key: &'static str, label: &'static str, help: &'static str, default: f64, (min, max, step): (f64, f64, f64)) -> Self {
        Self::new(key, label, help, Kind::Float { default, min, max, step })
    }

    pub fn tags(key: &'static str, label: &'static str, help: &'static str, placeholder: &'static str) -> Self {
        Self::new(key, label, help, Kind::Tags { placeholder })
    }

    /// A fixed list of `(value, label)` pairs.
    pub fn select(key: &'static str, label: &'static str, help: &'static str, default: &'static str, options: &[(&str, &str)]) -> Self {
        Self::select_from(key, label, help, default, Choice::list(options))
    }

    pub fn select_from(key: &'static str, label: &'static str, help: &'static str, default: &'static str, options: Vec<Choice>) -> Self {
        Self::new(key, label, help, Kind::Select { default, options, custom: false, dynamic: None })
    }

    /// Let a select take a value that isn't in its list (a new model id).
    pub fn custom(mut self) -> Self {
        if let Kind::Select { custom, .. } = &mut self.kind {
            *custom = true;
        }
        self
    }

    /// Let a select's list be fetched with `Provider::fetch_options(source)`.
    pub fn dynamic(mut self, source: &'static str) -> Self {
        if let Kind::Select { dynamic, .. } = &mut self.kind {
            *dynamic = Some(source);
        }
        self
    }

    pub fn default_value(&self) -> Value {
        match &self.kind {
            Kind::Secret { .. } => Value::String(String::new()),
            Kind::Text { default, .. } => Value::String((*default).into()),
            Kind::Bool { default } => Value::Boolean(*default),
            Kind::Int { default, .. } => Value::Integer(*default),
            Kind::Float { default, .. } => Value::Float(*default),
            Kind::Select { default, .. } => Value::String((*default).into()),
            Kind::Tags { .. } | Kind::MultiSelect { .. } => Value::Array(vec![]),
        }
    }
}

/// Insert defaults for missing keys and coerce values of the wrong type.
pub fn fill_defaults(fields: &[Field], t: &mut Table) {
    for f in fields {
        let ok = match (t.get(f.key), &f.kind) {
            (None, _) => false,
            (Some(Value::String(_)), Kind::Secret { .. } | Kind::Text { .. } | Kind::Select { .. }) => true,
            (Some(Value::Boolean(_)), Kind::Bool { .. }) => true,
            (Some(Value::Integer(_)), Kind::Int { .. }) => true,
            (Some(Value::Float(_)), Kind::Float { .. }) => true,
            (Some(Value::Integer(i)), Kind::Float { .. }) => {
                let v = *i as f64;
                t.insert(f.key.into(), Value::Float(v));
                true
            }
            (Some(Value::Array(_)), Kind::Tags { .. } | Kind::MultiSelect { .. }) => true,
            // A single value from before the field took several.
            (Some(Value::String(v)), Kind::MultiSelect { .. }) => {
                let v = Value::Array(vec![Value::String(v.clone())]);
                t.insert(f.key.into(), v);
                true
            }
            _ => false,
        };
        if !ok {
            t.insert(f.key.into(), f.default_value());
        }
    }
}

pub fn get_str(t: &Table, key: &str) -> String {
    t.get(key).and_then(Value::as_str).unwrap_or_default().to_string()
}

pub fn get_bool(t: &Table, key: &str) -> bool {
    t.get(key).and_then(Value::as_bool).unwrap_or(false)
}

pub fn get_int(t: &Table, key: &str) -> i64 {
    t.get(key).and_then(Value::as_integer).unwrap_or(0)
}

pub fn get_float(t: &Table, key: &str) -> f64 {
    match t.get(key) {
        Some(Value::Float(f)) => *f,
        Some(Value::Integer(i)) => *i as f64,
        _ => 0.0,
    }
}

pub fn get_list(t: &Table, key: &str) -> Vec<String> {
    t.get(key)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect())
        .unwrap_or_default()
}

/// A multi-select's values, kept as stored (an empty string is a value too).
pub fn get_values(t: &Table, key: &str) -> Vec<String> {
    t.get(key).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect()).unwrap_or_default()
}

pub fn parse_tags(text: &str) -> Value {
    Value::Array(text.split(',').map(str::trim).filter(|s| !s.is_empty()).map(|s| Value::String(s.into())).collect())
}

/// Human-readable value of a field, without masking.
pub fn display_value(f: &Field, t: &Table) -> String {
    match &f.kind {
        Kind::Secret { .. } | Kind::Text { .. } => get_str(t, f.key),
        Kind::Bool { .. } => if get_bool(t, f.key) { "On" } else { "Off" }.into(),
        Kind::Int { .. } => get_int(t, f.key).to_string(),
        Kind::Float { step, .. } => {
            let digits = if *step >= 1.0 {
                0
            } else if *step >= 0.1 {
                1
            } else {
                2
            };
            format!("{:.*}", digits, get_float(t, f.key))
        }
        Kind::Select { options, .. } => {
            let v = get_str(t, f.key);
            options.iter().find(|c| c.value == v).map(|c| c.label.clone()).unwrap_or(v)
        }
        Kind::Tags { .. } => get_list(t, f.key).join(", "),
        Kind::MultiSelect { options, .. } => get_values(t, f.key)
            .iter()
            .map(|v| options.iter().find(|c| c.value == *v).map_or(v.as_str(), |c| &c.label))
            .collect::<Vec<_>>()
            .join(", "),
    }
}
