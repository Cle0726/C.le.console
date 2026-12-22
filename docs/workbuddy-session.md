# WorkBuddy 登录维护

## 账号来源

| 登录方式 | 谁负责续期 | 到期后的处理 |
| --- | --- | --- |
| 在 C.le 添加账号并完成网页授权 | C.le | 后台在到期前两分钟内尝试续期。使用时已过期则按需续期 |
| 从本机导入，或通过切换账号写入桌面端 | WorkBuddy 桌面端 | 优先读取同一用户、同一企业和同一区域的桌面登录。读不到时提示更新桌面登录 |
| 文件、手动令牌、旧版来源不明的记录 | 原授权客户端 | 有效期内继续使用。若要由 C.le 自动续期，请在控制台独立授权一次 |

已经被服务端撤销的授权需要重新登录。请避免将一份登录备份用于多个可自动续期的客户端。向 CodeBuddy CN 同步时只传递访问凭证，跳过已有独立续期凭证的账号。

## 常见情况

- 国内版对话请求走官方桌面端域名 `https://www.workbuddy.cn`（`X-Domain: www.workbuddy.cn`、`X-Product: SaaS`），登录、刷新与对话链路统一携带 5.13.x 官方桌面端身份头、OTel trace 头以及 Windows Turing `X-Device-Token`（无本地 WorkBuddy 时按官方语义降级发送 `X-Device-Token-Error: TURING_UNAVAILABLE`）。
- 查额度失败会保留上次结果。单次额度接口 401 不会使账号退出。
- 控制台后台保活会跳过与本地 WorkBuddy 桌面端或 CodeBuddy CN 共用同一 `refresh_token` 的账号，且 CodeBuddy CN 与 WorkBuddy 双向同步不再复制 `refresh_token` 或覆盖独立控制台授权。
- 对话收到明确的凭证失效响应时，代理最多重试一次。网关返回的 HTML、空白 401、请求参数错误和模型输入长度超限不会触发续期。旧请求返回时若凭证已经变更，则使用最新登录。刚续期的一分钟内再次被拒绝，会暂缓重试。
- 续期失败时，明确的授权撤销会暂停后续请求。临时网络错误会短暂退避。新登录不受旧凭证的退避影响。
- 账号切换、桌面登录同步与续期发生冲突时，优先保留更新的凭证。此时可稍后再试一次。
- 登录版本标记只在本机代理与控制台之间传递，不会写入上游对话请求。

## 离线验证

从仓库根目录执行。先按项目构建说明准备平台配套程序并安装前端依赖。测试使用新建的临时目录，需要真实账号的测试保持关闭。

```sh
export CLE_CONSOLE_DATA_DIR="$(mktemp -d /tmp/workbuddy-management-repair.XXXXXX)"
export WORKBUDDY_STORAGE_SMOKE_DIR="$CLE_CONSOLE_DATA_DIR"
cargo test --locked -p cle-console --lib -- workbuddy credential_store account_singleflight provider_token_keeper
cargo test --locked -p cle-console --lib isolated_workbuddy_import_export_roundtrip -- --ignored
(cd sidecars/cle-cliproxy && go test -count=1 -run TestWorkbuddy .)
npm run typecheck
node scripts/test-workbuddy-management.cjs
node scripts/test-workbuddy-oauth-ui.cjs
```

并发回归使用 16 个模拟请求验证只发起一次续期，同时覆盖延迟到达的 401、续期期间重新授权、撤销后停止重试，以及重读磁盘中的最新凭证。

弹窗测试使用临时 Chrome 配置和模拟授权结果。可用 CHROME_PATH 指定浏览器。重启测试用两个独立进程分别写入和读取国内版、国际版模拟账号，覆盖已撤销账号重新登录和旧响应晚到。

## 正式客户端验证

请在待验证的客户端中用测试账号完成一次网页授权，确认对应账号只显示一次、刷新额度后状态正常。退出并重新启动控制台，检查同一账号仍然可用，再验证一次实际业务操作。两个系统分别记录结果。离线测试和下方的临时目录测试不能替代这一步。

## 使用测试账号验证登录

macOS 维护人员可以在本机运行下列命令。测试会在默认浏览器打开官方授权页面，需要本人完成授权。请使用专用测试账号。登录后会查询三次额度并重读账号文件，检查凭证是否保持一致。测试不调用模型，也不主动兑换刷新凭证。临时目录在测试结束后自动清理。

```sh
python3 - <<'PYTHON'
import os, subprocess, tempfile
with tempfile.TemporaryDirectory(prefix="cle-wb-live-") as root:
    env = dict(os.environ, CLE_CONSOLE_DATA_DIR=root, CLE_WB_LIVE_REGION="cn")
    subprocess.run(["cargo", "test", "--locked", "-p", "cle-console", "--lib",
                    "live_workbuddy_login_reuse", "--", "--ignored"], env=env, check=True)
PYTHON
```

国际版测试将上面的区域值改为 `intl`。

## 参考

- [DSH 的凭证归属隔离](https://github.com/dingminhua/dsh-connect-workbuddy/pull/476)
- [DSH 的同会话请求合并](https://github.com/dingminhua/dsh-connect-workbuddy/pull/478)
- [WorkDaddy 的桌面登录冲突排查](https://github.com/Ghost64847/WorkDaddy/issues/23)
- [DSH 的网关拒绝与登录失效区分](https://github.com/dingminhua/dsh-connect-workbuddy/issues/316)
- [Panel 的并发刷新与读取新凭证测试](https://github.com/linguo2625469/workbuddy2api-panel/blob/main/internal/upstream/refresh_singleflight_test.go)
- [WorkDaddy 的活跃账号冲突测试](https://github.com/Ghost64847/WorkDaddy/blob/main/test/issue-23-active-account-refresh.test.js)
- [WorkBuddy Bridge 的续期失败处理](https://github.com/hanhan1223/workbuddy-bridge)
