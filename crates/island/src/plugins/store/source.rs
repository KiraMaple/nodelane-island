use super::release::Candidate;
use crate::config_writer::{ConfigEdit, ConfigWriter};
use anyhow::{Context, Result, ensure};
use island::feed::{self, Feed};
use island_core::prefs::store::Source;
use island_script::{
    managed::Record,
    package::{self, version},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};
use toml::Value;

const INDEX: &str = "https://island.nodelane.net/v3/index.json";
const SOURCES: &str = "plugin_sources";
pub(super) const AUTO_UPDATE: &str = "plugin_auto_update";
const PAGE: usize = 20;

pub(super) fn configured(value: Option<&Value>) -> Result<Vec<Source>> {
    let Some(value) = value else {
        return Ok(vec![Source {
            name: "官方源".into(),
            url: INDEX.into(),
            enabled: true,
        }]);
    };
    let mut seen = BTreeSet::new();
    value
        .as_array()
        .context("plugin_sources 应为数组")?
        .iter()
        .map(|v| {
            let name = v
                .get("name")
                .and_then(Value::as_str)
                .context("缺少插件源名称")?
                .trim();
            let url = feed::normalize(
                v.get("url")
                    .and_then(Value::as_str)
                    .context("缺少插件源地址")?,
            )?;
            let enabled = v
                .get("enabled")
                .map(|b| b.as_bool().context("enabled 应为布尔值"))
                .transpose()?
                .unwrap_or(true);
            ensure!(
                !name.is_empty() && !name.contains(char::is_control),
                "请输入有效的源名称"
            );
            ensure!(seen.insert(url.clone()), "该插件源已存在");
            Ok(Source {
                name: name.to_owned(),
                url,
                enabled,
            })
        })
        .collect()
}

pub(super) fn load(config: &ConfigWriter) -> Result<(Vec<Source>, Option<bool>)> {
    let values = config.overrides()?;
    // 缺省关闭；类型错误单独提示，不能阻断手动检查和本地管理。
    let auto_update = values.get(AUTO_UPDATE).map_or(Some(false), Value::as_bool);
    Ok((configured(values.get(SOURCES))?, auto_update))
}

pub(super) fn edit(
    config: &ConfigWriter,
    change: impl FnOnce(&mut Vec<Source>) -> Result<()>,
) -> Result<Vec<Source>> {
    let original = config.overrides()?.remove(SOURCES);
    let mut sources = configured(original.as_ref())?;
    change(&mut sources)?;
    let next = Value::Array(
        sources
            .iter()
            .map(|s| {
                Value::Table(
                    [
                        ("name".into(), Value::from(s.name.clone())),
                        ("url".into(), Value::from(s.url.clone())),
                        ("enabled".into(), Value::from(s.enabled)),
                    ]
                    .into_iter()
                    .collect(),
                )
            })
            .collect(),
    );
    let sources = configured(Some(&next))?;
    // 连通性测试期间可能有手写配置变化，交给现有写入器在受理点核对原值。
    config.submit_if_current(ConfigEdit::new(&[SOURCES], None, Some(&next)), original)?;
    config.flush()?;
    Ok(sources)
}

#[derive(Default)]
pub(super) struct Origin {
    pub items: BTreeMap<String, Vec<Candidate>>,
    pub visible: BTreeSet<String>,
    installed: BTreeSet<String>,
    pub feed: Option<Feed>,
    pub error: Option<String>,
    pub lookup_errors: BTreeMap<String, String>,
    pub more: bool,
    skip: usize,
    cache: PathBuf,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Cached {
    token: String,
    downloads: Option<u64>,
}

impl Origin {
    pub fn checked(&self, id: &str) -> bool {
        self.feed.is_some() && self.error.is_none() && !self.lookup_errors.contains_key(id)
    }

    pub fn new(cache: &Path, source: &Source) -> Self {
        let mut origin = Self {
            cache: cache.join(package::sha256(source.url.as_bytes())),
            ..Default::default()
        };
        // 缓存只保存已签名清单和源统计；从磁盘恢复仍走同一验签入口。
        if let Ok(bytes) = fs::read(&origin.cache)
            && let Ok(saved) = serde_json::from_slice::<Vec<Cached>>(&bytes)
        {
            for entry in saved {
                if let Ok(package) = package::verify_token(&entry.token)
                    && let Ok(candidate) = Candidate::new(package, source.clone(), entry.downloads)
                {
                    origin
                        .items
                        .entry(candidate.package.release.id.clone())
                        .or_default()
                        .push(candidate);
                }
            }
        }
        origin
    }

    pub fn candidates(&self, id: &str) -> Option<&Vec<Candidate>> {
        // 其他源命中了同一 ID，也不能让本源往次搜索的缓存重新参与选版。
        if self.visible.contains(id) || self.installed.contains(id) {
            self.items.get(id)
        } else {
            None
        }
    }

    fn persist(&self) {
        let entries = self
            .items
            .values()
            .flatten()
            .map(|c| Cached {
                token: c.package.token.clone(),
                downloads: c.downloads,
            })
            .collect::<Vec<_>>();
        if let Ok(json) = serde_json::to_vec(&entries) {
            let _ = fs::write(&self.cache, json);
        }
    }

    pub fn refresh(
        &mut self,
        source: &Source,
        records: &BTreeMap<String, Record>,
        query: Option<&str>,
        more: bool,
        keep_going: impl Fn() -> bool,
    ) {
        if !more {
            self.installed = records
                .values()
                .filter(|r| r.current.is_some())
                .map(|r| r.id.clone())
                .collect();
            self.visible.clear();
            self.lookup_errors.clear();
            self.skip = 0;
            self.more = true;
        }
        if more && !self.more {
            return;
        }
        let start = self.skip;
        self.error = None;
        let result = self.fetch(source, query, more, keep_going);
        if let Err(error) = result {
            self.error = Some(error.to_string());
            if more {
                // 搜索页请求失败，重试仍从这页开始。
                self.skip = start;
                self.more = true;
                return;
            }
            // 仅搜索本身失败时才用历史缓存填充列表；已收到的搜索页仍是该源的准确信息。
            if let Some(query) = query
                && self.skip == 0
                && self.more
            {
                let query = query.to_lowercase();
                self.more = false;
                self.visible
                    .extend(self.items.iter().filter_map(|(id, candidates)| {
                        let r = &candidates.first()?.package.release;
                        (id.contains(&query)
                            || r.name.to_lowercase().contains(&query)
                            || r.author
                                .as_ref()
                                .is_some_and(|a| a.to_lowercase().contains(&query))
                            || r.tags.iter().any(|t| t.to_lowercase().contains(&query)))
                        .then(|| id.clone())
                    }));
            }
        } else {
            self.persist();
        }
    }

    fn fetch(
        &mut self,
        source: &Source,
        query: Option<&str>,
        more: bool,
        keep_going: impl Fn() -> bool,
    ) -> Result<()> {
        if query.is_none() && self.installed.is_empty() {
            return Ok(());
        }
        if !more || self.feed.is_none() {
            self.feed = Some(Feed::connect(&source.url).context("无法连接插件源")?);
        }
        let feed = self.feed.as_ref().context("未连接插件源")?;
        let mut ids = BTreeMap::new();
        if let Some(query) = query
            && self.more
        {
            let page = feed.search(
                if query.is_empty() { "island" } else { query },
                self.skip,
                PAGE,
            )?;
            self.skip += page.items.len();
            self.more = !page.items.is_empty() && self.skip < page.total;
            for hit in page.items {
                let id = hit.id.to_ascii_lowercase();
                if package::validate_id(&id).is_err() {
                    continue;
                }
                self.visible.insert(id.clone());
                ids.insert(id, hit.downloads);
            }
        }
        if !more {
            for id in &self.installed {
                if !keep_going() {
                    return Ok(());
                }
                if !ids.contains_key(id) {
                    let downloads = feed
                        .search(id, 0, PAGE)
                        .ok()
                        .and_then(|p| p.items.into_iter().find(|i| i.id.eq_ignore_ascii_case(id)))
                        .and_then(|hit| hit.downloads);
                    ids.insert(id.clone(), downloads);
                }
            }
        }
        for (id, downloads) in ids {
            if !keep_going() {
                return Ok(());
            }
            // 单个 ID 的注册页或清单请求失败时保留原缓存，继续检查同源其他插件。
            let cached = self.items.get(&id).map_or(&[][..], Vec::as_slice);
            match lookup(feed, source, &id, downloads, cached, &keep_going) {
                Ok(candidates) => {
                    self.lookup_errors.remove(&id);
                    if candidates.is_empty() {
                        self.items.remove(&id);
                    } else {
                        self.items.insert(id, candidates);
                    }
                }
                Err(error) => {
                    let message = format!("检查「{}」的 {id} 失败：{error:#}", source.name);
                    self.lookup_errors.insert(id, message);
                }
            }
        }
        Ok(())
    }
}

fn lookup(
    feed: &Feed,
    source: &Source,
    id: &str,
    downloads: Option<u64>,
    cached: &[Candidate],
    keep_going: impl Fn() -> bool,
) -> Result<Vec<Candidate>> {
    let mut versions: Vec<_> = feed
        .versions(id)?
        .into_iter()
        .filter_map(|v| Some((version(&v).ok()?, v)))
        .collect();
    versions.sort_unstable_by_key(|v| std::cmp::Reverse(v.0));
    let mut candidates = Vec::new();
    for (_, v) in versions {
        ensure!(keep_going(), "商店已关闭");
        // NuShelf 版本不可覆盖，本次注册页列出的已有版本可复用验签结果。
        let candidate = if let Some(c) = cached.iter().find(|c| c.package.release.version == v) {
            Candidate {
                downloads,
                ..c.clone()
            }
        } else {
            let xml = feed.manifest(id, &v)?;
            let Ok(p) = package::verify_manifest(&xml) else {
                continue;
            };
            if p.release.id != id || p.release.version != v {
                continue;
            }
            Candidate::new(p, source.clone(), downloads)?
        };
        // 降序遍历，首个兼容版本即为本源最高可用版本。
        let found = candidate.incompatible.is_none();
        candidates.push(candidate);
        if found {
            break;
        }
    }
    Ok(candidates)
}
