//! 商店只向窗口发布展示快照；签名、包文件和下载凭据不进入 UI。
use crate::view::DecodedImage;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Source {
    pub name: String,
    pub url: String,
    pub enabled: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Status {
    #[default]
    Install,
    Update,
    Installed,
    Conflict,
    Incompatible,
    Busy,
}

#[derive(Clone, Default)]
pub struct Screenshot {
    pub alt: String,
    pub image: Option<Arc<DecodedImage>>,
    pub failed: bool,
}

#[derive(Clone, Default)]
pub struct Item {
    pub id: String,
    pub name: String,
    pub author: Option<String>,
    pub description: Option<String>,
    pub icon: Option<String>,
    pub image: Option<Arc<DecodedImage>>,
    pub version: String,
    pub installed: Option<String>,
    pub tags: Vec<String>,
    pub license: Option<String>,
    pub repository: Option<String>,
    pub downloads: Option<u64>,
    /// 所选发行清单中的插件 ZIP 字节数，不含商店资料和外层封装。
    pub size: u64,
    /// 同版冲突时从 sources 中挑选，source 为当前选中源的显示名。
    pub source: String,
    pub sources: Vec<Source>,
    /// 仅同版冲突选定后携带，显示名称可能重名。
    pub selected_url: Option<String>,
    pub status: Status,
    pub error: Option<String>,
    pub screenshots: Vec<Screenshot>,
    pub readme: Option<String>,
    /// 安装时回传，避免用户看到的包被后到的刷新结果替换。
    pub ticket: String,
}

#[derive(Clone, Default)]
pub struct Catalog {
    pub sources: Vec<Source>,
    /// 以规范化地址关联每个离线源，源名可重复或修改。
    pub offline: BTreeMap<String, String>,
    /// 个别插件查询失败时，源内其他插件仍可用。
    pub check_errors: Vec<String>,
    pub filter: Option<String>,
    pub items: Vec<Item>,
    pub updates: Vec<Item>,
    pub auto_update: bool,
    pub managed: BTreeSet<String>,
    pub detail: Option<Item>,
    /// 更新成功后候选会离开列表，仍须能用提交时的票据确认结果。
    pub last_install: Option<(String, Result<(), String>)>,
    pub more: bool,
    pub busy: bool,
    pub error: Option<String>,
}

#[derive(Clone)]
pub enum Action {
    Discover(String),
    More,
    Refresh,
    Filter(Option<String>),
    SaveSource {
        previous: Option<String>,
        source: Source,
    },
    EnableSource(String, bool),
    RemoveSource(String),
    Visible(Vec<String>),
    Detail(String),
    Choose {
        id: String,
        url: String,
    },
    Screenshot(usize),
    CloseDetail,
    Import(PathBuf),
    Install(String),
    Uninstall(String),
    /// 只确认本次列表中的更新票据，服务端逐项复核。
    UpdateAll(Vec<String>),
    AutoUpdate(bool),
    /// 仅确认当前发现结果中的新装票据，不能用于更新或选源。
    InstallSelected(Vec<String>),
}

impl Action {
    /// 视口、截图和释放详情不占用商店的交互请求槽。
    pub fn quiet(&self) -> bool {
        matches!(
            self,
            Self::Visible(_) | Self::Screenshot(_) | Self::CloseDetail
        )
    }
}
