# Coda 音乐流转能力规划

## 背景与目标

本规划参考 Wow-CaiCai/Coda 的跨平台歌曲模型、音源能力协议和匹配规则，为 Cadence 设计平台歌单导入与迁移能力。目标是让用户从已登录的平台读取歌单，将歌曲匹配到目标平台，再创建或更新目标歌单，并能查看未匹配歌曲和部分失败结果。

Coda 仓库当前没有独立的跨平台歌单迁移流程。本规划借鉴的是它的插件能力边界和换源匹配方法，不将其描述为已有迁移实现。

## 现状与设计依据

- Cadence 目前通过 QQ 登录和 `cadence-api` 读取 QQ 歌单。`UserPlaylistId`、`UserPlaylist`、`PlaylistPage` 和 `Track` 都以 QQ 协议为中心。`Track` 有 `mid`、`media_mid`、歌手、专辑、时长和音质等信息，但没有统一的平台歌曲引用。
- `settings::LibraryCache` 和 `app::navigation::PageResourceCache` 都是带 TTL 的内存缓存，不适合作为导入后本地歌单的持久存储。
- Cadence 的 LX 兼容脚本通过 `lx` runtime 暴露 `musicUrl`，播放时用它为 QQ 曲目取链。该脚本协议不提供歌单目录、歌单详情或目标歌单修改能力。
- Coda 插件以 `plugin.json` 声明 source 与 `能力@版本`，入口 `activate(coda)` 在首个 await 前注册能力。歌单读取由 `library@1` 和 `catalog@1` 承担，目标平台修改由 `mutations@1` 承担。歌曲用稳定的平台 id 和歌曲 id 标识，标题、歌手、时长用于跨平台匹配，平台私有播放数据单独保留。
- Coda 的纯音源 `playback.audio@1` 用于取流，不能代替歌单迁移 API。Cadence 应保留现有 LX 播放链路，并独立建立迁移数据与平台读写适配。

## 目标范围

- 支持读取来源平台的用户歌单和完整曲目列表。
- 支持选择目标平台和目标歌单，必要时创建新歌单。
- 支持按目标平台原生歌曲 id 精确去重，并用标题、歌手、时长进行候选匹配。
- 在写入前展示匹配结果，区分唯一匹配、多个候选、未匹配和不可写入项目。
- 支持用户确认后批量写入，记录每首曲目的结果，失败后可重试未完成项目。
- 保存本地导入歌单副本及迁移任务状态，使导入结果不依赖短期页面缓存。
- 复用 Cadence 现有账号、协议客户端、Rust + GPUI 结构，以及小月 API 的本机认证边界。

## 非目标

- 不重做或更换 Cadence 的 UI 品牌和视觉语言。
- 不在本轮规划中实施代码变更，不迁移 LX runtime 到 Coda 的 JavaScriptCore 插件协议。
- 不把 LX `musicUrl` 当作歌单读取或写入协议。
- 首个版本不承诺任意平台到任意平台。先以当前 QQ 来源和已存在的目标平台写入能力为可用组合，其他组合在缺少接口时明确禁用。
- 不做 Coda 插件包兼容、插件市场、远程插件安装或平台协议逆向的范围扩张。
- 不把歌单内容与迁移历史混存在 `settings.json`，不改变现有播放队列或 QQ 歌单缓存语义。
- 不修改 `vendor/gpui`，不把 vendored workspace 加入根 workspace。

## 建议的数据模型

迁移域需要独立于 QQ `UserPlaylistId` 的稳定引用。建议在 `crates/cadence/src/music_transfer.rs` 中定义并 serde 持久化以下概念，最终字段以目标平台能力核对为准。

| 概念 | 建议字段 | 用途 |
| --- | --- | --- |
| `PlatformId` | 平台稳定字符串 id | 标识 QQ 或后续接入平台 |
| `PlatformTrackRef` | `platform_id`、`track_id`、`private_data` | 保存源/目标平台身份；私有数据只存未来调用必需且不过期的引用 |
| `TransferPlaylist` | 本地 id、来源 `PlatformPlaylistRef`、标题、封面、描述、曲目引用、导入时间 | 表示已导入的本地歌单快照 |
| `TransferJob` | job id、来源、目标、状态、创建/更新时间、曲目结果 | 支持预览、确认、续跑与汇总 |
| `TransferTrackResult` | 来源曲目、候选列表、选择结果、状态、错误摘要 | 表示已匹配、歧义、未匹配、待写入、已写入或失败 |

曲目稳定键使用 `(platform_id, track_id)`，不能只依赖 Cadence 当前 `mid`。跨平台候选评分使用归一化标题、主歌手/歌手集合和时长差。必须保留候选依据与分数供预览和人工选择，阈值应由测试样本校准，规划阶段不硬编码未经验证的阈值。重复曲目策略需在预览中明确，默认不向目标歌单重复添加同一目标平台 id。

持久化建议使用配置目录内独立的 `music-transfer.json`，由独立 store 负责版本兼容、原子替换和任务更新；歌单快照与迁移状态放在同一文件还是拆分文件，应以大小和写入频率验证结果决定。`settings.json` 仅保存轻量偏好或最近选择，并继续通过 serde default 兼容旧设置。

## 插件协议与 Cadence LX 接口对照

| 方面 | Coda source 插件 | Cadence 现有 LX 音源脚本 | 对迁移规划的影响 |
| --- | --- | --- | --- |
| 声明/注册 | `plugin.json` 声明 source、权限和 `requires`，`activate(coda)` 注册多个版本化能力 | `SourceScript { name, enabled, code }`，导入时执行 inspect，验证 `musicUrl` 与音质声明 | 不复用 LX 脚本字段承载迁移能力 |
| 运行时 | JavaScriptCore，每插件独立上下文和串行队列，标准宿主 API | Rust `rquickjs` 的 LX 兼容运行时，提供 `lx`、事件、网络与加密辅助 | 暂不引入 Coda runtime 或插件清单 |
| 音频 | `playback.audio@1.getAudioSource`，可处理自有或 foreign song | LX action `musicUrl`，用于现有 QQ Track 取链 | 保留现有路径，迁移不依赖播放 URL |
| 歌单读取 | `library@1.getUserPlaylists`、`catalog@1.getPlaylistDetail` | 当前没有对应标准能力 | Cadence 以原生平台 client 作为首个 source adapter |
| 歌单写入 | `mutations@1.createPlaylist`、`updatePlaylistTracks` 等 | 当前没有对应标准能力 | 目标写入必须经目标平台原生 API，先盘点现有支持 |
| 数据模型 | 跨平台 Song/Playlist，私有字段放 `data` | 以 QQ `Track`、`UserPlaylist` 为中心 | 新增迁移专用跨平台引用，避免破坏既有 API 模型 |

## 分阶段实施

### 阶段 0：能力盘点与边界确认

核对当前 QQ 歌单完整读取、其他平台搜索/曲库读取和歌单创建/曲目写入接口。形成来源 × 目标能力矩阵，明确第一版支持组合及限制。确认平台 id、歌曲 id、歌单 id 的稳定性和目标接口的批量/分页约束。

拟查看文件：

- `crates/cadence-api/src/models.rs`
- `crates/cadence-api/src/client/library.rs`
- `crates/cadence/src/app/playlists.rs`
- `crates/cadence/src/source.rs`
- 现有音源/平台 client 與歌單操作调用点

验收标准：能力矩阵有源码依据；不支持写入的目标平台不会被列为可执行目标；确认第一版只覆盖实际可读写的平台组合。

### 阶段 1：跨平台身份与本地存储

新增迁移专用模型和 store。为持久化格式设置显式版本与 serde 默认值，写入采用同目录临时文件和原子替换。迁移任务创建、状态转换和逐曲结果更新保持一致，重启后可恢复待处理任务。

拟新增/修改文件：

- 新增 `crates/cadence/src/music_transfer.rs`
- 新增 `crates/cadence/src/music_transfer_store.rs`（只有在 store 生命周期/持久化边界确实需要拆分时）
- `crates/cadence/src/main.rs` 或现有应用初始化入口，创建并接线 store
- `crates/cadence/src/settings.rs`，仅在需要保存轻量用户偏好时扩展 `AppSettings`
- `crates/cadence/src/app.rs`，挂接迁移状态实体或事件

验收标准：旧版设置仍可读取；本地导入歌单与任务可 round-trip 序列化；中断写入不会留下半份有效数据；两个平台上同 id 的曲目不会碰撞。

### 阶段 2：来源歌单导入与快照

从已登录来源平台读取歌单元数据和所有分页曲目，保存为本地快照。分页按来源 client 既有接口走，避免复用只为界面显示的 TTL 页面缓存作为最终数据。导入需处理空歌单、重复页、分页失败和来源歌单更新后重新导入。

拟新增/修改文件：

- `crates/cadence/src/app/playlists.rs`，复用当前 QQ `playlist_page` 请求机制
- `crates/cadence/src/app/account.rs`，获取有效来源账号/会话
- `crates/cadence/src/music_transfer.rs`，快照与来源身份
- `crates/cadence/src/music_transfer_store.rs`，持久化导入结果
- 新增迁移操作的 GPUI app 子模块，如 `crates/cadence/src/app/music_transfer.rs`

验收标准：多页歌单完整导入且顺序一致；请求失败可重试而不重复追加页面；已导入快照在重启后可查看；QQ 登录失效时给出明确错误且不覆盖已有快照。

### 阶段 3：候选匹配与预览

对每首来源曲目调用目标平台搜索/目录能力，按标题、歌手和时长排序候选。使用平台 id 精确命中优先，模糊匹配保留候选列表。用户可选择候选、标为跳过，或保留未匹配状态。预览阶段不得执行远端写入。

拟新增/修改文件：

- `crates/cadence-api/src/client/search.rs` 或现有目标平台搜索模块，复用已有搜索接口
- 新增 `crates/cadence/src/music_match.rs`
- `crates/cadence/src/music_transfer.rs`，存储候选与用户决策
- `crates/cadence/src/app/music_transfer.rs`
- 新增迁移预览 view，放在 `crates/cadence/src/app/` 现有 GPUI 页面结构内

验收标准：精确 id 优先；同名不同歌手不会自动误合并；时长缺失时结果进入低置信/人工确认；未确认预览不发起任何目标平台修改请求；匹配行为有聚焦的单元测试覆盖。

### 阶段 4：目标歌单创建、写入与续跑

用户选择已有目标歌单或创建新歌单并确认后，按目标 client 约束分批写入已选歌曲。每次成功后持久化逐曲状态。失败仅重试未确认成功的项目，避免整批重放造成重复。若目标 API 无法可靠识别写入结果，应将该批次标为结果待核实，不能假定成功。

拟新增/修改文件：

- `crates/cadence-api/src/client/library.rs`，补充经验证的目标歌单创建/曲目写入 client 方法
- `crates/cadence-api/src/models.rs`，只在协议返回形状需要时增加目标平台模型
- `crates/cadence/src/music_transfer.rs`，任务状态转换
- `crates/cadence/src/music_transfer_store.rs`，写入后立即保存逐曲结果
- `crates/cadence/src/app/music_transfer.rs`，执行、取消和重试编排

验收标准：写入前有明确确认；部分失败能显示成功、失败、跳过数量；重启后可续跑未完成曲目；重复执行不会重复写入已成功曲目；账号或目标歌单变化时阻止错误账号下继续任务。

### 阶段 5：小月 API 接入

在本机 API 上增加迁移查询、预览/确认和状态读取入口，或先只提供只读状态入口，由范围评估决定。所有新增端点沿用 loopback bind、Bearer token、8 KiB JSON body、请求超时、连接上限和统一 `{ok,data}` / `{ok:false,error}` envelope。不得通过 API 接收凭证或绕开 GPUI 主窗口的状态编排。

拟修改文件：

- `crates/cadence/src/xiaoyue.rs`，新增命令、路由和严格 JSON body 类型
- `crates/cadence/src/app/xiaoyue.rs`，处理迁移命令并返回脱敏状态
- `crates/cadence/src/app.rs`，连接迁移操作实体

验收标准：无效 token 不能访问新接口；超限、超时、未知字段和非法迁移状态得到既有 API 风格的错误响应；状态输出不含 Bearer token、账号凭证或过期播放 URL；通过路由与状态转换测试。

### 阶段 6：发布准备

补齐用户文档和变更记录，确认平台能力矩阵与实际支持一致。下一次发布版本必须从当前 `0.2.0` bump，实际版本号在发布分支按项目版本策略确定。本轮只写规划，不修改 Cargo.toml 版本。

拟修改文件：

- `CHANGELOG.md`（若仓库采用该文件）
- `docs/architecture.md`，记录迁移模块边界和数据生命周期
- `Cargo.toml` 及 workspace 内相关 crate manifest，仅在准备实际发布时同步版本

验收标准：迁移范围、权限/账号依赖、数据文件位置和失败恢复行为有用户可读说明；发布版本高于 `0.2.0`；根 workspace 的 gpui patch、members/exclude 规则保持有效。

## 全局验证要求

- 每阶段先跑最窄的相关单元测试，再按影响范围运行 `cargo check --locked -p cadence --all-targets`。
- 本项目后续实施遵从仓库要求，本地只运行 `cargo check`，不做全量编译；涉及 vendored GPUI 的变更不属于本规划范围。
- 迁移匹配测试覆盖精确 id、标题/歌手/时长冲突、缺失时长、多候选、重复曲目和空结果。
- 持久化测试覆盖旧数据缺字段、格式版本、写入中断恢复及成功状态不重复执行。
- 小月 API 测试覆盖 Bearer 认证、请求体上限、超时、非法状态和响应脱敏。

## 实施顺序与决策点

建议按阶段 0 → 1 → 2 → 3 → 4 → 5 → 6 推进。阶段 0 的能力矩阵是进入远端写入实施的前置条件。若现有平台 client 没有创建/修改目标歌单能力，应先扩展并验证该平台 API，再将其纳入可执行迁移组合。所有自动匹配都保留用户确认路径，所有远端写入都以逐曲持久化结果作为续跑依据。
