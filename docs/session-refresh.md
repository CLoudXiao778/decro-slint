# 登录续期（eapi `/api/login/token/refresh`）事实与不变量

本文是 Decro Slint 登录续期的唯一依据。修改 `src/auth.rs`、`src/libnetease.rs`（尤其 `login_refresh`）、`src/cookie_policy.rs` 或任何与登录态/凭证持久化相关的代码前必须先读本文，并遵守 `AGENTS.md` 的“登录/续期不变量（禁止回退）”。

## 背景：0.4.5 与 0.4.6 两次错误结论

- 用户日志显示，扫码登录后的 Cookie 只有 7 个名字：`MUSIC_A_T`、`MUSIC_R_T`、`MUSIC_U`、`NMTID`、`__csrf`、`os`、`sDeviceId`（没有 `MUSIC_R_U`，也没有 `MUSIC_A`）。
- 0.4.5（e76c93a）错误地认为“没有 `MUSIC_R_U` 时不能调用 token 续期”，用 `!has_cookie(before, "MUSIC_R_U")` 门控跳过 token 续期，改走 `GET https://music.163.com/` 的“网页会话续期”。该路径从不轮换认证 Cookie，日志表现为 `refresh path=web-session reason=no-music-r-u` → `web refresh skipped: no auth cookie change` → 退避；旧 Cookie 约 72 小时后服务端失效。
- 0.4.6（f355fec）正确删除了 `MUSIC_R_U` 门控与网页回退，但把续期通道写成了 **web/weapi**：`POST https://music.163.com/weapi/login/token/refresh`（`os=pc`、weapi `params/encSecKey`）。生产日志（2026-12-21 至 2026-12-28）显示 **30 次 token refresh 尝试全部失败：28 次 `HTTP 200 / code=200 / bizCode=400`（`Set-Cookie` 只有 `MUSIC_A_T/MUSIC_R_T`，无新 `MUSIC_U`）、2 次 `code=301`（会话已过期）、0 次 `refresh ok`**。会话在扫码登录后约 72 小时服务端失效，期间无一次成功续期，随后试听/每日推荐变游客，启动恢复才确认 `account=null` 并清凭证弹扫码。
- 外部真账号对照证据：
  - [campanula#14](https://github.com/campanula-music/campanula/issues/14)（2026-10-08）扫码/短信 Cookie 可续期、拿到新 `MUSIC_U` 的测试实际用的是 `hana-music-api@1.4.0` 的默认 **eapi** 通道，不是 weapi。
  - [hana-music-api#137](https://github.com/campanula-music/hana-music-api/issues/137)（2026-11-13）按网页路径把 `login_refresh` 迁到 web 后生产回归：`{code:200,bizCode:"400"}` 且不轮换 `MUSIC_U`。
  - [hana-music-api PR #147](https://github.com/campanula-music/hana-music-api/pull/147) / ADR-0007（2026-11-22，`5d31bf45`）对照实测：web 通道（含带/不带 checkToken）返回 `bizCode:"400"`、无新 `MUSIC_U`；**eapi 通道（默认 iPhone 身份）返回 `bizCode:"200"` 并通过 `Set-Cookie` 轮换新 `MUSIC_U`**，并把 `login_refresh` 锁回 eapi。
- 因此：**续期必须走 eapi，禁止回退 weapi/web；此前的“改 `ne_call_weapi` 保持 `os=pc` 即可避免 400”是误判，weapi 通道无论 `os=pc` 还是 `os=web` 都返回 400。**

## 协议事实表

| 事实 | 结论 | 依据 |
| --- | --- | --- |
| 续期接口 | `POST https://interface.music.163.com/eapi/login/token/refresh`；eapi 加密路径为 `/api/login/token/refresh`，加密前 JSON 为 `{"e_r":false,"header":{...}}`，表单为 `params=<hex>` | hana PR #147 / ADR-0007；`vendor/libnetease/src/core/request.c` `ne_login_refresh_build` |
| 请求身份与 Cookie | 临时 iPhone 身份：UA `NeteaseMusic 9.6.20/7636 (iPhone; iOS 27.0; zh_CN)`，`os=iPhone OS`、`osver=27.0`、`appver=9.6.20`、`channel=distribution`、稳定 `deviceId`（优先 jar `deviceId`，否则 `sDeviceId`）、`requestId`、`buildver`、`versioncode=140`、`mobilename=`、`resolution=1920x1080`；Cookie 头由这些 header 条目 URL 编码拼接，并保留 jar 的 `MUSIC_U`、`__csrf`、`MUSIC_A`（若有）、`NMTID`（若有），不发送 jar 的 `os=pc`/`sDeviceId`/`MUSIC_A_T`/`MUSIC_R_T` | 2026-12 取证；hana PR #147 / ADR-0007；`ne_login_refresh_build` |
| 不能改活 jar 的 `os`/`NMTID` | eapi 续期使用临时请求身份；不得在续期前调用 `ne_apply_request_strategy()` 把活 jar 的 `os` 写成 `pc` 或伪造 `NMTID`；`NMTID` 若 jar 已有则原样带上，不伪造 | 2026-12 日志根因与修复要求 |
| 扫码 Cookie 能否续期 | 能。eapi 下扫码/短信 `MUSIC_U` 都可在没有 `MUSIC_R_U` 时续期；`MUSIC_R_U` 是续期响应才下发的产物，不是前提 | campanula#14（实际 eapi）；hana PR #147；Decro 日志扫码只有 7 个 Cookie 且无 `MUSIC_R_U` |
| 续期成功的响应 | HTTP 200，`code=200`，`bizCode` 为 `"200"`（字符串）或 `200`（数字），并通过 `Set-Cookie` 下发新的 `MUSIC_U` 与新的 `__csrf`（首次续期还可能下发 `MUSIC_R_U`）。不得假设固定 180 天：外部 PR #147 观察到 eapi 续期响应 `Max-Age=2147483647`，而 Decro 日志中**未续期**的扫码会话约 72 小时即服务端失效；续期后真实绝对有效期须真机跨 72h 验证 | hana PR #147 / ADR-0007；2026-12 生产日志 |
| 续期失败的典型响应 | web/weapi：`HTTP 200 / code=200 / bizCode="400"`（或 `400`）且无新 `MUSIC_U`；无效/过期会话：`code=301` 或 `bizCode=504`/`401`，可能附带新 `NMTID`（不能把 NMTID 变化当成功） | 2026-12 生产日志；campanula#20；hana PR #147 |
| 续期成功的判定 | **必须出现新的 `MUSIC_U`**（指纹与请求前不同）且候选含非空 `__csrf`。200 但没有新 `MUSIC_U` 一律不算成功（首次 `MUSIC_R_U` 或仅 `os`/`NMTID`/`__csrf` 变化不算） | 既有审查结论；日志 `set-cookie source=refresh-token` 过滤 |
| 旧 Cookie 是否立即失效 | 外部测试显示续期后旧 Cookie 短期内仍可用（0/6.5/13/17.6 分钟），但续期成功后仍应尽快落盘新 Cookie；不要在续期失败时清凭证 | campanula#14/#20；hana PR #147 |
| 会话寿命（未续期） | Decro 多次实测：新扫码登录约 72 小时后服务端 `account=null`/`code=301`（12/18 13:26→12/21 13:34；12/25 17:58→12/28 18:00；12/21→12/25 因客户端关闭跨过 72h）。不要把 `MUSIC_U` 的 Set-Cookie Max-Age 当作实际服务端有效期 | 2026-12 生产日志 |
| 续期间隔与强制刷新 | 正常每 6 小时最多一次，失败退避 30 分钟 / 2 小时 / 6 小时；**独立账号检查返回 `account=null`（心跳或启动恢复）时必须绕过退避强制尝试一次**（仍受 `REFRESH_LOCK`、前置条件与 session/cookie epoch 守卫）；成功后重置退避并更新 marker | `src/auth.rs` `RefreshSchedule` / `refresh_session_forced` |
| 原项目 Cirro | Cirro 实际**没有任何续期实现**，不能照抄登录续期代码；只借鉴其原则：网络/请求失败不清凭证、只有确认未登录才清凭证、凭据原子落盘 | 原项目代码审查结论 |

## 实现不变量

1. **续期前置条件**（`refresh_precondition`）：会话有非空 `MUSIC_U` 且 `__csrf` 非空 → `Ready`；缺 `MUSIC_U` → `NoCredentials`（`null_account_outcome` 才可能是 `LoggedOut`）；缺 `__csrf` → `MissingCsrf`，`refresh_session_with_schedule` 记 `Failed`、退避并保留凭证。`MUSIC_R_U` 不参与判定。
2. **唯一续期通道**：`refresh_session` / `refresh_session_forced` 只调用 `tokio::task::spawn_blocking(libnetease::login_refresh)`，底层为 C 层 `ne_login_refresh()` → `ne_call_login_refresh_eapi()`；`refresh_session_cookies` 仅用于 QR 803 / 导入缺 `__csrf` 时补齐候选，它不是续期。禁止恢复 `/weapi/login/token/refresh`、`GET https://music.163.com/` 网页续期或任何 web-fallback。
3. **C 层 eapi 协议**：`ne_login_refresh` 不再调用 `ne_call_weapi`/`ne_create_weapi`，而是 `ne_call_login_refresh_eapi()`：取活 jar 快照 → 用 `ne_login_refresh_build` 构造 `https://interface.music.163.com/eapi/login/token/refresh`、URL 编码的 iPhone 身份 Cookie、eapi `params` 表单（`/api/login/token/refresh` + `header` + `e_r:false`）→ `finish_post_retry(..., NE_EAPI_REFRESH_UA)` → 严格校验顶层 `code`。不得写活 jar 的 `os=pc`/`NMTID`，不得让 eapi 请求使用 jar 的 `os=pc`。
4. **延迟捕获与事务候选**：
   - `libnetease` 用线程局部 `DEFERRED_SET_COOKIE_CAPTURE`（`DeferredSetCookieCaptureGuard`）在调用线程捕获 QR 与 `login_refresh` 的响应 `Set-Cookie` 原始行；传输层命中捕获时**不** apply 到活 C jar、**不**推进 cookie epoch。QR 803 的捕获行为保持不变。
   - `RefreshReport` 携带 `http_status` / `code` / `biz_code` / `biz_code_raw` / `biz_code_type` / `message` / `request_cookies`（请求前的**完整活 jar 快照**，作为 candidate 合并基底）/ `raw_set_cookies` / `request_epoch`（请求前 cookie epoch）。
   - `refresh_session` 收到 report 后先校验 `session_epoch` 未变且 `cookie_epoch == report.request_epoch`，否则返回 `Skipped` 且不写任何状态。
   - `build_refresh_candidate(before=request_cookies, raw_set_cookies, request_epoch, current_epoch)` 用 `cookie_policy::filter_set_cookies`（`request_authenticated=true, current_authenticated=true, login_request=true, allow_auth_delete=false`）过滤后 `merge_set_cookie_lines` 合并到本地 candidate；不触碰活 jar / Rust 镜像 / DPAPI。受保护的认证/`__csrf` 删除行会被 `auth-delete-blocked` 拦截。
5. **结果分类**（`parse_login_refresh_body` 先解析 JSON：`bizCode` 支持字符串 `"200"`/`"400"` 与数字 `200`/`400`，并保留 `bizCodeRaw`/`bizCodeType` 诊断；`classify_refresh`：`http==0/429/>=500` → `Transient`；`401`、`code==301/504`、`bizCode==504` → `Unauthorized`；`code!=200`、`bizCode==400` 或其他 bizCode → `Failed`；`code==200` 且 `bizCode` 为 `None/200/201` → `Ok`）：
   - `Ok`：`refresh_rotation_succeeded(before, candidate)` 必须为真（存在 `MUSIC_U`、其指纹与 before 不同、candidate 含非空 `__csrf`）。为假 → `note_refresh_failure("no-new-music-u")`、warn、返回 `Failed{message:"续期未返回新的 MUSIC_U"}`，不落盘、不清凭证、不 reset 退避。为真 → `commit_refreshed_cookies(state, &candidate, "refresh-ok", epoch, Some(request_epoch))`；仅 `persisted=true` 时 `mark_refresh_success()` + `reset_refresh_backoff()`；`persisted=false` 时 warn + `note_refresh_failure("persist-failed")`（仍返回 `Ok{rotated:true}`，下次退避后重试，日志明确 `persisted=false`）。成功日志包含 `rotated=true`、`persisted=...` 与脱敏 `cookie_summary(&candidate)`。
   - `Failed`：不回退网页/weapi、不 apply 任何响应 `Set-Cookie` 到活 jar；日志记录 `bizCodeRaw`/`bizCodeType`/`rotated`。若 `raw_set_cookies` 构造的 candidate 满足 `refresh_rotation_succeeded`（新 `MUSIC_U` 且含非空 `__csrf`），用 `fetch_account_quiet(state, &candidate)` 校验：有效且与 `state.account()`（若有）同一 `user_id` → `commit_refreshed_cookies(..., "refresh-rejected-rotation", epoch, Some(request_epoch))` 持久化，`note_refresh_failure("rejected-rotation-kept")`，返回 `Kept{account, message}`（不能返回 `Failed`，否则 `account=null` 时会被清）；否则 `note_refresh_failure("rejected")`，返回 `Failed{code, biz_code, message}`。捕获未写活 jar，无副作用、无需回滚。
   - `Unauthorized`：不回滚（捕获未写入）。独立 `fetch_account(state, &request_cookies)`：`Ok(Some(account))` → 保存账号缓存、`note_refresh_failure("unauthorized-kept")`、返回 `Kept`；`Ok(None)` → `expire_if_current(state, epoch)` 后返回 `Unauthorized`；`Err` → `note_refresh_failure("unauthorized-check-error")` 返回 `Transient`。保留 session_epoch / `SESSION_EXPIRED` 守卫。
   - `Transient` / transport / `spawn_blocking` 线程错误：`note_refresh_failure(...)` 后返回 `Transient`，不写 jar 或凭证。
6. **`null_account_outcome`**：`Failed` / `Transient` / `Skipped` / `Kept` / `Ok{rotated:false}` → `Offline`（保留凭证，按退避重试）；`NoCredentials` / `Unauthorized` / `Ok{rotated:true}` → `LoggedOut`。`refresh_after_null_account` 对 `Failed` 只 warn 保留凭证并等待退避，不再 expire。
7. **续期后的账号复核**（`verify_account_after_refresh`，启动 restore 的 `Ok` 分支与 `refresh_after_null_account` 共用）：最多 3 次，间隔 350ms / 500ms，每次读取 `current_cookies(state)` 的最新 jar；`Err` 与 `Ok(None)` 都重试。只有 3 次全部无错误且仍 `Ok(None)` 才允许 expire；只要出现过 `Err` 且没有拿到有效账号就返回 `Err`，调用方按 `Offline` 保留凭证。
8. **刷新 marker**：`netease-refresh.txt` 只记录最近一次登录、导入或已验证续期成功（`persisted=true`）的时间（`mark_refresh_success`）。`refresh_session` 不再在开始时写 marker；失败只走内存 `REFRESH_FAILURES` / `REFRESH_BACKOFF_UNTIL`。重启后允许按旧 marker 立即重试一次，这是期望行为。6 小时间隔常量与 30 分钟/2 小时/6 小时退避步进保持不变。
9. **账号为 null 时强制续期**：`refresh_after_null_account`（心跳/窗口恢复）与启动 restore 的 `account=null` 分支调用 `refresh_session_forced`（`RefreshSchedule::ForcedAfterNullAccount`），**绕过退避**强制尝试一次，仍受 `REFRESH_LOCK`（try_lock）、`refresh_precondition`、session epoch 与 cookie epoch 守卫。普通 6h/心跳路径 `refresh_if_due` 仍走 `RefreshSchedule::Scheduled` 遵守退避与 6h 间隔。失败仍按原分类保留凭证/退避；成功冲刷 marker 与退避。
10. **DPAPI 读取保护**：`load_cookies` 返回 `SavedCookiesOutcome`（`classify_cookie_file` 纯分类）：仅文件不存在、空文件、空明文是 `Empty`（干净未登录，可清理）；读取/解密/UTF-8 失败是 `Unreadable`，`auth_status` 记录 warn 并返回 `SessionStatus::Offline(load_cached_account())`，不得删除 `netease-auth.bin`、`account.json` 或 C jar，也不写会话状态。
11. **退出落盘**：`main.rs` 在 `ui.run()` 返回后的统一退出路径调用 `auth::persist_live_cookies()`；`logout`/`expire` 已通过 `persistence_allowed=false`、cookie epoch 推进与 `SESSION_EXPIRED` 阻断，不会写回旧 Cookie。

## 禁止事项（任何改动都不得违反）

- 不得按 `MUSIC_R_U` 存在与否分流续期；`MUSIC_R_U` 不是续期前提。
- **不得把续期改回 `/weapi/login/token/refresh`、`ne_create_weapi` 或 `ne_call_weapi`；weapi/web 通道实测 `bizCode=400` 且不轮换 `MUSIC_U`。** 不得删除 eapi 请求 profile/header/加密格式或把 `os=iPhone OS` 改回 jar 的 `os=pc`；不得为续期写活 jar 的 `os`/`NMTID`。
- 删除的 `GET https://music.163.com/` 网页续期 / `refresh_web_session` / `WebRefreshError` / 网页回退不得复活；日志中不得再出现 `refresh path=web-session` 或 `refresh path=web-fallback`。`refresh_session_cookies` 仅限 QR/导入补 `__csrf`。
- 不得把 `Failed` / `Transient` / `Skipped` / `Kept` / `Ok{rotated:false}` 当作登出而清凭证；只有 `NoCredentials`、独立 `account/get` 确认 `null` 的 `Unauthorized`、或已验证轮换后 3 次复核仍 `Ok(None)` 才可 expire。
- HTTP 200 但没有新 `MUSIC_U` 不算续期成功；首次出现 `MUSIC_R_U` 或仅 `os`/`NMTID`/`__csrf` 变化也不算。
- 不得删除续期事务的线程局部延迟捕获、`RefreshReport` 的 `request_cookies` / `raw_set_cookies` / `request_epoch`、`build_refresh_candidate`、`refresh_rotation_succeeded`、`session_epoch` / `cookie_epoch == report.request_epoch` / `SESSION_EXPIRED` 守卫。
- 不得在续期失败时删除 DPAPI 文件、账号缓存或清空 C jar；不得把 DPAPI 读取失败当作未登录清理。
- 不得在 `refresh_session` 开头写刷新 marker；marker 只记成功。
- 不得让传输层直接 apply 续期响应的 `Set-Cookie` 到活 jar（必须走延迟捕获 + 本地 candidate 提交）。
- 不得删除或削弱下方回归测试，也不要添加依赖真实网络或真实 DPAPI 的测试。

## 正常日志签名

正常续期应依次出现（`target=auth`，脱敏，不含 Cookie 值）：

- `refresh start count=... names=... MUSIC_U=true MUSIC_R_U=<true|false> ... fp=[...]`（`refresh_session`）
- `refresh request protocol=eapi host=interface.music.163.com path=/eapi/login/token/refresh api_path=/api/login/token/refresh body=[header,e_r] cookie_names=[...] csrf_len=... music_u=true music_r_u=<true|false> nmtid=<true|false> device_id_source=<deviceId|sDeviceId|missing>`（`libnetease::login_refresh`）
- `refresh response http=200 code=200 bizCode=200 bizCodeRaw=<"200"|200> bizCodeType=<string|number> message=...`（`auth`，以及 libnetease 的 debug 版）
- `refresh ok rotated=true persisted=true count=... MUSIC_U=true ... fp=[...]`（成功提交后；`persisted=false` 表示只写入了内存/C jar、DPAPI 落盘失败并会退避重试）
- 账号 `null` 强制续期时可见 `refresh forced after account=null: bypassing backoff remaining=...s failures=...`

不应出现：`refresh request path=/weapi/login/token/refresh`、`protocol=weapi`、`refresh path=web-session`、`refresh path=web-fallback`、`web refresh skipped: no auth cookie change`、`refresh ok` 但 `rotated=false`。

## 回归测试清单

`src/auth.rs`：

- `qr_cookies_without_music_r_u_are_ready_for_token_refresh`：7 个扫码 Cookie（无 `MUSIC_R_U`）`refresh_precondition == Ready`。
- `refresh_precondition_requires_music_u_and_csrf`：缺 `MUSIC_U` → `NoCredentials`；缺 `__csrf` → `MissingCsrf`。
- `refresh_rotation_requires_a_new_music_u_and_csrf`：`MUSIC_U` 未变（仅 os/NMTID/__csrf/首次 `MUSIC_R_U` 变化）→ false；新 `MUSIC_U` + 新 `__csrf` + `MUSIC_R_U` → true；新 `MUSIC_U` 但缺/空 `__csrf` → false。
- `build_refresh_candidate_filters_merges_and_keeps_before_unchanged`、`build_refresh_candidate_without_set_cookie_keeps_request_jar`、`build_refresh_candidate_discards_stale_cookie_epoch_lines`：真实样式 `Set-Cookie` 过滤合并、保留其余 Cookie、认证指纹变化、受保护删除行 `auth-delete-blocked`、不修改 before。
- `null_account_keeps_session_for_inconclusive_or_rejected_refresh_results`、`null_account_logs_out_only_when_credentials_are_confirmed_dead`：`null_account_outcome` 全表语义。
- `saved_cookie_classification_protects_unreadable_credentials`：`classify_cookie_file` 区分不存在/空/有效/DPAPI 失败/编码异常/读取失败。
- `classifies_refresh_results`、`parses_and_classifies_string_and_numeric_refresh_biz_codes`：`bizCode` 字符串 `"200"`/`"400"` 与数字 `200`/`400` 解析并分类；`504` → Unauthorized。
- `forced_null_account_refresh_bypasses_backoff_but_scheduled_respects_it`：`RefreshSchedule::ForcedAfterNullAccount` 绕过退避，`Scheduled` 遵守退避。
- `rejected_refresh_rotation_requires_same_valid_account`、`refresh_backoff_grows_then_caps_at_six_hours`、`expire_result_does_not_overwrite_a_concurrent_new_login`、`refresh_commit_only_clears_expiry_for_the_same_session` 等既有回归测试保留。

`src/libnetease.rs`：

- `eapi_refresh_request_uses_interface_host_iphone_identity_and_stable_device_id`：C 层 `ne_login_refresh_build` 生成 `https://interface.music.163.com/eapi/login/token/refresh`、iPhone 身份、`e_r:false`、`header` 字段、URL 编码 Cookie（含 MUSIC_U/__csrf/NMTID、无 os=pc/sDeviceId/MUSIC_A_T）、`params` 十六进制表单。
- `eapi_refresh_request_prefers_device_id_and_omits_absent_auth_cookies`：优先 jar `deviceId`，否则 `sDeviceId`；缺失 MUSIC_A/NMTID 不伪造。
- `eapi_refresh_cookie_header_percent_encodes_values`：Cookie 值按 URL 编码。
- `parses_string_and_numeric_biz_codes_for_refresh`：字符串/数字 `bizCode` 与 `biz_code` 别名、缺失/非法 body 行为。
- `deferred_set_cookie_capture_accumulates_without_applying`：捕获累加原始行、不触发应用。
- `deferred_set_cookie_capture_guard_clears_buffer_on_drop`：guard 释放（包括提前返回）后缓冲被清空，后续请求恢复默认应用。
- `deferred_set_cookie_capture_is_inactive_without_guard`：未开启捕获时不拦截任何 Set-Cookie。
