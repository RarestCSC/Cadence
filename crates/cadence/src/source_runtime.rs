use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use aes::cipher::{
    BlockDecryptMut as _, BlockEncryptMut as _, KeyInit, KeyIvInit as _,
    block_padding::{NoPadding, Pkcs7},
};
use aes::{Aes128, Aes192, Aes256};
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use cadence_api::{Quality, Track};
use md5::{Digest as _, Md5};
use rand::{TryRng as _, rngs::SysRng};
use reqwest::header::{HeaderName, HeaderValue};
use reqwest::{Client, Method, redirect};
use rquickjs::function::Async;
use rquickjs::{
    AsyncContext, AsyncRuntime, CatchResultExt as _, Ctx, Exception, Function, Object, Promise,
    Result as JsResult, context::EvalOptions,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use url::{Host, Url};

use crate::source::{
    Platform, PublicDns, SourceScript, is_local_name, is_public_ip, is_resolved_ip,
};

const TRACK_SOURCE: &str = "tx";
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(10);
const SCRIPT_MEMORY_LIMIT_BYTES: usize = 64 * 1024 * 1024;
const SCRIPT_STACK_BYTES: usize = 512 * 1024;
const MAX_CONCURRENT_REQUESTS: usize = 16;
const MAX_REQUEST_URL_BYTES: usize = 8 * 1024;
const MAX_REQUEST_BODY_BYTES: usize = 256 * 1024;
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(6);
const MAX_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

static LX_REQUEST_SLOTS: Semaphore = Semaphore::const_new(MAX_CONCURRENT_REQUESTS);
static LX_HTTP_CLIENT: OnceLock<std::result::Result<Client, String>> = OnceLock::new();

pub(crate) struct ScriptPlayback {
    pub(crate) url: String,
    pub(crate) quality: Quality,
    pub(crate) available_qualities: Vec<Quality>,
}

struct RawScriptPlayback {
    url: String,
    quality: Quality,
    available_qualities: Vec<Quality>,
}

#[derive(Deserialize)]
struct ScriptResponse {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

struct LxHostRequest {
    url: Url,
    method: Method,
    headers: Vec<(HeaderName, HeaderValue)>,
    body: Option<Vec<u8>>,
    timeout: Duration,
}

pub(crate) fn log_script_error(script_name: &str, stage: &str, error: &anyhow::Error) {
    eprintln!(
        "[LX音源] 脚本“{script_name}”在{stage}失败：{}",
        sanitize_log_text(&format!("{error:#}"))
    );
}

fn fail_stage(script_name: &str, stage: &str, error: anyhow::Error) -> anyhow::Error {
    log_script_error(script_name, stage, &error);
    error
}

pub(crate) fn sanitize_log_text(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut remaining = text;
    loop {
        let start = match (remaining.find("http://"), remaining.find("https://")) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        let Some(start) = start else {
            output.push_str(remaining);
            break;
        };
        output.push_str(&remaining[..start]);
        let tail = &remaining[start..];
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | ']' | '"' | '\'' | '，' | '。'))
            .unwrap_or(tail.len());
        let raw = &tail[..end];
        match Url::parse(raw) {
            Ok(mut url) => {
                let _ = url.set_username("");
                let _ = url.set_password(None);
                url.set_query(None);
                url.set_fragment(None);
                url.set_path("");
                output.push_str(url.as_str());
            }
            Err(_) => output.push_str("<已脱敏链接>"),
        }
        remaining = &tail[end..];
    }
    output
}

#[allow(dead_code)]
pub(crate) async fn fetch_playback(
    script: &SourceScript,
    track: &Track,
    desired_quality: Quality,
) -> Result<ScriptPlayback> {
    fetch_playback_cancellable(script, track, desired_quality, CancellationToken::new()).await
}

pub(crate) async fn fetch_playback_cancellable(
    script: &SourceScript,
    track: &Track,
    desired_quality: Quality,
    cancel: CancellationToken,
) -> Result<ScriptPlayback> {
    let script_name = script.name.as_str();
    let source = track_source(track).to_owned();
    let deadline = Instant::now() + SCRIPT_TIMEOUT;
    let runtime = AsyncRuntime::new()
        .context("无法创建音源脚本运行时")
        .map_err(|error| fail_stage(script_name, "运行时初始化", error))?;
    runtime
        .set_interrupt_handler(Some(Box::new(move || Instant::now() >= deadline)))
        .await;
    runtime.set_memory_limit(SCRIPT_MEMORY_LIMIT_BYTES).await;
    runtime.set_max_stack_size(SCRIPT_STACK_BYTES).await;
    let context = AsyncContext::full(&runtime)
        .await
        .context("无法创建音源脚本上下文")
        .map_err(|error| fail_stage(script_name, "运行时初始化", error))?;
    let outcome = tokio::select! {
        _ = cancel.cancelled() => return Err(anyhow!("音源脚本取链已取消")),
        outcome = tokio::time::timeout(
            SCRIPT_TIMEOUT,
            context.async_with(async |ctx| -> Result<RawScriptPlayback> {
            register_host_functions(&ctx, script_name, cancel.clone())
                .map_err(|error| fail_stage(script_name, "环境初始化", error))?;
            ctx.eval::<(), _>(include_str!("source_runtime.js"))
                .catch(&ctx)
                .map_err(|error| anyhow!("音源脚本环境初始化失败：{error}"))
                .map_err(|error| fail_stage(script_name, "环境初始化", error))?;
            let mut script_options = EvalOptions::default();
            script_options.strict = false;
            ctx.eval_with_options::<(), _>(
                script.code.trim_start_matches('\u{feff}'),
                script_options,
            )
            .catch(&ctx)
            .map_err(|error| anyhow!("音源脚本初始化失败：{error}"))
            .map_err(|error| fail_stage(script_name, "脚本加载", error))?;
            ctx.drain_jobs()
                .map_err(|_| anyhow!("音源脚本初始化任务失败"))
                .map_err(|error| fail_stage(script_name, "脚本加载", error))?;
            if Instant::now() >= deadline {
                return Err(fail_stage(
                    script_name,
                    "脚本加载",
                    anyhow!("音源脚本初始化超时"),
                ));
            }
            let declaration_fn: Function = ctx
                .globals()
                .get("__lxPlaybackDeclaration")
                .map_err(|error| anyhow!("无法读取脚本声明：{error}"))
                .map_err(|error| fail_stage(script_name, "inited 声明", error))?;
            let declaration: String = declaration_fn
                .call(())
                .catch(&ctx)
                .map_err(|error| anyhow!("脚本未声明可用的 musicUrl 接口：{error}"))
                .map_err(|error| fail_stage(script_name, "inited 声明", error))?;
            let platforms: HashMap<String, Platform> = serde_json::from_str(&declaration)
                .context("脚本音源声明格式无效")
                .map_err(|error| fail_stage(script_name, "inited 声明", error))?;
            let platform = platforms
                .get(source.as_str())
                .with_context(|| format!("脚本未声明 {source} 平台"));
            let platform =
                platform.map_err(|error| fail_stage(script_name, "inited 声明", error))?;
            if !platform.actions.iter().any(|action| action == "musicUrl") {
                return Err(fail_stage(
                    script_name,
                    "inited 声明",
                    anyhow!("脚本未声明 musicUrl 接口"),
                ));
            }
            let available_qualities = declared_qualities(&platform.qualitys);
            if available_qualities.is_empty() {
                return Err(fail_stage(
                    script_name,
                    "inited 声明",
                    anyhow!("脚本未声明受支持音质"),
                ));
            }
            let quality = Quality::fallback_order(&available_qualities, desired_quality)
                .into_iter()
                .next()
                .context("脚本没有可用音质")
                .map_err(|error| fail_stage(script_name, "请求准备", error))?;
            let quality_name = lx_quality(quality)
                .context("无法映射脚本音质")
                .map_err(|error| fail_stage(script_name, "请求准备", error))?;
            let music_info = lx_music_info(track, &source).to_string();
            let fetch: Function = ctx
                .globals()
                .get("__lxFetch")
                .map_err(|error| anyhow!("缺少取链入口：{error}"))
                .map_err(|error| fail_stage(script_name, "请求 musicUrl", error))?;
            let promise: Promise = fetch
                .call((source.as_str(), quality_name, music_info))
                .catch(&ctx)
                .map_err(|error| anyhow!("音源脚本取链失败：{error}"))
                .map_err(|error| fail_stage(script_name, "请求 musicUrl", error))?;
            let response: String = promise
                .into_future::<String>()
                .await
                .catch(&ctx)
                .map_err(|error| anyhow!("音源脚本取链失败：{error}"))
                .map_err(|error| fail_stage(script_name, "请求 musicUrl", error))?;
            let response: ScriptResponse = serde_json::from_str(&response)
                .context("音源脚本返回格式无效")
                .map_err(|error| fail_stage(script_name, "返回解析", error))?;
            if let Some(error) = response.error {
                return Err(fail_stage(
                    script_name,
                    "请求 musicUrl",
                    anyhow!("音源脚本取链失败：{error}"),
                ));
            }
            let url = response
                .url
                .context("音源脚本未返回播放链接")
                .map_err(|error| fail_stage(script_name, "返回解析", error))?;
            Ok(RawScriptPlayback {
                url,
                quality,
                available_qualities,
            })
        }),
        ) => outcome,
    };
    let outcome = outcome
        .map_err(|_| fail_stage(script_name, "请求 musicUrl", anyhow!("音源脚本取链超时")))?;
    let raw = outcome
        .map_err(|error| anyhow!("音源脚本任务异常：{error}"))
        .map_err(|error| fail_stage(script_name, "脚本执行", error))??;
    let url = validate_playback_url(&raw.url)
        .await
        .map_err(|error| fail_stage(script_name, "返回解析", error))?;
    Ok(ScriptPlayback {
        url,
        quality: raw.quality,
        available_qualities: raw.available_qualities,
    })
}

fn register_host_functions<'js>(
    ctx: &Ctx<'js>,
    script_name: &str,
    cancel: CancellationToken,
) -> Result<()> {
    ctx.globals()
        .set("__lxScriptName", script_name.to_owned())?;
    let sleep_cancel = cancel.clone();
    let sleep = Function::new(
        ctx.clone(),
        Async(move |ms: f64| {
            let sleep_cancel = sleep_cancel.clone();
            let ms = if ms.is_finite() {
                ms.clamp(0.0, 60_000.0)
            } else {
                0.0
            };
            async move {
                tokio::select! {
                    _ = sleep_cancel.cancelled() => {}
                    _ = tokio::time::sleep(Duration::from_millis(ms.round() as u64)) => {}
                }
            }
        }),
    )?;
    ctx.globals().set("__lxSleep", sleep)?;
    ctx.globals().set(
        "__lxRequest",
        lx_request_function(ctx, script_name, cancel)?,
    )?;
    ctx.globals().set("__lxMd5", md5_function(ctx)?)?;
    ctx.globals()
        .set("__lxAesEncrypt", aes_function(ctx, false)?)?;
    ctx.globals()
        .set("__lxAesDecrypt", aes_function(ctx, true)?)?;
    ctx.globals()
        .set("__lxRandomBytes", random_bytes_function(ctx)?)?;
    Ok(())
}

fn lx_request_function<'js>(
    ctx: &Ctx<'js>,
    script_name: &str,
    parent_cancel: CancellationToken,
) -> JsResult<Function<'js>> {
    let script_name = script_name.to_owned();
    Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>, url: String, options: String| -> JsResult<Object<'js>> {
            let cancel = parent_cancel.child_token();
            let future_cancel = cancel.clone();
            let script_name = script_name.clone();
            let future = async move {
                let result = match parse_lx_request(url, options) {
                    Ok(request) => perform_lx_request(request, future_cancel).await,
                    Err(error) => Err(error),
                };
                match result {
                    Ok(value) => value.to_string(),
                    Err(error) => {
                        log_script_error(&script_name, "lx.request 代理", &error);
                        json!({ "error": format!("{error:#}") }).to_string()
                    }
                }
            };
            let promise = Promise::wrap_future(&ctx, future)?;
            let abort = Function::new(ctx.clone(), move || cancel.cancel())?;
            let object = Object::new(ctx.clone())?;
            object.set("promise", promise)?;
            object.set("abort", abort)?;
            Ok(object)
        },
    )
}

fn md5_function<'js>(ctx: &Ctx<'js>) -> JsResult<Function<'js>> {
    Function::new(
        ctx.clone(),
        |ctx: Ctx<'js>, input: String| -> JsResult<String> {
            let bytes = decode_hex(&input)
                .map_err(|error| Exception::throw_message(&ctx, &error.to_string()))?;
            let digest = Md5::digest(bytes);
            Ok(encode_hex(&digest))
        },
    )
}

fn aes_function<'js>(ctx: &Ctx<'js>, decrypt: bool) -> JsResult<Function<'js>> {
    Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>,
              mode: String,
              data: String,
              key: String,
              iv: String|
              -> JsResult<String> {
            let result = (|| -> Result<String> {
                let data = decode_hex(&data)?;
                let key = decode_hex(&key)?;
                let iv = decode_hex(&iv)?;
                let output = aes_transform(&mode, &data, &key, &iv, decrypt)?;
                Ok(encode_hex(&output))
            })();
            result.map_err(|error| Exception::throw_message(&ctx, &error.to_string()))
        },
    )
}

fn random_bytes_function<'js>(ctx: &Ctx<'js>) -> JsResult<Function<'js>> {
    Function::new(
        ctx.clone(),
        |ctx: Ctx<'js>, size: f64| -> JsResult<String> {
            if !size.is_finite() || size < 0.0 || size > 65_536.0 || size.fract() != 0.0 {
                return Err(Exception::throw_message(&ctx, "随机字节长度无效"));
            }
            let mut bytes = vec![0_u8; size as usize];
            SysRng.try_fill_bytes(&mut bytes).map_err(|error| {
                Exception::throw_message(&ctx, &format!("无法生成随机字节：{error}"))
            })?;
            Ok(encode_hex(&bytes))
        },
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AesMode {
    Cbc,
    Ecb,
}

fn aes_transform(mode: &str, data: &[u8], key: &[u8], iv: &[u8], decrypt: bool) -> Result<Vec<u8>> {
    let normalized = mode.trim().to_ascii_lowercase().replace('_', "-");
    let no_pad = normalized.contains("nopad")
        || normalized.contains("no-pad")
        || normalized.contains("nopadding")
        || normalized.contains("no-padding");
    let algorithm = normalized
        .replace("-no-padding", "")
        .replace("-nopadding", "")
        .replace("-no-pad", "")
        .replace("-nopad", "")
        .replace("no-padding", "")
        .replace("nopadding", "")
        .replace("no-pad", "")
        .replace("nopad", "");
    let is_cbc = algorithm.contains("cbc");
    let is_ecb = algorithm.contains("ecb");
    ensure!(is_cbc ^ is_ecb, "不支持的 AES 模式：{mode}");
    let mode = if is_cbc { AesMode::Cbc } else { AesMode::Ecb };
    if mode == AesMode::Cbc {
        ensure!(iv.len() == 16, "AES-CBC 需要 16 字节 IV");
    }
    macro_rules! transform {
        ($cipher:ty) => {
            match mode {
                AesMode::Cbc => {
                    if decrypt {
                        let cipher = cbc::Decryptor::<$cipher>::new_from_slices(key, iv)
                            .map_err(|_| anyhow!("AES 参数无效"))?;
                        if no_pad {
                            cipher
                                .decrypt_padded_vec_mut::<NoPadding>(data)
                                .map_err(|_| anyhow!("AES 解密数据长度无效"))?
                        } else {
                            cipher
                                .decrypt_padded_vec_mut::<Pkcs7>(data)
                                .map_err(|_| anyhow!("AES 解密填充无效"))?
                        }
                    } else {
                        let cipher = cbc::Encryptor::<$cipher>::new_from_slices(key, iv)
                            .map_err(|_| anyhow!("AES 参数无效"))?;
                        if no_pad {
                            cipher.encrypt_padded_vec_mut::<NoPadding>(data)
                        } else {
                            cipher.encrypt_padded_vec_mut::<Pkcs7>(data)
                        }
                    }
                }
                AesMode::Ecb => {
                    let cipher = <$cipher as KeyInit>::new_from_slice(key)
                        .map_err(|_| anyhow!("AES 密钥长度无效"))?;
                    if decrypt {
                        if no_pad {
                            cipher
                                .decrypt_padded_vec_mut::<NoPadding>(data)
                                .map_err(|_| anyhow!("AES 解密数据长度无效"))?
                        } else {
                            cipher
                                .decrypt_padded_vec_mut::<Pkcs7>(data)
                                .map_err(|_| anyhow!("AES 解密填充无效"))?
                        }
                    } else if no_pad {
                        cipher.encrypt_padded_vec_mut::<NoPadding>(data)
                    } else {
                        cipher.encrypt_padded_vec_mut::<Pkcs7>(data)
                    }
                }
            }
        };
    }
    Ok(match key.len() {
        16 => transform!(Aes128),
        24 => transform!(Aes192),
        32 => transform!(Aes256),
        _ => bail!("AES 密钥长度无效"),
    })
}

fn parse_lx_request(raw_url: String, options: String) -> Result<LxHostRequest> {
    let url = Url::parse(raw_url.trim()).context("无效的请求地址")?;
    validate_public_url(&url)?;
    let options: Value = serde_json::from_str(&options).context("请求参数格式无效")?;
    let object = options.as_object().context("请求参数格式无效")?;

    let method_name = object
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("GET")
        .trim()
        .to_ascii_uppercase();
    ensure!(
        matches!(
            method_name.as_str(),
            "GET" | "POST" | "HEAD" | "PUT" | "DELETE" | "PATCH"
        ),
        "不支持的请求方法：{method_name}"
    );
    let method = Method::from_bytes(method_name.as_bytes()).context("无效的请求方法")?;

    let mut headers = Vec::new();
    if let Some(value) = object.get("headers").filter(|value| !value.is_null()) {
        let header_object = value.as_object().context("请求头格式无效")?;
        ensure!(header_object.len() <= 64, "请求头数量超过限制");
        for (name, value) in header_object {
            let lower = name.to_ascii_lowercase();
            ensure!(
                !matches!(
                    lower.as_str(),
                    "set-cookie"
                        | "authorization"
                        | "proxy-authorization"
                        | "host"
                        | "content-length"
                        | "connection"
                        | "transfer-encoding"
                        | "upgrade"
                ),
                "禁止携带令牌或传输控制请求头"
            );
            ensure!(name.len() <= 128, "请求头名称过长");
            let value = value_string(value);
            ensure!(value.len() <= 8192, "请求头内容过长");
            ensure!(
                !value.contains('\r') && !value.contains('\n'),
                "请求头内容包含非法字符"
            );
            let name = HeaderName::from_bytes(name.as_bytes()).context("无效的请求头名称")?;
            let value = HeaderValue::from_str(&value).context("无效的请求头内容")?;
            headers.push((name, value));
        }
    }

    let mut body = None;
    if let Some(value) = object.get("body").filter(|value| !value.is_null()) {
        let bytes = match value {
            Value::String(text) => text.clone().into_bytes(),
            other => serde_json::to_vec(other).context("无法序列化请求体")?,
        };
        ensure!(bytes.len() <= MAX_REQUEST_BODY_BYTES, "请求体超过限制");
        body = Some(bytes);
    } else if let Some(value) = object.get("form").filter(|value| !value.is_null()) {
        let form = value.as_object().context("表单参数格式无效")?;
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        for (name, value) in form {
            serializer.append_pair(name, &value_string(value));
        }
        let bytes = serializer.finish().into_bytes();
        ensure!(bytes.len() <= MAX_REQUEST_BODY_BYTES, "请求体超过限制");
        body = Some(bytes);
    }

    let timeout = object
        .get("timeout")
        .and_then(Value::as_f64)
        .filter(|timeout| timeout.is_finite() && *timeout > 0.0)
        .map(|timeout| Duration::from_millis(timeout.round().clamp(500.0, 15_000.0) as u64))
        .unwrap_or(DEFAULT_REQUEST_TIMEOUT)
        .min(MAX_REQUEST_TIMEOUT);

    Ok(LxHostRequest {
        url,
        method,
        headers,
        body,
        timeout,
    })
}

async fn perform_lx_request(request: LxHostRequest, cancel: CancellationToken) -> Result<Value> {
    let _permit = tokio::select! {
        _ = cancel.cancelled() => bail!("请求已取消"),
        permit = LX_REQUEST_SLOTS.acquire() => permit.map_err(|_| anyhow!("网络并发限制不可用"))?,
    };
    ensure!(!cancel.is_cancelled(), "请求已取消");
    let client = lx_client()?;
    let mut builder = client
        .request(request.method, request.url)
        .timeout(request.timeout);
    for (name, value) in request.headers {
        builder = builder.header(name, value);
    }
    if let Some(body) = request.body {
        builder = builder.body(body);
    }
    let mut response = tokio::select! {
        _ = cancel.cancelled() => bail!("请求已取消"),
        response = builder.send() => response.context("网络请求失败")?,
    };
    if let Some(length) = response.content_length() {
        ensure!(
            length <= MAX_RESPONSE_BYTES as u64,
            "响应体超过 {} 字节",
            MAX_RESPONSE_BYTES
        );
    }
    let status = response.status();
    let headers = response_headers_json(&response);
    let mut body = Vec::new();
    loop {
        let chunk = tokio::select! {
            _ = cancel.cancelled() => bail!("请求已取消"),
            chunk = response.chunk() => chunk.context("读取网络响应失败")?,
        };
        let Some(chunk) = chunk else {
            break;
        };
        ensure!(
            chunk.len() <= MAX_RESPONSE_BYTES - body.len(),
            "响应体超过 {} 字节",
            MAX_RESPONSE_BYTES
        );
        body.extend_from_slice(&chunk);
    }
    Ok(json!({
        "statusCode": status.as_u16(),
        "statusMessage": status.canonical_reason().unwrap_or_default(),
        "headers": headers,
        "body": String::from_utf8_lossy(&body),
    }))
}

fn lx_client() -> Result<&'static Client> {
    let client = LX_HTTP_CLIENT.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
        Client::builder()
            .no_proxy()
            .redirect(redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 5 {
                    return attempt.error("重定向次数过多");
                }
                if validate_public_url(attempt.url()).is_ok() {
                    attempt.follow()
                } else {
                    attempt.error("禁止重定向到本机或非公网地址")
                }
            }))
            .dns_resolver(Arc::new(PublicDns))
            .connect_timeout(Duration::from_secs(5))
            .build()
            .map_err(|error| error.to_string())
    });
    match client {
        Ok(client) => Ok(client),
        Err(error) => bail!("无法创建音源网络客户端：{error}"),
    }
}

fn validate_public_url(url: &Url) -> Result<()> {
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        "仅支持 HTTP 或 HTTPS 请求"
    );
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "请求地址不能包含凭据"
    );
    ensure!(url.as_str().len() <= MAX_REQUEST_URL_BYTES, "请求地址过长");
    ensure!(url_has_public_host(url), "禁止访问本机或非公网地址");
    Ok(())
}

fn url_has_public_host(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(host)) => !is_local_name(host),
        Some(Host::Ipv4(ip)) => is_public_ip(IpAddr::V4(ip)),
        Some(Host::Ipv6(ip)) => is_public_ip(IpAddr::V6(ip)),
        None => false,
    }
}

async fn validate_playback_url(raw: &str) -> Result<String> {
    let url = Url::parse(raw.trim()).context("音源脚本返回了无效链接")?;
    validate_public_url(&url).context("音源脚本返回的链接不可用")?;
    if let Some(Host::Domain(host)) = url.host() {
        let port = url.port_or_known_default().unwrap_or(80);
        let addresses = tokio::net::lookup_host((host, port))
            .await
            .with_context(|| format!("无法解析音源脚本链接主机 {host}"))?;
        let mut count = 0;
        for address in addresses {
            count += 1;
            ensure!(
                is_resolved_ip(address.ip()),
                "音源脚本返回的链接指向本机或非公网地址"
            );
        }
        ensure!(count > 0, "音源脚本返回的链接没有可用地址");
    }
    Ok(url.to_string())
}

fn response_headers_json(response: &reqwest::Response) -> Value {
    let mut headers = Map::new();
    for (name, value) in response.headers() {
        if headers.len() >= 64 {
            break;
        }
        let name = name.as_str();
        if name == "set-cookie" {
            continue;
        }
        let Ok(value) = value.to_str() else {
            continue;
        };
        if value.len() > 4096 {
            continue;
        }
        match headers.entry(name.to_owned()) {
            serde_json::map::Entry::Occupied(mut entry) => {
                if let Value::String(existing) = entry.get_mut() {
                    existing.push_str(", ");
                    existing.push_str(value);
                }
            }
            serde_json::map::Entry::Vacant(entry) => {
                entry.insert(Value::String(value.to_owned()));
            }
        }
    }
    Value::Object(headers)
}

fn value_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn quality_from_lx(quality: &str) -> Option<Quality> {
    match quality {
        "128k" => Some(Quality::Standard),
        "320k" => Some(Quality::High),
        "flac" => Some(Quality::Lossless),
        "flac24bit" => Some(Quality::HiRes),
        _ => None,
    }
}

fn lx_quality(quality: Quality) -> Option<&'static str> {
    match quality {
        Quality::Standard => Some("128k"),
        Quality::High => Some("320k"),
        Quality::Lossless => Some("flac"),
        Quality::HiRes => Some("flac24bit"),
        Quality::AtmosStereo | Quality::AtmosSurround | Quality::Master => None,
    }
}

fn declared_qualities(declared: &[String]) -> Vec<Quality> {
    let mut qualities = declared
        .iter()
        .filter_map(|quality| quality_from_lx(quality))
        .collect::<Vec<_>>();
    qualities.sort_unstable();
    qualities.dedup();
    qualities
}

fn track_source(track: &Track) -> &str {
    let platform = track.source_platform.trim();
    if platform.is_empty() || platform == "qq" {
        TRACK_SOURCE
    } else {
        platform
    }
}

fn lx_music_info(track: &Track, source: &str) -> Value {
    let mut types = Map::new();
    for (quality, size) in [
        ("128k", track.standard_size_bytes),
        ("320k", track.high_size_bytes),
        ("flac", track.lossless_size_bytes),
        ("flac24bit", track.hi_res_size_bytes),
        ("atmos", track.atmos_stereo_size_bytes),
        ("master", track.master_size_bytes),
    ] {
        if let Some(size) = size.filter(|size| *size > 0) {
            types.insert(quality.to_owned(), json!({ "size": size }));
        }
    }
    let mut info = json!({
        "source": source,
        "songmid": track.mid,
        "mid": track.mid,
        "media_mid": track.media_mid,
        "strMediaMid": track.media_mid.as_deref().unwrap_or(&track.mid),
        "songId": track.song_id.or_else(|| track.mid.parse().ok()),
        "name": track.title,
        "title": track.title,
        "singer": track.artists,
        "artist": track.artists,
        "albumName": track.album,
        "album": track.album,
        "albumMid": track.album_mid,
        "interval": track.duration_seconds,
        "cover": track.cover_url,
        "img": track.cover_url,
        "_types": types,
    });
    if let Some(object) = info.as_object_mut() {
        match source {
            "wy" => {
                object.insert("id".to_owned(), json!(track.mid));
            }
            "kg" => {
                object.insert("hash".to_owned(), json!(track.mid));
                object.insert("id".to_owned(), json!(track.mid));
            }
            "kw" => {
                object.insert("rid".to_owned(), json!(track.mid));
                object.insert("id".to_owned(), json!(track.mid));
            }
            _ => {}
        }
    }
    info
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

fn decode_hex(value: &str) -> Result<Vec<u8>> {
    ensure!(
        value.len() % 2 == 0 && value.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "无效的十六进制数据"
    );
    let mut output = Vec::with_capacity(value.len() / 2);
    for chunk in value.as_bytes().chunks_exact(2) {
        let high = hex_digit(chunk[0])?;
        let low = hex_digit(chunk[1])?;
        output.push((high << 4) | low);
    }
    Ok(output)
}

fn hex_digit(byte: u8) -> Result<u8> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => bail!("无效的十六进制数据"),
    }
}
