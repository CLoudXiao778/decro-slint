# Agent 约定

## 编译与验证：只走 GitHub Actions

本机性能不足，Rust 构建默认在 GitHub Actions 上跑（`.github/workflows/build.yml`，push `main` 或手动 `workflow_dispatch`），本地不保留 `target/`。

- **不要在本地运行** `cargo build` / `cargo check` / `cargo test` / `cargo clippy` / `cargo run`。
- **允许本地运行** 不产生构建产物的检查：`cargo fmt --all -- --check`、`git diff --check`、workflow YAML 解析、脚本/文档检查。
- 需要编译验证时：提交并 push（或 push 分支后 dispatch），读 Actions 结果；失败按日志修，不要在本地复现。
- 唯一例外：本地编译必须**同时**满足两个条件，否则交给 Actions：
  1. 相比 Action 往返能节省至少一半时间；
  2. 磁盘占用小于 3 GB。
  当前全量 `target/` 约 8.9 GB，因此默认视为不满足，仅允许极小的一次性原型（例如单个 crate 的玩具验证），用完立即删除。
- 发版仍只走 tag 触发的 Actions 流程，不要在本地打包或手动上传。

## 登录/续期不变量（禁止回退）

修改登录、续期、Cookie 持久化、`src/auth.rs`、`src/libnetease.rs` 的 `login_refresh` 或 `src/cookie_policy.rs` 前，必须先读 [`docs/session-refresh.md`](docs/session-refresh.md)。这是用户多次要求彻底修复的登录续期，**不要再以“网页兜底”“能力检测”“兼容 `MUSIC_R_U`”为由改回旧方案**：

- 任何含 `MUSIC_U` 的会话（包括没有 `MUSIC_R_U` 的扫码/导入 Cookie）续期都必须走 **eapi 移动通道** `libnetease::login_refresh` → C `ne_login_refresh` → `ne_call_login_refresh_eapi()`：`POST https://interface.music.163.com/eapi/login/token/refresh`，eapi 加密路径 `/api/login/token/refresh`，payload `{"e_r":false,"header":{...}}`，iPhone 身份（`os=iPhone OS`、`osver=27.0`、`appver=9.6.20`、`channel=distribution`、UA `NeteaseMusic 9.6.20/7636 (iPhone; iOS 27.0; zh_CN)`、稳定 `deviceId` 取自 jar `deviceId`/`sDeviceId`），Cookie 由 header 条目 URL 编码拼接并保留 `MUSIC_U`/`__csrf`/`NMTID`（若有）。`MUSIC_R_U` 是续期响应才下发的结果，不是续期前提。
- **禁止**把续期改回 `/weapi/login/token/refresh`、`ne_create_weapi` 或 `ne_call_weapi`（0.4.6 生产日志 30 次尝试全部 `HTTP 200 / bizCode=400` 且不轮换 `MUSIC_U`；hana-music-api PR #147 / ADR-0007 实测 web 400、eapi 200）；禁止按 `MUSIC_R_U` 存在与否分流，禁止恢复任何“网页会话 GET 续期”/网页回退路径（0.4.5 的 `refresh path=web-session` 已被证实不会轮换认证 Cookie，已删除）。`refresh_session_cookies` 只允许用于 QR/导入缺 `__csrf` 的候选补齐，不得用于续期。
- 续期请求不得写活 jar：不得为续期调用 `ne_apply_request_strategy()` 把 jar `os` 改成 `pc` 或伪造 `NMTID`；不得让 eapi 请求带上 jar 的 `os=pc`。eapi 请求身份是临时构建的，持久 jar 的 `os=pc`/`NMTID` 保持原样。
- 续期成功必须是新 `MUSIC_U`（指纹变化且含非空 `__csrf`）；HTTP 200 但 `MUSIC_U` 未变、仅 `os`/`NMTID`/`__csrf` 变化或首次下发 `MUSIC_R_U` 都不算成功，必须记为失败并退避。`bizCode` 可能是字符串 `"200"`/`"400"` 或数字 `200`/`400`，日志必须记录 `bizCodeRaw`/`bizCodeType` 与是否轮换 `MUSIC_U`（脱敏）。
- 不得把 `Failed`/`Transient`/`Skipped`/`Kept`/未轮换 `Ok` 当作登出清凭证；只有 `NoCredentials`、独立账号检查确认失效的 `Unauthorized`，或已验证轮换后账号复核仍为 `null` 才允许 expire。DPAPI 读取/解密失败同样不得删除凭证。
- 保留续期事务：响应 `Set-Cookie` 必须由 `libnetease::login_refresh` 线程局部延迟捕获，经 `build_refresh_candidate` + `cookie_policy` 过滤合并后在 session/cookie epoch 守卫下原子提交；不得让传输层直接 apply 续期响应，不得删除 `request_epoch`/`cookie_epoch`/`session_epoch` 校验。`request_cookies` 是请求前的完整活 jar 快照，作为候选合并基底。
- 账号检查返回 `null`（心跳/窗口恢复/启动恢复）时必须调用强制续期 `refresh_session_forced` 绕过退避尝试一次（仍受 `REFRESH_LOCK`/前置条件/epoch 守卫）；普通定时/心跳继续走 6 小时间隔与 30 分钟/2 小时/6 小时退避。
- 改动必须保留并补充回归测试：`refresh_precondition`、`refresh_rotation_succeeded`、`build_refresh_candidate`、`null_account_outcome`、`classify_refresh`、`rotation_validation_matches`、`ne_login_refresh_build`（eapi host/path/IPhone 身份/加密表单/无 os=pc）、`parse_login_refresh_body`（字符串/数字 bizCode）、`refresh_backoff_blocks`（强制刷新绕过退避）、延迟捕获 guard、`classify_cookie_file` 等；禁止依赖真实网络或真实 DPAPI 的测试。
