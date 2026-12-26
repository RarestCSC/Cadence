use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use directories::ProjectDirs;
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, WWW_AUTHENTICATE};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use rand::{TryRng as _, rngs::SysRng};
use serde::Deserialize;
use serde_json::{Value, json};
use subtle::ConstantTimeEq as _;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio::task::{JoinHandle, JoinSet};
use url::form_urlencoded;

use crate::runtime::RUNTIME;

const ADDRESS: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 17631);
const MAX_CONNECTIONS: usize = 32;

#[derive(Debug)]
pub(crate) struct ApiError(pub StatusCode, pub String);

impl ApiError {
    pub(crate) fn bad(message: impl Into<String>) -> Self {
        Self(StatusCode::BAD_REQUEST, message.into())
    }

    pub(crate) fn missing(message: impl Into<String>) -> Self {
        Self(StatusCode::NOT_FOUND, message.into())
    }

    pub(crate) fn unavailable(message: impl Into<String>) -> Self {
        Self(StatusCode::SERVICE_UNAVAILABLE, message.into())
    }

    pub(crate) fn upstream(message: impl Into<String>) -> Self {
        Self(StatusCode::BAD_GATEWAY, message.into())
    }

    pub(crate) fn conflict(message: impl Into<String>) -> Self {
        Self(StatusCode::CONFLICT, message.into())
    }
}

pub(crate) type ApiResult = Result<Value, ApiError>;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mode {
    Sequence,
    Shuffle,
    RepeatOne,
    RepeatAll,
}

pub(crate) enum TrackSelection {
    Track(String),
    Playlist {
        playlist_id: String,
        track_id: String,
    },
    Query(String),
}

pub(crate) enum Command {
    Status,
    Play,
    Pause,
    Next,
    Prev,
    Seek(f64),
    Volume(f32),
    Mode(Mode),
    Playlists,
    PlaylistTracks(String),
    PlayTrack(TrackSelection),
    Queue {
        track_id: String,
        next: bool,
    },
    Search {
        query: String,
        limit: u64,
    },
    Lyrics,
    TransferCapabilities,
    TransferStatus {
        job_id: Option<String>,
    },
    TransferImport {
        playlist_id: String,
    },
    TransferPreview {
        playlist_id: String,
        target_platform: String,
    },
    TransferConfirm {
        job_id: String,
    },
}

pub(crate) type Job = (Command, oneshot::Sender<ApiResult>);

pub(crate) struct Service(JoinHandle<()>);

impl Drop for Service {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Service {
    pub(crate) fn start() -> (Self, mpsc::Receiver<Job>) {
        let (sender, receiver) = mpsc::channel(MAX_CONNECTIONS);
        let task = RUNTIME.spawn(async move {
            if let Err(error) = serve(sender).await {
                eprintln!("小月接口不可用：{error:#}");
            }
        });
        (Self(task), receiver)
    }
}

async fn serve(sender: mpsc::Sender<Job>) -> Result<()> {
    let listener = TcpListener::bind(ADDRESS)
        .await
        .with_context(|| format!("无法监听 {ADDRESS}"))?;
    let token: Arc<str> = tokio::task::spawn_blocking(|| {
        let dirs =
            ProjectDirs::from("dev", "cadence", "Cadence").context("无法确定 Cadence 配置目录")?;
        load_token(&dirs.config_dir().join("xiaoyue_token"))
    })
    .await??
    .into();

    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            Some(_) = connections.join_next(), if !connections.is_empty() => {},
            accepted = listener.accept(), if connections.len() < MAX_CONNECTIONS => {
                let (stream, _) = accepted.context("无法接受小月 HTTP 连接")?;
                let token = token.clone();
                let sender = sender.clone();
                connections.spawn(async move {
                    let connection = http1::Builder::new()
                        .keep_alive(false)
                        .timer(TokioTimer::new())
                        .header_read_timeout(Duration::from_secs(5))
                        .serve_connection(TokioIo::new(stream), service_fn(move |request| {
                            let token = token.clone();
                            let sender = sender.clone();
                            async move {
                                let result = handle(request, &token, &sender).await;
                                Ok::<_, std::convert::Infallible>(response(result))
                            }
                        }));
                    let _ = connection.await;
                });
            }
        }
    }
}

fn load_token(path: &Path) -> Result<String> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    ensure!(!path.is_symlink(), "token 文件不能是符号链接");
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let dir = path.parent().context("token 文件没有配置目录")?;
            std::fs::create_dir_all(dir).context("无法创建小月 token 目录")?;
            let mut secret = [0_u8; 32];
            SysRng
                .try_fill_bytes(&mut secret)
                .context("无法生成小月 token")?;
            let token: String = secret.iter().map(|byte| format!("{byte:02x}")).collect();
            let mut file =
                tempfile::NamedTempFile::new_in(dir).context("无法创建小月 token 文件")?;
            secure_token_file(file.as_file())?;
            writeln!(file, "{token}").context("无法写入小月 token")?;
            file.as_file().sync_all().context("无法保存小月 token")?;
            match file.persist_noclobber(path) {
                Ok(_) => return Ok(token),
                Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                    options.open(path).context("无法读取小月 token")?
                }
                Err(error) => return Err(error.error).context("无法保存小月 token"),
            }
        }
        Err(error) => return Err(error).context("无法打开小月 token"),
    };
    secure_token_file(&file)?;
    let mut contents = String::new();
    file.take(4097)
        .read_to_string(&mut contents)
        .context("无法读取小月 token")?;
    let token = contents.trim_end_matches(['\r', '\n']);
    ensure!(
        !token.is_empty()
            && contents.len() <= 4096
            && token
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-._~+/=".contains(&byte)),
        "小月 token 文件为空或格式不合法"
    );
    Ok(token.to_owned())
}

fn secure_token_file(file: &File) -> Result<()> {
    let metadata = file.metadata().context("无法读取小月 token 文件属性")?;
    ensure!(metadata.is_file(), "小月 token 必须是普通文件");
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        // SAFETY: geteuid has no preconditions.
        ensure!(
            metadata.uid() == unsafe { libc::geteuid() } && metadata.nlink() == 1,
            "小月 token 必须由当前用户独占"
        );
        if metadata.mode() & 0o7777 != 0o600 {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .context("无法设置小月 token 权限 600")?;
        }
    }
    Ok(())
}

fn response(result: ApiResult) -> Response<Full<Bytes>> {
    let (status, body) = match result {
        Ok(data) => (StatusCode::OK, json!({"ok": true, "data": data})),
        Err(ApiError(status, error)) => (status, json!({"ok": false, "error": error})),
    };
    let mut builder = Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json; charset=utf-8")
        .header(CACHE_CONTROL, "no-store");
    if status == StatusCode::UNAUTHORIZED {
        builder = builder.header(WWW_AUTHENTICATE, "Bearer");
    }
    builder
        .body(Full::new(Bytes::from(body.to_string())))
        .expect("valid HTTP response")
}

async fn handle(request: Request<Incoming>, token: &str, sender: &mpsc::Sender<Job>) -> ApiResult {
    let mut auth = request.headers().get_all(AUTHORIZATION).iter();
    let valid = auth
        .next()
        .and_then(|header| header.to_str().ok())
        .and_then(|header| header.split_once(' '))
        .is_some_and(|(scheme, supplied)| {
            scheme.eq_ignore_ascii_case("Bearer")
                && bool::from(supplied.as_bytes().ct_eq(token.as_bytes()))
        });
    if !valid || auth.next().is_some() {
        return Err(ApiError(
            StatusCode::UNAUTHORIZED,
            "缺少或无效的 Bearer token".into(),
        ));
    }
    let (parts, body) = request.into_parts();
    let command = match (&parts.method, parts.uri.path()) {
        (&Method::GET, "/status") => Command::Status,
        (&Method::GET, "/lyrics") => Command::Lyrics,
        (&Method::GET, "/playlists") => Command::Playlists,
        (&Method::GET, "/search") => {
            let mut query = None;
            let mut limit = 10;
            for (name, value) in
                form_urlencoded::parse(parts.uri.query().unwrap_or_default().as_bytes())
            {
                match name.as_ref() {
                    "q" => query = Some(nonempty(&value, "q")?),
                    "limit" => {
                        limit = value
                            .parse::<u64>()
                            .ok()
                            .filter(|n| (1..=50).contains(n))
                            .ok_or_else(|| ApiError::bad("limit 必须是 1 到 50 的整数"))?
                    }
                    _ => {}
                }
            }
            Command::Search {
                query: query.ok_or_else(|| ApiError::bad("请输入搜索关键词 q"))?,
                limit,
            }
        }
        (&Method::GET, path)
            if let Some(id) = path
                .strip_prefix("/playlists/")
                .and_then(|s| s.strip_suffix("/tracks"))
                && !id.is_empty()
                && !id.contains('/') =>
        {
            Command::PlaylistTracks(id.to_owned())
        }
        (&Method::POST, "/play") => Command::Play,
        (&Method::POST, "/pause") => Command::Pause,
        (&Method::POST, "/next") => Command::Next,
        (&Method::POST, "/prev") => Command::Prev,
        (&Method::POST, "/seek") => {
            #[derive(Deserialize)]
            struct Body {
                position: f64,
            }
            let Body { position } = read_json(body).await?;
            if Duration::try_from_secs_f64(position).is_err() {
                return Err(ApiError::bad("position 必须是有效的非负秒数"));
            }
            Command::Seek(position)
        }
        (&Method::POST, "/volume") => {
            #[derive(Deserialize)]
            struct Body {
                volume: f32,
            }
            let Body { volume } = read_json(body).await?;
            if !(0.0..=1.0).contains(&volume) {
                return Err(ApiError::bad("volume 必须介于 0 和 1 之间"));
            }
            Command::Volume(volume)
        }
        (&Method::POST, "/mode") => {
            #[derive(Deserialize)]
            struct Body {
                mode: Mode,
            }
            Command::Mode(read_json::<Body>(body).await?.mode)
        }
        (&Method::POST, "/play-track") => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Body {
                playlist_id: Option<String>,
                track_id: Option<String>,
                query: Option<String>,
            }
            let Body {
                playlist_id,
                track_id,
                query,
            } = read_json(body).await?;
            let selection = match (playlist_id, track_id, query) {
                (Some(playlist_id), Some(track_id), None) => TrackSelection::Playlist {
                    playlist_id: nonempty(&playlist_id, "playlist_id")?,
                    track_id: nonempty(&track_id, "track_id")?,
                },
                (None, Some(track_id), None) => {
                    TrackSelection::Track(nonempty(&track_id, "track_id")?)
                }
                (None, None, Some(query)) => TrackSelection::Query(nonempty(&query, "query")?),
                _ => {
                    return Err(ApiError::bad(
                        "请提供 track_id（可带 playlist_id），或只提供 query",
                    ));
                }
            };
            Command::PlayTrack(selection)
        }
        (&Method::POST, "/queue") => {
            #[derive(Deserialize)]
            struct Body {
                track_id: String,
                next: bool,
            }
            let Body { track_id, next } = read_json(body).await?;
            Command::Queue {
                track_id: nonempty(&track_id, "track_id")?,
                next,
            }
        }
        (&Method::GET, "/transfer/capabilities") => Command::TransferCapabilities,
        (&Method::GET, "/transfer/status") => {
            let mut job_id = None;
            for (name, value) in
                form_urlencoded::parse(parts.uri.query().unwrap_or_default().as_bytes())
            {
                if name.as_ref() == "job_id" {
                    job_id = Some(nonempty(&value, "job_id")?);
                }
            }
            Command::TransferStatus { job_id }
        }
        (&Method::POST, "/transfer/import") => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Body {
                playlist_id: String,
            }
            let Body { playlist_id } = read_json(body).await?;
            Command::TransferImport {
                playlist_id: nonempty(&playlist_id, "playlist_id")?,
            }
        }
        (&Method::POST, "/transfer/preview") => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Body {
                playlist_id: String,
                target_platform: String,
            }
            let Body {
                playlist_id,
                target_platform,
            } = read_json(body).await?;
            Command::TransferPreview {
                playlist_id: nonempty(&playlist_id, "playlist_id")?,
                target_platform: nonempty(&target_platform, "target_platform")?,
            }
        }
        (&Method::POST, "/transfer/confirm") => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Body {
                job_id: String,
            }
            let Body { job_id } = read_json(body).await?;
            Command::TransferConfirm {
                job_id: nonempty(&job_id, "job_id")?,
            }
        }
        _ => return Err(ApiError::missing("接口不存在")),
    };
    let (reply, result) = oneshot::channel();
    sender
        .try_send((command, reply))
        .map_err(|_| ApiError::unavailable("Cadence 暂时无法接收请求"))?;
    tokio::time::timeout(Duration::from_secs(90), result)
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::GATEWAY_TIMEOUT,
                "等待 Cadence 操作结果超时".into(),
            )
        })?
        .map_err(|_| ApiError::unavailable("Cadence 播放服务已关闭"))?
}

async fn read_json<T: serde::de::DeserializeOwned>(body: Incoming) -> Result<T, ApiError> {
    let body = tokio::time::timeout(Duration::from_secs(5), Limited::new(body, 8192).collect())
        .await
        .map_err(|_| ApiError(StatusCode::REQUEST_TIMEOUT, "读取 JSON 请求体超时".into()))?
        .map_err(|_| ApiError::bad("无法读取 JSON 请求体，或请求体超过 8 KiB"))?;
    serde_json::from_slice(&body.to_bytes())
        .map_err(|error| ApiError::bad(format!("JSON 请求体无效：{error}")))
}

fn nonempty(value: &str, name: &str) -> Result<String, ApiError> {
    let value = value.trim();
    if value.is_empty() {
        return Err(ApiError::bad(format!("{name} 不能为空")));
    }
    Ok(value.to_owned())
}
