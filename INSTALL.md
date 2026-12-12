# J-Link MCP V1.3.1 预编译包

本包部署 Windows x64 MCP 主程序、同版本 Worker 和 Codex 插件。**用户电脑不需要 Rust、Cargo、MSVC、Windows SDK、Git 或源代码。** 安装脚本仅需 Windows 自带的 64 位 PowerShell 5.1；不会安装其他脚本运行时。

V1.3.1 使用 Z20K146M 时请保留实际芯片型号。运行中附加要求目标已运行，独立校验沿用当前会话。首次烧录或擦除会暂停目标并切换至芯片专用连接。该切换已通过主机模拟，尚待实机验收。

V1.1.0 已验证 Windows x64 / Codex / SWD / Z20K146MC / J-Link 9.64 / 1 MHz。P1-18 已实现但未完成专项验证；原 S32K118/J-Link 6.98a 的 P0-12 根因仍未由本版关闭。JTAG、其他客户端和 ARM64 未通过本次发布门禁；正式状态以对应版本的 Release 说明为准。

## 工程适配配置

首次进入工程时先用 `jlink_target.config_get` 查看来源、冲突和诊断。IAR 的多个配置会分别提供线索。`ARM7`、`Default` 和通用 Cortex-M 内核仅保留在来源与诊断中。若出现多个具体型号、`metadata_unreadable` 或 `configured_device_mismatch`，模型核对当前 EWP 配置、实际 MAP 的 `--config`、相应 ICF 和 SDK。未解决的具体型号冲突阻止连接。已明确设置的型号优先，发现不一致时先核对再使用。不得删除后缀或借用相近芯片。

### 连接前离线检查

同版本安装目录的 `bin\jlink-worker.exe --device-report` 接收标准输入中的单个 UTF-8 JSON 对象，最多 64 KiB。它只读取本机设备库和适配规则，不选择探针、不创建会话、不写工程，不增加 MCP 工具。使用已核对的安装路径和可信 DLL 摘要，勿执行固件工程提供的程序。以下输入仅说明字段格式。

```json
{
  "device": "Example-M7",
  "project_root": "D:\\Firmware\\Example",
  "dll_path": "C:\\SEGGER\\JLink\\JLink_x64.dll",
  "dll_sha256": "<已核实的 64 位十六进制摘要>"
}
```

1. 先检查完整型号是否在设备库内。失败时查看 JSON 中的 `error`，缺失型号需核对厂商支持包。核实后在允许编辑的工程中用 `config_set` 的 `project` 作用域保存 `target.device`，仅临时使用时选 `session`。重新读取配置确认生效。
2. 比较 `native_ram`、`hss_ram_banks` 与预期读取的完整区间。`database` 表示使用原表，`adapter_applied` 表示适配生效，`native_ram_mismatch` 表示原表不符合已有规则，仍采用原表，需人工或模型复核。
3. 仅在缺少已独立确认的 RAM 时，向同一输入追加 `"confirmed_ram":[{"address":536870912,"length":8192}]`，这里的数字为示例。地址和字节长度均为无符号整数。程序保留原分区，拒绝无原表、越界、重叠及冲突规则。已覆盖时 `suggested_toml` 为空。模型核对非空建议后，在授权范围内保存到下述工程文件，不覆盖已有规则。
4. 重新运行不含 `confirmed_ram` 的检查，确认整个读取区间在同一有效 RAM 分区。另用 `config_set` 维护最小必要的 `profile.readable_ram` 白名单，更新时保留已批准的条目。用 `jlink_hss.plan` 核对类型、长度及白名单。离线计划不验证设备库和实物，设备库检查也不扩大普通读写或烧录权限。

### 工程文件与复用

普通工程和已内置的 Z20K146M 无需额外配置。需要特殊处理时，模型根据当前构建和芯片资料，在工程根目录保存一个 UTF-8 文件 `.jlink-mcp/device-adapter.toml`。以下为虚构型号，实际参数须根据当前工程确定。

```toml
[device]
name = "Example-M7"
running_attach = "generic_core"
core = "Cortex-M7"

[[device.ram]]
address = 0x20000000
length = 0x20000
```

- 每个工程指定一个完整型号。仅调整连接时省略 RAM，沿用厂商连接时省略 `running_attach` 和 `core`。多段 RAM 分别填写 `[[device.ram]]`，长度单位为字节，保留分区间空洞。下节的内核、地址边界和项目白名单限制同样适用。
- 工程配置可省略 `expected_ram`。此时 DLL 必须报告非空 RAM 表，配置须完整覆盖各原生分区，否则仍用原表。填写 `expected_ram` 时按下节的精确匹配规则执行。已有内置或用户级规则的芯片沿用其限制，工程不能覆盖冲突项。原始地址 HSS 的每次读取仍受 `profile.readable_ram` 限制。
- 新 Worker 启动时读取一次配置（最多 64 KiB），正常断开并启动新 Worker 后更新。连接前拒绝无效配置或型号冲突。配置文件随工程复制后也会生效，首次使用外来工程时须核对其型号、连接策略和内存范围。配置本身不授予硬件操作权限。
- 业务修改、调参、增删源文件或重新编译无需重新适配。更换芯片、发现内存布局或厂商脚本变化、发生适配错误或用户要求重新识别时，重新核对实际使用的链接文件、SDK 和设备脚本。工程文件无需摘要或单独授权。DLL 身份和目标固件一致性仍按原流程验证。

## 设备适配配置

默认无需创建文件。仅在确认厂商脚本会影响正在运行的固件，或已核实 DLL 上报的 WorkRAM 小于实际 SRAM 时，在用户目录创建 `%LOCALAPPDATA%\jlink-mcp\device-adapters.toml`。此文件影响当前用户的所有工程。Worker 启动时读取一次，在活动采集结束、正常断开并启动新 Worker 后生效。项目里的同名文件不会生效。

以下为虚构型号的格式示例。按实际设备核对后填写。每个完整型号使用一个 `[[device]]`，可仅配置连接或仅配置 RAM。

```toml
[[device]]
name = "Example-M7"
running_attach = "generic_core"
core = "Cortex-M7"

[[device]]
name = "Example-Split"
expected_ram = [{ address = 0x20000000, length = 0x1000 }]
ram = [
  { address = 0x20000000, length = 0x4000 },
  { address = 0x24000000, length = 0x8000 },
]
```

- `name` 与实际 `target.device` 完整匹配，忽略 ASCII 大小写，保留后缀和分隔符。禁止通配符、重名和覆盖内置 Z20K146M。文件存在但解析或校验失败时 Worker 拒绝启动，修正配置后再使用。
- 省略 `running_attach` 或设为 `device` 时使用厂商连接，不填 `core`。选用 `generic_core` 时须同时指定 `Cortex-M0`、`Cortex-M0+`、`Cortex-M3`、`Cortex-M4`、`Cortex-M7`、`Cortex-M23`、`Cortex-M33`、`Cortex-M55` 或 `Cortex-M85` 之一。DLL 必须识别两者并报告相同的非零内核类型。仍需核实厂商初始化、调试权限与多核选择条件。运行中附加失败不会自动切回厂商连接。首次烧录或擦除仍须暂停、切回真实型号并核对身份。
- `expected_ram` 填当前 DLL 报告的全部 RAM 分区，`ram` 填按芯片手册、SDK 和工程链接布局核实的完整分区，长度单位为字节。两表各最多 32 段，限于 `[0x1FFF0000, 0x40000000)`，不得重叠或跨越 Flash，修正表须完整覆盖原分区。DLL 表不匹配时保留原表。不要把分区之间的空洞、外设、别名或保留区写成 RAM。
- 该修正只影响 HSS 原始地址读取。请求仍须完整位于一段有效 RAM 和项目 `profile.readable_ram` 白名单内。ELF 中出现某地址不会自动扩大权限。普通读写、Flash 和烧录工作区不使用修正表。

## 用户自行准备

- Codex，以及可运行 `codex plugin` 的 Codex CLI。CLI 具体安装方式由用户选择；本工具不自动下载或安装 Codex，也不要求必须使用 npm 版本。
- 需要操作硬件时，自行安装兼容的 SEGGER J-Link 软件及探针所需驱动，并准备目标工程、ELF 和实际器件标识。本版本已验证的 J-Link 基线是 9.64；不能直接假定任意其他版本兼容。
- SEGGER DLL 自身需要的运行库由用户按 SEGGER 的要求准备。我们的静态 CRT 构建不改变第三方 DLL 的依赖。

本包**不包含 SEGGER DLL、驱动或安装程序**；安装器不下载、安装、升级或卸载这些组件，不连接探针、不操作目标。未准备 SEGGER 仍可安装插件、初始化 MCP、列出六工具和查询断开状态。

## 下载和安装

1. 从可信的仓库 Release 取得 `jlink-mcp-V1.3.1-windows-x64.zip` 与 `.zip.sha256`。使用 `Get-FileHash <ZIP路径> -Algorithm SHA256` 与可信发布页的值核对；同来源的可修改摘要只能帮助检错，不能独立认证发布者。本版未进行代码签名。
2. 解压完整目录，保留 `.agents`、`.codex-plugin` 等目录；不要仅复制 EXE。
3. 关闭本工具正在运行的 Codex 任务/HSS 会话。在普通权限的 64 位 PowerShell 中进入解压根目录，执行：

   ```powershell
   powershell.exe -NoLogo -NoProfile -ExecutionPolicy RemoteSigned -File .\scripts\install-codex-plugin.ps1
   ```

   `RemoteSigned` 只作用于本次子进程，不修改全局策略，也不能覆盖组织组策略。若 Windows 将从网络下载的脚本标记为阻止，先核对来源和摘要，再由用户对该包的三个 `.ps1` 文件使用文件属性“解除锁定”或 `Unblock-File`；不要关闭安全软件或绕过组织策略。
4. 安装结果应包含版本 `1.3.1`、deployment 路径和 `segger_managed: false`。打开新的 Codex 任务，确认只出现本插件固定的六工具。

安装包位于其他目录时，可以给安装器传 `-PackageDirectory <完整发布包目录>`。从源码树直接运行安装器不会编译，必须先在开发机生成包。`-SkipBuild` 为旧调用保留，但不再改变任何行为；裸 `-BinaryDirectory` 不作为发布包接受。

安装完成后不再依赖解压目录，可由用户自行移走。不要移动安装器输出的 deployment 目录。

## 首次硬件配置

安装不会创建或覆盖工程 `jlink-mcp.toml`。参照 `jlink-mcp.example.toml` 填入实际器件、ELF，以及本机 DLL 路径、文件版本和 SHA-256。示例中的占位符不能直接用于连接。

DLL 身份属于工程基线，用户级配置不能覆盖 DLL 路径/版本/哈希。复制工程到新电脑时应显式更新适用工程配置并验证，不要关闭身份检查。配置有效后，由用户显式请求验证和连接；路径缺失、版本或摘要不符按已有错误合同报告，不自动修复 SEGGER 安装。

## 安装位置、升级和回退

产品根：`%LOCALAPPDATA%\Programs\jlink-mcp`。

```text
jlink-mcp/
  current.json                        当前完整 deployment 的原子指针
  install.lock                        安装/启动互斥锁文件
  deployments/1.3.1-<16位摘要前缀>/     成套 EXE、插件、marketplace 和安装资料
  transactions/                       本机安装及恢复记录
```

每次升级使用新包执行同一安装器。旧版 MCP 或 Worker 运行时，安装器会拒绝升级并保留进程。新版本验证后切换，切换失败时恢复原本的版本指针和本插件 marketplace 来源。安装器不会自动删除旧固定路径的二进制文件。

目录名使用摘要前缀缩短路径，复用目录时仍核对完整 SHA-256。若已有目录损坏或上次安装中断，新部署增加随机后缀而不覆盖原目录；新包在独立目录中完成校验后才发布指针。超过 Windows PowerShell 5.1 路径限制的用户目录会明确拒绝，不能通过忽略包校验继续安装。

安装器只自动替换可识别的本地 `jlink-mcp-v2` marketplace；遇到已禁用插件、Git marketplace 或无法确认的既有注册会停止，避免改变用户偏好或破坏来源。用户需显式处理该状态后重试。

安装进程若被强行终止或系统断电，Codex 注册可能尚未完成；已发布的指针仍只指向完整目录。重新执行安装器完成恢复。普通失败若显示 `Recovery also failed`，保留输出和 `transactions` 记录，先修复 Codex CLI/来源目录问题再重试；不能据此认为自动回退已成功。不要手工编辑或同时替换两份 EXE。

需要回退时，关闭本工具会话，然后用保留的上一份完整发布包运行同一安装器。升级或回退都不会修改工程配置、`.jlink-mcp/captures`、其他插件或 SEGGER 文件。安装成功后会删除已确认属于本产品且不再被当前指针引用的旧 deployment；无法识别或无法访问的目录会保留并在结果中报告。路径不存在与权限不足会分别报告。

## 卸载和排障

卸载是用户显式操作：关闭相关会话，使用 `codex plugin remove jlink-mcp@jlink-mcp-v2` 移除本插件，必要时使用 `codex plugin marketplace remove jlink-mcp-v2` 移除其 marketplace。产品文件与事务记录由用户确认后自行清理；工程配置、采集数据和 SEGGER 软件不属于本工具的自动清理范围。

- `codex` 不存在：先准备支持插件命令的 CLI；安装器不会代装。
- 清单或文件摘要不符：停止，重新取得可信完整包；不要忽略错误。
- 文件锁/进程占用：关闭本工具的任务和会话后重试；遗留的空 `install.lock` 文件本身不代表仍被占用。
- 缺少 DLL、哈希不符或目标无法连接：由用户检查 SEGGER 环境及工程配置。
- 不支持的 CLI 输出/策略限制：保持原安装，提供错误与 CLI 版本，不通过修改全局配置绕过。

## 测试固件准备与失败阻断（修复分支，尚未发布）

先固定当前工程经过确认的 DLL 路径、精确版本和 SHA-256，再检查
`config_get.readiness`。`static_ready` 只代表静态配置，不代表目标连接、
固件强身份或 HSS 能力已经验证。`flash/erase` 缺少 `loader_ram` 时先补齐；
`verify` 和普通读取不应因此受阻。HSS 先规划再启动，所有选择项合计载荷
不得超过 40 字节（另加时间戳），不要通过真实启动来发现静态限制。

完整发布包增加两个离线工作流辅助脚本，不自动调用、不自动连接或烧录：

```powershell
# BuildId 应随固件改变；以下字符串只是格式示例，不应重复用于不同固件。
./scripts/new-firmware-identity.ps1 -BuildId 'project-build-unique-id' -OutputPath './identity.c'

# 替换为已经获准执行的实际原生构建程序、参数和输出文件。
./scripts/invoke-verified-build.ps1 -FilePath '<compiler.exe>' -ArgumentList @('<project>', '<rebuild-options>') -ArtifactPath '<firmware.out>'
```

身份块必须在最终 ELF 中保留并位于加载到 Flash 的只读区。IAR 使用
`__root`，GCC/Clang 的 section GC 需要链接脚本 `KEEP` 对应段；生成源码
不替代最终 ELF 检查。构建辅助脚本失败时不生成成功凭据，也不会调用
`-OnSuccess` 提供的依赖步骤；旧固件文件不会被删除。成功凭据记录输出路径
和 SHA-256，后续独立操作仍需核对文件没有改变。该脚本不是所有外部构建
命令的全局拦截器，调用者不能忽略失败后继续烧录。

Worker 失联诊断日志按探针/PID 保存于租约目录下 `diagnostics/`，每个文件
最多 32 KiB。它是有界、尽力保留的日志尾部，不证明最终原生调用或 DLL 崩溃。
HSS 的 `.start-journal` 仅记录已刷盘的启动意图边界；`aborted/unknown` 不能
解释为采样从未执行。历史 key 可查询终态，但不能隐式重新启动旧采集。

## 无人值守器件选择

连接前会检查所选 DLL 的器件数据库；未知器件返回 `CONFIG_INVALID`，包含器件名、DLL 路径和支持包建议，不打开芯片选择窗口。不同 J-Link 版本的器件支持可能不同：请为对应安装目录配置厂商支持包，并使用包内明确的器件名称。不要自动把相近名称当作同一器件；厂商连接脚本也可能初始化 RAM。
