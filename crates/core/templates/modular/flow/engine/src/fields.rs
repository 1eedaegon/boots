//! The fields of a record or of a flow's input, written `type[!][ ro]`:
//! `text(80)!`, `int(1..)`, `open|done`, `text ro`.

use indexmap::IndexMap;
use serde_json::{Map, Value, json};

/// The longest text taken where a field does not say.
const LONGEST_TEXT: usize = 10_000;
/// The largest whole number that JavaScript tells from the next.
const LARGEST_INT: i64 = (1 << 53) - 1;

pub type Fields = IndexMap<String, Field>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    pub kind: FieldKind,
    /// `!`: it must be there.
    pub required: bool,
    /// `ro`: only handlers write it, never a client.
    pub read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldKind {
    Text(usize),
    /// From the first to the last, both included.
    Int(i64, i64),
    Num,
    Bool,
    List,
    Map,
    Any,
    OneOf(Vec<String>),
}

pub(crate) fn parse_fields(raw: IndexMap<String, String>, place: &str, problems: &mut Vec<String>) -> Fields {
    raw.into_iter()
        .map(|(name, text)| {
            if name == "id" || name == "owner" {
                problems.push(format!("{place}.{name}: every record has its own `{name}` already"));
            }
            let field = Field::parse(&text).unwrap_or_else(|| {
                problems.push(format!(
                    "{place}.{name}: `{text}` is not a type: text, text(80), int, int(1..), int(0..100), num, bool, list, map, any or a|b|c, then `!` if required and ` ro` if only handlers write it"
                ));
                Field { kind: FieldKind::Any, required: false, read_only: false }
            });
            (name, field)
        })
        .collect()
}

impl Field {
    fn parse(text: &str) -> Option<Self> {
        let (text, read_only) = match text.trim().strip_suffix(" ro") {
            Some(rest) => (rest.trim(), true),
            None => (text.trim(), false),
        };
        let (text, required) = match text.strip_suffix('!') {
            Some(rest) => (rest, true),
            None => (text, false),
        };
        let kind = match text {
            "text" => FieldKind::Text(LONGEST_TEXT),
            "int" => FieldKind::Int(-LARGEST_INT, LARGEST_INT),
            "num" => FieldKind::Num,
            "bool" => FieldKind::Bool,
            "list" => FieldKind::List,
            "map" => FieldKind::Map,
            "any" => FieldKind::Any,
            _ if text.contains('|') => {
                let names: Vec<String> = text.split('|').map(|one| one.trim().to_owned()).collect();
                if names.iter().any(String::is_empty) {
                    return None;
                }
                FieldKind::OneOf(names)
            }
            _ if text.starts_with("int(") => {
                let (least, most) = text.strip_prefix("int(")?.strip_suffix(')')?.split_once("..")?;
                let bound = |text: &str, open| if text.is_empty() { Some(open) } else { text.parse().ok() };
                FieldKind::Int(bound(least, -LARGEST_INT)?, bound(most, LARGEST_INT)?)
            }
            _ => FieldKind::Text(text.strip_prefix("text(")?.strip_suffix(')')?.parse().ok()?),
        };
        Some(Self { kind, required, read_only })
    }

    fn problem(&self, value: &Value) -> Option<String> {
        let fits = match &self.kind {
            FieldKind::Text(longest) => match value.as_str() {
                Some(text) if text.chars().count() > *longest => {
                    return Some(format!("is longer than {longest}"));
                }
                Some(text) if self.required && text.trim().is_empty() => {
                    return Some("is empty".to_owned());
                }
                found => found.is_some(),
            },
            FieldKind::Int(least, most) => match value.as_i64() {
                Some(number) if number < *least => return Some(format!("is less than {least}")),
                Some(number) if number > *most => return Some(format!("is more than {most}")),
                found => found.is_some(),
            },
            FieldKind::Num => value.is_number(),
            FieldKind::Bool => value.is_boolean(),
            FieldKind::List => value.is_array(),
            FieldKind::Map => value.is_object(),
            FieldKind::Any => true,
            FieldKind::OneOf(names) => value.as_str().is_some_and(|given| names.iter().any(|name| name == given)),
        };
        (!fits).then(|| format!("is not {}", self.kind.told()))
    }
}

impl FieldKind {
    /// Whether records are found by such a field.
    pub(crate) fn is_asked(&self) -> bool {
        matches!(self, Self::Text(_) | Self::OneOf(_) | Self::Int(..) | Self::Bool)
    }

    /// What `text`, the way a query says it, is as a value of this field; nothing
    /// if no record is found by such a field.
    pub(crate) fn asked(&self, text: &str) -> Option<Value> {
        match self {
            Self::Text(_) => (!text.contains('\0')).then(|| Value::from(text)),
            Self::OneOf(names) => names.iter().any(|name| name == text).then(|| Value::from(text)),
            Self::Int(..) => text.parse::<i64>().ok().map(Value::from),
            Self::Bool => text.parse::<bool>().ok().map(Value::from),
            Self::Num | Self::List | Self::Map | Self::Any => None,
        }
    }

    fn told(&self) -> String {
        match self {
            Self::Text(_) => "text".to_owned(),
            Self::Int(..) => "a whole number".to_owned(),
            Self::Num => "a number".to_owned(),
            Self::Bool => "true or false".to_owned(),
            Self::List => "a list".to_owned(),
            Self::Map => "an object".to_owned(),
            Self::Any => "a value".to_owned(),
            Self::OneOf(names) => format!("one of {}", names.join(", ")),
        }
    }

    /// The type as JSON Schema says it.
    pub(crate) fn schema(&self) -> Value {
        match self {
            Self::Text(longest) => json!({"type": "string", "maxLength": longest}),
            Self::Int(least, most) => json!({"type": "integer", "minimum": least, "maximum": most}),
            Self::Num => json!({"type": "number"}),
            Self::Bool => json!({"type": "boolean"}),
            Self::List => json!({"type": "array"}),
            Self::Map => json!({"type": "object"}),
            Self::Any => json!({}),
            Self::OneOf(names) => json!({"enum": names}),
        }
    }

    /// The type as TypeScript says it.
    pub(crate) fn typescript(&self) -> String {
        match self {
            Self::Text(_) => "string".to_owned(),
            Self::Int(..) | Self::Num => "number".to_owned(),
            Self::Bool => "boolean".to_owned(),
            Self::List => "any[]".to_owned(),
            Self::Map => "Record<string, any>".to_owned(),
            Self::Any => "any".to_owned(),
            Self::OneOf(names) => names.iter().map(|name| format!("{name:?}")).collect::<Vec<_>>().join(" | "),
        }
    }
}

/// `given` as `fields` take it from a client, or every way in which it does not
/// fit. `whole` asks for the required ones too; a change of a record does not.
pub(crate) fn fitted(fields: &Fields, given: Value, whole: bool) -> Result<Value, String> {
    let given = match given {
        Value::Null => Map::new(),
        Value::Object(map) => map,
        _ => return Err("the body is not a JSON object".to_owned()),
    };
    let mut problems = Vec::new();
    for (name, value) in &given {
        match fields.get(name) {
            None => {
                let known: Vec<&str> = fields.keys().map(String::as_str).collect();
                problems.push(format!("`{name}` is not a field (there is: {})", known.join(", ")));
            }
            Some(field) if field.read_only => problems.push(format!("`{name}` is not yours to set")),
            Some(field) if value.is_null() && !field.required => {}
            Some(field) => problems.extend(field.problem(value).map(|why| format!("`{name}` {why}"))),
        }
    }
    if whole {
        for (name, field) in fields {
            if field.required && !field.read_only && !given.contains_key(name) {
                problems.push(format!("`{name}` is missing"));
            }
        }
    }
    if !problems.is_empty() {
        return Err(problems.join("; "));
    }
    // In something new, null says no more than leaving it out does.
    Ok(Value::Object(given.into_iter().filter(|(_, value)| !(whole && value.is_null())).collect()))
}
