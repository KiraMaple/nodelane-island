use super::MIB;
use anyhow::{Result, ensure};
use island_script::package;
use std::time::Duration;
use ureq::{
    Agent, Body,
    config::Config,
    http::{Response, StatusCode, Uri},
    tls::{RootCerts, TlsConfig, TlsProvider},
    unversioned::{
        resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver},
        transport::{DefaultConnector, NextTimeout},
    },
};
use url::{Host, Url};

pub(super) fn address(input: &str) -> Result<Url> {
    let url = Url::parse(input)?;
    ensure!(
        input.split_once("://").is_some_and(|(scheme, rest)| {
            scheme.eq_ignore_ascii_case(url.scheme())
                && !rest.starts_with('/')
                && !rest.split('/').next().unwrap_or_default().contains('@')
        }) && !input.contains('\\')
            && !input.chars().any(char::is_control)
            && url.query().is_none()
            && url.fragment().is_none(),
        "请使用无凭据、查询参数和片段的绝对地址"
    );
    let loopback = match url.host() {
        Some(Host::Domain("localhost")) => true,
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.to_canonical().is_loopback(),
        _ => false,
    };
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && loopback),
        "仅支持 HTTPS，回环开发地址可用 HTTP"
    );
    Ok(url)
}

pub(super) enum Network {
    Feed,
    Public,
}

impl Network {
    pub(super) fn agent(self) -> Agent {
        // 不跟随跳转。总时限从 DNS 覆盖到读完响应体。
        let config = Agent::config_builder()
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_resolve(Some(Duration::from_secs(5)))
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(Duration::from_secs(60)))
            .tls_config(
                TlsConfig::builder()
                    .provider(TlsProvider::NativeTls)
                    .root_certs(RootCerts::PlatformVerifier)
                    .build(),
            );
        match self {
            // 匿名下载沿用 ureq 的环境代理和 NO_PROXY，代理地址不受开发源回环限制。
            Self::Public => Agent::new_with_config(config.build()),
            // 插件源可能携带发布凭据，始终直连。
            Self::Feed => Agent::with_parts(
                config.proxy(None).build(),
                DefaultConnector::default(),
                FeedResolver,
            ),
        }
    }
}

#[derive(Debug)]
struct FeedResolver;

impl Resolver for FeedResolver {
    fn resolve(
        &self,
        uri: &Uri,
        config: &Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        // HTTPS 由系统按原主机名验证证书，不能因代理的 Fake-IP 或混合 DNS 结果拒绝整站。
        // 仅明文开发源须在连接前确认所有地址都是回环，防止凭据外发。
        let addrs = DefaultResolver::default().resolve(uri, config, timeout)?;
        if uri.scheme_str() == Some("https")
            || addrs.iter().all(|a| a.ip().to_canonical().is_loopback())
        {
            Ok(addrs)
        } else {
            Err(ureq::Error::Other("HTTP 插件源仅支持回环地址".into()))
        }
    }
}

pub(super) fn bytes(response: Response<Body>, limit: u64) -> Result<Vec<u8>> {
    let status = response.status();
    ensure!(status == StatusCode::OK, "请求失败：HTTP {status}");
    let body = response.into_body();
    ensure!(
        body.content_length().is_none_or(|size| size <= limit),
        "响应超过 {limit} 字节"
    );
    // 分块传输或没有 Content-Length 时仍以读到的字节数为准。
    Ok(body.into_with_config().limit(limit).read_to_vec()?)
}

/// 截图和宿主更新只走匿名公开 HTTPS 直链，与插件源隔离连接池。
pub fn public_file(url: &str, limit: u64) -> Result<Vec<u8>> {
    let url = package::public_https_url(url)?;
    let mut request = Network::Public.agent().get(url.as_str());
    // 超过截图上限的安装包给慢速连接最多 10 分钟；DNS、建连及日常后台检查仍用短时限。
    if limit > 8 * MIB {
        request = request
            .config()
            .timeout_global(Some(Duration::from_secs(600)))
            .build();
    }
    bytes(request.call()?, limit)
}

pub fn screenshot(url: &str) -> Result<Vec<u8>> {
    public_file(url, 8 * MIB)
}

#[test]
fn only_plain_http_restricts_resolved_addresses() -> Result<()> {
    // 用字面量固定解析结果，只走解析器，不发起网络连接。
    let resolve = |uri: Uri| FeedResolver.resolve(&uri, &Config::default(), NextTimeout::default());
    assert!(resolve("https://198.18.0.1".parse()?).is_ok());
    assert!(resolve("http://198.18.0.1".parse()?).is_err());
    Ok(())
}
