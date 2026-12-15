use super::release::Candidate;
use anyhow::{Context, Result, ensure};
use html5ever::{parse_document, tendril::TendrilSink};
use island::feed::{self, Feed};
use island_core::view::{DecodedImage, Size};
use island_script::{decode_image, package};
use markup5ever_rcdom::{Handle, NodeData, RcDom};
use std::{fs, path::Path, sync::Arc};

pub(super) fn image(
    cache: &Path,
    candidate: &Candidate,
    feed: Option<&Feed>,
    local: Option<&[u8]>,
    index: Option<usize>,
) -> Result<Arc<DecodedImage>> {
    let p = &candidate.package;
    let r = &p.release;
    let (size, digest) = if let Some(i) = index {
        let s = r.store.screenshots.get(i).context("截图不存在")?;
        (s.size, &s.sha256)
    } else {
        let asset = r.store.icon.as_ref().context("无商店图标")?;
        (asset.size, &asset.sha256)
    };
    // 缓存名只使用包层已验证的摘要；磁盘命中和网络响应都按签名清单复核。
    let path = cache.join(digest);
    let matches = |bytes: &Vec<u8>| bytes.len() as u64 == size && package::sha256(bytes) == *digest;
    let bytes = if let Some(bytes) = fs::read(&path).ok().filter(matches) {
        bytes
    } else {
        let bytes = if let Some(i) = index {
            feed::screenshot(&r.store.screenshots[i].url)?
        } else if let Some(bytes) = local {
            package::read_store(bytes, p, "store/icon.png")?
        } else {
            feed.context("插件源离线")?.icon(&r.id, &r.version)?
        };
        ensure!(matches(&bytes), "展示图片与发行清单不一致");
        let _ = fs::write(path, &bytes);
        bytes
    };
    let size = index.is_none().then(|| Size::new(48., 48.));
    decode_image(&bytes, size).map_err(anyhow::Error::msg)
}

pub(super) fn readme(
    candidate: &Candidate,
    feed: Option<&Feed>,
    local: Option<&[u8]>,
) -> Option<String> {
    let p = &candidate.package;
    let r = &p.release;
    let asset = r.store.readme.as_ref()?;
    let html = if let Some(bytes) = local {
        let md = package::read_store(bytes, p, &asset.path).ok()?;
        markdown::to_html(str::from_utf8(&md).ok()?)
    } else {
        feed?.readme(&r.id, &r.version).ok()??
    };
    let text = plain_text(&html);
    (!text.is_empty()).then_some(text)
}

fn plain_text(html: &str) -> String {
    // 只取静态正文，不执行 HTML、不打开内嵌链接或另发图片请求。
    fn append(node: &Handle, out: &mut String, depth: usize, mut prefix: &str) {
        if depth > 64 {
            return;
        }
        let mut block = false;
        match &node.data {
            NodeData::Text { contents } => {
                // 在正文换行处加标记，避免引用内的 <p> 和代码内的多行文本丢失样式。
                for line in contents.borrow().split_inclusive('\n') {
                    if (out.is_empty() || out.ends_with('\n')) && !line.trim().is_empty() {
                        out.push_str(prefix);
                    }
                    out.push_str(line);
                }
            }
            NodeData::Element { name, .. } => {
                let tag = name.local.as_ref();
                if matches!(
                    tag,
                    "head" | "script" | "style" | "template" | "iframe" | "svg"
                ) {
                    return;
                }
                block = matches!(
                    tag,
                    "br" | "div"
                        | "p"
                        | "pre"
                        | "blockquote"
                        | "li"
                        | "tr"
                        | "h1"
                        | "h2"
                        | "h3"
                        | "h4"
                        | "h5"
                        | "h6"
                );
                if block && !out.ends_with('\n') {
                    out.push('\n');
                }
                prefix = match tag {
                    "li" => "• ",
                    "blockquote" => "│ ",
                    "pre" => "    ",
                    "h1" | "h2" => "# ",
                    "h3" | "h4" | "h5" | "h6" => "### ",
                    _ => prefix,
                };
            }
            _ => {}
        }
        for child in node.children.borrow().iter() {
            append(child, out, depth + 1, prefix);
        }
        if block {
            out.push('\n');
        }
    }
    let dom = parse_document(RcDom::default(), Default::default()).one(html);
    let mut text = String::new();
    append(&dom.document, &mut text, 0, "");
    text.lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn description_is_static_and_preserves_lists() {
    assert_eq!(
        plain_text(
            "<h1>介绍</h1><script>bad()</script><img src='x'><h4>列表</h4><ul><li>A &amp; B</li><li><b>二</b></li></ul><blockquote><p>引用</p></blockquote><pre><code>a\n  b</code></pre>"
        ),
        "# 介绍\n### 列表\n• A & B\n• 二\n│ 引用\n    a\n      b"
    );
}
