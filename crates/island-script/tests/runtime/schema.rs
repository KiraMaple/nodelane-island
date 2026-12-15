use super::{discovery::entry, support::Fixture};
use island_core::prefs::{PluginIcon, SelectStyle, SettingType, SettingValue, SymbolId};
use island_script::{PluginSpec, discover, setting_from_toml, setting_to_toml};
use std::fs;

const SETTINGS: &str = r##"==Settings==
enabled = { type="toggle", default=true, label="启用", description="显示状态", group="显示" }
low = { type="number", default=2, label="下限", min=-10, max=99, step=0.1, lte="high", unit="%" }
high = { type="slider", default=10, label="上限", min=0, max=100, gte="low" }
choice = { type="select", default=1, label="选择", options=[{value=1,label="一"}, {value=2,label="二"}] }
color = { type="color", default="#a0B1c2", label="颜色", presets=["#112233"] }
name = { type="text", default="岛", label="名称", placeholder="输入名称", max_length=3, pattern='^\p{Han}+$' }
minutes = { type="tags", default=[5, 15, 25, 45], label="预设", item_type="float", min=0, max=200, unit="min", unique=true, max_items=4 }
token = { type="secret_ref", default="", label="账号凭据", placeholder="输入凭据" }
accounts = { type="custom", default={ owner="old", meta={ rank=1 }, rows=[1,2] }, label="账号" }
==/Settings==
"##;

fn installation() -> Fixture {
    let f = Fixture::new();
    f.plugin_with_header("typed", SETTINGS, "error('discovery executed Lua')");
    f
}

fn spec(f: &Fixture) -> PluginSpec {
    let found = discover(&f.dir).unwrap();
    assert!(found.rejected.is_empty(), "{:?}", found.rejected);
    found.plugins.into_iter().find(|p| p.id == "typed").unwrap()
}

#[test]
fn offline_schema_keeps_declaration_order_and_all_nine_typed_defaults() {
    let f = installation();
    fs::write(f.dir.join("config.toml"), "[plugins.typed]\nenabled=false").unwrap();
    let p = spec(&f);
    assert!(!p.policy.enabled);
    assert_eq!(
        p.schema.iter().map(|(key, _)| key).collect::<Vec<_>>(),
        [
            "enabled", "low", "high", "choice", "color", "name", "minutes", "token", "accounts"
        ]
    );
    let enabled = p.schema.get("enabled").unwrap();
    assert_eq!(enabled.label, "启用");
    assert_eq!(enabled.group.as_deref(), Some("显示"));
    assert_eq!(enabled.description.as_deref(), Some("显示状态"));
    assert!(matches!(
        p.schema.get("choice").unwrap().kind,
        SettingType::Select {
            style: SelectStyle::Segmented,
            ..
        }
    ));
    let token = p.schema.get("token").unwrap();
    assert_eq!(token.secret_slot("token", &token.default), Some("token"));
    assert_eq!(
        token.secret_slot("token", &SettingValue::String("account-2".into())),
        Some("account-2")
    );
    assert_eq!(enabled.secret_slot("enabled", &token.default), None);
    assert_eq!(p.settings["token"].as_str(), Some(""));
    assert_eq!(p.settings["minutes"].as_array().unwrap().len(), 4);
    assert_eq!(
        p.validate_settings(&toml::Table::new()).unwrap(),
        p.settings
    );
    for (key, v) in p.schema.defaults() {
        assert_eq!(setting_to_toml(&v).unwrap(), p.settings[&key]);
    }
}

#[test]
fn discovery_and_edits_merge_only_declared_settings_and_validate_linked_constraints() {
    let f = installation();
    let config = f.dir.join("config.toml");
    let valid = r#"
        low = 20.3
        high = 20.3
        minutes = [0, 2.5, 200.0]
        choice = 2
        token = "account-2"
        name = "海岛"
        accounts.meta.value = 2001-02-03T04:05:06Z
        accounts.rows = [{ x = 2 }]
        unknown.setting = false
    "#;
    let overrides: toml::Table = valid.parse().unwrap();
    let defaults = spec(&f).settings;
    let source = format!("[plugins.typed.settings]\n{valid}");
    fs::write(&config, &source).unwrap();
    let p = spec(&f);
    assert!(p.settings_diagnostics.is_empty());
    let effective = p.validate_settings(&overrides).unwrap();
    assert_eq!(p.settings, effective);
    assert_eq!(effective["accounts"]["meta"]["rank"].as_integer(), Some(1));
    assert!(effective["accounts"]["meta"]["value"].is_datetime());
    assert_eq!(effective["accounts"]["owner"].as_str(), Some("old"));
    assert_eq!(effective["accounts"]["rows"][0]["x"].as_integer(), Some(2));
    assert!(!effective.contains_key("unknown"));
    assert_eq!(
        p.validate_setting_edits(&overrides, &["low", "high"])
            .unwrap(),
        effective
    );
    let error = p
        .validate_setting_edits(&overrides, &["unknown"])
        .unwrap_err();
    assert_eq!(error.key, "unknown");
    assert_eq!(fs::read_to_string(config).unwrap(), source);
    assert_eq!(p.validate_settings(&toml::Table::new()).unwrap(), defaults);
    let mut invalid = overrides;
    invalid.insert("high".into(), 20.into());
    let err = p.validate_settings(&invalid).unwrap_err();
    assert_eq!(err.key, "low");
    assert_eq!(err.related.as_deref(), Some("high"));
    assert_eq!(p.settings, effective);
}

#[test]
fn invalid_external_values_restore_only_their_linked_groups_and_remain_diagnosable() {
    let f = installation();
    let path = f.dir.join("config.toml");
    for (low, high, culprit, line) in [
        ("'bad'", "50", "low", 3),
        ("4", "'bad'", "high", 4),
        ("5", "4", "low", 3),
    ] {
        fs::write(&path, format!("\u{feff}# 中文\r\n[plugins.typed.settings]\r\nlow={low}\r\nhigh={high}\r\nenabled=false\r\ntoken=42\r\nmanual='ok'")).unwrap();
        let p = spec(&f);
        assert_eq!(
            (
                p.settings["low"].as_integer(),
                p.settings["high"].as_integer()
            ),
            (Some(2), Some(10))
        );
        assert_eq!(p.settings["token"].as_str(), Some(""));
        assert_eq!(p.settings["enabled"].as_bool(), Some(false));
        assert!(!p.settings.contains_key("manual"));
        assert_eq!(
            p.settings_diagnostics.len(),
            2,
            "{:?}",
            p.settings_diagnostics
        );
        for (key, at) in [(culprit, line), ("token", 6)] {
            let d = p
                .settings_diagnostics
                .iter()
                .find(|d| d.key == key)
                .unwrap();
            assert_eq!(d.path, path);
            assert_eq!(d.line, Some(at));
            assert!(!d.reason.is_empty());
            assert!(!d.reason.contains("'bad'"));
        }
    }
    fs::write(&path, "[plugins.typed]\nsettings = false").unwrap();
    let p = spec(&f);
    assert_eq!(p.settings_diagnostics[0].line, Some(2));
    assert_eq!(
        p.validate_settings(&toml::Table::new()).unwrap(),
        p.settings
    );
}

#[test]
fn each_managed_type_rejects_incompatible_values_before_a_batch_can_be_written() {
    let p = spec(&installation());
    for patch in [
        "enabled=1",
        "low=true",
        "low=-11",
        "low=100",
        "low=1.01",
        "low=nan",
        "high=inf",
        "high=-1",
        "choice='1'",
        "choice=3",
        "choice=1.0",
        "color='#GG00FF'",
        "color='#112233ff'",
        "color='000000'",
        "name='岛屿地图'",
        "name='abc'",
        "name=2",
        "minutes=[2,2.0]",
        "minutes=[-0.0,0]",
        "minutes=[1,2,3,4,5]",
        "minutes=[nan]",
        "minutes=[-1]",
        "minutes=[201]",
        "minutes=['2']",
        "minutes={}",
        "token=false",
        r#"token="bad\u0000slot""#,
    ] {
        let patch = patch.parse().unwrap();
        assert!(p.validate_settings(&patch).is_err(), "{patch:?}");
    }
    for patch in [
        "low=0.3",
        "low=-10",
        "high=100",
        "color='#abcdef'",
        "name='岛岛岛'",
        "minutes=[0,0.5,200]",
        "token=''",
        "accounts=3",
        "accounts=1999-12-31",
    ] {
        assert!(
            p.validate_settings(&patch.parse().unwrap()).is_ok(),
            "{patch}"
        );
    }
}

#[test]
fn numeric_comparisons_preserve_integer_precision_and_tags_match_the_declared_item_type() {
    let f = Fixture::new();
    f.plugin_with_header(
        "typed",
        r#"==Settings==
bound = { type="number", label="bound", default=0, max=9007199254740992.0 }
stepped = { type="number", label="stepped", min=-9223372036854775808, step=2, default=0 }
ints = { type="tags", label="ints", item_type="int", unique=true, default=[] }
floats = { type="tags", label="floats", item_type="float", unique=true, default=[] }
words = { type="tags", label="words", item_type="string", unique=true, default=["岛"] }
==/Settings==
"#,
        "",
    );
    let p = spec(&f);
    for bad in [
        "bound=9007199254740993",
        "stepped=9223372036854775807",
        "ints=[1.0]",
        "ints=[1,1]",
        "floats=[9007199254740992,9007199254740992.0]",
        "words=[1]",
        "words=['岛','岛']",
    ] {
        assert!(p.validate_settings(&bad.parse().unwrap()).is_err(), "{bad}");
    }
    for ok in [
        "stepped=9223372036854775806",
        "ints=[9223372036854775807,9223372036854775806]",
        "floats=[9007199254740993,9007199254740992.0]",
        "floats=[9223372036854775807,9223372036854775808.0]",
    ] {
        p.validate_settings(&ok.parse().unwrap()).unwrap();
    }
}

#[test]
fn rejected_header_diagnostics_point_to_the_offending_source_line_in_directory_plugins() {
    let f = Fixture::new();
    let source = f.dir.join("plugins/sub/init.lua");
    fs::create_dir(source.parent().unwrap()).unwrap();
    for (section, blame, reason) in [
        ("old=3", "old=3", "declaration table"),
        ("[x]\ntype='unknown'", "type=", "unknown setting type"),
        ("[x]\ntype='toggle'\nlabel='x'", "[x]", "default"),
        ("[x]\ntype='toggle'\ndefault=true", "[x]", "label"),
        (
            "[x]\ntype='toggle'\ndefault=true\nlabel='x'\nmin=0",
            "min=",
            "unknown declaration field",
        ),
        (
            "[x]\ntype='toggle'\ndefault=1\nlabel='x'",
            "default=",
            "boolean",
        ),
        (
            "[x]\ntype='slider'\ndefault=1\nlabel='x'\nmax=10",
            "[x]",
            "min",
        ),
        (
            "[x]\ntype='number'\nmin=1\nmax=0\ndefault=1\nlabel='x'",
            "max=",
            "less than min",
        ),
        (
            "[x]\ntype='number'\nstep=0\ndefault=1\nlabel='x'",
            "step=",
            "positive",
        ),
        (
            "[x]\ntype='number'\nmin=nan\ndefault=1\nlabel='x'",
            "min=",
            "finite",
        ),
        (
            "[x]\ntype='number'\nlte='missing'\ndefault=1\nlabel='x'",
            "lte=",
            "numeric setting",
        ),
        (
            "[x]\ntype='number'\ngte='x'\ndefault=1\nlabel='x'",
            "gte=",
            "numeric setting",
        ),
        (
            "y={type='text',label='y',default='5'}\n[x]\ntype='number'\ngte='y'\ndefault=1\nlabel='x'",
            "gte=",
            "numeric setting",
        ),
        (
            "y={type='number',label='y',default=2}\n[x]\ntype='number'\ngte='y'\ndefault=1\nlabel='x'",
            "gte=",
            "violates",
        ),
        (
            "[x]\ntype='select'\noptions=[]\ndefault='a'\nlabel='x'",
            "options=",
            "option",
        ),
        (
            "[x]\ntype='select'\noptions=[{value='a',label='A'},{value='a',label='B'}]\ndefault='a'\nlabel='x'",
            "options=",
            "duplicate",
        ),
        (
            "[x]\ntype='select'\noptions=[{value=0,label='A'}]\nstyle='tabs'\ndefault=0\nlabel='x'",
            "style=",
            "segmented",
        ),
        (
            "[x]\ntype='select'\noptions=[{value=1,label='A'}]\ndefault=2\nlabel='x'",
            "default=",
            "option",
        ),
        (
            "[x]\ntype='color'\npresets=['#123']\ndefault='#123456'\nlabel='x'",
            "presets=",
            "#RRGGBB",
        ),
        (
            "[x]\ntype='text'\npattern='['\ndefault='x'\nlabel='x'",
            "pattern=",
            "regex",
        ),
        (
            "[x]\ntype='text'\nmax_length=-1\ndefault='x'\nlabel='x'",
            "max_length=",
            "max_length",
        ),
        (
            "[x]\ntype='tags'\nitem_type='bool'\ndefault=[]\nlabel='x'",
            "item_type=",
            "float",
        ),
        (
            "[x]\ntype='tags'\nitem_type='int'\ndefault=[1.2]\nlabel='x'",
            "default=",
            "item_type",
        ),
        (
            "[x]\ntype='secret_ref'\ndefault=false\nlabel='x'",
            "default=",
            "slot",
        ),
        (
            "[x]\nlabel='中文'\ntype='custom'\ndefault=}",
            "default=",
            "invalid",
        ),
    ] {
        let script = format!(
            "\u{feff}#!luajit\n-- 中文\n{}",
            entry(
                "x",
                &format!("==Settings==\n{section}\n==/Settings==\n"),
                ""
            )
        );
        let line = script.lines().position(|s| s.starts_with(blame)).unwrap() + 1;
        fs::write(&source, script.replace('\n', "\r\n")).unwrap();
        let found = discover(&f.dir).unwrap();
        let [error] = found.rejected.as_slice() else {
            panic!("{section}: {found:?}");
        };
        assert!(found.plugins.is_empty());
        assert_eq!(error.path, source);
        assert_eq!(error.line, Some(line), "{section}: {error:?}");
        assert!(error.reason.contains(reason), "{section}: {error:?}");
        assert!(error.retains_source(&source));
    }
}

#[test]
fn icon_and_channel_metadata_errors_report_the_exact_header_field() {
    let f = Fixture::new();
    let source = f.dir.join("plugins/icon.lua");
    for (icon, expected) in [
        ("A", PluginIcon::Symbol(SymbolId::parse("A").unwrap())),
        (
            "BatteryCharging",
            PluginIcon::Symbol(SymbolId::parse("BatteryCharging").unwrap()),
        ),
        (
            "\u{E916}",
            PluginIcon::Symbol(SymbolId::parse("Timer").unwrap()),
        ),
        ("图标.png", PluginIcon::Asset("图标.png".into())),
        (
            "assets/image.png",
            PluginIcon::Asset("assets/image.png".into()),
        ),
    ] {
        fs::write(
            &source,
            entry("icon", "", "").replace("@name Test", &format!("@name Test\n@icon {icon}")),
        )
        .unwrap();
        assert_eq!(discover(&f.dir).unwrap().plugins[0].icon, Some(expected));
    }
    for icon in [
        "",
        "UnknownSymbol",
        "../icon.png",
        "assets/../icon.png",
        "C:icon.png",
        "C:/icon.png",
        r"\\share\icon.png",
        "/icon.png",
    ] {
        fs::write(
            &source,
            entry("icon", "", "").replace("@name Test", &format!("@name Test\n@icon {icon}")),
        )
        .unwrap();
        let found = discover(&f.dir).unwrap();
        assert_eq!(found.rejected[0].line, Some(5), "{icon}");
        assert!(found.rejected[0].reason.contains("@icon"));
    }
    for invalid in ["description=1", "label=' '", "level='peek'"] {
        let section = format!("==Channels==\n[live]\nkind='activity'\n{invalid}\n==/Channels==\n");
        fs::write(&source, entry("icon", &section, "")).unwrap();
        let d = &discover(&f.dir).unwrap().rejected[0];
        assert_eq!(d.line, Some(11), "{d:?}");
        assert!(d.reason.contains(invalid.split('=').next().unwrap()));
    }
}

#[test]
fn custom_toml_values_round_trip_recursively_without_conflating_dates_and_strings() {
    let table: toml::Table = r#"
        data = [true, 2, 1.25, "2001-01-01", 2001-01-01, 12:34:56, { rows = [{ n=-1 }] }]
    "#
    .parse()
    .unwrap();
    let value = setting_from_toml(&table["data"]);
    assert_eq!(setting_to_toml(&value).unwrap(), table["data"]);
    assert!(setting_to_toml(&SettingValue::Datetime("not a date".into())).is_err());
}

#[test]
fn multiline_invalid_elements_point_to_the_element_in_the_header_or_config() {
    let f = Fixture::new();
    let source = f.dir.join("plugins/typed.lua");
    let settings = "==Settings==\n[points]\ntype='tags'\nlabel='Points'\nitem_type='int'\nunique=true\ndefault=[\n  1,\n  2,\n  1,\n]\n==/Settings==\n";
    let script = entry("typed", settings, "");
    fs::write(&source, &script).unwrap();
    let found = discover(&f.dir).unwrap();
    let error = &found.rejected[0];
    assert_eq!(error.line, Some(17));
    assert!(error.reason.contains("duplicate tag"));
    fs::write(&source, script.replace("  2,\n  1,", "  2,\n  3,")).unwrap();
    fs::write(
        f.dir.join("config.toml"),
        "[plugins.typed.settings]\npoints = [\n  1,\n  'wrong',\n]",
    )
    .unwrap();
    let p = spec(&f);
    assert_eq!(p.settings_diagnostics[0].line, Some(4));
    assert_eq!(p.settings["points"].as_array().unwrap().len(), 3);
}

#[test]
fn invalid_one_way_numeric_link_restores_the_whole_connected_group_only() {
    let f = Fixture::new();
    f.plugin_with_header(
        "typed",
        r#"==Settings==
a = { type="number", label="A", default=1, lte="b" }
b = { type="number", label="B", default=2 }
c = { type="number", label="C", default=3, gte="b" }
d = { type="number", label="D", default=4 }
==/Settings==
"#,
        "",
    );
    fs::write(
        f.dir.join("config.toml"),
        "[plugins.typed.settings]\na=70\nb=60\nc=80\nd=90",
    )
    .unwrap();
    let p = spec(&f);
    assert_eq!(p.settings, toml::toml! { a=1 b=2 c=3 d=90 });
    assert_eq!(p.settings_diagnostics[0].key, "a");
}
