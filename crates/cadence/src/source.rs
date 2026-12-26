use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use reqwest::{Client, Url, dns};
use rquickjs::{CatchResultExt as _, Context, Function, Runtime, context::EvalOptions};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt as _;

const MAX_SCRIPT_BYTES: usize = 2 * 1024 * 1024;
const MAX_SOURCES: usize = 8;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub(crate) struct SourceMetadata {
    pub(crate) author: String,
    pub(crate) version: String,
    pub(crate) description: String,
    pub(crate) platforms: Vec<DeclaredPlatform>,
    pub(crate) cadence_supported: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub(crate) struct DeclaredPlatform {
    pub(crate) id: String,
    pub(crate) actions: Vec<String>,
    pub(crate) qualitys: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct SourceScript {
    #[serde(default)]
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) enabled: bool,
    pub(crate) code: Arc<str>,
    #[serde(default)]
    pub(crate) metadata: Option<SourceMetadata>,
}

#[derive(Clone, Debug, Deserialize)]
pub(super) struct Platform {
    #[serde(default)]
    pub(super) actions: Vec<String>,
    #[serde(default)]
    pub(super) qualitys: Vec<String>,
}

impl SourceScript {
    pub(crate) async fn from_file(path: &Path) -> Result<Self> {
        ensure!(
            path.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("js")),
            "请选择 .js 文件"
        );
        ensure!(tokio::fs::metadata(path).await?.is_file(), "请选择普通文件");
        let file = tokio::fs::File::open(path).await?;
        let mut bytes = Vec::new();
        file.take(MAX_SCRIPT_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .await?;
        Self::import(
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("音源脚本")
                .to_owned(),
            bytes,
        )
        .await
    }

    pub(crate) async fn from_url(raw: &str) -> Result<Self> {
        let url = Url::parse(raw.trim()).context("无效的脚本链接")?;
        ensure!(
            url.scheme() == "https" && url.username().is_empty() && url.password().is_none(),
            "请输入不含凭据的 HTTPS 链接"
        );
        ensure!(
            match url.host() {
                Some(url::Host::Domain(host)) => !is_local_name(host),
                Some(url::Host::Ipv4(ip)) => is_public_ip(ip.into()),
                Some(url::Host::Ipv6(ip)) => is_public_ip(ip.into()),
                None => false,
            },
            "禁止访问本机或非公网地址"
        );

        let name = url
            .path_segments()
            .and_then(Iterator::last)
            .filter(|name| !name.is_empty())
            .unwrap_or("在线音源脚本")
            .to_owned();
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(Arc::new(PublicDns))
            .timeout(Duration::from_secs(12))
            .build()?;
        let mut response = client.get(url).send().await?;
        ensure!(
            response.status().is_success(),
            "脚本下载失败：HTTP {}",
            response.status()
        );
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            ensure!(
                chunk.len() <= MAX_SCRIPT_BYTES - bytes.len(),
                "脚本超过 2 MiB"
            );
            bytes.extend_from_slice(&chunk);
        }
        Self::import(name, bytes).await
    }

    async fn import(name: String, bytes: Vec<u8>) -> Result<Self> {
        ensure!(bytes.len() <= MAX_SCRIPT_BYTES, "脚本超过 2 MiB");
        let code = String::from_utf8(bytes).context("脚本必须使用 UTF-8 编码")?;
        tokio::task::spawn_blocking(move || {
            let platforms = inspect(&code)?;
            let header = source_header(&code);
            let name = header
                .get("name")
                .filter(|name| !name.is_empty())
                .cloned()
                .unwrap_or(name)
                .chars()
                .take(100)
                .collect();
            let id = stable_source_id(&code);
            let cadence_supported = platforms.get("tx").is_some_and(|platform| {
                platform.actions.iter().any(|action| action == "musicUrl")
                    && !platform.qualitys.is_empty()
            });
            let declared = metadata_platforms(platforms);
            let metadata = SourceMetadata {
                author: header.get("author").cloned().unwrap_or_default(),
                version: header.get("version").cloned().unwrap_or_default(),
                description: header.get("description").cloned().unwrap_or_default(),
                platforms: declared,
                cadence_supported,
            };
            Ok(Self {
                id,
                name,
                enabled: false,
                code: code.into(),
                metadata: Some(metadata),
            })
        })
        .await
        .context("音源脚本检查任务异常退出")?
    }

    pub(crate) fn add_to(self, scripts: &mut Vec<Self>) -> Result<()> {
        ensure!(scripts.len() < MAX_SOURCES, "最多可导入 8 个音源脚本");
        ensure!(
            !scripts.iter().any(|script| script.code == self.code),
            "该脚本已导入"
        );
        scripts.push(self);
        Ok(())
    }

    pub(crate) fn ensure_identity(&mut self) {
        if self.id.trim().is_empty() {
            self.id = stable_source_id(&self.code);
        }
    }

    pub(crate) fn stable_id_for(code: &str) -> String {
        stable_source_id(code)
    }

    pub(crate) fn stable_key(&self) -> String {
        if self.id.trim().is_empty() {
            stable_source_id(&self.code)
        } else {
            self.id.clone()
        }
    }

    /// 旧设置缺少声明摘要时在后台检查脚本头部与 inited 声明，不启用脚本也不访问网络。
    pub(crate) fn inspect_metadata(code: &str) -> Result<SourceMetadata> {
        let platforms = inspect(code)?;
        let header = source_header(code);
        let cadence_supported = platforms.get("tx").is_some_and(|platform| {
            platform.actions.iter().any(|action| action == "musicUrl")
                && !platform.qualitys.is_empty()
        });
        let declared = metadata_platforms(platforms);
        Ok(SourceMetadata {
            author: header.get("author").cloned().unwrap_or_default(),
            version: header.get("version").cloned().unwrap_or_default(),
            description: header.get("description").cloned().unwrap_or_default(),
            platforms: declared,
            cadence_supported,
        })
    }
}

fn stable_source_id(code: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in code.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("source-{hash:016x}")
}

fn metadata_platforms(platforms: HashMap<String, Platform>) -> Vec<DeclaredPlatform> {
    let mut declared = platforms
        .into_iter()
        .map(|(id, platform)| DeclaredPlatform {
            id: clean_tag(&id).chars().take(24).collect(),
            actions: platform
                .actions
                .into_iter()
                .take(16)
                .map(|action| clean_tag(&action).chars().take(64).collect())
                .collect(),
            qualitys: platform
                .qualitys
                .into_iter()
                .take(16)
                .map(|quality| clean_tag(&quality).chars().take(32).collect())
                .collect(),
        })
        .collect::<Vec<_>>();
    declared.sort_by(|a, b| platform_order(&a.id).cmp(&platform_order(&b.id)));
    declared
}

fn platform_order(id: &str) -> usize {
    ["kw", "kg", "tx", "wy", "mg"]
        .iter()
        .position(|candidate| *candidate == id)
        .unwrap_or(5)
}

fn clean_tag(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !ch.is_control())
        .take(200)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn source_header(code: &str) -> HashMap<String, String> {
    let mut header = HashMap::new();
    for line in code.lines().take(32) {
        let Some(rest) = line.trim().strip_prefix('*') else {
            continue;
        };
        let rest = rest.trim_start();
        for key in ["name", "author", "version", "description"] {
            let marker = format!("@{key} ");
            if let Some(value) = rest.strip_prefix(&marker) {
                let value = clean_tag(value);
                if !value.is_empty() {
                    header.entry(key.to_owned()).or_insert(value);
                }
            }
        }
    }
    header
}

pub(crate) fn inspect(code: &str) -> Result<HashMap<String, Platform>> {
    let runtime = Runtime::new()?;
    let deadline = Instant::now() + Duration::from_secs(2);
    runtime.set_interrupt_handler(Some(Box::new(move || Instant::now() >= deadline)));
    runtime.set_memory_limit(48 * 1024 * 1024);
    runtime.set_max_stack_size(512 * 1024);
    let context = Context::full(&runtime)?;
    let declaration = context.with(|ctx| -> Result<String> {
        let check: Function = ctx.eval(include_str!("source_bootstrap.js"))?;
        let mut script_options = EvalOptions::default();
        script_options.strict = false;
        ctx.eval_with_options::<(), _>(code.trim_start_matches('\u{feff}'), script_options)
            .catch(&ctx)
            .map_err(|error| anyhow::anyhow!("脚本初始化失败：{error}"))?;
        ctx.drain_jobs()
            .map_err(|_| anyhow::anyhow!("脚本初始化任务失败"))?;
        ensure!(Instant::now() < deadline, "脚本初始化超时");
        check
            .call::<_, String>(())
            .catch(&ctx)
            .map_err(|error| anyhow::anyhow!("脚本未声明可用的 musicUrl 接口：{error}"))
    })?;
    let platforms: HashMap<String, Platform> = serde_json::from_str(&declaration)?;
    ensure!(
        ["kw", "kg", "tx", "wy", "mg"]
            .iter()
            .any(|id| platforms.get(*id).is_some_and(|platform| {
                platform.actions.iter().any(|action| action == "musicUrl")
                    && !platform.qualitys.is_empty()
            })),
        "脚本未声明支持 musicUrl 的平台和音质"
    );
    Ok(platforms)
}

pub(super) struct PublicDns;

impl dns::Resolve for PublicDns {
    fn resolve(&self, name: dns::Name) -> dns::Resolving {
        Box::pin(async move {
            if is_local_name(name.as_str()) {
                return Err(std::io::Error::other("禁止解析本地主机名").into());
            }
            let mut addresses: Vec<_> = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .filter(|address| is_resolved_ip(address.ip()))
                .collect();
            // 本机 fake-IP 代理下 IPv6 假地址常连接超时，优先使用 IPv4。
            addresses.sort_by_key(|address| matches!(address.ip(), IpAddr::V6(_)));
            if addresses.is_empty() {
                return Err(std::io::Error::other("没有可用的公网地址").into());
            }
            Ok(Box::new(addresses.into_iter()) as dns::Addrs)
        })
    }
}

pub(super) fn is_local_name(name: &str) -> bool {
    let name = name.trim_end_matches('.');
    !name.contains('.') || name.ends_with(".localhost") || name.ends_with(".local")
}

pub(super) fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_documentation()
                || ip == Ipv4Addr::BROADCAST
                || a == 0
                || a >= 224
                || (a == 100 && (64..=127).contains(&b))
                || (a == 198 && (b == 18 || b == 19))
                || (a == 192 && b == 0 && c == 0))
        }
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            a & 0xe000 == 0x2000 && a != 0x2002 && (a != 0x2001 || (b > 0x1ff && b != 0xdb8))
        }
    }
}

// 本机透明代理/TUN 常用 RFC 2544 段作为 fake-IP；仅接受域名解析结果，仍拒绝字面量。
pub(super) fn is_resolved_ip(ip: IpAddr) -> bool {
    if is_public_ip(ip) {
        return true;
    }
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, ..] = ip.octets();
            a == 198 && (b == 18 || b == 19)
        }
        IpAddr::V6(ip) => {
            let [a, b, c, ..] = ip.segments();
            a == 0x2001 && b == 0x0002 && c == 0
        }
    }
}
