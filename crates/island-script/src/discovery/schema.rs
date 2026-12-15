use super::{
    ReadError,
    header::{Declaration, Section},
    setting_from_toml,
};
use island_core::prefs::{
    Number, NumericConstraints, SelectOption, SelectStyle, SelectValue, SettingKind, SettingSpec,
    SettingsSchema, TagItemType, TextPattern,
};
use serde::Deserialize;
use std::sync::Arc;

#[derive(Debug)]
struct Pattern(regex::Regex);

impl TextPattern for Pattern {
    fn as_str(&self) -> &str {
        self.0.as_str()
    }

    fn is_match(&self, text: &str) -> bool {
        self.0.is_match(text)
    }
}

pub(super) fn parse(section: &Section<'_>) -> Result<SettingsSchema, ReadError> {
    let mut entries = Vec::new();
    for (key, item) in section.doc.iter() {
        let decl = section.declaration(key, item)?;
        let kind = setting_kind(&decl)?;
        entries.push((
            key.to_owned(),
            SettingSpec {
                kind,
                default: setting_from_toml(&decl.required("default")?),
                label: decl.required("label")?,
                description: decl.optional("description")?,
                group: decl.optional("group")?,
            },
        ));
    }
    SettingsSchema::new(entries).map_err(|e| {
        let decl = section
            .declaration(&e.key, &section.doc[&e.key])
            .expect("schema entries came from declaration tables");
        decl.validation_error(&e)
    })
}

fn number(decl: &Declaration<'_>, field: &str) -> Result<Option<Number>, ReadError> {
    decl.optional::<toml::Value>(field)?
        .map(|v| match v {
            toml::Value::Integer(i) => Ok(Number::Integer(i)),
            toml::Value::Float(f) => Ok(Number::Float(f)),
            _ => Err(decl.error(field, "expected a numeric constraint")),
        })
        .transpose()
}

#[derive(Deserialize)]
#[serde(remote = "SelectValue", untagged)]
enum OptionValue {
    Integer(i64),
    String(String),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOption {
    #[serde(with = "OptionValue")]
    value: SelectValue,
    label: String,
}

fn setting_kind(d: &Declaration<'_>) -> Result<SettingKind, ReadError> {
    const COMMON: &[&str] = &["type", "default", "label", "description", "group"];
    let name: String = d.required("type")?;
    let check = |allowed: &[&str]| d.check_fields(COMMON, allowed);
    Ok(match name.as_str() {
        "toggle" | "custom" => {
            check(&[])?;
            if name == "toggle" {
                SettingKind::Toggle
            } else {
                SettingKind::Custom
            }
        }
        "number" | "slider" => {
            check(&["min", "max", "step", "unit", "lte", "gte"])?;
            let min = number(d, "min")?;
            let max = number(d, "max")?;
            if name == "number" {
                SettingKind::Number(numeric(d, min, max)?)
            } else {
                SettingKind::Slider(numeric(
                    d,
                    min.ok_or_else(|| d.error("min", "slider requires min"))?,
                    max.ok_or_else(|| d.error("max", "slider requires max"))?,
                )?)
            }
        }
        "select" => {
            check(&["options", "style"])?;
            let options: Vec<RawOption> = d.required("options")?;
            let style = match d.optional::<String>("style")?.as_deref() {
                Some("segmented") => SelectStyle::Segmented,
                Some("dropdown") => SelectStyle::Dropdown,
                None if options.len() <= 4 => SelectStyle::Segmented,
                None => SelectStyle::Dropdown,
                _ => return Err(d.error("style", "expected segmented or dropdown")),
            };
            SettingKind::Select {
                options: options
                    .into_iter()
                    .map(|o| SelectOption {
                        label: o.label,
                        value: o.value,
                    })
                    .collect(),
                style,
            }
        }
        "color" => {
            check(&["presets"])?;
            SettingKind::Color {
                presets: d.optional("presets")?.unwrap_or_default(),
            }
        }
        "text" => {
            check(&["placeholder", "max_length", "pattern"])?;
            let pattern = d
                .optional::<String>("pattern")?
                .map(|s| {
                    regex::Regex::new(&s)
                        .map(|r| Arc::new(Pattern(r)) as Arc<dyn TextPattern>)
                        .map_err(|e| d.error("pattern", e))
                })
                .transpose()?;
            SettingKind::Text {
                placeholder: d.optional("placeholder")?,
                max_length: d.optional("max_length")?,
                pattern,
            }
        }
        "tags" => {
            check(&["item_type", "unit", "unique", "min", "max", "max_items"])?;
            SettingKind::Tags {
                item_type: match d.required::<String>("item_type")?.as_str() {
                    "int" => TagItemType::Int,
                    "float" => TagItemType::Float,
                    "string" => TagItemType::String,
                    _ => return Err(d.error("item_type", "expected int, float or string")),
                },
                unit: d.optional("unit")?,
                unique: d.optional("unique")?.unwrap_or(false),
                min: number(d, "min")?,
                max: number(d, "max")?,
                max_items: d.optional("max_items")?,
            }
        }
        "secret_ref" => {
            check(&["placeholder"])?;
            SettingKind::SecretRef {
                placeholder: d.optional("placeholder")?,
            }
        }
        _ => return Err(d.error("type", format!("unknown setting type {name:?}"))),
    })
}

fn numeric<B>(d: &Declaration<'_>, min: B, max: B) -> Result<NumericConstraints<B>, ReadError> {
    Ok(NumericConstraints {
        min,
        max,
        step: number(d, "step")?,
        unit: d.optional("unit")?,
        lte: d.optional("lte")?,
        gte: d.optional("gte")?,
    })
}
