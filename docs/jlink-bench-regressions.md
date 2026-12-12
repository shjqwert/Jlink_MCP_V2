# J-Link 台架故障与回归检查

供后续维护者在改动相关路径前查阅。按症状找到条目，先确认触发条件，再检查代码和测试是否仍能阻止同一故障。新证据应注明固件、DLL、测试范围和未验证项。历史成功记录不能代替当前设备状态检查。

2026-12-11 至 12 日基线为 1.2.4（`374f1f3`）、Windows x64、J-Link 6.98a、Z20K146M、SWD 1000 kHz。以下结论区分历史转储、隔离构建实机结果和正式源码主机测试。未确认的故障不合并归因。

## 连接后位置回初值、Watch 清空或计数异常

**保留运行现场的关键是连接前选对 DLL 设备。** 当时安装的 Z20K146M 设备脚本在 `SetupTarget` 中将 `[0x20000000, 0x20004000)` 写零。10 份历史转储都含该脚本初始化的开始和结束日志。S1 的 `.hfp_fast` 位于 `[0x20000800, 0x20002D34)`，包含 DMA 中断和电流环。Flash 校验通过仍可能存在 RAM 代码损坏。Watch 和位置变量本身在清零范围外，恢复初值的具体复位路径未证实。

| 操作 | 必须保留的行为 |
|---|---|
| 连接和断开状态下的临时验证 | 仅对完整型号 Z20K146M，内部选择 Cortex-M4。保留原型号、探针、接口、地址分类和固件身份校验。不得扩展到相似型号或要求用户把配置改成通用内核。 |
| 运行中附加失败 | 出现 SRAM 初始化报告或首次观察到非运行态即失败并关闭，不自动恢复或回退到厂商连接。日志缺少标记不能证明 RAM 未变。 |
| 独立 verify、调试和采集 | 复用当前会话，不为校验重新选择器件。地址边界仍按真实芯片检查。 |
| 显式 flash、erase | 先检查 HSS 互斥、目标配置、镜像或擦除范围和 loader RAM。首次从通用内核切换时确认在线、暂停并确认 halted、关闭、按原芯片连接一次、复核探针和目标 ID 及 halted 状态，再执行原烧录准备。切换使旧连接的验证及固件证据失效。后续失败按副作用阶段处理，不自动重放。 |

代码入口为 [DLL 网关](../crates/jlink-worker/src/gateway.rs)、[会话](../crates/jlink-worker/src/session.rs) 和 [烧录流程](../crates/jlink-worker/src/program.rs)。`ConnectionMode` 表示 DLL 设备选择，主配置仍为实际芯片。通用内核和 GetId 不能独立证明具体芯片型号。断开前若把目标留在 halted，下一次运行中附加会被拒绝。冷启动、空片及故障恢复不能套用运行中附加的验收结论。

**回归判据**。在现场确认安全且硬件禁止输出后，使用同一镜像对比单连接三次采集与三次独立连接。每次在 verify 前后和断开前对照 ELF 装载段与运行段。同步比较固件计数和主机时间，避免仅凭一次零值判断复位。地址、频率和位置基准必须按本次固件重取。复位后不得直接用逻辑位置推断机械位置。

隔离构建静态实测 4 次连接，6 次 100 Hz、8 秒采集共 4801 条，12 次 RAM 比对均与 S1 镜像的 9524 字节一致，21 段计数连续。该构建禁止写入及烧录。**正式代码新增的厂商烧录切换只做了主机模拟，尚未实机验收。** 下一次获授权后需验证暂停、切换、烧录、回读、最终状态及重新附加。不得用此前隔离测试宣称烧录或运动回归通过。

## Worker 崩溃、空采集与交叉写入

| 历史症状与依据 | 修复和回归判据 |
|---|---|
| 访问冲突 `0xC0000005`，常见偏移 `0x160DBF` | 10 份可用转储都指向 Stop 成功后再次 Read。保留块描述符，活动期有界排空，Stop 一次后禁止 Read。Stop 失败隔离网关，不再 Stop、Close 或显式卸载。无法断言 DLL 是唯一根因。 |
| Start 成功后 `completed` 但零完整帧 | 新采集零完整帧必须为 `failed / FRAME_INVALID`。历史文件保留原终态，使用前检查完整帧数。Start 失败不补 Stop。缺少独立证据时丢样和溢出保持 unknown。 |
| 6.98a 下 Start 返回负值，随后同 Worker 新采集返回成功却始终无帧 | 只在正式 Start 返回 `HSS_START_FAILED` 后限制该 Worker 的新采集。原键原请求返回已保存的终态，新键在预检与建文件前返回 `OPERATION_CONFLICT`，不消耗该键。保留正常调试和断开能力。不得自动重放、补 Stop 或自动重连。预检拒绝不触发此限制。 |
| 采集中交叉写入、失联或截止时间竞争 | 只允许同一操作者串行派发。需要记录刺激时先确认 running 且有完整帧。截止后拒绝新写入。已经派发但结果不明时保留 `EXECUTION_UNCERTAIN`，不得自动补发运动、写入、烧录或 STOP。 |
| 断开应答与进程退出不同步 | 自建 worker 收到成功应答后还要等进程正常退出，拒绝断开则保留会话。租约覆盖 DLL 清理和卸载。历史进程对照中，仅等应答有 10/10 尚存活，修复后 0/10。没有证明发生过 USB 并发访问。 |

检查 [采集状态机](../crates/jlink-worker/src/hss.rs)、[Worker 生命周期](../crates/jlink-worker/src/runtime.rs) 和 [客户端](../crates/jlink-mcp/src/worker_client.rs)。此前单次反向运动 6 次交叉写入全部成功，属于附加方案变更前的证据。速度模式失联后不得依赖软件停机。运动需独立安全条件和当次授权。

### 已应答后的进程退出延迟与复用

无探针测试中，PID 50156 已记录 `FreeLibrary` 返回 1，Windows 等待进程句柄仍返回 258。另一次 PID 6036 在应答后约 31.124 秒正常退出。两份转储的唯一线程均处于 `LdrShutdownProcess`，经第三方模块进入 `SleepEx`。这可以解释本机原有的两秒退出等待误报，不能证明所有超时同源，也不能解释 USB 移除或 HSS 启动失败。

- 仅在收到 disconnect 或 shutdown 成功应答后，对自建子进程的原句柄最多等待 40 秒。进程正常退出立即返回，超时或异常退出返回不可重试的 `WORKER_UNAVAILABLE`，保留 PID、应答标志、等待上限、实际等待和系统等待结果。禁止强杀、重发或将 DLL 卸载等同于进程退出。shutdown 的 IPC 请求限时仍为两秒。
- 连续调试尽量复用当前已授权连接。目标已断开、Worker 空闲时，重复配置同一探针、DLL 和完整型号，或只调整接口、速度和 profile，可继续复用该进程。有效探针、DLL 或型号变更时仍退出。活动连接和 HSS 的配置限制不变。需要刷新设备适配文件时显式断开，只有新 Worker 会加载新规则。
- 单独运行 `historical_exit_delay_after_ack_succeeds` 模拟 31.124 秒慢退出。选定 Worker 和 DLL 后，`real_worker_reuses_idle_process_without_target` 验证保持 PID 及换芯片退出，`real_worker_disconnect_handoff_without_target` 验证显式断开和交接。三项均需单独指定测试名并加 `-- --ignored --nocapture`，均不打开探针。

2026-12-12 本机 1.3.0 工作树、6.98a DLL 无探针对照中，连续 20 次空闲配置更新保持同一 PID，切换型号后退出。5 组共 100 轮真实 Worker 交接通过，其中 50 轮单独计时，最长一次应答后等待 31.020 秒并确认正常退出。模拟慢退出耗时 31.137 秒。该结果验证等待策略，第三方退出延迟仍然存在。

## 错误码与证据边界

### 2026-12-13 启动失败与探针内存

- 本机 6.98a x64 离线仿真中，向下层注入 -2 后，外层仍保留活动标志，下一次 Start 返回 0 却没有下发。若主机分配描述符失败也可返回 -2，但没有留下该标志。5 组可确认复用 Worker 的历史负返回后，下一次均为零帧。首次 -2 的来源仍待实测。D1 准备前的 039、040 原始采集头分别为 9 块和 10 块，各 900 帧，不能从失败分布推导通用的 9 块限制。
- `started` 表示受理。需要记录刺激时核对同一采集的 `state=running` 且 `complete_records>0`，不以固定延时替代。空读或未拼完的记录不增加计数。保留空读的计时、质量和交叉写入证据。返回 0 只检查首帧哨兵，正长度仍按完整缓冲区边界校验。
- 单次静态附加使用全新 Worker，日志记录探针最大块 408 字节，低于该 DLL 的 1024 字节常规门槛及 512 字节特例，随后 Connect 返回 -262。未验证目标镜像。这是探针报告值，与 MCU RAM 映射分开。不能据此认定存在泄漏或与 -2 同源。
- 仅当 Connect 返回 -262 且回调报告 `low on memory`，才在 Close 前尝试一次可选的最大块查询。保留原始错误。`probe_max_block_recheck_bytes` 是复查值，不能回填为 Connect 当时的值。缺少导出或返回 0 时不提供数值，短响应也可能返回 0。
- 6.98a 仿真中下层 Stop 返回失败时，公开 Stop 仍可能返回 0。获准进行资源诊断时，在启动 MCP 前设置 `JLINK_MCP_TRACE_PROBE_MEMORY=1`，在连接成功和 Stop 成功后各查询一次，正值写入 Worker 日志。默认关闭，Stop 失败后禁止查询。比较无采集对照及相同采集计划的最大块变化，单次观察不能证明资源已释放。
- 进一步离线复核本机 6.98a 默认驱动的已打开分支，Close 先清除驱动能力缓存，再派发 HSS 清理回调。模拟下层 Start 返回 -2 后，回调尝试 Stop，能力检查返回 -262，未进入 Stop 传输，三块主机缓冲区仍释放。该内部 Stop 返回值与 Connect 的低内存报错来自不同调用点。驱动关闭是否已回收探针资源未知。正常成功启动仍须在 Close 前完成一次 Stop，失败的 Start 不补 Stop。后续单独比较空闲、仅查询能力和固定计划采集，保留每轮最大块及首次异常。

回归覆盖 `controlled_start_failure_is_queryable_and_idempotent_without_partial_data`、`preflight_failure_does_not_block_later_hss`、`first_record_requires_all_bytes_and_empty_drain_preserves_write_evidence`、`connect_memory_recheck_is_scoped_and_preserves_original_error`。另用文末的 ABI 替身测试分别检查默认和开启内存诊断的路径。上述新逻辑尚未实机复测。

- `GetSN = -3` 曾被无符号转换为 4294967293。保留有符号返回及 Connect 诊断，负值拒绝身份确认。探针移除事件早于该次 MCP 响应约 121 ms。`Connect = -257` 附近也有移除记录，不能由此断定线缆、Hub、驱动、探针或进程是根因。
- 三次 `HSS_Start = -2` 出现在同一 worker 内，随后出现零样本。当时无对应 PnP 移除记录。对齐原生调用边界、PID、时间、返回值和 Windows 事件，不靠盲目延时、清错或重试掩盖异常。
- Flash 不匹配时只做有限诊断复读，不覆盖首次失败。IAR 枚举的 `TYPE_UNSUPPORTED` 和原始地址超出设备 RAM 表是独立限制。禁止靠猜测枚举宽度、放宽全部 RAM 边界或改用通用内核配置绕过。

## 1.2.5 后续回归（2026-12-12）

- **活动文件查询**。300 秒采集中读取当前 `.partial` 返回 Windows 共享冲突 32，最终仍有 3001 条记录。快照读者只允许共享读，写入句柄仍持有写权限。不要对增长中的文件直接执行孤立前缀恢复，否则可能误报 `aborted`。按 key 查找时只共享读取已刷盘的固定头，快照仍保持不可变。文件占用返回 `OPERATION_CONFLICT`，不推断目标执行结果。活动期间用 status 看进度，query 可读其他已发布录波。当前录波等终态再查，不重放 start、写入或控制。按 ID 和 key 都要覆盖占用、发布及孤立前缀恢复。
- **IAR 枚举**。旧索引跳过 `DW_TAG_enumeration_type`。仅当明确引用的有符号或无符号整数与枚举等宽时允许数值读取和 HSS。禁止根据枚举常量猜宽度，禁止复用读取计划写枚举或包含枚举的结构体。IMG-S1 的 `gstHfpMotor.enPhase` 位于 `0x200060E8`，宽 1 字节。IMG-O1-580 的 `gastHfpPredriverFault[1]` 为 24 字节，其中 `enReadResult` 为 1 字节。这些地址和宽度只适用于当次 ELF。
- **原始地址 HSS**。6.98a 按 Z20K146M 名称离线查询只返回与 JLinkDevices.xml WorkRAM 相同的 16 KiB，和是否运行中附加无关。SMO SDK 的 `Z20K146M.h` 中 SRAMU 及 `Z20K146M_sram.icf` 确认范围为 `0x20000000..=0x2001FFFF`。仅该型号且仅此单一 16 KiB 表形态在原始地址 HSS 读取时使用 SRAMU 边界，仍须通过 profile 和完整范围校验。不可推广到其他器件、普通写入或烧录。

主机回归使用 `JLINK_TEST_IMAGES` 指向包含 IMG-S1 和 IMG-O1-580 的归档目录，运行 `cargo test -p jlink-mcp --lib iar_bench_ -- --ignored`。设置 `JLINK_MCP_T_P2_PRG_DLL` 为已核验的 6.98a 路径、`JLINK_MCP_T_P2_PRG_DEVICE` 为 Z20K146M 后，运行 `cargo test -p jlink-worker --lib frozen_dll_reports_non_empty_device_flash_regions -- --ignored`，只查设备库。以上均不验证探针实际采样。实机另需授权，在禁止输出时对照符号和原始地址的静态录波，核对活动查询、终态及文件可读性。

## 1.3.0 多 MCU 适配

[内置规则](../crates/jlink-worker/src/gateway/devices.toml)仅保存 Z20K146M 的既有例外。新增设备按[设备适配配置](../INSTALL.md#设备适配配置)逐型号核实。连接和 RAM 两项独立，禁止从相近型号或 ELF 地址自动生成权限。新 Worker 加载规则，活动会话不热切换。

- 检查 `gateway::adapters` 测试，覆盖无配置、重名、错误字段、分区不匹配、跨界和 Flash 重叠。未配置的型号保持原策略。
- `z20k146m_program_handoff` 使用 6.98a 设备库和模拟探针覆盖内置 Z20K146M、测试配置 S32K144 和 STM32F103C8。核对 M4/M3 选择、错误内核在选择探针前拒绝、暂停后切回原型号及身份变化时失败。测试配置并未在用户目录或其他工程启用。
- 新型号获实机授权后，先在硬件禁止输出时验证运行计数、RAM 代码和配置保持，再核对符号与原始地址静态采样、分区边界及断开。需要验证烧录时单独取得暂停、重连和烧录授权。数据库匹配和模拟测试不能代替芯片实测。

## 工程适配复用

- 首次识别先读 `config_get`。旧 XCL 的 Default、J-Link 的 ARM7 和通用内核只作线索。IAR 多配置给出不同具体型号时，连接前必须解决冲突。显式选型保留来源差异，若出现 `configured_device_mismatch` 或 `metadata_unreadable` 则核对当前构建。回归用例 `processor_hints_never_mask_a_concrete_device_or_become_the_target` 和 `ambiguous_discovery_blocks_live_access_until_a_concrete_selection`。
- 用[连接前离线检查](../INSTALL.md#连接前离线检查)分别核对原表和实际生效的 RAM 表。适配只用于原始地址 HSS。地址拒绝时检查 `hss_ram_policy`、`hss_ram_banks` 及完整请求范围，再独立检查 profile。保留原表、空洞和 Flash 边界，已有规则不一致时禁止自动覆盖或自动重试。
- 2026-12-12 主机回归使用 11 个本机 IAR 工程和固定 6.98a 设备库。8 个直接识别，SPD1179、Z20K118N 结合当前构建补判，10 个在隔离目录通过保存、离线计划和跨进程复用。SPD1179、Z20K144MS、YTM32B1MD14 三个样例验证工程 RAM 建议生成和重新加载，未添加全局规则。IM942 与 IM942KALBLT 保留冲突，当前设备库两者均未找到。以上未连接实物，不能证明芯片可访问性或厂商包支持。
- [工程适配配置](../INSTALL.md#工程适配配置)只保留设备参数。模型根据当前构建实际使用的 ICF、LD 或 scatter 文件以及 SDK 和设备脚本分析特殊行为。外来配置须核对，尤其注意新增 RAM 和运行中附加。普通编译不重新适配，禁止把 EWP、ICF、MAP、SDK 或脚本摘要重新设为连接门槛。
- `gateway::adapters::project` 测试验证不同构建复用、缺省策略、错误型号、冲突配置、内存边界和禁止热切换。模拟连接测试覆盖内置 Z20K146M、用户级 S32K144 和工程级 STM32F103C8，后两者只在测试中启用。
- 工程规则只随新 Worker 加载。DLL、固件身份校验、原始地址白名单和烧录保护独立保留。既有适配配置不代表现场授权。

## IAR ELF 文件表未按 4 字节对齐

IAR 8.32.3 和 9.60.2 的部分 ARM `.out` 文件在重新链接后仍有程序头表和节头表偏移不能被 4 整除。Z20K118N、YTM32B1MD14、YTM32B1HA01 样本在离线符号查询和 HSS 规划阶段均可触发 `Invalid ELF program header size or alignment`。只调整两张表的位置还可能遇到 `Invalid ELF symbol table data`。

工作区的 `object` 依赖保留 `unaligned` 特性，让主机读取非对齐的文件结构。不得对原文件补齐、向下取整偏移或放宽目标内存访问规则。相同报错也可能来自损坏的文件，仍须检查表项大小和数据边界。

回归运行 `cargo test --locked -p jlink-domain --lib iar_elf`，覆盖程序头表偏移模 4 的四种结果，核对 PT_LOAD 的地址与内容，拒绝错误表项大小、截断表和越界加载段。使用真实 IAR 产物时，另用默认构建的 MCP 离线执行 `inspect.symbols` 和 `hss.plan`，对照独立工具的地址与 DWARF 类型长度。无需连接探针。

## 验证入口

已有构建授权时先运行受影响测试，如 `cargo test -p jlink-worker -p jlink-mcp --lib`。重点检查 `z20k146m_uses_core_only_for_running_attach`、`disconnect_waits_for_exit_and_keeps_only_rejected_sessions`、HSS 终态和禁止重放测试。需要匹配的 6.98a DLL 时，设置 `JLINK_MCP_T_P3_ABI_DLL` 后单独运行以下测试。它读取设备数据库，探针与目标调用使用替身。

```powershell
cargo test -p jlink-worker --lib z20k146m_program_handoff -- --ignored --nocapture
```

不要批量执行 ignored 测试，其中包含真实硬件操作。本机原始记录保存在 Git 忽略的 `validation/evidence/` 下，可按 `2026-12-12-hss-offline-analysis.md`、`2026-12-12-link-motion`、`2026-12-12-link-diagnostics`、`2026-12-12-link-ab` 和 `2026-12-12-isolated-attach` 查阅。新克隆可能没有这些文件。不要把旧实验补丁再次应用到正式源码。
