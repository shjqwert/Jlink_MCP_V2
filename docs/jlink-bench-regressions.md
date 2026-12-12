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
| 采集中交叉写入、失联或截止时间竞争 | 只允许同一操作者串行派发。需要记录刺激时先确认 running 且有完整帧。截止后拒绝新写入。已经派发但结果不明时保留 `EXECUTION_UNCERTAIN`，不得自动补发运动、写入、烧录或 STOP。 |
| 断开应答与进程退出不同步 | 自建 worker 收到成功应答后还要等进程正常退出，拒绝断开则保留会话。租约覆盖 DLL 清理和卸载。历史进程对照中，仅等应答有 10/10 尚存活，修复后 0/10。没有证明发生过 USB 并发访问。 |

检查 [采集状态机](../crates/jlink-worker/src/hss.rs)、[Worker 生命周期](../crates/jlink-worker/src/runtime.rs) 和 [客户端](../crates/jlink-mcp/src/worker_client.rs)。此前单次反向运动 6 次交叉写入全部成功，属于附加方案变更前的证据。速度模式失联后不得依赖软件停机。运动需独立安全条件和当次授权。

**断开超时仍有独立复现。** 正式集成后，无探针的 `real_worker_disconnect_handoff_without_target` 有通过也有超时。一次超时的 PID 50156 已记录 `FreeLibrary` 返回 1，Windows 进程句柄等待仍返回 258。该时点唯一线程的转储显示进程位于 `LdrShutdownProcess`，经第三方模块进入 `SleepEx`。这是一次进程退出延迟的证据，不能解释此前 USB 移除或所有超时。排查时对齐同一 PID 的 Close、FreeLibrary、等待结果和退出堆栈。两秒内未确认自建进程正常退出仍返回失败，不重发断开，不把 DLL 卸载成功当作进程已退出。

## 错误码与证据边界

- `GetSN = -3` 曾被无符号转换为 4294967293。保留有符号返回及 Connect 诊断，负值拒绝身份确认。探针移除事件早于该次 MCP 响应约 121 ms。`Connect = -257` 附近也有移除记录，不能由此断定线缆、Hub、驱动、探针或进程是根因。
- 三次 `HSS_Start = -2` 出现在同一 worker 内，随后出现零样本。当时无对应 PnP 移除记录。对齐原生调用边界、PID、时间、返回值和 Windows 事件，不靠盲目延时、清错或重试掩盖异常。
- Flash 不匹配时只做有限诊断复读，不覆盖首次失败。IAR 枚举的 `TYPE_UNSUPPORTED` 和原始地址超出设备 RAM 表是独立限制。禁止靠猜测枚举宽度、放宽全部 RAM 边界或改用通用内核配置绕过。

## 1.2.5 后续回归（2026-12-12）

- **活动文件查询**。300 秒采集中读取当前 `.partial` 返回 Windows 共享冲突 32，最终仍有 3001 条记录。快照读者只允许共享读，写入句柄仍持有写权限。不要对增长中的文件直接执行孤立前缀恢复，否则可能误报 `aborted`。按 key 查找时只共享读取已刷盘的固定头，快照仍保持不可变。文件占用返回 `OPERATION_CONFLICT`，不推断目标执行结果。活动期间用 status 看进度，query 可读其他已发布录波。当前录波等终态再查，不重放 start、写入或控制。按 ID 和 key 都要覆盖占用、发布及孤立前缀恢复。
- **IAR 枚举**。旧索引跳过 `DW_TAG_enumeration_type`。仅当明确引用的有符号或无符号整数与枚举等宽时允许数值读取和 HSS。禁止根据枚举常量猜宽度，禁止复用读取计划写枚举或包含枚举的结构体。IMG-S1 的 `gstHfpMotor.enPhase` 位于 `0x200060E8`，宽 1 字节。IMG-O1-580 的 `gastHfpPredriverFault[1]` 为 24 字节，其中 `enReadResult` 为 1 字节。这些地址和宽度只适用于当次 ELF。
- **原始地址 HSS**。6.98a 按 Z20K146M 名称离线查询只返回与 JLinkDevices.xml WorkRAM 相同的 16 KiB，和是否运行中附加无关。SMO SDK 的 `Z20K146M.h` 中 SRAMU 及 `Z20K146M_sram.icf` 确认范围为 `0x20000000..=0x2001FFFF`。仅该型号且仅此单一 16 KiB 表形态在原始地址 HSS 读取时使用 SRAMU 边界，仍须通过 profile 和完整范围校验。不可推广到其他器件、普通写入或烧录。

主机回归使用 `JLINK_TEST_IMAGES` 指向包含 IMG-S1 和 IMG-O1-580 的归档目录，运行 `cargo test -p jlink-mcp --lib iar_bench_ -- --ignored`。设置 `JLINK_MCP_T_P2_PRG_DLL` 为已核验的 6.98a 路径、`JLINK_MCP_T_P2_PRG_DEVICE` 为 Z20K146M 后，运行 `cargo test -p jlink-worker --lib frozen_dll_reports_non_empty_device_flash_regions -- --ignored`，只查设备库。以上均不验证探针实际采样。实机另需授权，在禁止输出时对照符号和原始地址的静态录波，核对活动查询、终态及文件可读性。

## 验证入口

已有构建授权时先运行受影响测试，如 `cargo test -p jlink-worker -p jlink-mcp --lib`。重点检查 `z20k146m_uses_core_only_for_running_attach`、`disconnect_waits_for_exit_and_keeps_only_rejected_sessions`、HSS 终态和禁止重放测试。需要匹配的 6.98a DLL 时，设置 `JLINK_MCP_T_P3_ABI_DLL` 后单独运行以下测试。它读取设备数据库，探针与目标调用使用替身。

```powershell
cargo test -p jlink-worker --lib z20k146m_program_handoff -- --ignored --nocapture
```

不要批量执行 ignored 测试，其中包含真实硬件操作。本机原始记录保存在 Git 忽略的 `validation/evidence/` 下，可按 `2026-12-12-hss-offline-analysis.md`、`2026-12-12-link-motion`、`2026-12-12-link-diagnostics`、`2026-12-12-link-ab` 和 `2026-12-12-isolated-attach` 查阅。新克隆可能没有这些文件。不要把旧实验补丁再次应用到正式源码。
