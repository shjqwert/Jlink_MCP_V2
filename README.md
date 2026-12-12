# J-Link MCP

通过 Codex 使用 SEGGER J-Link 调试 ARM Cortex-M 目标。Windows x64 Rust 实现，以独立 Worker 隔离 J-Link DLL 和目标会话。

当前源码版本为 **1.3.1**。模型根据当前工程、链接文件和设备脚本识别适配需求。Worker 复用已保存的型号、连接和 RAM 配置，重新编译不触发工程文件指纹检查。需要特殊处理时，可按工程保存[工程适配配置](INSTALL.md#工程适配配置)，也可维护[用户级设备规则](INSTALL.md#设备适配配置)。旧工程无需迁移。仅 Z20K146M 有内置规则，其他型号默认沿用厂商连接和 DLL 设备表。

1.2.6 支持读取和采集具备明确整数底层类型且宽度一致的 IAR 枚举，修正 Z20K146M 原始地址 HSS 的 SRAMU 边界。活动录波用 `status` 查看进度，结束后用 `query` 查询。文件共享冲突返回 `OPERATION_CONFLICT`。

1.2.5 修复 HSS 停止后继续读取、零样本误报完成和 Worker 退出交接问题。Z20K146M 运行中附加与烧录分开选择设备，连接时不再自动恢复非运行态目标。验证范围见[台架故障与回归检查](docs/jlink-bench-regressions.md)。

1.2.4 离线 HSS Viewer 的桌面波形图加高至 560 px，右侧滑轨可单独调整当前高亮通道的纵向位置。

自 1.2.3 起，新 HSS 采集文件名包含 Windows 本地日期、当日序号和完整采集 ID，历史采集仍可按原有 ID 或恢复键查询。

1.2.2 的离线 HSS Viewer 支持固定纵轴、快捷键和选中通道波形置顶。

1.2.1 在初始化工程的 `.jlink-mcp` 目录时自动放入离线 HSS Viewer。

1.2.0 改进了 HSS 时序质量判定，保留全部完整记录，并提供离线 Viewer。Windows x64、J-Link 9.64 和 Z20K146MC 上已完成连接、烧录校验、读写恢复，以及 1、3、5、10 变量在 100、500、1000 Hz 请求下的采集验收。实际交付率随变量数量变化，已知源与主机时钟偏差仍由质量字段标记。

1.1.6 支持由已校验的 Flash 镜像为同一连接中的匹配符号 ELF 建立身份证据，并分别报告 HSS 源时间推导频率和主机帧到达率。

1.1.4 修复写后验证错误、Worker 超时与 HSS 清理隔离，支持中断采集有效前缀查询和导出；完善离线规划、配置更新、速率评估复用及有证据的增量构建流程。

对应功能已完成 Windows 主机门禁、J-Link 9.64 与安装匹配智芯支持包后的 6.98a 采集/中断恢复、真实 IAR 构建到烧录流程，以及 Luna 新 Codex 任务的原生插件验收。新任务只验证当前变量一致性与强身份读取，不代表重新执行请求或多轮稳定性。依赖指定 DLL 或硬件的 ignored 测试不计作默认测试通过；正式发布状态以 Releases 为准。

此前 1.1.2 在 Windows x64、Codex、SWD、Z20K146MC、J-Link 9.64 和 1 MHz 环境实测：5 秒 100 Hz 返回 600 条，5 秒 50 Hz 返回 300 条，主机约 5.04 秒而源时间约 5.98 秒，两次均正确报告 degraded 和 source_host_clock_mismatch。本次两种 DLL 版本的补测仍报告该质量限制；源/主机时间比例差异尚未定位，不能声明物理采样计时已修复。历史 V1.1.0 及原 S32K118/J-Link 6.98a 证据保留；P1-18、P0-12 根因及 JTAG 真机发布门禁仍保留原有待办。

## 安装与使用

普通用户使用预编译 ZIP，无需 Rust、MSVC C++、Windows SDK 或源码。下载入口为本仓库 [Releases](https://github.com/shjqwert/Jlink_MCP_V2/releases)；开发版本请使用明确标注的非正式构建。安装、配置与排障见 [INSTALL.md](INSTALL.md)。

Codex、兼容的 SEGGER 软件和探针所需驱动由用户自行准备。本工具不捆绑或代装 SEGGER 组件，不在安装时连接或操作目标。

| 工具 | 用途 |
|---|---|
| `jlink_target` | 工程配置、目标连接和验证 |
| `jlink_program` | 固件烧录、校验和擦除 |
| `jlink_inspect` | 符号、变量、内存和寄存器读取 |
| `jlink_write` | 变量、内存和寄存器写入 |
| `jlink_control` | 暂停、运行、复位和单指令步进 |
| `jlink_hss` | 固定时长采集、数据查询和质量证据 |

连接可能恢复 CPU 运行，故障恢复可能复位目标。操作前确保测试板和控制输出安全；调试使用的 ELF/OUT 应与板内固件对应。

## 离线 HSS Viewer（初版）

新采集文件采用 `YYYY-MM-DD_001__<capture_id>.capture` 命名，按采集开始时的 Windows 本地日期和所在存储目录分配当日序号。写入时使用同名 `.partial`，完成或恢复发布时只更换扩展名。历史文件仍可按原有采集 ID 或恢复键查询。

初始化工程的 `.jlink-mcp` 目录时，Worker 会放入 `.jlink-mcp/hss-viewer.html`，并保留已有的同名文件。用浏览器打开页面，导入本地 `.capture` 或 `.partial`。也可以直接使用仓库里的 [tools/hss-viewer.html](tools/hss-viewer.html)。单个 HTML 无外部依赖或网络请求，提供统一绘图区、记录索引和原始值查看。CRC/SHA 校验及质量状态可见，相同时间戳不去重，时间轴不自动校正。

导入时可按全文件适配一次纵轴，也可以逐通道设置每格数值和纵轴中心。变量表最右侧提供纵轴比例和放大、缩小按钮，点比例可编辑。横向缩放和全览保留纵轴设置，可见极值仍按当前横向窗口计算。超出绘图区的波形会裁剪，相应通道会标出超出方向。

拖动波形图右侧的「纵轴位置」滑块可上下移动当前高亮通道。松手后保留其位置，纵轴比例和横向窗口保持不变。桌面波形图高度为 560 px。

波形区、工具栏或变量表获得焦点后，`←` / `→` 逐条移动光标，`[` / `]` 横向缩小或放大，`Ctrl+H` 恢复横向全览。主键区和数字小键盘的 `-` / `+` 按工具栏所选范围调节纵轴。点击变量名会选中该通道，并将其可见波形置于最上层。也可以切换到已勾选通道并按同一倍率批量调节。每行的按钮单独调节该行。设置弹窗打开时保留弹窗的键盘操作。

页面分别显示主机采集窗口和源时间跨度。普通采集文件的主机窗口按请求时长标注。若有同次采集的诊断 JSON，可在“文件信息与质量证据”中关联，匹配原始载荷与计划后显示实测 Start/Stop 窗口。源时间与主机窗口存在偏差时，默认按记录序号绘图，也可切回源时间轴。

当前已验证真实 3/10 通道 DWARF 标量、旧文件和 partial 前缀。初版单文件上限 64 MiB；raw-address 通道、union 和结构体成员位域暂不绘制，会明确提示。64 位超安全整数保留精确文本。该页面尚未纳入正式安装包，不代表 HSS 时间准确性已通过。

## 源码构建

开发者需要 Windows x64、[固定的 Rust 工具链](rust-toolchain.toml)、MSVC C++ 构建工具和 Windows SDK。用户安装预编译包不需要这些依赖。

在仓库根目录执行：

```powershell
./scripts/check-workspace.ps1
cargo build --locked --release --target x86_64-pc-windows-msvc -p jlink-mcp -p jlink-worker
```

生成静态 CRT 的完整分发包：

```powershell
./scripts/build-release.ps1
```

打包脚本要求已提交且干净的 Git 检出；开发中的构建可显式传入 `-AllowDirty`，清单会记录未提交状态。输出位于 `target/distribution/`；ZIP 和 SHA-256 作为 Release 附件交付，不提交构建产物。

## 仓库范围

- `crates/`：四个 crate 的生产源码、源码内单元测试和编译必需资源。
- `plugins/`、`.agents/plugins/`：Codex 插件、使用指引和市场入口。
- `scripts/`：源码检查、构建、打包、安装和启动脚本。
- `tools/`：无需安装的离线工具，当前包含 HSS Viewer 初版。
- `.github/workflows/`：公开源码检查与预编译包构建流程。

设计资料、实验、独立集成测试、硬件验证脚本和开发上下文保留在开发者本地，不再纳入后续 Git 提交；旧历史不会改写。这些本地文件需要单独备份。

`check-workspace.ps1` 检查当前检出中存在的全部目标和测试。新克隆及公开 CI 只包含源码内单元测试；开发者保留独立测试时会执行更多用例。公开 CI 不替代完整集成、安装器、客户端或硬件回归，正式发布需要对同一发布包取得相应证据。

## 许可证

项目使用 [MIT License](LICENSE)。发布包附带第三方依赖声明；SEGGER 组件不包含在本项目的分发包中。


### HSS clock evidence

`actual_rate_millihz` uses raw source timestamp intervals; it is not a host-clock
rate measurement. When a source timestamp exceeds its host read completion plus
the Start-call mapping bound, `source_host_clock_mismatch` marks degraded timing
and disables period/runtime estimates. All raw records remain available; unknown
loss evidence stays unknown. Do not truncate or rescale records to fit a request.
The host `duration_s` interval starts after DLL Start returns. Completion elapsed
includes the final drain and Stop. The worker drains immediately available data
before Stop and never calls Read after Stop. A capture with no complete records
ends as `failed` with `FRAME_INVALID`. Historical captures keep their recorded
status, so check `complete_records` before using them. DLL/probe clock discrepancies
require separate hardware investigation and cannot be corrected by relabelling source time.

Only the named device operator may use J-Link, including reads; code delegation
does not transfer device ownership. For an authorized stimulus during HSS, use
`return_when: started`. When recording the stimulus is essential, check that
`status` still reports `running` and at least one complete record before issuing
the authorized write. A successful Start alone cannot establish data flow.
The worker rejects new interleaved writes at or beyond the capture deadline.

If HSS reports `hss_reconnect_required=true`, the current worker will reject
new captures. Use status to inspect the original capture. When safe, explicitly
disconnect and reconnect before starting a new capture with a fresh key.
Do not replay a failed start or write. See the [bench regression notes](docs/jlink-bench-regressions.md)
for probe memory diagnostics and their limits.

On Flash verification mismatch, the worker samples up to 16 bytes of the first
differing range once more after the full comparison. The diagnostic result in
`first_mismatch_recheck` never clears the original failure or repeats programming.
