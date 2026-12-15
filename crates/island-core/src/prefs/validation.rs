use super::*;
use std::collections::BTreeSet;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidationError {
    pub key: String,
    /// Field in the Header declaration, or "default" for a candidate value.
    pub field: &'static str,
    /// Zero-based element in a TOML array, when one particular element is invalid.
    pub index: Option<usize>,
    /// Both endpoints of a failed numeric relation belong to the same edit.
    pub related: Option<String>,
    pub reason: String,
}

impl ValidationError {
    fn new(key: &str, field: &'static str, reason: impl Into<String>) -> Self {
        Self {
            key: key.to_owned(),
            field,
            index: None,
            related: None,
            reason: reason.into(),
        }
    }

    fn at_index(mut self, index: usize) -> Self {
        self.index = Some(index);
        self
    }
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Settings {:?}", self.key)?;
        if !self.field.is_empty() {
            write!(f, ".{}", self.field)?;
        }
        if let Some(index) = self.index {
            write!(f, "[{index}]")?;
        }
        write!(f, ": {}", self.reason)
    }
}

impl std::error::Error for ValidationError {}

impl SettingsSchema {
    /// Check the declarations and the complete set of defaults, including forward references.
    pub fn new(entries: Vec<(String, SettingSpec)>) -> Result<Self, ValidationError> {
        let schema = Self(entries);
        let mut keys = BTreeSet::new();
        for (key, spec) in schema.iter() {
            if key.trim().is_empty() || !keys.insert(key) {
                return Err(ValidationError::new(
                    key,
                    "",
                    "empty or duplicate setting key",
                ));
            }
            if spec.label.trim().is_empty() {
                return Err(ValidationError::new(
                    key,
                    "label",
                    "expected a nonempty label",
                ));
            }
            let fail = |field, reason| ValidationError::new(key, field, reason);
            match &spec.kind {
                SettingKind::Number(n) => n.validate_constraints(key)?,
                SettingKind::Slider(n) => n.validate_constraints(key)?,
                SettingKind::Select { options, .. } => {
                    if options.is_empty() {
                        return Err(fail("options", "expected at least one option"));
                    }
                    let mut seen = BTreeSet::new();
                    for (i, option) in options.iter().enumerate() {
                        if option.label.trim().is_empty() {
                            return Err(
                                fail("options", "option labels must be nonempty").at_index(i)
                            );
                        }
                        if !seen.insert(&option.value) {
                            return Err(fail("options", "duplicate option value").at_index(i));
                        }
                    }
                }
                SettingKind::Color { presets } => {
                    if let Some(i) = presets.iter().position(|p| !is_color(p)) {
                        return Err(fail("presets", "expected #RRGGBB colors").at_index(i));
                    }
                }
                SettingKind::Tags {
                    min,
                    max,
                    item_type,
                    ..
                } => {
                    if *item_type == TagItemType::String && (min.is_some() || max.is_some()) {
                        return Err(fail(
                            if min.is_some() { "min" } else { "max" },
                            "numeric bounds require numeric tags",
                        ));
                    }
                    check_bounds(key, *min, *max)?;
                }
                _ => {}
            }
            for (field, target, _) in spec.kind.relations() {
                if target == key
                    || !schema.get(target).is_some_and(|s| {
                        matches!(s.kind, SettingKind::Number(_) | SettingKind::Slider(_))
                    })
                {
                    return Err(ValidationError::new(
                        key,
                        field,
                        format!("expected another numeric setting, got {target:?}"),
                    ));
                }
            }
        }
        schema.validate(&schema.defaults())?;
        Ok(schema)
    }

    /// 校验完整生效快照中所有声明项及其关联约束。
    pub fn validate(&self, values: &SettingValues) -> Result<(), ValidationError> {
        for (key, spec) in self.iter() {
            let value = values
                .get(key)
                .ok_or_else(|| ValidationError::new(key, "default", "missing value"))?;
            spec.validate_value(key, value)?;
        }
        for (key, spec) in self.iter() {
            for (field, target, invalid) in spec.kind.relations() {
                let a = values[key].as_number().expect("validated numeric setting");
                let b = values[target]
                    .as_number()
                    .expect("validated numeric target");
                if a.partial_cmp(&b) == Some(invalid) {
                    let mut error =
                        ValidationError::new(key, field, format!("violates {field} {target:?}"));
                    error.related = Some(target.to_owned());
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    /// 单项编辑只需检查直接相邻的约束。返回另一端及当前值相对它不允许的大小关系。
    pub fn numeric_peers<'a>(&'a self, key: &'a str) -> impl Iterator<Item = (&'a str, Ordering)> {
        self.iter().flat_map(move |(name, spec)| {
            spec.kind
                .relations()
                .filter_map(move |(_, target, invalid)| {
                    if name == key {
                        Some((target, invalid))
                    } else if target == key {
                        Some((name, invalid.reverse()))
                    } else {
                        None
                    }
                })
        })
    }

    /// All keys connected to this setting by numeric constraints, including incoming links.
    pub fn related_keys<'a>(&'a self, key: &'a str) -> BTreeSet<&'a str> {
        let mut keys = BTreeSet::from([key]);
        loop {
            let previous = keys.len();
            for (name, spec) in self.iter() {
                for (_, target, _) in spec.kind.relations() {
                    if keys.contains(name) || keys.contains(target) {
                        keys.insert(name);
                        keys.insert(target);
                    }
                }
            }
            if keys.len() == previous {
                return keys;
            }
        }
    }
}

impl SettingType {
    fn relations(&self) -> impl Iterator<Item = (&'static str, &str, Ordering)> {
        let (lte, gte) = match self {
            Self::Number(n) => (n.lte.as_deref(), n.gte.as_deref()),
            Self::Slider(n) => (n.lte.as_deref(), n.gte.as_deref()),
            _ => (None, None),
        };
        [
            ("lte", lte, Ordering::Greater),
            ("gte", gte, Ordering::Less),
        ]
        .into_iter()
        .filter_map(|(field, target, invalid)| target.map(|key| (field, key, invalid)))
    }
}

impl<B: Copy + Into<Option<Number>>> NumericConstraints<B> {
    fn validate_constraints(&self, key: &str) -> Result<(), ValidationError> {
        check_bounds(key, self.min.into(), self.max.into())?;
        if self
            .step
            .is_some_and(|s| !s.as_f64().is_finite() || s <= Number::Integer(0))
        {
            return Err(ValidationError::new(
                key,
                "step",
                "expected a finite positive step",
            ));
        }
        Ok(())
    }

    fn validate_value(&self, key: &str, value: &SettingValue) -> Result<(), ValidationError> {
        let fail = |reason| ValidationError::new(key, "default", reason);
        let n = value.as_number().ok_or_else(|| fail("expected a number"))?;
        n.validate_range(self.min.into(), self.max.into(), self.step)
            .map_err(fail)
    }
}

impl Number {
    /// Header 与动态输入共用刻度原点和浮点容差；滑动时无需构造设置声明。
    pub fn validate_range(
        self,
        min: Option<Self>,
        max: Option<Self>,
        step: Option<Self>,
    ) -> Result<(), &'static str> {
        if !in_range(self, min, max) {
            return Err("expected a finite number within min/max");
        }
        if let Some(step) = step
            && !on_grid(self, min.unwrap_or(Self::Integer(0)), step)
        {
            return Err("value is not aligned to step");
        }
        Ok(())
    }
}

fn check_bounds(
    key: &str,
    min: Option<Number>,
    max: Option<Number>,
) -> Result<(), ValidationError> {
    for (field, bound) in [("min", min), ("max", max)] {
        if bound.is_some_and(|n| !n.as_f64().is_finite()) {
            return Err(ValidationError::new(key, field, "expected a finite bound"));
        }
    }
    if min.zip(max).is_some_and(|(lo, hi)| lo > hi) {
        return Err(ValidationError::new(key, "max", "max is less than min"));
    }
    Ok(())
}

fn in_range(n: Number, min: Option<Number>, max: Option<Number>) -> bool {
    n.as_f64().is_finite() && min.is_none_or(|lo| lo <= n) && max.is_none_or(|hi| n <= hi)
}

fn on_grid(n: Number, base: Number, step: Number) -> bool {
    fn integer(n: Number) -> Option<i128> {
        match n {
            Number::Integer(i) => Some(i.into()),
            Number::Float(f) if f.fract() == 0.0 && f.abs() <= (1_u64 << 63) as f64 => {
                Some(f as i128)
            }
            _ => None,
        }
    }
    if !step.as_f64().is_finite() || step <= Number::Integer(0) {
        return false;
    }
    if let (Some(n), Some(base), Some(step)) = (integer(n), integer(base), integer(step)) {
        return (n - base) % step == 0;
    }
    // Subtracting a nonzero minimum also carries the rounding error of both operands.
    let steps = (n.as_f64() - base.as_f64()) / step.as_f64();
    if !steps.is_finite() {
        return false;
    }
    let scale = (n.as_f64().abs().max(base.as_f64().abs()) / step.as_f64()).max(steps.abs());
    let tolerance = (scale * f64::EPSILON * 8.0).min(1.0e-7);
    (steps - steps.round()).abs() <= tolerance
}

fn is_color(s: &str) -> bool {
    s.len() == 7 && s.starts_with('#') && s.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit)
}

/// Equality for validated tags. An integer-valued float shares the integer's key
/// only when that exact i64 exists (in particular, 2^63 is distinct from i64::MAX).
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Tag<'a> {
    String(&'a str),
    Integer(i64),
    Float(u64),
}

impl Tag<'_> {
    fn float(f: f64) -> Self {
        if Number::Float(f) == Number::Integer(f as i64) {
            Self::Integer(f as i64)
        } else {
            Self::Float(f.to_bits())
        }
    }
}

impl SettingSpec {
    /// Check this key's value before checking numeric relations on the merged snapshot.
    pub fn validate_value(&self, key: &str, value: &SettingValue) -> Result<(), ValidationError> {
        let fail = |reason| ValidationError::new(key, "default", reason);
        match (&self.kind, value) {
            (SettingKind::Toggle, SettingValue::Bool(_)) | (SettingKind::Custom, _) => {}
            (SettingKind::Number(n), value) => n.validate_value(key, value)?,
            (SettingKind::Slider(n), value) => n.validate_value(key, value)?,
            (SettingKind::Select { options, .. }, value) => {
                if !options.iter().any(|o| match (&o.value, value) {
                    (SelectValue::String(a), SettingValue::String(b)) => a == b,
                    (SelectValue::Integer(a), SettingValue::Integer(b)) => a == b,
                    _ => false,
                }) {
                    return Err(fail("expected a declared option value"));
                }
            }
            (SettingKind::Color { .. }, SettingValue::String(s)) if is_color(s) => {}
            (
                SettingKind::Text {
                    max_length,
                    pattern,
                    ..
                },
                SettingValue::String(s),
            ) => {
                if max_length.is_some_and(|max| s.chars().count() > max) {
                    return Err(fail("text exceeds max_length"));
                }
                if pattern.as_ref().is_some_and(|p| !p.is_match(s)) {
                    return Err(fail("text does not match pattern"));
                }
            }
            (
                SettingKind::Tags {
                    item_type,
                    unique,
                    min,
                    max,
                    max_items,
                    ..
                },
                SettingValue::Array(items),
            ) => {
                if let Some(max) = *max_items
                    && items.len() > max
                {
                    return Err(fail("tags exceed max_items").at_index(max));
                }
                let mut seen = BTreeSet::new();
                for (i, item) in items.iter().enumerate() {
                    let tag = match (item_type, item) {
                        (TagItemType::String, SettingValue::String(s)) => Tag::String(s),
                        (TagItemType::Int | TagItemType::Float, SettingValue::Integer(n))
                            if in_range(Number::Integer(*n), *min, *max) =>
                        {
                            Tag::Integer(*n)
                        }
                        (TagItemType::Float, SettingValue::Float(f))
                            if in_range(Number::Float(*f), *min, *max) =>
                        {
                            Tag::float(*f)
                        }
                        _ => {
                            return Err(
                                fail("tag violates item_type or numeric bounds").at_index(i)
                            );
                        }
                    };
                    if *unique && !seen.insert(tag) {
                        return Err(fail("duplicate tag").at_index(i));
                    }
                }
            }
            (SettingKind::SecretRef { .. }, _) if self.secret_slot(key, value).is_some() => {}
            (SettingKind::Toggle, _) => return Err(fail("expected a boolean")),
            (SettingKind::Color { .. }, _) => return Err(fail("expected a #RRGGBB color")),
            (SettingKind::Text { .. }, _) => return Err(fail("expected a string")),
            (SettingKind::Tags { .. }, _) => return Err(fail("expected an array of tags")),
            (SettingKind::SecretRef { .. }, _) => {
                return Err(fail("expected a credential slot name"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimal_steps_account_for_the_magnitude_of_a_nonzero_minimum() {
        for (min, aligned) in [(4.0, 4.1), (10.0, 10.3), (100.0, 100.3), (-100.0, -99.7)] {
            let bounds = NumericConstraints {
                min: Some(Number::Float(min)),
                step: Some(Number::Float(0.1)),
                ..Default::default()
            };
            assert!(
                bounds
                    .validate_value("threshold", &SettingValue::Float(aligned))
                    .is_ok()
            );
            for offset in [-0.05, -1e-6, 1e-6, 0.05] {
                assert!(
                    bounds
                        .validate_value("threshold", &SettingValue::Float(aligned + offset))
                        .is_err()
                );
            }
        }
        use Number::Float;
        assert!(!on_grid(Float(f64::MAX), Float(-f64::MAX), Float(0.1)));
        assert!(!on_grid(
            Float(100_000_000.0_f64.next_up()),
            Float(100_000_000.0),
            Float(0.1)
        ));
    }
}
