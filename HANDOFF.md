# Decro Slint — 交接

## 项目

- 工作目录：`/home/cloud/code/decro-slint`
- 仓库：`https://github.com/CLoudXiao778/decro-slint`，分支 `main`
- 当前版本：`0.4.7`（已发布预发布版 `v0.4.7-slint`，commit `9fa9797`；后续普通迭代构建显示为 `0.4.7+<short hash>`）
- 最新发布：`https://github.com/CLoudXiao778/decro-slint/releases/tag/v0.4.7-slint`
  - 资产：`Decro.Slint_0.4.7_portable_x64.zip`
  - SHA256：`62359a110885996de1ce015a767ab8e363f2720cfcec10368c409e36eff29e71`
  - 大小：`9002971` 字节（约 8.59 MiB）
  - 预发布；登录续期 eapi 修复（eapi 移动通道 `POST /eapi/login/token/refresh` + iPhone 临时身份、不污染持久 jar、`account=null` 强制续期、协议文档与日志）+ 启动速度修复（封面缓存启动仅加载索引、可取消后台 reconcile、消除 O(N²)、同尺寸免读头校验/无变化不重写索引、音频缓存后台清理与启动分段耗时日志）；release commit `9fa9797`，tag `v0.4.7-slint`，Actions run `52291977161`（main）、`52292836739`（tag）通过
- 上一发布：`https://github.com/CLoudXiao778/decro-slint/releases/tag/v0.4.6-slint`
  - 资产：`Decro.Slint_0.4.6_portable_x64.zip`
  - SHA256：`7a1ca3076c794f3c5cd0b4ffd445a65f3b8f50bff61d6fee14ae09da3eb5ed97`
  - 大小：`9021409` 字节（约 8.60 MiB）
  - 预发布；登录续期彻底修复（任何含 `MUSIC_U` 会话统一走 token refresh、事务化捕获与失败保留凭证）+ 不可播放歌曲灰显/懒探测下一首移出队列/自动跳过上限、窗口原生拖动与边缘缩放、《轻轨列车》整秒时长 04:02 修复与跳转失败友好提示；release commit `2f7d386`，tag `v0.4.6-slint`，Actions run `50799893859`（main）、`50800056586`（tag）通过
- 再上一发布：`https://github.com/CLoudXiao778/decro-slint/releases/tag/v0.4.5-slint`
  - 资产：`Decro.Slint_0.4.5_portable_x64.zip`
  - SHA256：`5471f3cfff691d4f9958ba2c36ec39136700b639e915486325dde5f16c8dfc92`
  - 预发布；批 1/2/3 审查修复 57 项 + 0.4.4 之后小修复（账号业务错误保留凭证、失效会话清理防 VIP 试听、歌单/歌词搜索对齐与封面、续期/恢复并发守卫、封面缓存/歌词渐隐/搜索入口等）
- 再之前发布：`v0.4.4-slint`（`deaa8f57e58b5ab5bb889fbe805864bb722cb3c502b7b563d2567eb4b85be71a`）
- 历史上误发的雷达 0.4.3 release/tag 已删除；`v0.4.3-slint` 是上一版，当前最新为 `v0.4.7-slint`
- 0.4.3 之后迭代：`0.4.3+bdc3074` 完成审查修复：预解码缓冲声道对齐、同步 seek、进度量纲、首页缓存完整性、歌词分类检索、详情返回栈、Set-Cookie 同步等；Actions run 45105565107 通过
- 0.4.3 之后迭代：`0.4.3+e39aace` 增加登录诊断与续期心跳（`login/token/refresh`、15 分钟 account 校验、窗口恢复检查、`MUSIC_R_U`、保存锁）；Actions run 46782289076 通过。待 Windows 真机看 `refresh response` / `heartbeat` / `need login` 日志和“复制登录诊断”；P2 的单 jar + 单写者持久化尚未做
- 0.4.3 之后迭代：`0.4.3+f21820d` 补登录失效处理与试听边界（301/account=null 清 DPAPI/C jar、清个人首页/资料库/详情并弹扫码；试听 30 秒结束停止并提示不再自动下一首；续期间隔 6 小时）；Actions run 46919977439 通过。待 Windows 真机验证：失效时是否真的弹登录、VIP 歌曲是否恢复完整播放、试听结束提示
- 0.4.4 发布：A/B/C 三批审查修复已合入 main（实际音质、错误/seek、四态登录、首页/资料库快照、LRC 清洗、播放模式/上一首、歌词跟随/首句前/交叉淡入、喜欢入口/轻量 likes、详情缓存/返回栈/本地搜索、扫码落盘/重试、真实来源上报）；release commit `0b2ffcb`，tag `v0.4.4-slint`
- 0.4.5 发布：批 1/2/3 审查修复（57 项：认证/续期语义、Cookie 原子提交与登录/导入/二维码事务、C/FFI 安全、详情搜索导航、播放循环/缓冲/设备恢复、媒体队列与播放上报、首页/资料库异步渲染与搜索、流式响应上限/重定向/缓存分页/目录回退、歌词翻译容差与 offset、UI 清理与封面/歌词页细节）+ 0.4.4 之后小修复（账号业务错误保留凭证、失效会话清理防 VIP 试听、歌单/歌词搜索对齐与封面、续期/恢复并发守卫、封面缓存索引/歌词渐隐/搜索入口等）；release commit `1c6d79e`，tag `v0.4.5-slint`，Actions run `49741261251` 通过
- 0.4.6 发布：登录续期彻底修复（任何含 `MUSIC_U` 会话统一走 `libnetease::login_refresh`，事务化延迟捕获并校验 Set-Cookie，失败不误清凭证，DPAPI 读取失败保留凭证，退出补持久化；移除网页续期回退）+ 不可播放歌曲灰显/懒探测下一首移出队列/自动跳过与上限、窗口原生拖动与边缘缩放、《轻轨列车》整秒时长 04:02 修复与跳转失败友好提示；release commit `2f7d386`，tag `v0.4.6-slint`，Actions run `50799893859`（main）与 `50800056586`（tag）通过
- 0.4.7 发布：登录续期 eapi 修复（改用 `POST /eapi/login/token/refresh` + iPhone 临时身份，修复 weapi `bizCode=400`、不污染持久 jar、`account=null` 强制续期、eapi 协议文档与日志）+ 启动速度修复（封面缓存启动仅加载索引、后台可取消 reconcile、消除 O(N²) 文件匹配、同尺寸免读头校验/无变化不重写索引、音频缓存后台清理与启动分段耗时日志）；release commit `9fa9797`，tag `v0.4.7-slint`，Actions run `52291977161`（main）与 `52292836739`（tag）通过
- 定位：Tauri 版 Decro 的原生 Slint 重写，Windows x64 便携版。当前开始作为正式项目开发，不再是方案验证。
- Tauri 参考仓库：`/home/cloud/code/neteaseM3PC`（只读参考；本对话后续专注修 Slint，不要再把两者混在一起改）。

## 技术栈与硬约束

- Slint `1.18.1`，默认 OpenGL（femtovg）硬件渲染，保留 `renderer-software` 作为无可用 GL 环境的自动回退；不依赖 WebView2。
- 数据便携：exe 同目录 `data/`，升级只替换 exe。
- 目标：正常内存 <150MB、最小化 <75MB；保持低存储占用。
- 中文界面；UI 按 Tauri 截图/CSS 重绘，不另起炉灶。0.4.0 起支持浅色/深色主题，播放页保持深色。
- 渲染限制：没有 WebView 式实时 `backdrop-filter`；封面模糊是 `image` crate 预生成的真实模糊图。

## 已实现能力（0.4.7）

- 网易云扫码登录、Cookie 导入、登录态恢复（DPAPI）。
- 登录态四态：已登录/未登录/离线/会话过期；断网或超时不清凭证、不弹扫码，保留账号资料与缓存；扫码成功先保存 Cookie，资料接口失败仍保持登录；轮询失败退避重试并显示倒计时/过期。
- 登录续期：任何含 `MUSIC_U` 的会话（包括无 `MUSIC_R_U` 的扫码/导入 Cookie）统一调用 `libnetease::login_refresh`，使用 eapi 移动通道 `POST https://interface.music.163.com/eapi/login/token/refresh`（eapi 加密路径 `/api/login/token/refresh`、iPhone 临时身份与 URL 编码 Cookie），不污染持久 jar；延迟捕获响应 `Set-Cookie` 并在 session/cookie epoch 守卫下经 `cookie_policy` 过滤合并后原子提交；只有 `MUSIC_U` 指纹变化且含非空 `__csrf` 才算成功，失败/瞬时错误/跳过不误清凭证，DPAPI 读取失败保留文件按离线处理；`account=null` 时强制尝试一次续期。
- 启动性能：封面缓存启动只加载索引，目录扫描/校验/淘汰延后到窗口显示后的可取消后台任务，消除索引 O(N²) 文件匹配；同尺寸条目免重复读头校验，无变化启动不重写索引；音频缓存清理移到后台，并记录 `startup phase=... elapsed_ms=...` 分段耗时日志。
- 不可播放歌曲：音源返回 404/下架/无版权时在歌曲列表与队列中灰显并标注“不可播放”；播放时自动跳过并移出队列，同时懒探测下一首并提前移出不可播放项；连续自动跳过达到上限（8 首）后停止并提示。
- 无边框窗口：标题栏使用 Win32 原生拖动，四边/四角使用 `WM_NCHITTEST` 原生命中缩放；最大化不缩放，拖动结束后补发释放避免按钮卡住。
- 播放时长与跳转：整秒时长溢出归一化（如《轻轨列车》正确显示 04:02）；播放跳转失败提示“定位失败，当前位置保持不变”。
- 首页/资料库按账号显示缓存快照并后台重拉；单个分区失败保留旧值；空“新歌速递”不缓存。
- 首页/推荐/资料库/搜索/歌单详情/最近播放/每日推荐；推荐歌单按推荐日（06:00 切换）缓存，同一天不重复请求。
- 搜索分类：歌曲/歌单/歌手/专辑（分类始终显示）。
- 歌手页、专辑页，专辑→歌手返回栈。
- 播放/暂停/上一首/下一首、进度恢复、音量、音质、喜欢、歌词与翻译。
- 浅色/深色主题（标题栏/设置页切换，`settings.json` 持久化）；播放页/歌词页/队列固定深色。
- 资料库歌单置顶、打开次数排序、常用 8 个/展开全部（`data/playlist-state.json`）。
- 播放页更多菜单：查看歌手/专辑、复制歌曲信息、单曲音质覆盖（`data/track-quality.json`）。
- 详情页分享/更多、曲目菜单、歌单/每日推荐随机播放。
- 播放页：dock↔播放页封面飞行、播放/下一首按钮 morph、波形进度条、队列面板。
- Windows SMTC：媒体键、系统媒体浮层、任务栏封面/状态、拖动进度 seek。
- 任务栏缩略图按钮（上一首/播放暂停/下一首）与任务栏播放进度。
- 播放页专辑/多歌手内联链接、悬停下划线；多歌手分别打开详情，更多菜单按歌手列出。
- 播放页音质徽标只显示服务端实际授予的播放音质（`标准` / `极高` / `无损` / `Hi-Res` 等），未知档显示“未知”，重启恢复上次实发档，不再拼接歌曲最高可用音质；试听显示 `标准 · 试听`。
- 播放队列支持顺序/列表循环/单曲循环/随机；顺序播完停止、列表循环回绕、单曲循环重播、随机关闭恢复原顺序；上一首在当前播放超过 3 秒时先回到本曲开头；UI/SMTC/任务栏一致。
- 解码/读取/seek 失败不再静默切歌：音频不完整会保留当前曲并提示，seek 失败保持位置并提示；进度条拖动只预览、松手提交一次，连续 seek 合并，加载中 seek 到末尾不再归零。
- 歌词：头/尾块制作人员、版权和标题行清洗，正文中的“制作：…”保留；`[offset:]` 修正为 time-offset；首句前不高亮；280ms 缓动跟随；约 120ms 刷新；长行降字号、边缘渐隐、封面→歌词过渡。
- 封面/背景交叉淡入：换歌保留旧图直到新图就绪，再约 280ms 淡入，快速连切只让最新请求生效。
- 资料库“我喜欢的音乐”入口与轻量 likes（只取 ID，喜欢页按需加载）；详情头部缓存/失败重试/收藏与点赞乐观更新；详情返回栈保留层级并恢复滚动；资料库本地搜索。
- 播放上报使用真实队列来源 sourceId，在实际出声后上报，同一播放实例只报一次，切音质不重复，失败重试并记录日志。
- 播放页打开时，从标题栏点击搜索/设置/主页/探索/资料库会自动收起播放页并显示目标页面。
- 关闭修复：X/Alt+F4 退出事件循环并结束进程（5 秒强制退出兜底）。
- 内存日志与最小化工作集回收（`target=memory`）；播放期间跳过 `EmptyWorkingSet`，避免解码页被换出造成音频停顿。
- 15 秒预解码缓冲（`src/audio_buffer.rs`）：后台线程提前解码，实时输出线程只取已解码样本；跳转时在解码线程重建缓冲，实时线程同步等待完成，欠载写 `prefetch underrun` 日志。
- 音频输出使用约 120ms 固定缓冲并注册 MMCSS Audio 线程（`open_audio_output`），设备不支持时回退 rodio 默认输出；用于缓解打开浏览器/应用时系统调度造成的输出线程卡顿。
- 首页推荐：不走旧公开推荐接口；“欧美私人雷达”固定第一，其余从「欧美」歌单广场随机页获取（最多 30 个，首页架 10 个，“更多”进入完整列表）；右侧大卡片固定“私人雷达”并去重；推荐日缓存 `data/home-cache.json`。
- 性能优化：OpenGL 硬件渲染、环境光预渲染、播放页背景去 1.16x 过采样、播放页展开后隐藏背后工作区。

## 代码地图

- `src/main.rs`：入口、UI 回调、播放器、恢复/保存、封面加载、morph、内存/退出逻辑。
- `src/audio_buffer.rs`：15 秒预解码缓冲（`PrefetchSource`）。
- `ui/app.slint`：全部 UI、动画、播放页、列表、弹窗。
- `src/netease.rs` / `src/libnetease.rs` / `vendor/libnetease/`：网易云 API 与 C 封装。
- `src/media.rs`：Windows SMTC + 任务栏缩略图/进度（独立线程 + 原子命令）+ 剪贴板文本。
- `src/memory.rs`：working set / private 统计与 `EmptyWorkingSet`。
- `src/auth.rs`、`src/state.rs`、`src/logger.rs`（每次启动新建 `logs/log<时间>.log`）、`src/paths.rs`、`src/secure_store.rs`、`src/home_cache.rs`。
- `assets/icons/`、`assets/wave.svg`、`assets/icon.png`。
- `Cargo.toml`、`build.rs`、`.github/workflows/build.yml`。
- `CHANGELOG.md`、`README.md`。

## 构建/发布

- **只使用 GitHub Actions**（`.github/workflows/build.yml`），不在本地或 `/tmp` 做发布构建，不再手动 `gh release create`，也不再通过取消 tag workflow 来保护手工资产。
- push `main`：自动运行 `cargo fmt --all -- --check`、`cargo test --locked`、Windows MSVC release 构建，并上传 Actions artifact；不发布、不提升版本号。
- 迭代构建的应用 footer 显示 `0.4.7+<short hash>`，产物名为 `Decro.Slint_<version>-<hash>_portable_x64.zip`，用 hash 区分每次提交。
- 只有积累到值得发布时才提升 `Cargo.toml` 版本：把 `CHANGELOG.md` 的 `Unreleased` 改成新版本号段，push `main`，再推送 `vX.Y.Z-slint` tag。
- push tag：同样先格式检查、测试、构建；校验 tag 与 `Cargo.toml` 版本一致后，自动发布 prerelease，资产使用干净的 `Decro.Slint_<version>_portable_x64.zip`，并附带 `sha256.txt`。
- Actions 使用 Windows MSVC + 静态 CRT。
- Git 凭据由 OpenChamber 官方集成提供：`credential.https://github.com.helper = !/home/cloud/.config/openchamber/bin/git-credential-openchamber`。

## 当前待办/风险

- **最新发布为 0.4.7**：`v0.4.7-slint` 已由 GitHub Actions 自动发布并校验 SHA256（`62359a110885996de1ce015a767ab8e363f2720cfcec10368c409e36eff29e71`，`9002971` 字节，Actions run `52291977161` main / `52292836739` tag）。
- **0.4.7 待 Windows 真机验证**：重点验证 eapi 续期成功轮换并长期保持登录（日志观察 eapi host/path、`bizCodeRaw`/`bizCodeType`、新 `MUSIC_U` 轮换，超过 72 小时不失效），以及启动速度修复（`startup phase=... elapsed_ms=...` 分段日志、封面缓存后台 reconcile 可取消、设置页占用自动刷新、无变化启动不重写索引、音频缓存后台清理）；同时保留 0.4.6 清单（标题栏原生拖动与四边/四角缩放、不可播放歌曲灰显/懒探测/自动跳过上限、《轻轨列车》04:02 与跳转失败友好提示）与 0.4.5/0.4.4/0.4.3 清单。
- **0.4.6 待 Windows 真机验证**：重点验证标题栏原生拖动与四边/四角缩放（最大化不缩放、拖动后按钮不卡住）、《轻轨列车》整秒时长显示 04:02 与跳转失败友好提示、不可播放歌曲灰显/懒探测下一首移出队列/连续自动跳过上限，以及登录续期约 3 天不再掉登录（观察 `netease-refresh.txt`、`refresh`/`heartbeat` 日志与重启后仍保持登录）；同时保留 0.4.5 清单（扫码/导入与登出并发、详情/搜索返回与缓存详情播放队列、单曲循环断网连续播放、启动无音频设备后插入恢复、首页/资料库异步刷新与本地搜索、重定向白名单、换歌无封面占位与登出清理、歌词页提前关闭）与 0.4.4/0.4.3 清单。
- **Windows 播放设备跟随待真机验证**：音频线程每 750ms 比对一次系统默认输出端点 ID，切换后重建 cpal 输出流并在新设备上恢复当前曲目。日志应出现 `default output changed; reopened ...`；重点验证播放中/暂停中切换扬声器↔耳机、蓝牙设备、曲尾 3 秒内切换。无法取得端点 ID 时回退为不跟随。
- **Windows 11 任务栏**：如果系统不显示传统缩略图工具栏，任务栏上一首/播放暂停/下一首按钮不可见；进度条仍可用。已改为在 `TaskbarButtonCreated` 后注册并监听 Explorer 重启，窗口子类在事件循环中等待原生窗口就绪后安装；需真机确认悬停任务栏图标时按钮可见且点击有反应（日志 `taskbar button clicked id=`）、Explorer 重启后仍能恢复。
- **性能**：已切换 OpenGL femtovg；若仍卡顿，先确认任务管理器 GPU 占用非 0，再排查长列表（资料库/最近播放/详情/搜索）虚拟化。
- **功能差距**：应用级快捷键/命令面板、窗口大小位置持久化、单实例唤回、桌面歌词/托盘。
- Cookie jar 与服务端 Set-Cookie 续期尚未全量同步到所有直连请求。
- 真机验证清单：浅色/深色主题、任务栏按钮/进度、SMTC seek、多歌手跳转、单曲音质重载、最小化 SMTC 播放暂停。

## 新会话建议顺序

1. `git pull`，确认 0.4.7（设置页 footer 的 `0.4.7+<hash>`）真机验证结果（重点见上方 0.4.7 清单；同时确认 0.4.6/0.4.5/0.4.4/0.4.3 清单中的登录续期、启动耗时日志、窗口拖动/缩放、不可播放歌曲、音频缓冲/MMCSS、任务栏按钮、输出设备跟随等）。
2. 性能：先确认 OpenGL 是否启用，再定位具体卡顿页面。
3. 编译/测试只走 GitHub Actions（见 `AGENTS.md`），本机不保留 `target/`；发版走 tag 流程，不要本地打包或手动上传。
4. 每次改动保持：默认 OpenGL + 软件回退、便携数据目录、内存目标、中文 UI、Tauri 视觉参考。
