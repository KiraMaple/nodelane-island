use super::{finite, read_array, tone};
use island_core::prefs::{PrefsChart, PrefsChartKind, PrefsNode};
use mlua::{Error, Result, Table, Value};

// mlua 的 String 转换会把数字当成文字，图表标题、刻度和单位都须显式传字符串。
fn text(value: Value) -> Result<String> {
    match value {
        Value::String(s) => Ok(s.to_str()?.to_owned()),
        _ => Err(Error::runtime("expected chart text to be a string")),
    }
}

pub(super) fn parse(kind: PrefsChartKind, t: &Table) -> Result<PrefsNode> {
    let label = text(t.raw_get("label")?)?;
    if label.trim().is_empty() {
        return Err(Error::runtime("chart label must be nonempty"));
    }
    let values = read_array(t.raw_get("values")?, finite)?;
    let labels = t
        .raw_get::<Option<Table>>("labels")?
        .map(|labels| read_array(labels, text))
        .transpose()?;
    if labels.as_ref().is_some_and(|l| l.len() != values.len()) {
        return Err(Error::runtime("chart labels must match values in length"));
    }
    Ok(PrefsNode::Chart(PrefsChart {
        kind,
        label,
        values,
        labels,
        unit: t.raw_get::<Option<Value>>("unit")?.map(text).transpose()?,
        tone: tone(t, "tone")?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prefs::page::{constructors, snapshot};
    use island_core::prefs::PrefsTone;
    use mlua::Lua;

    #[test]
    fn charts_preserve_signed_samples_and_common_options() -> Result<()> {
        let lua = Lua::new();
        lua.globals().set("p", constructors(&lua)?)?;
        let root = lua
            .load(
                r#"p.page{tabs={{id="stats", title="统计", children={
                    p.sparkline{label="负载", values={0}},
                    p.line_chart{label="温度", values={-2.5, -2.5}},
                    p.bar_chart{id="net", label="净增", values={-2, 0, 3},
                        labels={"一", "一", "三"}, unit="人", tone="positive", disabled=true},
                    p.bar_chart{visible=false}
                }}}}"#,
            )
            .eval()?;
        let (page, _) = snapshot(root, None, &Default::default())?;
        let [spark, line, bar] = page.tabs[0].children.as_slice() else {
            panic!("只保留可见图表")
        };
        for (node, kind) in [
            (spark, PrefsChartKind::Sparkline),
            (line, PrefsChartKind::Line),
            (bar, PrefsChartKind::Bar),
        ] {
            assert!(matches!(node.content(), PrefsNode::Chart(c) if c.kind == kind));
        }
        assert_eq!(bar.id(), Some("net"));
        assert!(bar.disabled());
        let PrefsNode::Chart(chart) = bar.content() else {
            unreachable!()
        };
        assert_eq!(chart.values, [-2., 0., 3.]);
        assert_eq!(chart.labels.as_ref().unwrap(), &["一", "一", "三"]);
        assert_eq!(chart.unit.as_deref(), Some("人"));
        assert_eq!(chart.tone, PrefsTone::Positive);
        Ok(())
    }

    #[test]
    fn charts_require_dense_finite_values_and_matching_text() -> Result<()> {
        let lua = Lua::new();
        let empty = lua.load("{label='a',values={},labels={}}").eval()?;
        assert!(parse(PrefsChartKind::Line, &empty).is_ok());
        for spec in [
            "{label=' ',values={1}}",
            "{label=9,values={1}}",
            "{label='a'}",
            "{label='a',values={1,[3]=3}}",
            "{label='a',values={'2'}}",
            "{label='a',values={0/0}}",
            "{label='a',values={math.huge}}",
            "{label='a',values={1},labels={}}",
            "{label='a',values={1},labels={1}}",
            "{label='a',values={1},unit=2}",
            "{label='a',values={1},tone='red'}",
        ] {
            let t = lua.load(spec).eval()?;
            assert!(parse(PrefsChartKind::Line, &t).is_err(), "{spec}");
        }
        Ok(())
    }
}
