# 登录续期（`/weapi/login/token/refresh`）事实与不变量

本文是 Decro Slint 登录续期的唯一依据。修改 `src/auth.rs`、`src/libnetease.rs`（尤其 `login_refresh`）、`src/cookie_policy.rs` 或任何与登录态/凭证持久化相关的代码前必须先读本文，并遵守 `AGENTS.md` 的“登录/续期不变量（禁止回退）”。

## 背景：0.4.5 的错误结论与本轮根因

- 用户日志显示，扫码登录后的 Cookie 只有 7 个名字：`MUSIC_A_T`、`MUSIC_R_T`、`MUSIC_U`、`NMTID`、`__csrf`、`os`、`sDeviceId`（没有 `MUSIC_R_U`，也没有 `MUSIC_A`）。
- 0.4.5（e76c93a）错误地认为“没有 `MUSIC_R_U` 时调用 `/weapi/login/token/refresh` 必然 `bizCode=400`”，于是用 `!has_cookie(before, "MUSIC_R_U")` 门控跳过 token 续期，改走 `GET https://music.163.com/` 的“网页会话续期”。该路径从不轮换认证 Cookie，日志表现为 `refresh path=web-session reason=no-music-r-u` → `web refresh skipped: no auth cookie change` → 进入退避；`refresh request` / `refresh response` / `refresh ok` 从未出现。旧 Cookie 最终过期，约 3 天后服务端 `account=null`，启动 restore 清空 DPAPI/C jar 并弹出扫码。
- 第三方真账号实测证明扫码/短信 Cookie 都可在没有 `MUSIC_R_U` 时直接调用 `/weapi/login/token/refresh` 续期。本轮彻底删除按 `MUSIC_R_U` 分流与网页续期路径，所有含 `MUSIC_U` 的会话统一走 token 续期；0.4.5 CHANGELOG 中的对应描述已加注被取代。

## 协议事实表（真账号实测）

| 事实 | 结论 | 依据 |
| --- | --- | --- |
| 续期接口 | `POST /weapi/login/token/refresh`（weapi，`csrf_token` 取自 jar 的 `__csrf`；`os=pc`，请求 Cookie 原样带上） | `vendor/libnetease/src/service/services.c` `ne_login_refresh`；campanula#14 第 4 项 |
| 扫码 Cookie 能否续期 | 能。扫码和短信登录的 `MUSIC_U` 都可以直接续期返回 200，不存在“扫码 Cookie 不能续期”的限制 | [campanula#14](https://github.com/campanula-music/campanula/issues/14)（2026-10-08 实测） |
| `MUSIC_R_U` 的角色 | **续期响应才下发**（访问 `/api/login/token/refresh`、`/eapi/login/token/refresh` 时返回），不是续期的前提；首次续期前没有它是正常的 | campanula#14 有效期表；[campanula#20](https://github.com/campanula-music/campanula/issues/20) |
| 续期成功的响应 | HTTP 200，下发新的 `MUSIC_U`（重新计算 180 天）和新的 `__csrf`；首次续期还可能下发 `MUSIC_R_U` | campanula#14 第 4 项；campanula#20 完成情况与审查补充 |
| 续期成功的判定 | **必须出现新的 `MUSIC_U`**（指纹与请求前不同）且候选含非空 `__csrf`。200 但没有新 `MUSIC_U` 一律不算成功（campanula#20 审查专门修过这个假成功） | campanula#20 补充：`14a285f` |
| 有效期 | `MUSIC_U` 15552000 秒（180 天）；`__csrf` 1296010 秒（约 15 天）；`MUSIC_R_U` 180 天；`MUSIC_A_T`/`MUSIC_R_T` 2147483647；`NMTID` 10 年 | campanula#14 第 4 项有效期表 |
| 旧 Cookie 是否立即失效 | 不会。续期后 0、6.5、13、17.6 分钟新旧 Cookie 都还能用（直到退出登录才一起失效） | campanula#14 第 4 项；campanula#20 |
| 失效/过期的表现 | 续期返回 301/504（或 401）或 `account/get` 返回 `account`/`profile` 为 `null`；无效凭据续期 301 时还可能附带一条新 `NMTID`（不能把 NMTID 变化当成续期成功） | campanula#20 留言“发现”与“新录的数据” |
| 续期间隔 | 本项目 6 小时（`REFRESH_INTERVAL_SECS`），失败退避 30 分钟 / 2 小时 / 6 小时；远短于 180 天，续期不会让旧 Cookie 立即失效 | `src/auth.rs` |
| 原项目 Cirro | Cirro 实际**没有任何续期实现**，不能照抄登录续期代码；只借鉴其原则：网络/请求失败不清凭证、只有确认未登录才清凭证、凭据原子落盘 | 原项目代码审查结论 |

## 实现不变量

1. **续期前置条件**（`refresh_precondition`）：会话有非空 `MUSIC_U` 且 `__csrf` 非空 → `Ready`；缺 `MUSIC_U` → `NoCredentials`（`null_account_outcome` 才可能是 `LoggedOut`）；缺 `__csrf` → `MissingCsrf`，`refresh_session` 记 `Failed`、退避并保留凭证。`MUSIC_R_U` 不参与判定。
2. **唯一续期通道**：`refresh_session` 只调用 `tokio::task::spawn_blocking(libnetease::login_refresh)`；`refresh_session_cookies` 仅用于 QR 803 / 导入缺 `__csrf` 时补齐候选，它不是续期。
3. **C 层协议**：`libnetease::login_refresh` 必须先 `ne_apply_request_strategy()`（写 `os=pc`；已有 `NMTID` 保留，不伪造），再取 jar 快照，然后调用 `ne_login_refresh()`；C 层走 `ne_call_weapi`（原样保留请求 Cookie 与 `os=pc`），**不得改回 `ne_create_weapi`**（它会注入 `os=ios/appver=9.0.65` 并触发 `bizCode=400`）。不要修改 C 层协议。
4. **延迟捕获与事务候选**：
   - `libnetease` 用线程局部 `DEFERRED_SET_COOKIE_CAPTURE`（`DeferredSetCookieCaptureGuard`）在调用线程捕获 QR 与 `login_refresh` 的响应 `Set-Cookie` 原始行；传输层命中捕获时**不** apply 到活 C jar、**不**推进 cookie epoch。QR 803 的捕获行为保持不变。
   - `RefreshReport` 携带 `http_status` / `code` / `biz_code` / `message` / `request_cookies`（`ne_apply_request_strategy` 后、请求前的 jar 快照）/ `raw_set_cookies` / `request_epoch`（请求前 cookie epoch）。
   - `refresh_session` 收到 report 后先校验 `session_epoch` 未变且 `cookie_epoch == report.request_epoch`，否则返回 `Skipped` 且不写任何状态。
   - `build_refresh_candidate(before=request_cookies, raw_set_cookies, request_epoch, current_epoch)` 用 `cookie_policy::filter_set_cookies`（`request_authenticated=true, current_authenticated=true, login_request=true, allow_auth_delete=false`）过滤后 `merge_set_cookie_lines` 合并到本地 candidate；不触碰活 jar / Rust 镜像 / DPAPI。受保护的认证/`__csrf` 删除行会被 `auth-delete-blocked` 拦截。
5. **结果分类**（`classify_refresh`：`http==0/429/>=500` → `Transient`；`401`、`code==301/504`、`bizCode==504` → `Unauthorized`；`code!=200`、`bizCode==400` 或其他 bizCode → `Failed`；`code==200` 且 `bizCode` 为 `None/200/201` → `Ok`）：
   - `Ok`：`refresh_rotation_succeeded(before, candidate)` 必须为真（存在 `MUSIC_U`、其指纹与 before 不同、candidate 含非空 `__csrf`）。为假 → `note_refresh_failure("no-new-music-u")`、warn、返回 `Failed{message:"续期未返回新的 MUSIC_U"}`，不落盘、不清凭证、不 reset 退避。为真 → `commit_refreshed_cookies(state, &candidate, "refresh-ok", epoch, Some(request_epoch))`；仅 `persisted=true` 时 `mark_refresh_success()` + `reset_refresh_backoff()`；`persisted=false` 时 warn + `note_refresh_failure("persist-failed")`（仍返回 `Ok{rotated:true}`，下次退避后重试，日志明确 `persisted=false`）。成功日志包含 `rotated=true`、`persisted=...` 与脱敏 `cookie_summary(&candidate)`。
   - `Failed`：不回退网页、不 apply 任何响应 `Set-Cookie` 到活 jar。若 `raw_set_cookies` 构造的 candidate 满足 `refresh_rotation_succeeded`（新 `MUSIC_U` 且含非空 `__csrf`），用 `fetch_account_quiet(state, &candidate)` 校验：有效且与 `state.account()`（若有）同一 `user_id` → `commit_refreshed_cookies(..., "refresh-rejected-rotation", epoch, Some(request_epoch))` 持久化，`note_refresh_failure("rejected-rotation-kept")`，返回 `Kept{account, message}`（不能返回 `Failed`，否则 `account=null` 时会被清）；否则 `note_refresh_failure("rejected")`，返回 `Failed{code, biz_code, message}`。捕获未写活 jar，无副作用、无需回滚。
   - `Unauthorized`：不回滚（捕获未写入）。独立 `fetch_account(state, &request_cookies)`：`Ok(Some(account))` → 保存账号缓存、`note_refresh_failure("unauthorized-kept")`、返回 `Kept`；`Ok(None)` → `expire_if_current(state, epoch)` 后返回 `Unauthorized`；`Err` → `note_refresh_failure("unauthorized-check-error")` 返回 `Transient`。保留 session_epoch / `SESSION_EXPIRED` 守卫。
   - `Transient` / transport / `spawn_blocking` 线程错误：`note_refresh_failure(...)` 后返回 `Transient`，不写 jar 或凭证。
6. **`null_account_outcome`**：`Failed` / `Transient` / `Skipped` / `Kept` / `Ok{rotated:false}` → `Offline`（保留凭证，按退避重试）；`NoCredentials` / `Unauthorized` / `Ok{rotated:true}` → `LoggedOut`。`refresh_after_null_account` 对 `Failed` 只 warn 保留凭证并等待退避，不再 expire。
7. **续期后的账号复核**（`verify_account_after_refresh`，启动 restore 的 `Ok` 分支与 `refresh_after_null_account` 共用）：最多 3 次，间隔 350ms / 500ms，每次读取 `current_cookies(state)` 的最新 jar；`Err` 与 `Ok(None)` 都重试。只有 3 次全部无错误且仍 `Ok(None)` 才允许 expire；只要出现过 `Err` 且没有拿到有效账号就返回 `Err`，调用方按 `Offline` 保留凭证。
8. **刷新 marker**：`netease-refresh.txt` 只记录最近一次登录、导入或已验证续期成功（`persisted=true`）的时间（`mark_refresh_success`）。`refresh_session` 不再在开始时写 marker；失败只走内存 `REFRESH_FAILURES` / `REFRESH_BACKOFF_UNTIL`。重启后允许按旧 marker 立即重试一次，这是期望行为。6 小时间隔常量与 30 分钟/2 小时/6 小时退避步进保持不变。
9. **DPAPI 读取保护**：`load_cookies` 返回 `SavedCookiesOutcome`（`classify_cookie_file` 纯分类）：仅文件不存在、空文件、空明文是 `Empty`（干净未登录，可清理）；读取/解密/UTF-8 失败是 `Unreadable`，`auth_status` 记录 warn 并返回 `SessionStatus::Offline(load_cached_account())`，不得删除 `netease-auth.bin`、`account.json` 或 C jar，也不写会话状态。
10. **退出落盘**：`main.rs` 在 `ui.run()` 返回后的统一退出路径调用 `auth::persist_live_cookies()`；`logout`/`expire` 已通过 `persistence_allowed=false`、cookie epoch 推进与 `SESSION_EXPIRED` 阻断，不会写回旧 Cookie。

## 禁止事项（任何改动都不得违反）

- 不得按 `MUSIC_R_U` 存在与否分流续期；`MUSIC_R_U` 不是续期前提。
- 删除的 `GET https://music.163.com/` 网页续期 / `refresh_web_session` / `WebRefreshError` / 网页回退不得复活；日志中不得再出现 `refresh path=web-session` 或 `refresh path=web-fallback`。`refresh_session_cookies` 仅限 QR/导入补 `__csrf`。
- 不得把 `Failed` / `Transient` / `Skipped` / `Kept` / `Ok{rotated:false}` 当作登出而清凭证；只有 `NoCredentials`、独立 `account/get` 确认 `null` 的 `Unauthorized`、或已验证轮换后 3 次复核仍 `Ok(None)` 才可 expire。
- HTTP 200 但没有新 `MUSIC_U` 不算续期成功；首次出现 `MUSIC_R_U` 或仅 `os`/`NMTID`/`__csrf` 变化也不算。
- `ne_login_refresh` / `login_refresh` 不得改回 `ne_create_weapi`；不要改 C 层续期协议。
- 不得删除续期事务的线程局部延迟捕获、`RefreshReport` 的 `request_cookies` / `raw_set_cookies` / `request_epoch`、`build_refresh_candidate`、`refresh_rotation_succeeded`、`session_epoch` / `cookie_epoch == report.request_epoch` / `SESSION_EXPIRED` 守卫。
- 不得在续期失败时删除 DPAPI 文件、账号缓存或清空 C jar；不得把 DPAPI 读取失败当作未登录清理。
- 不得在 `refresh_session` 开头写刷新 marker；marker 只记成功。
- 不得让传输层直接 apply 续期响应的 `Set-Cookie` 到活 jar（必须走延迟捕获 + 本地 candidate 提交）。
- 不要删除或削弱下方回归测试，也不要添加依赖真实网络或真实 DPAPI 的测试。

## 正常日志签名

正常续期应依次出现（`target=auth`，脱敏，不含 Cookie 值）：

- `refresh start count=... names=... MUSIC_U=true MUSIC_R_U=<true|false> ... fp=[...]`（`refresh_session`）
- `refresh request path=/weapi/login/token/refresh body=[csrf_token] cookie_names=[...] csrf_len=... os=pc music_r_u=<true|false>`（`libnetease::login_refresh`）
- `refresh response http=200 code=200 bizCode=201 message=...`（`auth`，以及 libnetease 的 debug 版）
- `refresh ok rotated=true persisted=true count=... MUSIC_U=true ... fp=[...]`（成功提交后；`persisted=false` 表示只写入了内存/C jar、DPAPI 落盘失败并会退避重试）

不应出现：`refresh path=web-session`、`refresh path=web-fallback`、`web refresh skipped: no auth cookie change`、`refresh ok` 但 `rotated=false`。

## 回归测试清单

`src/auth.rs`：

- `qr_cookies_without_music_r_u_are_ready_for_token_refresh`：7 个扫码 Cookie（无 `MUSIC_R_U`）`refresh_precondition == Ready`。
- `refresh_precondition_requires_music_u_and_csrf`：缺 `MUSIC_U` → `NoCredentials`；缺 `__csrf` → `MissingCsrf`。
- `refresh_rotation_requires_a_new_music_u_and_csrf`：`MUSIC_U` 未变（仅 os/NMTID/__csrf/首次 `MUSIC_R_U` 变化）→ false；新 `MUSIC_U` + 新 `__csrf` + `MUSIC_R_U` → true；新 `MUSIC_U` 但缺/空 `__csrf` → false。
- `build_refresh_candidate_filters_merges_and_keeps_before_unchanged`、`build_refresh_candidate_without_set_cookie_keeps_request_jar`、`build_refresh_candidate_discards_stale_cookie_epoch_lines`：真实样式 `Set-Cookie` 过滤合并、保留其余 Cookie、认证指纹变化、受保护删除行 `auth-delete-blocked`、不修改 before。
- `null_account_keeps_session_for_inconclusive_or_rejected_refresh_results`、`null_account_logs_out_only_when_credentials_are_confirmed_dead`：`null_account_outcome` 全表语义。
- `saved_cookie_classification_protects_unreadable_credentials`：`classify_cookie_file` 区分不存在/空/有效/DPAPI 失败/编码异常/读取失败。
- `classifies_refresh_results`、`rejected_refresh_rotation_requires_same_valid_account`、`refresh_backoff_grows_then_caps_at_six_hours`、`expire_result_does_not_overwrite_a_concurrent_new_login`、`refresh_commit_only_clears_expiry_for_the_same_session` 等既有回归测试保留。

`src/libnetease.rs`：

- `deferred_set_cookie_capture_accumulates_without_applying`：捕获累加原始行、不触发应用。
- `deferred_set_cookie_capture_guard_clears_buffer_on_drop`：guard 释放（包括提前返回）后缓冲被清空，后续请求恢复默认应用。
- `deferred_set_cookie_capture_is_inactive_without_guard`：未开启捕获时不拦截任何 Set-Cookie。
