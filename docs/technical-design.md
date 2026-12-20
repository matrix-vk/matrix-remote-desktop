# Matrix Remote Desktop 技术方案

版本 v0.1 · 对应 [产品需求 v0.2](requirements.md) · 选型与设计，待原型验证

## 1. 技术选型

首版采用**单个 Linux 服务端实例 + 内嵌 Web 管理端 + 三平台原生客户端**。客户端通过公网 HTTPS 下载，与对应实例建立 WSS 连接。实例在同一进程内完成分发、配对、状态管理和会话中继。对外 TLS 由 Caddy 或已有反向代理终止，管理端通过独立的内网入口开放。代码和协议按以下选型进入原型，首发由第 8 节的实测门槛决定。

| 层 | 首选 | 取舍 |
| --- | --- | --- |
| 服务端 | Rust stable、Tokio、Axum | 同一二进制包含 HTTP、WebSocket、状态与静态资源服务。一个实例使用内存会话状态和独立本地目录，部署无需数据库或消息队列。Axum 提供 WebSocket 帧、消息与写缓冲上限。 [Axum WebSocket 文档](https://docs.rs/axum/latest/axum/extract/ws/struct.WebSocketUpgrade.html) |
| Web 管理端 | TypeScript、Vite、原生 DOM | 首版为状态表、摘要、筛选与下载页。CI 将静态资源编入服务端产物；运行主机无需 Node.js。分页状态 API 每 3 秒轮询，原型确认在状态变化 10 秒内更新。 |
| 桌面客户端 | Rust、eframe/egui、wgpu | 网络、协议、状态、传输和绘制逻辑共用。使用原生多窗口显示远端屏幕，系统采集、权限和输入各有平台适配。原型先用 CPU 转换画面并上传 GPU 纹理，性能不足时优化拷贝路径。 [egui 原生多窗口](https://docs.rs/egui/latest/egui/viewport/index.html) · [egui 的 wgpu 集成](https://docs.rs/egui-wgpu/latest/egui_wgpu/) |
| 传输 | WSS、Protobuf（`prost`）、`rustls` 与平台证书验证 | TCP 443 便于单入口部署。会话信令及键鼠、画面、文件分别使用有界连接。WSS 适合先做可用的跨网中继，原型须验证 TCP 拥塞下的交互延迟。WebRTC 与 TURN 作为后续传输候选，首版协议保持独立的会话授权与媒体接口。 [RFC 6455](https://www.rfc-editor.org/rfc/rfc6455.html) · [Rust TLS 平台验证](https://docs.rs/rustls-platform-verifier/latest/rustls_platform_verifier/) · [WebRTC 连接指南](https://webrtc.org/getting-started/peer-connections) |
| 视频 | `libyuv` 像素转换、`libvpx` VP8 编解码 | 先统一为软件编码和解码，以一套线格式验证三端。每块共享屏幕独立编码，接收端以纹理绘制。原型检测软件编码的 CPU 开销，硬件编码作为后续优化。发布时保留所引依赖版本对应的许可证、专利声明和第三方通知。 [libvpx 源码与分发声明](https://chromium.googlesource.com/webm/libvpx/+/refs/heads/main/) · [libyuv](https://chromium.googlesource.com/libyuv/libyuv/+/refs/heads/main/) |

建议一个仓库包含 `server`、`web`、`desktop` 和共享 `protocol`。平台适配位于桌面客户端，Rust 可直接调用 Windows 和 Ubuntu 接口，macOS 用少量 Swift/AppKit 桥接系统入口和采集。服务端只验证信令、授权和数据边界，画面编码与解码、键鼠注入和落盘全部在客户端完成。

## 2. 服务端与管理端部署

```mermaid
flowchart LR
    D[客户端浏览器] -->|HTTPS 下载| C[Caddy 或现有反代]
    A[控制方客户端] <-->|WSS| C
    B[被控方客户端] <-->|WSS| C
    C <-->|回环公开监听| S[Matrix 服务端进程]
    M[部署者浏览器] -->|SSH 转发或受控内网入口| P[回环管理监听]
    P --> S
    S --> R[(实例身份与专属客户端包)]
```

### 2.1 发布与运行

1. 提供 Linux amd64 服务端二进制、同版本全部客户端的已构建发布资产、部署示例和校验清单。标准发布包把这些放在同一归档中，初始化过程直接使用本地资产。容器交付运行同一个程序并挂载实例数据目录。
2. 部署者分配对外 HTTPS 域名，初始化时配置 `public_base_url`、实例显示名和独立数据目录。程序以系统安全随机源生成实例 UUID 并持久化，按第 3 节生成专属客户端包。初次启动前完成产物准备，健康检查在该版本三平台发布包校验通过后才就绪。
3. 以独立低权限账户和 systemd 启动服务。公网反代只转发给公开监听。Caddy 用于管理证书和 WebSocket 转发，域名解析、防火墙和 ACME 校验由部署配置完成。使用已有反代时保留 WebSocket 升级，下载采用流式响应，代理超时需长于应用心跳。 [systemd 服务说明](https://www.freedesktop.org/software/systemd/man/latest/systemd.service.html) · [Caddy 自动 HTTPS](https://caddyserver.com/docs/automatic-https) · [Caddy 反向代理](https://caddyserver.com/docs/caddyfile/directives/reverse_proxy)
4. 部署者通过 SSH 转发打开管理页，或按部署既有方式在受控内网提供管理入口。最终用户打开同实例的公开下载页，选系统并下载。管理页复制的是该公开 HTTPS 下载链接，其包内容与管理页下载入口相同。

以下监听和路由是实现契约，端口是示例。

| 监听 | 路由 | 访问边界 |
| --- | --- | --- |
| 公开入口 `https://remote.example.org`，反代到 `127.0.0.1:8080` | `/`、`/download/`、`/downloads/{release}/{platform}/{arch}`、`/api/v1/instance`、`/ws/v1/control`、`/ws/v1/data` | 用户下载与客户端通信。实例信息只返回显示名、实例 UUID、发布版本和协议范围。公开路由树不注册管理页面和管理 API。 |
| 管理监听 `127.0.0.1:8081` | `/admin/`、`/admin/api/v1/summary`、`/admin/api/v1/clients`、`/healthz` | 默认只经本机 SSH 转发或独立的受控代理访问。首版不建产品账户，访问控制下沉到部署入口。管理页面与 API 使用相同入口，拒绝非允许 Host 和跨站访问，状态响应使用 `Cache-Control: no-store`。 |

公网反代不能转发到管理监听器。来源限流只信任已配置反代提供的地址信息，代理日志与应用日志均不应保存来源地址、请求内容或令牌。国际化错误文案由前端根据枚举渲染，避免代理或系统错误详情进入管理页。

首发可提供以下拓扑的配置模板。公开站点始终只有一个反代上游。管理访问由部署者通过 SSH 隧道打开本机转发端口的 `/admin/`。

```caddyfile
remote.example.org {
    reverse_proxy 127.0.0.1:8080
}
```

服务端配置模板保存 `public_base_url`、`public_listen`、`admin_listen`、`data_dir` 和 `display_name`。systemd 单元通过配置文件路径启动实例，实例目录仅向对应服务用户开放写权限。容器模式在主机侧保持相同隔离，管理端口只能映射到宿主机回环或配置好的管理网络。

### 2.2 实例隔离、持久化和升级

| 数据 | 保存位置和生命周期 |
| --- | --- |
| `instance.toml`、实例 UUID、当前发布指针 | 每实例独立数据目录。重启和原地升级保留身份、入口地址与下载配置。新部署时生成新 UUID；迁移已有部署时先停止旧实例并完整迁移数据，同一个 UUID 同时只对应一套运行实例。 |
| 已验证的通用资产、生成的专属包 | 保存于实例独立发布目录。以版本、平台、架构和绑定配置摘要确定生成产物。当全部包就绪后原子切换默认版本，保留上一版供回滚。发布服务只按清单查找产物。 |
| 连接、邀请、授权、中继队列、客户端状态 | 进程内存。离线状态建议最多保留 24 小时，重启后清空。重启撤销旧会话、邀请码和数据连接票据；客户端可自动重新签到。 |
| 文件与画面 | 用户选择接收的文件仅落在接收端。服务端仅有有界传输缓冲，后台接口只读取允许展示的状态投影。 |

多机部署各自创建实例 ID、数据目录与访问地址。同一主机上的多实例使用不同回环端口和数据目录，Caddy 通过独立域名路由。客户端身份、邀请、授权和流量都由本地进程产生和处理。一个实例停止或升级不影响其他实例，也没有跨实例查找或公共中继。

### 2.3 Web 状态与隐私

管理页面读取 `ClientStatus` 公开投影，字段固定为匿名编号、平台类别、客户端版本、连接状态、协助状态、是否传文件、分钟级更新时间和允许展示的错误类别。实例汇总提供连接数、会话数、收发流量等。客户端在控制连接上使用自己的实例内随机安装标识供重连识别，服务端分配独立的短展示编号。平台和版本只能落入规范字段，显示编号也不接受客户端提交的文本。

连接、邀请和传输事件通过状态机更新投影。心跳建议每 3 秒检查，超过 9 秒无响应即标离线；页面从 API 取得过期时间，到达时先显示离线或状态过期，再由下一次轮询确认，避免轮询和心跳超时叠加超过 10 秒。状态 API 分页并按更新时间和编号稳定排序。日志和指标采用同类白名单，禁止序列化内部连接、邀请、文件请求及协议消息作为诊断输出。管理员只能看到状态和下载入口，协议中无管理端订阅画面、接收文件或操纵客户端的能力。

## 3. 打包和实例绑定

### 3.1 通用构建与实例封装

项目 CI 在目标系统上构建 Windows x64、macOS arm64/x86_64、Ubuntu amd64 产物，同时生成版本、架构、最低系统、协议范围、资源散列与分发声明。项目发布使用已签名的资产清单；实例导入时使用固定的项目发布公钥校验清单和资产。Windows 客户端由发布方签名。macOS 发行方使用 Developer ID 签名、公证并给 `.app` 附票。签名私钥只在发行环境，服务端不需要它们。 [Microsoft SignTool 文档](https://learn.microsoft.com/en-us/dotnet/framework/tools/signtool-exe) · [Apple 公证与附票流程](https://developer.apple.com/documentation/security/customizing-the-notarization-workflow/)

服务端初始化和升级时，用经过校验的通用资产与实例配置组装下载包。仅封装固定清单中声明的发布文件，保留对应平台需要的文件权限、符号链接和签名资源。配置包含 `schema_version`、`instance_id`、`display_name`、`public_base_url`。这几项都属于公开信息。它们来自本机部署配置，独立于请求的 Host、代理头和管理员打开网页时使用的地址。实例名只作为文本展示，URL 只能是受支持的 HTTPS 实例入口。

两类验证各自独立。发行清单与平台签名识别客户端程序的发布方；专属包通过部署者的域名及 HTTPS 交付，客户端通过 TLS 校验域名，并用包中 UUID 检查是否连接到预期实例。UUID 是路由和隔离标识，信任来源为下载站点的 HTTPS 和部署者。专属配置不携带管理员权限、会话凭证或全局接入密钥。

### 3.2 三平台的下载安装与首次启动

| 平台 | 下载物 | 首次启动与后续使用 |
| --- | --- | --- |
| Windows 11 x64 | ZIP，内含 Authenticode 签名的 `Matrix Remote Desktop.exe`、随包依赖和同级 `instance.json` | 完整解压后双击 EXE。程序从自身实际安装路径定位同级配置，与工作目录无关。每份解压目录保持自己的绑定，匿名标识、普通设置和缓存按实例 ID 保存。程序以普通用户权限运行。 |
| macOS 15，Apple Silicon 与 Intel | 两个架构的 ZIP，内含已签名、公证且附票的 `.app` 和「启动此服务端.mrdconnect」文档 | 首次把 `.app` 放到 Applications，再双击包内启动文档。Finder 把文档交给已注册该文件类型的客户端，AppKit 读取绑定并自动连接，无需输入地址或从设置里导入。以后可继续从专属启动文档打开，或从客户端已绑定的实例列表选择。裸启动没有已选绑定时不出网。文档与 `.app` 分开，避免依赖 App Translocation 后的相邻路径。 [Apple 文档类型登记](https://developer.apple.com/documentation/bundleresources/information-property-list/cfbundledocumenttypes) · [Apple AppKit 文件打开事件](https://developer.apple.com/documentation/AppKit/NSApplicationDelegate/application%28_%3Aopen%3A%29) · [Apple DTS App Translocation 说明](https://developer.apple.com/forums/thread/724969) |
| Ubuntu 24.04 LTS amd64 | 每实例一个 `.deb`，包含校验过的 Linux 客户端、运行依赖声明、实例配置和桌面菜单项 | 用户安装后从应用菜单打开该实例入口。模板按 UUID 生成唯一包名、目录与 `.desktop` 文件，菜单用固定参数传入绑定配置路径，不通过 shell 拼装命令。安装可要求 Ubuntu 的软件安装权限，日常运行和 Portal 授权在当前桌面用户下完成。 [Debian 包格式与依赖](https://www.debian.org/doc/manuals/debian-faq/pkg-basics.en.html) · [Desktop Entry 的 Exec 规则](https://specifications.freedesktop.org/desktop-entry/latest/exec-variables.html) |

macOS 的首次操作明确是「安装应用，打开专属启动文档」，因此同一份通用 `.app` 可以对应多台服务器。下载页在对应平台按钮旁展示两步说明。此路线需在从未安装客户端的 Mac 上用浏览器下载实际 ZIP 验证 Finder 关联、公证和首次连接，不能用开发目录直接运行的结果替代。

Ubuntu 实例包可在初始化或导入版本时，用 `dpkg-deb` 从固定模板和预构建客户端资产生成。`Package` 名和安装路径只插入规范化 UUID，实例地址只写入配置文件。包不携带安装脚本、开机服务或提权逻辑。发布清单声明共享库和 Wayland 组件的实际依赖，干净 Ubuntu 环境验证安装后可直接从菜单启动。 [Debian 二进制包字段](https://www.debian.org/doc/debian-policy/ch-controlfields.html)

同机多实例的应用设置按实例 ID 分目录。Windows 从专属目录打开、macOS 从对应启动文档或已绑定列表进入、Ubuntu 从对应桌面菜单项进入。绑定不同的实例时开启独立会话上下文，禁止覆盖已有窗口的实例身份与通道权限。

### 3.3 客户端握手与故障处理

1. 客户端读取当前启动入口的绑定，校验格式与 HTTPS 地址，并展示实例名及实际域名。缺失或无效时进入提示页。
2. 使用系统信任的证书根验证服务端域名；通过 `GET /api/v1/instance` 读取 UUID 和协议范围，并与所选绑定匹配。禁止自动接受跨域跳转。实例 ID 或协议不匹配时停止。
3. 建立 WSS 控制连接，`Hello` 携带预期 UUID、应用版本、协议范围和实例内安装标识。服务端再次确认 UUID、协商协议、分配连接和展示编号。包中的 UUID 与当前 TLS 路径共同决定后续所有会话与下载。
4. 短暂网络故障只重试原地址，连接采用带抖动的退避。旧会话结束，重新签到后可重新邀请。常规证书续期保持原域名与 UUID 即可继续连接。域名变更由部署者过渡配置，或从新入口发放更新绑定的下载包。

## 4. 邀请、授权与协议

### 4.1 状态机和连接

```mermaid
stateDiagram-v2
    [*] --> Ready
    Ready --> Offered: 生成连接码和临时密码
    Offered --> Pending: 凭证通过且占用邀请
    Offered --> Ready: 取消或过期
    Pending --> Viewing: 本机同意仅查看
    Pending --> Controlling: 本机与系统同意控制
    Pending --> Closed: 拒绝或超时
    Viewing --> Controlling: 被控端本机重新授权
    Controlling --> Viewing: 撤销或失去输入权限
    Viewing --> Paused: 画面权限受限
    Controlling --> Paused: 画面权限受限
    Paused --> Viewing: 本机确认恢复共享
    Viewing --> Closed: 结束或失联
    Controlling --> Closed: 结束或失联
    Paused --> Closed: 锁屏或会话结束
    Closed --> Ready: 重新发起需新邀请
```

- **邀请**。由当前实例生成连接码和临时密码，采用需求中的随机格式、5 分钟有效期和初始限流。服务端在内存中保留短期验证数据，先限流再验证，单事务占用邀请。待确认最长 60 秒且不超出原邀请有效期；系统权限弹窗未确认时保持等待。拒绝、超时、刷新或断开撤销旧邀请。会话激活前禁止发送画面、输入和文件数据。
- **控制连接**。每端一条长期 WSS，承载签到、心跳、邀请、权限变更、键鼠、屏幕列表和文件信令。消息带协议版本、类型和序号；需要应答的请求另带请求 ID。鼠标移动允许合并，按键、点击、滚轮边界、授权和结束事件保序。用单写入任务和小型高优先队列发送，避免进程内视频或文件队列拖延控制。
- **数据连接**。会话确认后，由服务端按当前连接、角色、方向、通道类型和会话颁发短期一次性随机票据。数据 WSS 握手后首条消息提交票据，服务器消费后才允许发送。画面使用独立连接，文件上行与下行可按需各建一条连接。每端最多一条控制、一条画面和两条文件连接。同一实例内的其他连接也不得使用该会话的通道。票据、密码和会话令牌始终经 TLS 消息传递，不进入 URL 或日志。
- **授权与终止**。服务端和被控端分别检查会话、角色、权限版本和当前系统授权。控制撤销时，被控端先关本地输入闸门、丢掉排队输入并释放已注入的按下状态，再向服务端同步。结束时先停本机采集、输入与传输，后关闭所有连接；控制连接中断或许可心跳超时则撤销数据连接。正常断开 2 秒内通知对端，失联 10 秒内终止为首版目标。

### 4.2 本机确认的边界

首次确认发生在远程输入尚未开启时。会话中的再授权、文件发送与接收确认、选择保存位置、扩大共享范围，均进入本机交互流程。打开确认界面前，被控端先暂停远程输入消费，清空待注入事件并释放远程合成的按键；平台适配完成输入队列切断后再接受新的本机操作。对确认窗口和文件选择器关闭远程输入，禁止续接此前缓存的点击。无法确认切断的环境应保持暂停或降为仅查看。Windows、macOS 与 Wayland 需要用实际本机与远程事件验证这一点。安全模型假定本机操作系统和操作者可信，应用级授权门限不承担隔离整台桌面上其他已获系统权限的软件。

### 4.3 中继信任和流量限制

客户端至公网入口使用 HTTPS/WSS。采用 Caddy 前置时，Caddy 终止 TLS，并在同机回环转给服务端。自建服务端和代理属于受信部署边界，具备接触经过它们的画面、键鼠及文件数据的能力。隐私要求落实到管理端、API、日志与持久化边界。首版不承诺对服务器本身隐藏内容。若发布前提高这一要求，需选定成熟的端到端加密实现并明确本次协助如何验证对端身份。

每种通道设独立的帧大小、消息频率、内存和带宽预算。原型建议控制消息上限 64 KiB、文件数据消息上限 80 KiB（含协议开销）、画面消息上限 2 MiB。服务端在解析之前限制 WebSocket 帧和消息长度，解析后再次验证字段、枚举、方向和会话。中继队列满时先回压文件；画面过载则只保留可解码的后续画面，必要时请求关键帧。单链路带宽共享仍需做文件限速与拥塞测试。

## 5. 远程查看、控制和分屏

### 5.1 平台适配

| 平台 | 远程画面 | 键鼠控制与系统边界 |
| --- | --- | --- |
| Windows | Windows Graphics Capture，按被控方批准的 `HMONITOR` 创建 `GraphicsCaptureItem`，每屏用独立 D3D11 帧池。大小变化时先停止使用旧画面，再更新帧池和屏幕状态。 | `SendInput` 与虚拟桌面绝对坐标。区分 UI 的 DPI 逻辑尺寸与真实桌面坐标。遵守 UIPI 与系统安全桌面限制，失去普通交互桌面时暂停或结束。 [显示器采集](https://learn.microsoft.com/en-us/windows/win32/api/windows.graphics.capture.interop/nf-windows-graphics-capture-interop-igraphicscaptureiteminterop-createformonitor) · [D3D11 帧池](https://learn.microsoft.com/en-us/uwp/api/windows.graphics.capture.direct3d11captureframepool) · [SendInput](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-sendinput) · [虚拟桌面坐标](https://learn.microsoft.com/en-us/windows/win32/api/winuser/ns-winuser-mouseinput) |
| macOS | 用 ScreenCaptureKit 枚举 `SCDisplay`，按授权屏幕创建 `SCStream`，输出到编码线程。屏幕录制权限由用户在本机授予。 | 控制前单独检查辅助功能授权，用 Core Graphics 事件接口发出键鼠事件。区分 Retina 画面像素、显示区逻辑坐标和全局桌面位置。启动文档事件从 AppKit 进入共享状态机，先验证当前 GUI 框架的事件生命周期。 [ScreenCaptureKit 示例](https://developer.apple.com/documentation/screencapturekit/capturing-screen-content-in-macos) · [Apple 辅助功能权限](https://support.apple.com/en-ie/guide/mac-help/mh43185/27/mac/27) · [Core Graphics 事件接口](https://developer.apple.com/documentation/coregraphics/quartz-event-services) · [winit 的 macOS 集成](https://docs.rs/winit/latest/winit/platform/macos/index.html) |
| Ubuntu GNOME Wayland | 在会话开始时调用 XDG ScreenCast Portal 请求系统选择一块或多块物理显示器。获取获准的 PipeWire 流，只编码选定流。 | 仅查看用 ScreenCast 会话；远程控制用 RemoteDesktop Portal 联合 ScreenCast，征得键盘和指针许可。首选可用的 `ConnectToEIS` 与 `libei`，按后端提供的区域标识配对视频流与绝对指针区域。旧接口仅在当前 Portal 公开支持且实测映射正确时使用 `NotifyPointerMotionAbsolute` 等方法。查看升级到控制时，可暂停当前画面并请本机用户重新完成系统选择。无法获得有效的多屏映射时不接受对应屏幕的定位输入，并将该组合列入原型阻塞项。 [ScreenCast 流属性](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.impl.portal.ScreenCast.html) · [RemoteDesktop Portal](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.RemoteDesktop.html) · [PipeWire 流接口](https://pipewire.pages.freedesktop.org/pipewire/group__pw__stream.html) |

普通桌面以本机权限运行，不采用后台特权服务、虚拟输入驱动或绕过系统授权的方式。锁屏、切换用户、客户端退出或系统结束采集时，前端立即展示状态，按需求暂停或关闭。临时失去画面后恢复时先进入仅查看，并在需要控制时重新申请。

### 5.2 端到端画面链路

```text
被控端：采集授权屏幕 → 颜色转换和缩放 → 每屏 VP8 编码 → 画面 WSS
服务端：按会话、画面通道和订阅关系验证并有界转发
主控端：按屏幕与布局版本接收 → VP8 解码 → wgpu 纹理 → 窗口或平铺视图
```

帧消息记录屏幕 ID、布局版本、流配置版本、帧序号、尺寸、关键帧标记与编码字节。视频包仅在对应会话的画面连接上流动。编码端按使用中的分屏模式调整活跃屏幕和配置。单屏优先以 720p、20–30 fps 原型运行；同窗平铺未聚焦的屏幕可下调分辨率或帧率，独立窗口与全屏在预算内提高需求。一个会话设置总码率预算，不按屏无限叠加。指针优先用平台捕获接口内嵌至画面，平台以独立指针数据提供时，再按屏幕 ID 对齐绘制。

正常过载时优先丢弃**编码前**的陈旧原始帧。中继已编码画面若发生跳帧，则清除该屏剩余依赖帧、发出关键帧请求，并等待下一个关键帧恢复。新订阅、重新显示、尺寸变化或解码失败也从新的关键帧开始。对屏幕数量、像素尺寸、单帧大小、编解码线程与队列长度设限，避免无界排队。CPU 转换和 wgpu 上传分开测量，用实测决定是否引入平台零拷贝或硬件编解码。

### 5.3 分屏和坐标映射

1. 被控端发送 `DisplayLayout`，每个已授权显示器有会话内随机 ID、可展示的序号、画面像素尺寸、旋转方向以及用于布局的位置和逻辑尺寸。原始 OS 显示器标识及捕获句柄留在被控端。控制端订阅这些显示器，可单屏切换、按实际位置平铺或用多个原生窗口显示。Wayland 下由用户或系统合成器安排本地窗口位置。
2. 主控端为每个窗格计算实际画面边界，扣除黑边后把指针转换到画面内的归一化坐标，并发送 `{display_id, layout_epoch, x, y}`。窗格留边与控件区域不发送定位事件。被控端校验授权、布局版本与坐标范围，再将坐标映射到本地坐标系。画面与桌面相对旋转只应用一次，由平台适配明确转换发生在哪一侧。
3. Windows 将屏幕局部坐标转换成物理虚拟桌面坐标，再归一化给 `SendInput`，包括原点左侧和上方的屏幕。macOS 将编码像素映射到目标显示器的 Quartz 坐标，验证 Retina 与外接屏缩放。Wayland 将捕获流映射到 Portal 给予的逻辑坐标范围或 libei 区域；流像素尺寸和 compositor 坐标不能混用。
4. 用户插拔屏幕、旋转、改变缩放或分辨率时，被控侧停用旧映射并提高 `layout_epoch`，使队列里的旧点击失效。主控侧收到新布局后先更新窗口和画面，再恢复对应屏幕的输入。新屏幕需重新由本机授权。移除仅剩的已授权屏幕时暂停共享，等待新选择。
5. 键盘以物理键、按下/释放和修饰键事件为主，由目标平台适配到本地键盘。以被控端应用焦点为准。主控端只有当前聚焦的远程窗口发送输入，窗口切换、撤销控制或掉线均释放已发送的按键和鼠标键。验收按需求验证普通字符、常用快捷键、拖拽和本机输入法行为。

## 6. 双向文件传输

文件发送和接收共用同一个流程，两种桌面模式都允许发起。文件功能只处理发送方本机选中的文件；接收是否开始及保存位置由接收方在本机确认。传输权限按文件请求管理，独立于键鼠授权。

| 阶段 | 协议和处理 |
| --- | --- |
| 提议 | `FileOffer` 包含文件条目 ID、文件名、长度与总量，发送方路径只保留在本机。校验单文件限额初始为 2 GiB、文件数、队列长度和任务 ID。空文件可以走完整确认与提交流程。 |
| 选择与同意 | 接收端展示提议，在受保护的本机对话框中选择文件和保存目录。`FileAccept` 只返回接受的条目及接收能力，不返回目标路径。拒绝、超时或取消后销毁请求，不打开可写文件。 |
| 传输 | 服务端在双方会话内开通对应文件方向。初始块大小 64 KiB，每方向最多 4 块未确认数据作为原型参数。每块带传输 ID、文件 ID 和偏移量。接收端按顺序写入同目标目录的独占临时文件，写入成功的应用层回执归还发送额度。服务端只用有界缓冲转发，接收端背压会限制发送进度。 |
| 校验与提交 | 流式计算 SHA-256 与长度，接收端校验相符后将临时文件以同目录、不覆盖的原子方式提交到已选择位置，再发 `FileComplete`。文件名按目标平台校验，仅接受安全的单段名称；防止目录穿越、意外跟随符号链接和并发覆盖。同名文件由接收方选择重命名或跳过。摘要用于传输与落盘完整性，发布包中的代码签名与文件传输互不相关。 |
| 中断和重试 | 任一方取消、传输授权撤销、磁盘不足、连接丢失或摘要不一致时停止该任务并清理临时文件。强制退出后由下次启动依据应用自己的临时文件登记安全清理。会话仍有效时可重新发起，重试走新确认和新任务 ID。接收完成的文件仅遵循系统默认打开行为，应用不自动执行。 |

双向可同时传输。每个方向维护独立限速和额度，服务端再施加按会话、按实例带宽上限。控制连接优先、画面保底，文件使用剩余带宽。限速和压测结合验证正常网络下的输入延迟与本机即时结束。TCP 链路拥塞影响各流时，下调文件吞吐和画面码率，避免用扩大缓冲掩盖延迟。

## 7. 最小开发顺序

1. **部署与发行验证**。完成两个 Linux 实例、两个监听、匿名状态 API、三种包的生成及冷启动握手。先在干净 Mac 验证公证应用和启动文档，在 Ubuntu 上验证 `.deb` 安装及应用菜单启动。该阶段可用模拟状态完成隔离和隐私验收。
2. **平台能力与最小桌面闭环**。同步验证 Windows WGC、macOS ScreenCaptureKit 和 Ubuntu Wayland Portal 的单屏、多屏和控制授权。跑通一屏画面与键鼠，然后加入屏幕订阅、坐标版本、平铺与独立窗口。
3. **文件、中继并发与发布**。加入独立双向文件传输、并发控制、错误清理、升级回滚和客户端重连。跑完验收矩阵并确认可公开的源码、包、示例配置与日志中没有本地用户名、个人路径、私钥或真实连接凭证。

## 8. 首发验证门槛

这些是设计验收要求，未进行跨平台实测。需求中的性能基线保持不变。下表列出冻结选型前必须得到的结果。

| 门槛 | 核对内容 | 对应需求 |
| --- | --- | --- |
| 两实例部署与私有管理 | 全新 Linux 启动 A、B，Caddy 只代理公开端口。A、B 的状态、邀请码、会话及下载绑定隔离；停掉 B，A 继续。内部管理 API 与静态管理资源无法从公网入口取得；检查响应、日志和包内容的隐私白名单。 | AC-01、AC-08、AC-09 |
| 下载后自动连接 | 在首次安装的三个系统上从真实下载网页取得专属包，执行对应启动动作，完全无需键入地址。macOS 验证两架构的 Finder 注册、启动文档、公证与两个实例切换；Ubuntu 验证两个实例包可并存。服务端改版和证书续期后老包能连接，错误证书和实例 ID 均失败。 | AC-01、AC-09、AC-12 |
| 系统许可与本机确认 | 三种系统验证拒绝与撤销采集、控制授权。控制会话尝试通过远程操作点击被控端的保护对话框，确认请求不会生效；断线、锁屏和受限桌面时清除输入与数据权限。 | AC-02、AC-03、AC-04、AC-12 |
| 多屏与跨平台 | 三平台各当被控端，验证单屏选择、双屏平铺、双窗口上两块本机屏幕、混合 DPI、左侧副屏、竖屏和热插拔后旧输入失效。Ubuntu 24.04 在实际 GNOME Wayland 会话中验证系统授权、两屏采集和双屏输入映射，记录 Portal 后端版本和使用的 API。按主控、被控方向完成 9 组互连。 | AC-05、AC-10、AC-12 |
| 画面与文件并发 | 单屏基线先达到首帧 P95 ≤ 3 秒、平均 ≥ 20 fps、输入可见反馈 P95 ≤ 300 ms，再记录同机双屏时的 CPU、GPU、内存和带宽。验证达到默认上限的文件、同时互传、同名文件、中断清理和弱网降级；记录五对会话时中继峰值。 | AC-06、AC-07、AC-11 |

最先决定方案能否落地的是 **macOS 专属包首次启动、Ubuntu Wayland 双屏输入映射，以及软件 VP8 在双屏和文件并发下的延迟**。若其中一项未达要求，先在该层替换打包入口、平台适配或媒体实现，继续沿用已验证的实例隔离、授权状态机和 Web 管理模型。
