# media-bridge 0.1.5 项目审计

基线为 main 的 `a508378`。本次检查以长期运行的桌面宿主为主要场景。只新增审计文档，未改变程序行为。下文源码路径相对 `crates/media-bridge/src/`，脚本及工作流路径相对仓库根目录。

## 架构和结论

平台适配层把 macOS MediaRemote、Windows GSMTC、Linux MPRIS 统一成快照。MediaBridge 轮询并补全封面和歌词，比较前后状态后广播事件。stdio、HTTP 和 WebSocket 共享 RPC 分发逻辑。音频走独立采集线程、环形缓冲和频谱分析，按需输出 PCM。macOS 另有构建期嵌入的动态库。

共享模型和 mock 后端让协议测试成本较低。风险集中在三个交界处：传输连接和后台任务的生命周期、媒体来源和封面来源、平台命令返回值和对外回执。建议先处理下列高优先级问题，再扩大常驻服务的部署范围。

## 高优先级

### 1. WebSocket 断开后后台任务仍可能常驻〔实测和静态审查〕

`ipc/http.rs:416–523` 在每条连接上独立启动事件、频谱和可选 PCM 任务。读循环结束后只丢弃一个发送端，随后等待 writer。频谱未订阅时，任务每 200 ms 醒来一次并继续持有发送端和 bridge。空订阅的事件任务也不会尝试发送，因而无法通过发送错误发现断开。

本机 mock HTTP 服务初始 subscribers 为 0。客户端订阅空列表，收到成功响应后关闭连接并退出，4 秒后服务仍报告 1。长期重连会积累任务。SSE 的过滤循环也只在尝试发送时发现下游消失，见 `ipc/http.rs:319–349`。

建议让连接持有转发任务句柄，读写任一侧结束时统一取消并等待结束，再限时排空队列。SSE 在 select 中监听发送端关闭。回归测试覆盖空订阅、默认订阅、连续重连，检查订阅数恢复基线以及后台任务退出。

### 2. 封面获取会误读媒体源、阻塞刷新并丢失结果〔静态审查〕

- `platform/linux.rs:222–223,303–333` 先把 xesam:url 放进 source.url，仅部分路径改写为 mpris:artUrl。如果本地封面已读取成功或根本没有封面，字段可能仍指向歌曲。
- `service.rs:541,589–598,839–861` 先 take 掉 artwork_raw，再用 is_none 判定是否需要下载。开启 online 编译特性时，即使已有封面也可能每轮读取音频文件或请求媒体 URL。file 分支整文件读入内存，HTTP 分支超时设为 8 秒。等待期间仍持有 apply_lock，主动刷新和控制回读也会排队。运行时 --no-online 只配置歌词，不能关闭这条路径。
- `service.rs:697,758–777,789–795` 下载结果写入旧状态，随后由 raw.now 覆盖。封面事件、当前快照和取图接口可能互相矛盾。切到无图曲目时，取图接口还可能读到上首缓存。

建议拆出 artwork_url，只有缺图且来源明确时才发起请求。按曲目和 URL 去重，限制读取量，在锁外处理，提交时核对当前曲目并先更新快照再发事件。验收应覆盖只有歌曲 URL、已有本地图片、慢响应期间切歌、换到无图曲目四种情况。

### 3. 单独订阅 PCM 可能成功但一直没有数据〔静态审查〕

`ipc/mod.rs:343–366` 只有订阅 spectrum 才会启动采集。`ipc/stdio.rs:99–117` 和 `ipc/http.rs:479–497` 的 PCM 转发只等待数据。即使启动时已加 --pcm，首次只订阅 pcm 也可能永远等不到首帧。未启用 PCM 时订阅仍可能返回成功。WebSocket 转发遇到 Lagged 也会永久退出。

建议先验证配置，pcm 或 spectrum 任一被请求都按需启动，成功后再提交订阅。落后时跳过丢失片段并继续。用模拟采集源验证独立订阅、未启用和慢消费者恢复。

### 4. HTTP 来源配置与请求授权范围不一致〔静态审查〕

`main.rs:306–316` 和 `ipc/http.rs:81–115,150–163,409–414` 默认监听回环地址并允许任意来源。普通请求先进入处理器再附加响应头，WebSocket 升级没有单独检查来源。配置 --cors off 或来源列表无法保证服务端拒绝不允许的操作。控制、媒体信息和已开启的音频流共用这个入口。默认 stdio 启动方式不开放此端口。

单宿主优先使用 stdio。需要 HTTP 时，建议默认限制来源，在执行操作和升级连接前统一检查访问权限，为控制和音频提供显式授权。测试应验证拒绝后播放器状态未变化且采集没有启动。

## 中优先级

| 问题及证据 | 建议和验收 |
|---|---|
| **正常播放误报跳变〔实测〕**。见 `service.rs:664–697`。上一轮位置加上距上次事件的时间，重复累计已播放时长，且忽略倍速。mock 每 200 ms 轮询、连续播放 6.2 秒，无控制操作仍在 14912 和 17677 ms 收到两次 playback。 | 位置和时间取自同一快照，按上一轮倍速外推。测试正常、暂停、倍速及真实 seek。 |
| **退出不及时〔实测〕**。见 `main.rs:339–348`、`ipc/stdio.rs:48–150`。Unix 先等 Ctrl+C 再等 SIGTERM。HTTP mock 单发 SIGINT 之后 1 秒仍在运行。stdio 多个发送端存活，关闭 stdin 后实测 2.003 秒退出，与超时相符。 | 并发等待两种信号，先结束生产任务再排空输出。分别验证单次信号和 EOF，确认最后一条响应完整。 |
| **回执可能高估执行结果〔静态〕**。见 `service.rs:415–429`、`platform/linux.rs:338–428`、`platform/macos.rs:848–854`。部分命令发送成功即 applied，部分 effective 来自请求参数。回读失败也保留原回执，与 README 所称的实际生效有差距。 | 区分已发送、已验证、无法确认。用接受命令但不改变状态的假播放器测试。 |
| **音频编译开关不生效〔静态〕**。见 `lib.rs:36`、`audio/mod.rs:415–434`、`main.rs:213,242`。关闭 audio 后能力列表隐藏音频，但平台后端仍编译且可按运行时配置启动。 | 对后端和启动入口统一做特性门控。无默认特性构建应验证不会启动设备。 |
| **封面缓存复用错误〔静态〕**。见 `artwork.rs:83–110`、`service.rs:712–716`。同 key 直接返回旧图，文件名仅依赖 key、MIME 和长度，HTTP 版本仅用 key 首字节。 | 以图片内容摘要区分版本，测试同曲替换同尺寸、等字节数图片及跨进程重启。 |
| **PCM 可能跳样或重复〔静态〕**。见 `audio/mod.rs:143–164,475–516`。泵先读取总写入量，再调用 tail 重新读取结束位置。如果期间发生写入，取样窗口前移，但下一轮仍从第一次计数处计算增量。 | 固定同一结束游标，显式处理覆盖。用连续递增样本在两次读取之间插入写入并验证连续性。 |
| **持续错误时轮询加速〔静态〕**。见 `service.rs:437–488`。每次错误都重设 2 秒突发窗口，持续失败时默认每 200 ms 重试并发送错误。 | 连续失败采用有上限的退避，合并相同错误，成功后恢复正常频率。 |
| **验证脚本可能误报成功〔静态〕**。见 `scripts/verify.sh:15–18,35–37,48–56`。测试汇总未保留 Cargo 退出码，两次交叉检查只判断后一次，真机步骤没有断言峰值且按名称结束 afplay。 | 单独保存各命令退出码，断言采集结果，按 PID 清理本次子进程。用首项失败、后项成功验证脚本最终仍报错。 |
| **最低 Rust 版本与发布依赖不符〔本机元数据〕**。根 Cargo.toml 声明 1.85，锁定的 lofty、lofty_attr、ogg_pager 声明 1.89。发布工作流启用了 embedded。 | 明确默认和完整功能的最低版本，加入最低版本构建任务；本次未在 1.85 上实编。 |

## 验证记录

环境为 macOS arm64、rustc 1.97.1。各配置重复运行了部分相同测试，数量不可相加作为独立用例数。

| 检查 | 结果 |
|---|---|
| cargo test --locked | 106 通过，0 失败 |
| cargo test --locked --all-features | 108 通过，0 失败 |
| cargo test --locked --no-default-features | 100 通过，0 失败 |
| cargo check --locked --all-targets --features embedded --target TARGET | x86_64-pc-windows-msvc、x86_64-unknown-linux-gnu、aarch64-unknown-linux-gnu 均通过 |
| cargo clippy --locked --all-targets --all-features | 完成，有警告，库目标 11 条 |
| cargo fmt --all -- --check | 未通过，30 个文件有格式差异 |

额外进程测试使用 mock、独立临时缓存、--no-audio 和 --no-online，HTTP 仅监听随机回环端口。未运行真实音频采集、播放器控制、外部歌词或封面下载，未在 Windows/Linux 真机运行。未做依赖公告扫描、渗透测试或完整 FFI 内存安全验证。以上优先级依据用户可见影响及常驻运行成本确定。

## 修复与回归验证

以上记录保留审计时的代码位置和测量结果。以下为同一工作区修复后的状态。测试名称均可作为 `cargo test --locked --all-features` 的过滤参数，关闭功能的专项测试请改用 `--no-default-features`。

| 编号 | 改动 | 回归验证 |
|---|---|---|
| P1-01 | 连接结束后取消转发任务并排空写队列，SSE 同时监听下游关闭 | `disconnected_streams_release_subscriptions` 连续三次 WS 重连并验证 SSE 断开 |
| P1-02 | 从平台单独传递封面 URL，在后台限量下载，按曲目和地址去重，提交前核对任务身份 | `cover_download_is_deduplicated_and_cannot_overwrite_a_new_track` 使用本机 HTTP 服务器延迟响应 |
| P1-03 | 独立 PCM 订阅启动采集，失败保留原订阅，落后后继续接收 | `pcm_only_starts_pump_and_delivers_samples`、`pcm_rejection_preserves_previous_subscription`、`lagged_pcm_receiver_resumes_at_the_live_chunk` |
| P1-04 | 请求和 WS 升级前统一检查来源及令牌，GET 仅开放规定的方法 | `rejects_before_dispatch_and_before_upgrade` 检查错误码、播放状态和订阅数 |
| P2-01 | 以同一快照的位置、时间和倍速外推 | `steady_playback_does_not_emit_seeks` 验证正常、倍速、暂停和跳变 |
| P2-02 | 并发监听退出信号，EOF 时先停止转发再排空响应 | `either_signal_stops_the_server`、`eof_flushes_the_last_rpc_reply`，原有 stdio 测试退出上限收紧到 1.5 秒 |
| P2-03 | 服务控制回执区分 accepted 和 applied，effective 取自回读 | `accepted_command_requires_a_matching_readback` 和原有控制往返测试 |
| P2-04 | 关闭 audio 时排除平台后端，禁止启动采集或创建 PCM 通道 | `no_audio_feature_never_starts_a_device` |
| P2-05 | 使用内容指纹更新文件名、事件和 HTTP 版本，取图以当前快照为准 | `same_size_replacement_survives_cache_reopen`、`changed_bytes_update_http_version_and_track_without_picture_clears_it` |
| P2-06 | 固定每批读取结束游标，覆盖后丢弃受影响的批次 | `sampled_cursor_is_stable_between_writes` |
| P2-07 | 连续错误时指数退避，合并相同错误，成功后恢复 | `repeated_errors_back_off_and_recovery_resets` |
| P2-08 | 分别保留各个命令退出码，真机模式校验峰值且只清理自己的播放器 | `bash scripts/test-verify.sh` 注入测试和第一次交叉检查的失败 |
| P2-09 | 最低版本调到 Rust 1.89，CI 增加该版本的构建和无默认功能测试 | `cargo +1.89.0 check --locked --all-targets --all-features` |

macOS arm64 上默认功能 119 项、完整功能 122 项、关闭默认功能 106 项均通过。各组有重复用例。运行 `bash scripts/verify.sh` 可复测。回归测试使用模拟采集和本地 HTTP 服务，未验证真机音频、外部播放器或远端媒体服务。

升级前请查阅 [接入说明](INTEGRATION.md) 和 [协议说明](PROTOCOL.md)。Rust 调用方如使用完整结构体字面量，需补上 BridgeConfig.artwork_online、RawNowPlaying.artwork_url 或 ControlOutcome.accepted。服务回读尚未确认时不宜自动重试切换类命令。
